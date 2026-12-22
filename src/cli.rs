use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub const RAW_ADDRESS_WARNING: &str = "WARNING: Addresses are passed unchanged and validated only by the agent. Erase and dump use memory-mapped addresses (main flash at 0x00800000); the address alone selects the flash.";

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

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ImageType {
    Bootloader,
    Ap,
    Cp,
    FlexFile,
}
impl From<ImageType> for ectool::ImageKind {
    fn from(value: ImageType) -> Self {
        match value {
            ImageType::Bootloader => Self::Bootloader,
            ImageType::Ap => Self::Ap,
            ImageType::Cp => Self::Cp,
            ImageType::FlexFile => Self::FlexFile,
        }
    }
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Storage {
    ApFlash,
    CpFlash,
}
impl From<Storage> for ectool::FlashStorage {
    fn from(value: Storage) -> Self {
        match value {
            Storage::ApFlash => Self::ApFlash,
            Storage::CpFlash => Self::CpFlash,
        }
    }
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
    /// Seconds to wait for the download port to appear (not BootROM readiness)
    #[arg(long, default_value_t = 120)]
    pub timeout: u64,
}

#[derive(Args)]
pub struct AtArgs {
    /// Explicit AT serial port used to send AT+ECRST=delay,599 (USB) or delay,650 (UART)
    #[arg(long)]
    pub at_port: Option<String>,
    /// Baud rate for --at-port
    #[arg(long, default_value_t = 115200)]
    pub at_baud: u32,
}

#[derive(Args)]
pub struct FlashArgs {
    /// Firmware package, identified by validated contents rather than suffix
    pub file: PathBuf,
    #[command(flatten)]
    pub selection: SelectionArgs,
}

#[derive(Args)]
pub struct FlashImageArgs {
    pub file: PathBuf,
    /// Acknowledge raw-write risks (required)
    #[arg(long = "unsafe", required = true)]
    pub unsafe_ack: bool,
    #[arg(long, value_enum)]
    pub image_type: ImageType,
    #[arg(long, value_enum)]
    pub storage: Storage,
    /// Address passed unchanged to the image header
    #[arg(long)]
    pub address: String,
}

#[derive(Args)]
pub struct EraseArgs {
    /// Acknowledge raw-erase risks (required)
    #[arg(long = "unsafe", required = true)]
    pub unsafe_ack: bool,
    /// Memory-mapped, 4 KiB-aligned start address (flash starts at 0x00800000)
    #[arg(long)]
    pub address: String,
    #[arg(long)]
    pub size: String,
}

#[derive(Args)]
pub struct DumpArgs {
    /// Memory-mapped bus address (flash starts at 0x00800000)
    #[arg(long)]
    pub address: String,
    #[arg(long)]
    pub size: String,
    /// New output file; an existing file is never overwritten
    #[arg(short, long)]
    pub output: PathBuf,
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
        #[command(flatten)]
        args: FlashArgs,
        #[command(flatten)]
        download: DownloadArgs,
        #[command(flatten)]
        at: AtArgs,
    },
    /// Write a standalone image using explicit protocol image type and storage
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    FlashImage {
        #[command(flatten)]
        args: FlashImageArgs,
        #[command(flatten)]
        download: DownloadArgs,
    },
    /// Erase a raw range with the address passed unchanged
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    Erase {
        #[command(flatten)]
        args: EraseArgs,
        #[command(flatten)]
        download: DownloadArgs,
    },
    /// Dump memory-mapped bytes (flash, RAM) through AgentBoot
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    Dump {
        #[command(flatten)]
        args: DumpArgs,
        #[command(flatten)]
        download: DownloadArgs,
    },
    /// Load AgentBoot once and run several commands at a prompt
    #[command(after_long_help = SHELL_HELP)]
    Shell {
        #[command(flatten)]
        download: DownloadArgs,
        #[command(flatten)]
        at: AtArgs,
        /// Read commands from this file instead of the terminal
        #[arg(long)]
        script: Option<PathBuf>,
    },
    /// Capture or replay EigenComm UniLog records
    Unilog {
        /// Explicit UniLog serial port; required for live capture
        #[arg(short, long, required_unless_present = "decode")]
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

        /// Decode an existing binary capture (no live connection)
        #[arg(long, conflicts_with_all = ["port", "baud", "out_file", "append", "comdb_version_check"])]
        decode: Option<PathBuf>,

        /// Write captured bytes to this file
        #[arg(short = 'o', long)]
        out_file: Option<PathBuf>,

        #[arg(long, requires = "out_file")]
        append: bool,

        /// COMDB version policy for live decoded capture
        #[arg(long, value_enum, default_value_t = ectool::unilog::ComdbVersionCheck::Default)]
        comdb_version_check: ectool::unilog::ComdbVersionCheck,
    },
}

pub const SHELL_HELP: &str = "Each line takes the same syntax as the one-shot command, without the port and AgentBoot options: flash, flash-image, erase, dump, inspect. Raw writes and erases still need --unsafe. `help` lists commands; `exit`, Ctrl-D or Ctrl-C leaves AgentBoot and boots the normal firmware. A failed command reports its error and keeps AgentBoot running. With --script or piped input, the shell stops at the first failure.";

/// One line typed into `ectool shell`.
#[derive(Parser)]
#[command(
    name = "ectool>",
    about = "Commands run on the loaded AgentBoot",
    no_binary_name = true,
    disable_version_flag = true
)]
pub struct ShellLine {
    #[command(subcommand)]
    pub command: ShellCommand,
}

#[derive(Subcommand)]
pub enum ShellCommand {
    /// Validate a package and list every entry, including metadata
    Inspect { file: PathBuf },
    /// Flash supported package firmware
    Flash(FlashArgs),
    /// Write a standalone image using explicit protocol image type and storage
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    FlashImage(FlashImageArgs),
    /// Erase a raw range with the address passed unchanged
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    Erase(EraseArgs),
    /// Dump memory-mapped bytes (flash, RAM) through AgentBoot
    #[command(after_long_help = RAW_ADDRESS_WARNING)]
    Dump(DumpArgs),
    /// Leave AgentBoot and boot the normal firmware
    #[command(alias = "quit")]
    Exit,
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands, ShellCommand, ShellLine};
    use clap::{CommandFactory, Parser};
    use ectool::unilog::ComdbVersionCheck;

    #[test]
    fn public_cli_exposes_package_and_raw_commands_without_general_at() {
        let command = Cli::command();
        let names = command
            .get_subcommands()
            .map(|subcommand| subcommand.get_name())
            .collect::<Vec<_>>();
        assert!(names.contains(&"flash"));
        for name in ["inspect", "flash-image", "dump", "erase", "unilog"] {
            assert!(names.contains(&name));
        }
        assert!(names.contains(&"shell"));
        for name in ["read", "at", "unsafe", "quit-agent"] {
            assert!(!names.contains(&name));
        }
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
        if let Commands::Flash { args, .. } = cli.command {
            let selection = args.selection;
            assert_eq!(selection.entry, ["ap", "cp", "updater"]);
            assert_eq!(selection.entry_index, [2, 3]);
        } else {
            panic!("expected flash");
        }
    }

    #[test]
    fn raw_mutations_require_unsafe_and_dump_has_no_fake_storage_selector() {
        for extra in [
            vec!["erase", "--address", "0", "--size", "16"],
            vec![
                "flash-image",
                "image",
                "--address",
                "0",
                "--image-type",
                "flex-file",
                "--storage",
                "ap-flash",
            ],
        ] {
            let mut args = vec!["ectool"];
            args.extend(extra);
            args.extend(["--agentboot", "agent"]);
            assert!(Cli::try_parse_from(args.clone()).is_err());
            args.push("--unsafe");
            assert!(Cli::try_parse_from(args).is_ok());
        }
        assert!(Cli::try_parse_from([
            "ectool",
            "dump",
            "--address",
            "0",
            "--size",
            "16",
            "--output",
            "dump.bin",
            "--agentboot",
            "agent",
            "--storage",
            "cp-flash"
        ])
        .is_err());
    }

    #[test]
    fn unilog_keeps_one_command_with_distinct_live_and_offline_flags() {
        assert!(Cli::try_parse_from(["ectool", "unilog", "--decode", "capture", "--raw"]).is_ok());
        assert!(Cli::try_parse_from([
            "ectool",
            "unilog",
            "--port",
            "serial",
            "--raw",
            "--out-file",
            "capture"
        ])
        .is_ok());
        for extra in [
            vec!["--port", "serial"],
            vec!["--out-file", "capture"],
            vec!["--baud", "115200"],
            vec!["--comdb-version-check", "strict"],
        ] {
            let mut args = vec!["ectool", "unilog", "--decode", "input", "--raw"];
            args.extend(extra);
            assert!(Cli::try_parse_from(args).is_err());
        }
        for extra in [
            vec!["--file", "capture"],
            vec!["--out", "capture"],
            vec!["--append"],
        ] {
            let mut args = vec!["ectool", "unilog", "--port", "serial", "--raw"];
            args.extend(extra);
            assert!(Cli::try_parse_from(args).is_err());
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
    #[test]
    fn live_unilog_requires_an_explicit_serial_port() {
        assert!(Cli::try_parse_from(["ectool", "unilog", "--raw"]).is_err());
        assert!(Cli::try_parse_from(["ectool", "unilog", "--port", "serial", "--raw"]).is_ok());
        assert!(Cli::try_parse_from(["ectool", "unilog", "--decode", "capture", "--raw"]).is_ok());
    }

    #[test]
    fn shell_lines_reuse_command_syntax_and_still_require_unsafe() {
        let parse = |line: &[&str]| ShellLine::try_parse_from(line);
        assert!(parse(&["erase", "--address", "0x800000", "--size", "0x1000"]).is_err());
        assert!(matches!(
            parse(&[
                "erase",
                "--unsafe",
                "--address",
                "0x800000",
                "--size",
                "0x1000"
            ])
            .unwrap()
            .command,
            ShellCommand::Erase(_)
        ));
        assert!(parse(&[
            "flash-image",
            "a.bin",
            "--image-type",
            "ap",
            "--storage",
            "ap-flash",
            "--address",
            "0"
        ])
        .is_err());
        assert!(parse(&["dump", "--address", "0", "--size", "1", "-o", "x"]).is_ok());
        assert!(parse(&["flash", "pkg", "--class", "ap"]).is_ok());
        // Port and AgentBoot options belong to the shell, not to its lines.
        assert!(parse(&[
            "dump",
            "--address",
            "0",
            "--size",
            "1",
            "-o",
            "x",
            "--port",
            "p"
        ])
        .is_err());
        assert!(parse(&[
            "erase",
            "--unsafe",
            "--address",
            "0",
            "--size",
            "1",
            "--agentboot",
            "a"
        ])
        .is_err());
        for exit in ["exit", "quit"] {
            assert!(matches!(
                parse(&[exit]).unwrap().command,
                ShellCommand::Exit
            ));
        }
    }

    #[test]
    fn one_shot_commands_have_no_keep_or_reuse_agent_flags() {
        for flag in ["--keep-agent", "--reuse-agent"] {
            assert!(Cli::try_parse_from([
                "ectool",
                "dump",
                "--address",
                "0",
                "--size",
                "1",
                "-o",
                "x",
                "--agentboot",
                "a",
                flag
            ])
            .is_err());
        }
        assert!(
            Cli::try_parse_from(["ectool", "shell", "--agentboot", "a", "--script", "s"]).is_ok()
        );
        assert!(Cli::try_parse_from(["ectool", "shell"]).is_err());
    }
}
