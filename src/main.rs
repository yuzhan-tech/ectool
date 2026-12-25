mod cli;

use anyhow::{bail, Result};
use clap::Parser;
use cli::{AtArgs, Cli, Commands, DownloadArgs, Transport};
use ectool::commands::{extract, inspect, load_package, one_shot, read_agentboot, shell, Job};
use ectool::{
    find_download_port_now, open_port, resolve_transfer_config, wait_for_download_port,
    AgentBootConfig, BinpkgResult, DownloadPort, FlashSession, PortType, TransferOverrides,
};
use std::time::Duration;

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
    let agent = read_agentboot(agentboot)?;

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

fn at_port(at: &AtArgs) -> Option<(&str, u32)> {
    at.at_port.as_deref().map(|port| (port, at.at_baud))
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
            print!("{}", inspect(&load_package(&file)?));
            Ok(())
        }
        Commands::Extract(args) => extract(&args),
        Commands::Flash { args, download, at } => one_shot(Job::flash(&args)?, |package| {
            start_session(&download, at_port(&at), package)
        }),
        Commands::FlashImage { args, download } => one_shot(Job::image(&args)?, |package| {
            start_session(&download, None, package)
        }),
        Commands::Erase { args, download } => one_shot(Job::erase(&args)?, |package| {
            start_session(&download, None, package)
        }),
        Commands::Dump { args, download } => one_shot(Job::dump(&args)?, |package| {
            start_session(&download, None, package)
        }),
        Commands::Shell {
            download,
            at,
            script,
        } => shell("ectool>", script.as_deref(), || {
            start_session(&download, at_port(&at), None)
        }),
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
}
