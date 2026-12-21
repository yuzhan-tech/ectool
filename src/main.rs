mod cli;

use anyhow::{bail, Context, Result};
use clap::Parser;
use cli::{
    Cli, Commands, DownloadArgs, FirmwareClass, SelectionArgs, Transport, RAW_ADDRESS_WARNING,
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
use std::path::Path;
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
            ectool::serial::at::enter_download_mode(at_port, at_baud)?;
        } else if existing.is_none() {
            log::info!(
                "Waiting for download mode. Use the BOOT pin, or pass --at-port to send AT+ECRST=delay,99"
            );
        }
    }

    wait_for_download_port(&args.port, Duration::from_secs(args.wait))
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
    let agent = fs::read(&args.agentboot)
        .with_context(|| format!("Failed to read agentboot {}", args.agentboot.display()))?;
    if agent.is_empty() {
        bail!("agentboot {} is empty", args.agentboot.display());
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
        args.agentboot.display(),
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

fn flash_package(
    file: &Path,
    args: &DownloadArgs,
    at_port: Option<(&str, u32)>,
    selection_args: &SelectionArgs,
) -> Result<()> {
    let package = load_package(file)?;
    report_unsupported(&package);
    let selection = if selection_args.interactive {
        interactive_selection(&package)?
    } else {
        package_selection(selection_args)
    };
    let plan = plan_selected_binpkg_images(&package, &selection)?;
    print_plan(&plan);
    if selection_args.interactive
        && !Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Flash exactly this plan?")
            .default(false)
            .interact()?
    {
        bail!("Flash cancelled before opening the download port");
    }
    log::info!("Package product: {}", package.product_name);
    let mut session = start_session(args, at_port, Some(&package))?;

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
            return Err(error).with_context(|| format!("Failed to flash {}", image.entry.name));
        }
        progress.finish_with_message(format!("{} done", image.target.tag));
    }

    session
        .finish_reset()
        .context("Images were written, but the final device reset failed")?;
    log::info!("Flash complete: {} image(s)", plan.len());
    Ok(())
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

fn flash_image(
    file: &Path,
    address: &str,
    image_type: ectool::ImageKind,
    storage: FlashStorage,
    args: &DownloadArgs,
) -> Result<()> {
    let address = parse_u32(address, "address")?;
    let data = fs::read(file).with_context(|| format!("Failed to read {}", file.display()))?;
    let size = u32::try_from(data.len()).context("image is too large")?;
    validate_range(address, size)?;
    eprintln!("{RAW_ADDRESS_WARNING}");
    let label = file.display().to_string();
    eprintln!(
        "Raw write: {label}, {image_type:?}, {}, address 0x{address:08X} (unchanged), {size} bytes",
        storage_name(storage)
    );
    let mut session = start_session(args, None, None)?;
    let progress = progress_bar(size as u64, &label);
    let mut update = |completed, _total| progress.set_position(completed);
    if let Err(error) = session.flash_image(
        ImageTarget {
            image_type,
            storage,
            address,
            tag: &label,
        },
        &data,
        Some(&mut update),
    ) {
        progress.abandon_with_message("image FAILED");
        return Err(error);
    }
    progress.finish_with_message("image done");
    session
        .finish_reset()
        .context("Image was written, but the final device reset failed")
}

fn erase(address: &str, size: &str, args: &DownloadArgs) -> Result<()> {
    let address = parse_u32(address, "address")?;
    let size = parse_u32(size, "size")?;
    validate_range(address, size)?;
    eprintln!("{RAW_ADDRESS_WARNING}");
    let mut session = start_session(args, None, None)?;
    let progress = progress_bar(size as u64, "erase range");
    let mut update = |completed, _total| progress.set_position(completed);
    if let Err(error) = session.erase_with_progress(address, size, Some(&mut update)) {
        progress.abandon_with_message("erase range FAILED");
        return Err(error);
    }
    progress.finish_with_message("erase range done");
    session
        .finish_reset()
        .context("Erase completed, but the final device reset failed")
}

fn dump(address: &str, size: &str, output: &Path, args: &DownloadArgs) -> Result<()> {
    let address = parse_u32(address, "address")?;
    let size = parse_u32(size, "size")?;
    validate_range(address, size)?;
    if output
        .try_exists()
        .with_context(|| format!("Failed to check {}", output.display()))?
    {
        bail!(
            "Output {} already exists; choose a new file",
            output.display()
        );
    }
    eprintln!("{RAW_ADDRESS_WARNING}");
    let mut session = start_session(args, None, None)?;
    let data = session.read(address, size)?;
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .with_context(|| {
                format!(
                    "Failed to create {} (existing files are not overwritten)",
                    output.display()
                )
            })?;
        file.write_all(&data)
            .with_context(|| format!("Failed to write {}", output.display()))
    })();
    if let Err(write_error) = write_result {
        return match session.finish_reset() {
            Ok(()) => Err(write_error).context("Read succeeded, but writing the output failed"),
            Err(reset_error) => Err(write_error).context(format!(
                "Read succeeded, but writing the output failed; the recovery device reset also failed: {reset_error:#}"
            )),
        };
    }
    session
        .finish_reset()
        .context("Read completed, but the final device reset failed")?;
    log::info!("Wrote {} bytes to {}", size, output.display());
    Ok(())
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
        Commands::Flash {
            file,
            download,
            at_port,
            at_baud,
            selection,
        } => flash_package(
            &file,
            &download,
            at_port.as_deref().map(|port| (port, at_baud)),
            &selection,
        ),
        Commands::FlashImage {
            file,
            address,
            image_type,
            storage,
            download,
            unsafe_ack: _,
        } => flash_image(
            &file,
            &address,
            image_type.into(),
            storage.into(),
            &download,
        ),
        Commands::Erase {
            unsafe_ack: _,
            address,
            size,
            download,
        } => erase(&address, &size, &download),
        Commands::Dump {
            address,
            size,
            output,
            download,
        } => dump(&address, &size, &output, &download),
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
