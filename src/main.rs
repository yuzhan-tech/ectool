mod cli;

use anyhow::{bail, Context, Result};
use clap::Parser;
use cli::{
    AtArgs, Cli, Commands, DownloadArgs, DumpArgs, EraseArgs, FirmwareClass, FlashArgs,
    FlashImageArgs, SelectionArgs, ShellCommand, ShellLine, Transport, RAW_ADDRESS_WARNING,
};
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect};
use ectool::{
    binpkg_entry_target, entry_class, find_download_port_now, open_port, parse_binpkg,
    plan_selected_binpkg_images, resolve_transfer_config, wait_for_download_port, AgentBootConfig,
    BinpkgResult, DownloadPort, EntryClass, EntrySelection, FlashSession, FlashStorage,
    ImageTarget, PackageSelection, PlannedImage, PortType, TransferOverrides,
};
use indicatif::{ProgressBar, ProgressStyle};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn parse_u32(value: &str, label: &str) -> Result<u32> {
    let value = value.trim();
    let (digits, radix) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map(|digits| (digits, 16))
        .unwrap_or((value, 10));
    u32::from_str_radix(digits, radix).with_context(|| format!("Invalid {label} value: {value}"))
}

fn port_type(transport: Transport) -> PortType {
    match transport {
        Transport::Usb => PortType::Usb,
        Transport::Uart => PortType::Uart,
    }
}

/// The requested transport, or the one inferred from the port. An explicit
/// choice always wins, but a contradiction of the detected port is reported.
fn select_port_type(requested: Option<Transport>, port: &DownloadPort) -> PortType {
    let inferred = port.inferred_port_type();
    let selected = requested.map_or(inferred, port_type);
    if selected == PortType::Uart && inferred == PortType::Usb {
        log::warn!(
            "--transport uart overrides the detected native USB download port {}. \
             If the package enables dribble download, a USB AgentBoot can write \
             corrupted data and still report success",
            port.name
        );
    }
    selected
}

/// The transport to enter download mode for, chosen before the reset. A port
/// that does not exist yet is a USB download port that the reset will create.
fn reset_port_type(requested: Option<Transport>, existing: Option<&DownloadPort>) -> PortType {
    match (requested, existing) {
        (Some(transport), _) => port_type(transport),
        (None, Some(port)) => port.inferred_port_type(),
        (None, None) => PortType::Usb,
    }
}

fn load_package(path: &Path) -> Result<BinpkgResult> {
    let data = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    parse_binpkg(&data, true).with_context(|| format!("Failed to parse {}", path.display()))
}

fn prepare_download_port(
    args: &DownloadArgs,
    at_port: Option<(&str, u32)>,
) -> Result<DownloadPort> {
    if matches!(args.transport, Some(Transport::Uart)) && args.port == "auto" {
        bail!("UART download ports are never auto-detected; specify --port");
    }

    let existing = find_download_port_now(&args.port)?;
    let verified_usb_boot = existing
        .as_ref()
        .map(|port| port.verified_usb_download)
        .unwrap_or(false);

    if !verified_usb_boot {
        if let Some((at_port, at_baud)) = at_port {
            match reset_port_type(args.transport, existing.as_ref()) {
                PortType::Usb => ectool::serial::at::enter_download_mode(at_port, at_baud)?,
                PortType::Uart => ectool::serial::at::enter_uart_download_mode(at_port, at_baud)?,
            }
        } else if existing.is_none() {
            log::info!(
                "Waiting for download mode. Use the BOOT pin, or pass --at-port to send AT+ECRST"
            );
        }
    }

    wait_for_download_port(&args.port, Duration::from_secs(args.timeout))
}

fn start_session(
    args: &DownloadArgs,
    at_port: Option<(&str, u32)>,
    package: Option<&BinpkgResult>,
) -> Result<FlashSession> {
    let resolve = |port_type| {
        resolve_transfer_config(
            package,
            port_type,
            TransferOverrides {
                agent_baud: args.agent_baud,
                ..TransferOverrides::default()
            },
        )
    };
    // Reject malformed bundled settings before touching a device. An explicit
    // port may not exist yet, so without --transport either one may be used.
    match args.transport {
        Some(transport) => {
            resolve(port_type(transport))?;
        }
        None if args.port == "auto" => {
            resolve(PortType::Usb)?;
        }
        None => {
            resolve(PortType::Usb)?;
            resolve(PortType::Uart)?;
        }
    }
    let agentboot = args.agentboot.as_path();
    let agent = fs::read(agentboot)
        .with_context(|| format!("Failed to read agentboot {}", agentboot.display()))?;
    if agent.is_empty() {
        bail!("agentboot {} is empty", agentboot.display());
    }

    let download_port = prepare_download_port(args, at_port)?;

    let port_type = select_port_type(args.transport, &download_port);
    let resolved = resolve(port_type)?;
    log::info!(
        "Using download port {} ({port_type:?}, {})",
        download_port.name,
        if args.transport.is_some() {
            "from --transport"
        } else {
            "inferred"
        }
    );
    let port = open_port(&download_port.name, port_type)?;
    log::info!(
        "Loading agentboot {} at {} baud",
        agentboot.display(),
        resolved.agent_baud
    );
    FlashSession::start(
        port,
        AgentBootConfig {
            data: &agent,
            baud: resolved.agent_baud,
            pullup_qspi: resolved.pullup_qspi,
        },
        resolved.transfer,
    )
}

fn package_selection(args: &SelectionArgs) -> EntrySelection {
    if !args.entry.is_empty() || !args.entry_index.is_empty() {
        return EntrySelection::Entries {
            names: args.entry.clone(),
            indices: args.entry_index.clone(),
        };
    }
    if args.class.is_empty() {
        return EntrySelection::All;
    }
    let mut selected = PackageSelection {
        bootloader: false,
        ap: false,
        cp: false,
        pkgflx: false,
    };
    for class in &args.class {
        match class {
            FirmwareClass::Bl => selected.bootloader = true,
            FirmwareClass::Ap => selected.ap = true,
            FirmwareClass::Cp => selected.cp = true,
            FirmwareClass::Pkgflx => selected.pkgflx = true,
        }
    }
    EntrySelection::Classes(selected)
}

fn storage_name(storage: FlashStorage) -> &'static str {
    match storage {
        FlashStorage::ApFlash => "ap-flash",
        FlashStorage::CpFlash => "cp-flash",
    }
}

/// Prints left-aligned columns separated by two spaces.
fn print_table<const N: usize>(rows: &[[String; N]]) {
    let widths: [usize; N] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or(0)
    });
    for row in rows {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
}

fn inspect_package(package: &BinpkgResult) {
    println!(
        "Product: {} | physical flash capacity: UNKNOWN",
        package.product_name
    );
    let mut rows = vec![[
        "INDEX",
        "NAME",
        "CLASS",
        "STATUS",
        "STORAGE",
        "PACKAGE_ADDRESS",
        "RESOLVED_TARGET",
        "SIZE",
        "DECLARED_ALLOCATION",
    ]
    .map(String::from)];
    let mut problems = Vec::new();
    for (index, entry) in package.entries.iter().enumerate() {
        let (status, storage, target) = match binpkg_entry_target(package, entry) {
            Ok(Some(target)) => {
                let status = match plan_selected_binpkg_images(
                    package,
                    &EntrySelection::Entries {
                        names: vec![],
                        indices: vec![index],
                    },
                ) {
                    Ok(_) => "flashable",
                    Err(error) => {
                        // Kept out of the table so a long reason cannot widen it.
                        problems.push(format!("Entry {index} is invalid: {error}"));
                        "invalid"
                    }
                };
                (
                    status,
                    storage_name(target.storage),
                    format!("0x{:08X}", target.address),
                )
            }
            Ok(None) => ("metadata", "-", "-".into()),
            Err(_) => ("unsupported", "-", "-".into()),
        };
        rows.push([
            index.to_string(),
            entry.name.clone(),
            entry.image_type.clone(),
            status.into(),
            storage.into(),
            format!("0x{:08X}", entry.addr),
            target,
            entry.image_size.to_string(),
            entry.flash_size.to_string(),
        ]);
    }
    print_table(&rows);
    for problem in problems {
        println!("{problem}");
    }
    println!("Target addresses are passed unchanged from package entries; agent storage mappings are unverified. Declared allocations are not total physical capacity.");
}

fn report_unsupported(package: &BinpkgResult) {
    for (index, entry) in package.entries.iter().enumerate() {
        if entry_class(entry) == EntryClass::Unsupported {
            eprintln!("Unsupported loadable entry {index}: {} ({}). It cannot be flashed; default selection fails. Use an explicit supported selection to exclude it.", entry.name, entry.image_type);
        }
    }
}

fn interactive_selection(package: &BinpkgResult) -> Result<EntrySelection> {
    if !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || !std::io::stderr().is_terminal()
    {
        bail!("--interactive requires a terminal for input and display");
    }
    inspect_package(package);
    let mut indices = Vec::new();
    let mut labels = Vec::new();
    for (index, entry) in package.entries.iter().enumerate() {
        if matches!(
            entry_class(entry),
            EntryClass::Metadata | EntryClass::Unsupported
        ) {
            continue;
        }
        // An invalid supported entry must be reported, not silently removed.
        plan_selected_binpkg_images(
            package,
            &EntrySelection::Entries {
                names: vec![],
                indices: vec![index],
            },
        )?;
        indices.push(index);
        labels.push(format!(
            "[{index}] {} ({}, {} bytes)",
            entry.name, entry.image_type, entry.image_size
        ));
    }
    if indices.is_empty() {
        bail!("package has no supported flashable entries");
    }
    let checked = vec![true; labels.len()];
    let selected = MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt("Select firmware (Space toggles, Enter reviews; metadata cannot be selected)")
        .items(&labels)
        .defaults(&checked)
        .interact_opt()?
        .context("Selection cancelled before opening the download port")?;
    Ok(EntrySelection::Entries {
        names: vec![],
        indices: selected.into_iter().map(|choice| indices[choice]).collect(),
    })
}

fn print_plan(plan: &[PlannedImage<'_>]) {
    println!("Flash plan (package order; physical capacity UNKNOWN):");
    for image in plan {
        println!(
            "  [{}] {} | {} | {} | target 0x{:08X} | {} bytes",
            image.index,
            image.entry.name,
            image.entry.image_type,
            storage_name(image.target.storage),
            image.target.address,
            image.entry.image_size
        );
    }
}

fn progress_bar(total: u64, label: &str) -> ProgressBar {
    let progress = ProgressBar::new(total);
    progress.set_style(
        ProgressStyle::default_bar()
            .template(&format!(
                "  {{bar:40.cyan/blue}} {{percent:>3}}% {{pos:>7}}/{{len:7}} {label}"
            ))
            .expect("static progress template is valid")
            .progress_chars("##-"),
    );
    progress
}

fn validate_range(address: u32, size: u32) -> Result<()> {
    if size == 0 {
        bail!("size must be greater than zero");
    }
    address
        .checked_add(size - 1)
        .context("address range overflows 32-bit space")?;
    Ok(())
}

/// A command validated on the host, ready to run on an AgentBoot session.
enum Job {
    Flash {
        package: BinpkgResult,
        selection: EntrySelection,
    },
    Image {
        data: Vec<u8>,
        label: String,
        image_type: ectool::ImageKind,
        storage: FlashStorage,
        address: u32,
    },
    Erase {
        address: u32,
        size: u32,
    },
    Dump {
        address: u32,
        size: u32,
        output: PathBuf,
    },
}

impl Job {
    fn done_message(&self) -> &'static str {
        match self {
            Job::Flash { .. } => "Images were written",
            Job::Image { .. } => "Image was written",
            Job::Erase { .. } => "Erase completed",
            Job::Dump { .. } => "Read completed",
        }
    }
}

/// The device work succeeded but the dump file could not be written.
#[derive(Debug)]
struct HostOutputError;
impl std::fmt::Display for HostOutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("read succeeded, but writing the output failed")
    }
}
impl std::error::Error for HostOutputError {}

fn prepare_flash(args: &FlashArgs) -> Result<Job> {
    let package = load_package(&args.file)?;
    report_unsupported(&package);
    let selection = if args.selection.interactive {
        interactive_selection(&package)?
    } else {
        package_selection(&args.selection)
    };
    let plan = plan_selected_binpkg_images(&package, &selection)?;
    print_plan(&plan);
    if args.selection.interactive
        && !Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Flash exactly this plan?")
            .default(false)
            .interact()?
    {
        bail!("Flash cancelled before any device I/O");
    }
    log::info!("Package product: {}", package.product_name);
    Ok(Job::Flash { package, selection })
}

fn prepare_image(args: &FlashImageArgs) -> Result<Job> {
    let address = parse_u32(&args.address, "address")?;
    let data =
        fs::read(&args.file).with_context(|| format!("Failed to read {}", args.file.display()))?;
    let size = u32::try_from(data.len()).context("image is too large")?;
    validate_range(address, size)?;
    let label = args.file.display().to_string();
    let image_type: ectool::ImageKind = args.image_type.into();
    let storage: FlashStorage = args.storage.into();
    eprintln!(
        "Raw write: {label}, {image_type:?}, {}, address 0x{address:08X} (unchanged), {size} bytes",
        storage_name(storage)
    );
    Ok(Job::Image {
        data,
        label,
        image_type,
        storage,
        address,
    })
}

fn prepare_erase(args: &EraseArgs) -> Result<Job> {
    let address = parse_u32(&args.address, "address")?;
    let size = parse_u32(&args.size, "size")?;
    validate_range(address, size)?;
    Ok(Job::Erase { address, size })
}

fn prepare_dump(args: &DumpArgs) -> Result<Job> {
    let address = parse_u32(&args.address, "address")?;
    let size = parse_u32(&args.size, "size")?;
    validate_range(address, size)?;
    if args
        .output
        .try_exists()
        .with_context(|| format!("Failed to check {}", args.output.display()))?
    {
        bail!(
            "Output {} already exists; choose a new file",
            args.output.display()
        );
    }
    Ok(Job::Dump {
        address,
        size,
        output: args.output.clone(),
    })
}

fn run_job(session: &mut FlashSession, job: &Job) -> Result<()> {
    match job {
        Job::Flash { package, selection } => {
            let plan = plan_selected_binpkg_images(package, selection)?;
            for image in &plan {
                let data = image
                    .entry
                    .data
                    .as_deref()
                    .expect("the package planner validates retained entry data");
                let progress = progress_bar(data.len() as u64, image.target.tag);
                let mut update = |completed, _total| progress.set_position(completed);
                if let Err(error) = session.flash_image(image.target, data, Some(&mut update)) {
                    progress.abandon_with_message(format!("{} FAILED", image.target.tag));
                    return Err(error)
                        .with_context(|| format!("Failed to flash {}", image.entry.name));
                }
                progress.finish_with_message(format!("{} done", image.target.tag));
            }
            log::info!("Flash complete: {} image(s)", plan.len());
        }
        Job::Image {
            data,
            label,
            image_type,
            storage,
            address,
        } => {
            let progress = progress_bar(data.len() as u64, label);
            let mut update = |completed, _total| progress.set_position(completed);
            if let Err(error) = session.flash_image(
                ImageTarget {
                    image_type: *image_type,
                    storage: *storage,
                    address: *address,
                    tag: label,
                },
                data,
                Some(&mut update),
            ) {
                progress.abandon_with_message("image FAILED");
                return Err(error);
            }
            progress.finish_with_message("image done");
        }
        Job::Erase { address, size } => {
            let progress = progress_bar(*size as u64, "erase range");
            let mut update = |completed, _total| progress.set_position(completed);
            if let Err(error) = session.erase_with_progress(*address, *size, Some(&mut update)) {
                progress.abandon_with_message("erase range FAILED");
                return Err(error);
            }
            progress.finish_with_message("erase range done");
        }
        Job::Dump {
            address,
            size,
            output,
        } => {
            let data = session.read(*address, *size)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)
                .and_then(|mut file| file.write_all(&data).map(|()| file))
                .with_context(|| {
                    format!(
                        "Failed to write {} (existing files are not overwritten)",
                        output.display()
                    )
                })
                .context(HostOutputError)?;
            file.flush().context(HostOutputError)?;
            log::info!("Wrote {} bytes to {}", size, output.display());
        }
    }
    Ok(())
}

fn at_port(at: &AtArgs) -> Option<(&str, u32)> {
    at.at_port.as_deref().map(|port| (port, at.at_baud))
}

/// Run one command in its own AgentBoot session and reboot afterwards.
fn one_shot(job: Job, download: &DownloadArgs, at: Option<&AtArgs>) -> Result<()> {
    if !matches!(job, Job::Flash { .. }) {
        eprintln!("{RAW_ADDRESS_WARNING}");
    }
    let package = match &job {
        Job::Flash { package, .. } => Some(package),
        _ => None,
    };
    let mut session = start_session(download, at.and_then(at_port), package)?;
    if let Err(error) = run_job(&mut session, &job) {
        // Failed reads and erases already attempted a recovery reset, and a
        // failed image write is left alone. A dump whose device read
        // succeeded still needs its final reset.
        if error.downcast_ref::<HostOutputError>().is_some() {
            if let Err(reset_error) = session.finish_reset() {
                return Err(error).context(format!(
                    "the recovery device reset also failed: {reset_error:#}"
                ));
            }
        }
        return Err(error);
    }
    session
        .finish_reset()
        .with_context(|| format!("{}, but the final device reset failed", job.done_message()))
}

enum LineSource {
    Editor(rustyline::DefaultEditor),
    Reader(Box<dyn std::io::BufRead>),
}

impl LineSource {
    /// Next line, or None at end of input, Ctrl-D or Ctrl-C.
    fn next_line(&mut self) -> Result<Option<String>> {
        match self {
            LineSource::Editor(editor) => match editor.readline("ectool> ") {
                Ok(line) => {
                    let _ = editor.add_history_entry(line.as_str());
                    Ok(Some(line))
                }
                Err(
                    rustyline::error::ReadlineError::Eof
                    | rustyline::error::ReadlineError::Interrupted,
                ) => Ok(None),
                Err(error) => Err(error).context("failed to read a shell line"),
            },
            LineSource::Reader(reader) => {
                let mut line = String::new();
                if reader
                    .read_line(&mut line)
                    .context("failed to read a shell line")?
                    == 0
                {
                    return Ok(None);
                }
                Ok(Some(line))
            }
        }
    }
}

/// Parse and run one shell line. Ok(false) means the user asked to exit.
fn run_shell_line(session: &mut FlashSession, words: &[String]) -> Result<bool> {
    let line = match ShellLine::try_parse_from(words) {
        Ok(line) => line,
        Err(error) => {
            use clap::error::ErrorKind;
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) {
                let _ = error.print();
                return Ok(true);
            }
            let message = error.render().to_string();
            bail!(
                "{}",
                message
                    .strip_prefix("error: ")
                    .unwrap_or(&message)
                    .trim_end()
            );
        }
    };
    let job = match line.command {
        ShellCommand::Exit => return Ok(false),
        ShellCommand::Inspect { file } => {
            inspect_package(&load_package(&file)?);
            return Ok(true);
        }
        ShellCommand::Flash(args) => prepare_flash(&args)?,
        ShellCommand::FlashImage(args) => prepare_image(&args)?,
        ShellCommand::Erase(args) => prepare_erase(&args)?,
        ShellCommand::Dump(args) => prepare_dump(&args)?,
    };
    run_job(session, &job)?;
    Ok(true)
}

/// Load AgentBoot once, run commands from a prompt, stdin or a script, then
/// boot the normal firmware.
fn shell(download: &DownloadArgs, at: &AtArgs, script: Option<&Path>) -> Result<()> {
    let mut source = match script {
        Some(path) => LineSource::Reader(Box::new(std::io::BufReader::new(
            fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?,
        ))),
        None if std::io::stdin().is_terminal() => LineSource::Editor(
            rustyline::DefaultEditor::new().context("failed to start the line editor")?,
        ),
        None => LineSource::Reader(Box::new(std::io::BufReader::new(std::io::stdin()))),
    };
    let interactive = matches!(source, LineSource::Editor(_));

    eprintln!("{RAW_ADDRESS_WARNING}");
    let mut session = start_session(download, at_port(at), None)?;
    session.set_recovery_reset(false);
    if interactive {
        eprintln!("AgentBoot is running. Type `help` for commands; `exit` or Ctrl-D boots the normal firmware.");
    }

    let mut line_number = 0;
    let outcome = loop {
        let line = match source.next_line() {
            Ok(Some(line)) => line,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        line_number += 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let result = match shlex::split(line) {
            Some(words) => run_shell_line(&mut session, &words),
            None => Err(anyhow::anyhow!("unbalanced quotes")),
        };
        match result {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(error) => {
                if !session.is_responsive() {
                    return Err(error).context(
                        "AgentBoot stopped answering; leaving the shell without booting the firmware",
                    );
                }
                if !interactive {
                    break Err(error)
                        .with_context(|| format!("shell stopped at line {line_number}"));
                }
                eprintln!("error: {error:#}");
            }
        }
    };

    eprintln!("Leaving AgentBoot; booting the normal firmware.");
    let reset = session
        .finish_reset()
        .context("failed to boot the normal firmware");
    outcome.and(reset)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let log_level = if cli.debug { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level))
        .format_target(false)
        .format_timestamp(None)
        .init();

    match cli.command {
        Commands::Inspect { file } => {
            let package = load_package(&file)?;
            inspect_package(&package);
            Ok(())
        }
        Commands::Flash { args, download, at } => {
            one_shot(prepare_flash(&args)?, &download, Some(&at))
        }
        Commands::FlashImage { args, download } => one_shot(prepare_image(&args)?, &download, None),
        Commands::Erase { args, download } => one_shot(prepare_erase(&args)?, &download, None),
        Commands::Dump { args, download } => one_shot(prepare_dump(&args)?, &download, None),
        Commands::Shell {
            download,
            at,
            script,
        } => shell(&download, &at, script.as_deref()),
        Commands::Unilog {
            port,
            baud,
            comdb,
            raw,
            phy,
            owner,
            module,
            sub,
            level,
            decode,
            out_file,
            append,
            comdb_version_check,
        } => ectool::unilog::run(ectool::unilog::UnilogArgs {
            port,
            baud,
            comdb,
            raw,
            phy,
            owner,
            module,
            sub,
            level,
            file: decode,
            out: out_file,
            append,
            comdb_version_check,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_is_inferred_from_the_port_unless_requested() {
        let port = |verified_usb_download| DownloadPort {
            name: "port".to_string(),
            verified_usb_download,
        };
        assert_eq!(select_port_type(None, &port(true)), PortType::Usb);
        assert_eq!(select_port_type(None, &port(false)), PortType::Uart);
        // An explicit choice wins even when it contradicts the port.
        let uart = Some(Transport::Uart);
        assert_eq!(select_port_type(uart, &port(true)), PortType::Uart);
        let usb = Some(Transport::Usb);
        assert_eq!(select_port_type(usb, &port(false)), PortType::Usb);
    }

    #[test]
    fn reset_targets_uart_only_for_a_present_or_requested_uart_port() {
        let adapter = DownloadPort {
            name: "adapter".to_string(),
            verified_usb_download: false,
        };
        assert_eq!(reset_port_type(None, None), PortType::Usb);
        assert_eq!(reset_port_type(None, Some(&adapter)), PortType::Uart);
        assert_eq!(
            reset_port_type(Some(Transport::Usb), Some(&adapter)),
            PortType::Usb
        );
        assert_eq!(reset_port_type(Some(Transport::Uart), None), PortType::Uart);
    }

    #[test]
    fn cli_selection_forms_class_unions_or_exact_entries() {
        assert_eq!(
            package_selection(&SelectionArgs::default()),
            EntrySelection::All
        );
        assert_eq!(
            package_selection(&SelectionArgs {
                class: vec![FirmwareClass::Ap, FirmwareClass::Cp, FirmwareClass::Ap],
                ..Default::default()
            }),
            EntrySelection::Classes(PackageSelection {
                bootloader: false,
                ap: true,
                cp: true,
                pkgflx: false
            })
        );
        assert_eq!(
            package_selection(&SelectionArgs {
                entry: vec!["exact".into()],
                entry_index: vec![3],
                ..Default::default()
            }),
            EntrySelection::Entries {
                names: vec!["exact".into()],
                indices: vec![3]
            }
        );
    }
    #[test]
    fn raw_ranges_reject_zero_and_overflow_before_device_io() {
        assert!(validate_range(0, 0).is_err());
        assert!(validate_range(u32::MAX, 2).is_err());
        assert!(validate_range(u32::MAX, 1).is_ok());
    }
}
