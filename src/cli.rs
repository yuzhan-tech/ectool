use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "ectool",
    version,
    about = "Generic flashing and UniLog tools for EigenComm chips"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
    /// Enable debug logging
    #[arg(short, long, global = true)]
    pub debug: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Transport {
    Usb,
    Uart,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FirmwareClass {
    Bl,
    Ap,
    Cp,
    Pkgflx,
}

#[derive(Args)]
pub struct DownloadArgs {
    /// Download port, or "auto" to find exactly VID:PID 17D1:0001
    #[arg(short, long, default_value = "auto")]
    pub port: String,
    /// Download transport [default: usb for a 17D1:0001 port, otherwise uart]
    #[arg(short = 't', long, value_enum)]
    pub transport: Option<Transport>,
    /// Vendor agentboot.bin matching this chip and transport
    #[arg(long)]
    pub agentboot: PathBuf,
    /// Baud rate requested when starting agentboot
    #[arg(long)]
    pub agent_baud: Option<u32>,
    /// Seconds to poll OS download-port enumeration (not BootROM readiness)
    #[arg(long, default_value_t = 120)]
    pub wait: u64,
}

#[derive(Args, Default)]
pub struct SelectionArgs {
    /// Exact, case-sensitive package entry names (repeat or comma-separated)
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["class", "interactive"])]
    pub entry: Vec<String>,
    /// Stable zero-based entry indices shown by inspect (repeat or comma-separated)
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["class", "interactive"])]
    pub entry_index: Vec<usize>,
    /// Firmware classes to include (repeat or comma-separated)
    #[arg(long, value_enum, value_delimiter = ',', conflicts_with_all = ["entry", "entry_index", "interactive"])]
    pub class: Vec<FirmwareClass>,
    /// Terminal checkbox selector, followed by plan review and confirmation
    #[arg(long, conflicts_with_all = ["entry", "entry_index", "class"])]
    pub interactive: bool,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Validate a package and list every entry, including metadata
    Inspect { file: PathBuf },
    /// Flash supported package firmware (default: BL/AP/CP/PKGFLX in package order)
    Flash {
        /// Firmware package, identified by validated contents rather than suffix
        file: PathBuf,
        #[command(flatten)]
        download: DownloadArgs,
        #[command(flatten)]
        selection: SelectionArgs,
        /// Explicit AT serial port used to send AT+ECRST=delay,99
        #[arg(long)]
        at_port: Option<String>,
        /// Baud rate for --at-port
        #[arg(long, default_value_t = 115200)]
        at_baud: u32,
    },

    /// Erase a raw AP-flash range
    Erase {
        #[arg(long)]
        address: String,

        #[arg(long)]
        size: String,

        #[command(flatten)]
        download: DownloadArgs,
    },

    /// Read a raw memory range through agentboot
    Read {
        #[arg(long)]
        address: String,

        #[arg(long)]
        size: String,

        #[arg(short, long)]
        output: PathBuf,

        #[command(flatten)]
        download: DownloadArgs,
    },

    /// Capture or replay EigenComm UniLog records
    Unilog {
        /// Explicit UniLog serial port; required for live capture
        #[arg(short, long)]
        port: Option<String>,

        /// Serial baud rate for live capture
        #[arg(
            short,
            long,
            default_value_t = ectool::unilog::DEFAULT_UNILOG_BAUD,
            value_parser = clap::value_parser!(u32).range(1..)
        )]
        baud: u32,

        /// comdb.txt used for decoding
        #[arg(short, long)]
        comdb: Option<PathBuf>,

        /// Print raw records without a comdb
        #[arg(long)]
        raw: bool,

        /// Show undecodable PHY records
        #[arg(long)]
        phy: bool,

        #[arg(long, value_delimiter = ',')]
        owner: Vec<String>,

        #[arg(long, value_delimiter = ',')]
        module: Vec<String>,

        #[arg(long, value_delimiter = ',')]
        sub: Vec<String>,

        #[arg(long, value_delimiter = ',')]
        level: Vec<String>,

        /// Replay a captured byte file instead of opening a live port
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,

        /// Write captured bytes to this file
        #[arg(short, long)]
        out: Option<PathBuf>,

        #[arg(long)]
        append: bool,

        /// COMDB version policy for live capture
        #[arg(
            long,
            value_enum,
            default_value_t = ectool::unilog::ComdbVersionCheck::Default
        )]
        comdb_version_check: ectool::unilog::ComdbVersionCheck,
    },
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands};
    use clap::{CommandFactory, Parser};
    use ectool::unilog::ComdbVersionCheck;

    #[test]
    fn public_cli_is_package_only() {
        let command = Cli::command();
        let names = command
            .get_subcommands()
            .map(|subcommand| subcommand.get_name())
            .collect::<Vec<_>>();
        assert!(names.contains(&"flash"));
        assert!(!names.contains(&"flash-image"));
        assert!(!names.contains(&"unpack"));
    }

    #[test]
    fn unilog_baud_defaults_to_three_megabaud() {
        let cli = Cli::try_parse_from(["ectool", "unilog", "--port", "serial", "--raw"]).unwrap();

        match cli.command {
            Commands::Unilog { baud, .. } => {
                assert_eq!(baud, ectool::unilog::DEFAULT_UNILOG_BAUD)
            }
            _ => panic!("expected unilog command"),
        }
    }

    #[test]
    fn unilog_baud_accepts_a_positive_override() {
        let cli = Cli::try_parse_from([
            "ectool", "unilog", "--port", "serial", "--baud", "6000000", "--raw",
        ])
        .unwrap();

        match cli.command {
            Commands::Unilog { baud, .. } => assert_eq!(baud, 6_000_000),
            _ => panic!("expected unilog command"),
        }
    }

    #[test]
    fn unilog_baud_rejects_zero() {
        let result = Cli::try_parse_from([
            "ectool", "unilog", "--port", "serial", "--baud", "0", "--raw",
        ]);

        assert!(result.is_err());
    }
    #[test]
    fn selection_modes_are_exclusive_and_lists_form_unions() {
        for args in [
            vec!["--entry", "ap", "--class", "ap"],
            vec!["--entry-index", "1", "--class", "ap"],
            vec!["--interactive", "--entry", "ap"],
            vec!["--only", "ap"],
        ] {
            let mut command = vec!["ectool", "flash", "package", "--agentboot", "agent"];
            command.extend(args);
            assert!(Cli::try_parse_from(command).is_err());
        }
        let cli = Cli::try_parse_from([
            "ectool",
            "flash",
            "package",
            "--agentboot",
            "agent",
            "--entry",
            "ap,cp",
            "--entry",
            "updater",
            "--entry-index",
            "2,3",
        ])
        .unwrap();
        if let Commands::Flash { selection, .. } = cli.command {
            assert_eq!(selection.entry, ["ap", "cp", "updater"]);
            assert_eq!(selection.entry_index, [2, 3]);
        } else {
            panic!("expected flash");
        }
    }

    #[test]
    fn unilog_comdb_version_check_defaults_to_default() {
        let cli = Cli::try_parse_from(["ectool", "unilog", "--port", "serial", "--raw"]).unwrap();

        match cli.command {
            Commands::Unilog {
                comdb_version_check,
                ..
            } => assert_eq!(comdb_version_check, ComdbVersionCheck::Default),
            _ => panic!("expected unilog command"),
        }
    }

    #[test]
    fn unilog_comdb_version_check_accepts_all_modes() {
        for (value, expected) in [
            ("default", ComdbVersionCheck::Default),
            ("strict", ComdbVersionCheck::Strict),
            ("off", ComdbVersionCheck::Off),
        ] {
            let cli = Cli::try_parse_from([
                "ectool",
                "unilog",
                "--port",
                "serial",
                "--raw",
                "--comdb-version-check",
                value,
            ])
            .unwrap();

            match cli.command {
                Commands::Unilog {
                    comdb_version_check,
                    ..
                } => assert_eq!(comdb_version_check, expected),
                _ => panic!("expected unilog command"),
            }
        }
    }

    #[test]
    fn unilog_rejects_the_old_version_check_flag() {
        let result = Cli::try_parse_from([
            "ectool",
            "unilog",
            "--port",
            "serial",
            "--raw",
            "--version-check",
        ]);

        assert!(result.is_err());
    }
}
