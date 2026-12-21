pub mod capture;
pub mod comdb;
pub mod decode;
pub mod filter;
pub mod output;

use crate::transport::{CancellationToken, Connector, SerialConnector, Transport};
use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default baud rate for live UniLog capture.
///
/// Physical UART capture must use the rate configured by the firmware. USB CDC
/// ACM ignores this host-side line-rate setting at the wire.
pub const DEFAULT_UNILOG_BAUD: u32 = 3_000_000;

/// Stack-scratch buffer for one `serial.read()` call.
const READ_BUF_SIZE: usize = 4096;
/// EPAT sends `at^logversion\r\n` (note the CRLF) on the same port; the device's
/// log command handler matches the `^logversion` substring. The reply, if any,
/// comes back as a UniLog record (`"LOGVERSION : %s"`), not a plain AT response.
const LOG_VERSION_COMMAND: &[u8] = b"^logversion\r\n";
const LOG_VERSION_TIMEOUT: Duration = Duration::from_millis(1500);
const LOG_VERSION_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Policy for comparing the live device's UniLog DB version with the COMDB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum ComdbVersionCheck {
    /// Probe when possible, but warn and continue if the version cannot be
    /// checked or does not match.
    #[default]
    Default,
    /// Require the device and COMDB versions to be present and equal.
    Strict,
    /// Do not probe or compare versions.
    Off,
}

impl ComdbVersionCheck {
    fn enabled(self) -> bool {
        self != Self::Off
    }
}

/// Arguments for the `unilog` subcommand.
pub struct UnilogArgs {
    pub port: Option<String>,
    pub baud: u32,
    pub comdb: Option<PathBuf>,
    pub raw: bool,
    pub phy: bool,
    pub owner: Vec<String>,
    pub module: Vec<String>,
    pub sub: Vec<String>,
    pub level: Vec<String>,
    pub file: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub append: bool,
    pub comdb_version_check: ComdbVersionCheck,
}

/// Live capture settings independent of device discovery, serial baud or replay.
/// Rendered records go to stdout; `out` optionally preserves the binary input.
#[derive(Default)]
pub struct CaptureOptions {
    pub comdb: Option<PathBuf>,
    pub raw: bool,
    pub phy: bool,
    pub owner: Vec<String>,
    pub module: Vec<String>,
    pub sub: Vec<String>,
    pub level: Vec<String>,
    pub out: Option<PathBuf>,
    pub append: bool,
    pub comdb_version_check: ComdbVersionCheck,
}

/// Capture from a caller-supplied connector. No serial enumeration, firmware
/// profiles or discovery is performed here. Connector errors propagate. The
/// cancellation token stops capture normally between bounded I/O operations.
pub fn run_with_connector(
    options: CaptureOptions,
    connector: &mut dyn Connector,
    cancel: &CancellationToken,
) -> Result<()> {
    run_inner(
        UnilogArgs {
            port: None,
            baud: 0,
            file: None,
            comdb: options.comdb,
            raw: options.raw,
            phy: options.phy,
            owner: options.owner,
            module: options.module,
            sub: options.sub,
            level: options.level,
            out: options.out,
            append: options.append,
            comdb_version_check: options.comdb_version_check,
        },
        connector,
        cancel,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DictionarySource {
    Comdb(PathBuf),
}

fn select_dictionary_source(raw: bool, comdb: Option<PathBuf>) -> Result<Option<DictionarySource>> {
    if raw {
        return Ok(None);
    }

    if let Some(path) = comdb {
        return Ok(Some(DictionarySource::Comdb(path)));
    }

    bail!("unilog decoding requires a dictionary: pass --comdb <comdb.txt> or --raw")
}

fn load_dictionary(source: &DictionarySource) -> Result<comdb::Comdb> {
    match source {
        DictionarySource::Comdb(path) => {
            let db = comdb::Comdb::from_path(path)
                .with_context(|| format!("loading comdb {}", path.display()))?;
            log::info!("Loaded comdb {} ({} sites)", path.display(), db.len());
            Ok(db)
        }
    }
}

fn open_out_file(path: &Path, append: bool) -> Result<File> {
    if append {
        return OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Failed to open --out-file {}", path.display()));
    }

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "--out-file {} already exists; pass --append to append",
                path.display()
            )
        }
        Err(err) => {
            Err(err).with_context(|| format!("Failed to create --out-file {}", path.display()))
        }
    }
}

fn normalize_log_version(version: &str) -> Option<String> {
    let trimmed = version
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '\0');
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    let parsed = u32::from_str_radix(hex, 16).ok()?;
    Some(format!("0x{parsed:08x}"))
}

fn extract_log_version(body: &str) -> Option<String> {
    let marker = body.find("LOGVERSION")?;
    let rest = &body[marker + "LOGVERSION".len()..];
    let value = rest.trim_start().strip_prefix(':')?.trim_start();
    let token = value.split_whitespace().next()?;
    normalize_log_version(token)
}

fn validate_log_version(device_version: &str, db: &comdb::Comdb) -> Result<()> {
    let expected = db
        .db_version()
        .ok_or_else(|| anyhow::anyhow!("comdb has no DbVersion block"))?;
    let actual = normalize_log_version(device_version)
        .ok_or_else(|| anyhow::anyhow!("invalid device LOGVERSION: {device_version:?}"))?;

    if actual == expected {
        Ok(())
    } else {
        bail!("UniLog DB version mismatch: device {actual}, comdb {expected}")
    }
}

fn handle_version_check_issue(policy: ComdbVersionCheck, error: anyhow::Error) -> Result<()> {
    match policy {
        ComdbVersionCheck::Default => {
            log::warn!("{error}");
            Ok(())
        }
        ComdbVersionCheck::Strict => Err(error),
        ComdbVersionCheck::Off => Ok(()),
    }
}

fn validate_version_check_context(
    policy: ComdbVersionCheck,
    has_comdb: bool,
    replay: bool,
) -> Result<()> {
    if policy != ComdbVersionCheck::Strict {
        return Ok(());
    }
    if replay {
        bail!("--comdb-version-check strict requires live capture; it cannot check --decode replay")
    }
    if !has_comdb {
        bail!("--comdb-version-check strict requires decoded mode with --comdb")
    }
    Ok(())
}

struct ProbeControl<'a> {
    policy: ComdbVersionCheck,
    cancel: &'a CancellationToken,
}

/// Probe the device's UniLog DB version with `at^logversion`.
///
/// The reply (when it comes) is a UniLog record `"LOGVERSION : <hex>"` emitted by
/// the device's log command handler, not a plain AT response. In practice many
/// firmware builds never answer: the USB UniLog endpoint can be IN-only, so
/// the downlink command never reaches the handler. EPAT itself sends the command
/// repeatedly, gets no reply, and proceeds anyway. The default policy mirrors
/// that behavior; strict policy returns an error on missing metadata, no reply,
/// or a mismatch. Records seen while waiting are printed so no data is lost.
/// Their terminal output is deferred until after the probe so an existing log
/// backlog cannot consume the version-check deadline through stdout writes.
fn verify_device_log_version(
    serial: &mut dyn Transport,
    db: &comdb::Comdb,
    capture: &mut capture::EpatStreamDecoder,
    out_file: &mut Option<File>,
    show_phy: bool,
    filters: &filter::Filters,
    control: ProbeControl<'_>,
) -> Result<()> {
    let ProbeControl { policy, cancel } = control;
    let Some(expected) = db.db_version() else {
        return handle_version_check_issue(
            policy,
            anyhow::anyhow!("comdb has no DbVersion block; skipping UniLog DB version check"),
        );
    };

    let deadline = Instant::now() + LOG_VERSION_TIMEOUT;
    let mut next_attempt = Instant::now();
    let mut attempts = 0u32;
    let mut buf = [0u8; READ_BUF_SIZE];
    let mut deferred_lines = Vec::new();

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            print_deferred_lines(&mut deferred_lines);
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        serial.set_timeout(remaining.min(Duration::from_millis(100)))?;
        let now = Instant::now();
        if now >= next_attempt {
            let send_result = serial
                .write_all(LOG_VERSION_COMMAND)
                .context("write logversion command")
                .and_then(|()| serial.flush().context("flush logversion command"));
            if let Err(error) = send_result {
                print_deferred_lines(&mut deferred_lines);
                return handle_version_check_issue(policy, error);
            }
            attempts += 1;
            next_attempt = now + LOG_VERSION_RETRY_INTERVAL;
            if attempts > 1 {
                log::debug!("Retried ^logversion probe (attempt {attempts})");
            }
        }

        match serial.read(&mut buf) {
            Ok(n) if n > 0 => {
                let chunk = &buf[..n];
                if let Some(f) = out_file.as_mut() {
                    if let Err(error) = f.write_all(chunk).context("write --out-file file") {
                        print_deferred_lines(&mut deferred_lines);
                        return Err(error);
                    }
                }

                let records = capture.feed(chunk);
                let mut reported_version = None;
                for rec in &records {
                    let line = decode::decode(rec, db);
                    if let Some(version) = extract_log_version(&line.body) {
                        reported_version = Some(version);
                        deferred_lines.push(output::render_decoded(&line));
                        continue;
                    }
                    if hide_unmapped_phy(rec, &line, show_phy) {
                        continue;
                    }
                    if !filters.accepts(rec, &line) {
                        continue;
                    }
                    deferred_lines.push(output::render_decoded(&line));
                }
                if let Some(version) = reported_version {
                    print_deferred_lines(&mut deferred_lines);
                    return match validate_log_version(&version, db) {
                        Ok(()) => Ok(()),
                        Err(error) => handle_version_check_issue(policy, error),
                    };
                }
            }
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "transport closed during version check",
                )
                .into())
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(e) => {
                print_deferred_lines(&mut deferred_lines);
                return Err(e).context("read at^logversion response");
            }
        }
    }

    print_deferred_lines(&mut deferred_lines);
    handle_version_check_issue(
        policy,
        anyhow::anyhow!(
            "Device did not report a UniLog DB version (this firmware may not answer \
             ^logversion); expected comdb {expected} after {attempts} attempts over {:.3}s",
            LOG_VERSION_TIMEOUT.as_secs_f64()
        ),
    )
}

fn print_deferred_lines(lines: &mut Vec<String>) {
    for line in lines.drain(..) {
        println!("{line}");
    }
}

/// Owner IDs 0 (PHY_ONLINE) and 1 (PHY_OFFLINE) are the PHY layer. PHY records
/// have no text definition in any comdb/database and make up the bulk of the
/// stream, so unmapped PHY records are hidden unless `--phy` is set.
const UNILOG_PHY_OWNER_MAX: u8 = 1;

/// Whether to suppress a decoded line: an unmapped PHY record with `--phy` off.
fn hide_unmapped_phy(record: &capture::Record, line: &decode::DecodedLine, show_phy: bool) -> bool {
    line.unmapped && !show_phy && record.owner_id() <= UNILOG_PHY_OWNER_MAX
}

fn validate_live_baud(baud: u32) -> Result<()> {
    if baud == 0 {
        bail!("live UniLog baud must be greater than zero");
    }
    Ok(())
}

/// Entrypoint for the `unilog` subcommand. Captures the UniLog binary stream
/// from the device and prints decoded log records.
pub fn run(args: UnilogArgs) -> Result<()> {
    if args.file.is_none() {
        validate_live_baud(args.baud)?;
        anyhow::ensure!(
            args.port.is_some(),
            "live UniLog capture requires --port <PORT>"
        );
    }
    let mut connector = SerialConnector::new(
        args.port.clone().unwrap_or_default(),
        args.baud,
        Duration::from_millis(100),
    );
    run_inner(args, &mut connector, &CancellationToken::new())
}

fn run_inner(
    args: UnilogArgs,
    connector: &mut dyn Connector,
    cancel: &CancellationToken,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    let UnilogArgs {
        port: _,
        baud: _,
        comdb,
        raw,
        phy,
        owner,
        module,
        sub,
        level,
        file,
        out,
        append,
        comdb_version_check,
    } = args;

    let dictionary_source = select_dictionary_source(raw, comdb)?;
    let db = dictionary_source
        .as_ref()
        .map(load_dictionary)
        .transpose()?;
    validate_version_check_context(comdb_version_check, db.is_some(), file.is_some())?;
    let raw_mode = raw;
    let show_phy = phy;

    let filters = filter::Filters::parse(&owner, &module, &sub, &level)?;
    if raw_mode && filters.has_name_or_level_terms() {
        log::warn!("--raw mode can only filter by numeric id; name/level filters are ignored");
    }

    if let Some(path) = file {
        return replay_from_file(&path, db.as_ref(), raw_mode, show_phy, &filters);
    }

    // Note up front (with the other startup logs) rather than mid-stream, so the
    // record output stays clean. Only relevant in decoded mode — raw mode shows
    // PHY records.
    if !raw_mode && !show_phy && db.is_some() {
        log::info!("Hiding undecodable PHY records (owner 0/1); pass --phy to show them");
    }

    let mut out_file = match &out {
        Some(path) => Some(open_out_file(path, append)?),
        None => None,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }
    let mut serial = match connector.connect(cancel) {
        Ok(stream) => stream,
        Err(_) if cancel.is_cancelled() => return Ok(()),
        Err(error) => return Err(error).context("open capture transport"),
    };
    serial.set_timeout(Duration::from_millis(100))?;
    let mut buf = [0u8; READ_BUF_SIZE];
    let mut capture = capture::EpatStreamDecoder::default();
    if comdb_version_check.enabled() {
        if let Some(ref db) = db {
            verify_device_log_version(
                serial.as_mut(),
                db,
                &mut capture,
                &mut out_file,
                show_phy,
                &filters,
                ProbeControl {
                    policy: comdb_version_check,
                    cancel,
                },
            )?;
        }
    }

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let received = serial.read(&mut buf).and_then(|n| {
            if n == 0 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "transport closed",
                ))
            } else {
                Ok(n)
            }
        });
        match received {
            Ok(n) => {
                let chunk = &buf[..n];
                if let Some(f) = out_file.as_mut() {
                    f.write_all(chunk).context("write --out-file file")?;
                }
                let records = capture.feed(chunk);
                for rec in &records {
                    if raw_mode {
                        if filters.accepts_raw(rec) {
                            println!("{}", output::render_raw(rec));
                        }
                    } else if let Some(ref db) = db {
                        let line = decode::decode(rec, db);
                        if hide_unmapped_phy(rec, &line, show_phy) {
                            continue;
                        }
                        if !filters.accepts(rec, &line) {
                            continue;
                        }
                        println!("{}", output::render_decoded(&line));
                    }
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                log::warn!("UniLog transport read error: {e}. Reconnecting...");
                capture = capture::EpatStreamDecoder::default();
                drop(serial);
                serial = match connector.reconnect(cancel) {
                    Ok(stream) => stream,
                    Err(_) if cancel.is_cancelled() => return Ok(()),
                    Err(e) => return Err(e).context("reconnect capture transport"),
                };
                serial.set_timeout(Duration::from_millis(100))?;
                if comdb_version_check.enabled() {
                    if let Some(ref db) = db {
                        verify_device_log_version(
                            serial.as_mut(),
                            db,
                            &mut capture,
                            &mut out_file,
                            show_phy,
                            &filters,
                            ProbeControl {
                                policy: comdb_version_check,
                                cancel,
                            },
                        )?;
                    }
                }
            }
        }
    }
}

/// Replay a captured byte file through the same decode pipeline as the live
/// path, so a `--out-file` capture (or an EPAT `RecvDump/*.bin` dump) can be decoded
/// offline. EPAT dump framing is stripped automatically when present.
///
/// Each line is stamped with the record's device time (EPAT `UE Time`,
/// `f1:f2:f3:f4`), not the host clock, so replay output never claims the replay
/// moment as the capture time.
fn replay_from_file(
    path: &Path,
    db: Option<&comdb::Comdb>,
    raw_mode: bool,
    show_phy: bool,
    filters: &filter::Filters,
) -> Result<()> {
    let bytes =
        std::fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let stream = capture::strip_epat_dump_framing(&bytes);
    if stream.len() != bytes.len() {
        log::info!(
            "Stripped EPAT dump framing: {} -> {} bytes",
            bytes.len(),
            stream.len()
        );
    }

    let mut capture = capture::EpatStreamDecoder::default();

    // Feed in read-sized chunks so the decoder exercises the same incremental
    // path as live capture (a single huge feed would behave differently across
    // resyncs).
    let mut records = Vec::new();
    for chunk in stream.chunks(READ_BUF_SIZE) {
        records.extend(capture.feed(chunk));
    }
    records.extend(capture.flush());

    let mut printed = 0usize;
    let mut hidden_phy = 0usize;
    for rec in &records {
        if raw_mode {
            if filters.accepts_raw(rec) {
                println!("{}", output::render_raw_replay(rec));
                printed += 1;
            }
        } else if let Some(db) = db {
            let line = decode::decode(rec, db);
            if hide_unmapped_phy(rec, &line, show_phy) {
                hidden_phy += 1;
                continue;
            }
            if !filters.accepts(rec, &line) {
                continue;
            }
            println!("{}", output::render_decoded_replay(&line, rec.device_time));
            printed += 1;
        }
    }

    if hidden_phy > 0 {
        log::info!(
            "Replayed {} records from {} ({} undecodable PHY records hidden; pass --phy to show)",
            printed,
            path.display(),
            hidden_phy
        );
    } else {
        log::info!("Replayed {} records from {}", printed, path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn dictionary_is_required_unless_raw_is_enabled() {
        let err = select_dictionary_source(false, None).unwrap_err();

        assert!(err.to_string().contains("--comdb"));
        assert!(err.to_string().contains("--raw"));
    }

    #[test]
    fn raw_mode_allows_missing_dictionary() {
        assert_eq!(select_dictionary_source(true, None).unwrap(), None);
    }

    #[test]
    fn live_baud_must_be_positive() {
        validate_live_baud(DEFAULT_UNILOG_BAUD).unwrap();
        assert!(validate_live_baud(0).is_err());
    }

    #[test]
    fn explicit_comdb_is_used() {
        let comdb = PathBuf::from("comdb.txt");

        assert_eq!(
            select_dictionary_source(false, Some(comdb.clone())).unwrap(),
            Some(DictionarySource::Comdb(comdb))
        );
    }

    fn decoded(unmapped: bool) -> decode::DecodedLine {
        decode::DecodedLine {
            level: None,
            owner: String::new(),
            module: String::new(),
            site: String::new(),
            body: String::new(),
            unmapped,
        }
    }

    #[test]
    fn hides_unmapped_phy_records_unless_requested() {
        let phy = capture::Record::new(0x1000_0000, vec![]); // owner=1 PHY_OFFLINE
        let custom = capture::Record::new(0x6000_0000, vec![]); // owner=6 CUSTOMER

        // Unmapped PHY is hidden by default, shown with --phy.
        assert!(hide_unmapped_phy(&phy, &decoded(true), false));
        assert!(!hide_unmapped_phy(&phy, &decoded(true), true));
        // Mapped PHY (has a comdb hit) is never hidden.
        assert!(!hide_unmapped_phy(&phy, &decoded(false), false));
        // Unmapped non-PHY (e.g. SIG_DUMP / PS records) is always shown.
        assert!(!hide_unmapped_phy(&custom, &decoded(true), false));
    }

    #[test]
    fn extracts_log_version_from_decoded_response() {
        assert_eq!(
            extract_log_version("LOGVERSION : 0x09573d6f "),
            Some("0x09573d6f".to_string())
        );
        assert_eq!(
            extract_log_version("LOGVERSION:0X09573D6F"),
            Some("0x09573d6f".to_string())
        );
    }

    #[test]
    fn validates_matching_log_version() {
        let db = comdb::Comdb::parse(
            "\
DbVersion
156712303,100
<end>
0,0,0,0,PHY_ONLINE,FOO_MOD,Site0,P_INFO,swLogPrintf(\"value=%d \");
",
        )
        .unwrap();

        validate_log_version("0X09573D6F", &db).unwrap();
    }

    #[test]
    fn rejects_mismatched_log_version() {
        let db = comdb::Comdb::parse(
            "\
DbVersion
156712303,100
<end>
0,0,0,0,PHY_ONLINE,FOO_MOD,Site0,P_INFO,swLogPrintf(\"value=%d \");
",
        )
        .unwrap();

        let err = validate_log_version("0x11111111", &db).unwrap_err();

        assert!(err.to_string().contains("mismatch"));
        assert!(err.to_string().contains("0x11111111"));
        assert!(err.to_string().contains("0x09573d6f"));
    }

    #[test]
    fn version_check_issue_policy_warns_by_default_and_errors_in_strict_mode() {
        handle_version_check_issue(
            ComdbVersionCheck::Default,
            anyhow::anyhow!("version unavailable"),
        )
        .unwrap();
        handle_version_check_issue(
            ComdbVersionCheck::Off,
            anyhow::anyhow!("version unavailable"),
        )
        .unwrap();

        let err = handle_version_check_issue(
            ComdbVersionCheck::Strict,
            anyhow::anyhow!("version unavailable"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "version unavailable");
    }

    #[test]
    fn strict_version_check_requires_live_decoded_capture() {
        validate_version_check_context(ComdbVersionCheck::Strict, true, false).unwrap();

        let replay =
            validate_version_check_context(ComdbVersionCheck::Strict, true, true).unwrap_err();
        assert!(replay.to_string().contains("live capture"));

        let raw =
            validate_version_check_context(ComdbVersionCheck::Strict, false, false).unwrap_err();
        assert!(raw.to_string().contains("--comdb"));

        validate_version_check_context(ComdbVersionCheck::Default, false, true).unwrap();
        validate_version_check_context(ComdbVersionCheck::Off, false, true).unwrap();
    }

    #[test]
    fn out_file_without_append_errors_if_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture.bin");
        std::fs::write(&path, b"old").unwrap();

        let err = open_out_file(&path, false).unwrap_err();

        assert!(err.to_string().contains("--append"));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn out_file_with_append_preserves_existing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture.bin");
        std::fs::write(&path, b"old").unwrap();

        let mut file = open_out_file(&path, true).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);

        assert_eq!(std::fs::read(&path).unwrap(), b"oldnew");
    }

    #[test]
    fn out_file_without_append_creates_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("capture.bin");

        let mut file = open_out_file(&path, false).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
}
