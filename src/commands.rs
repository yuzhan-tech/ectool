//! The package, raw flash and shell commands, for command-line tools.
//!
//! These are the arguments, checks and output of the `ectool` commands without
//! its device handling: callers pass a function that opens their own transport
//! and returns a started [`FlashSession`]. Results are printed to stdout, and
//! warnings and progress to stderr.
//!
//! Packages are read with [`load_package`]. A tool with its own package formats
//! passes a loader to [`extract_with`], [`Job::flash_with`] and [`shell_with`]
//! instead: it gets the path the user typed and returns the package with entry
//! data retained. Selection, planning and overwrite checks run on that result,
//! but payload hashes are only checked by [`load_package`]. Loader errors are
//! reported unchanged, so they should name the file.
//!
//! ```no_run
//! use ectool::{commands::shell_with, BinpkgResult, FlashSession};
//! use std::path::Path;
//!
//! fn load(path: &Path) -> anyhow::Result<BinpkgResult> {
//!     // Unpack or repair the caller's own format here.
//!     ectool::commands::load_package(path)
//! }
//!
//! fn run(start: impl FnOnce() -> anyhow::Result<FlashSession>) -> anyhow::Result<()> {
//!     shell_with("tool>", None, load, start)
//! }
//! ```
use crate::package::plan::{entry_payload, unique_entry_index};
use crate::{
    binpkg_entry_target, entry_class, parse_binpkg, plan_selected_binpkg_images, BinpkgResult,
    EntryClass, EntrySelection, FlashSession, FlashStorage, ImageTarget, PackageSelection,
    PlannedImage,
};
use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect};
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

pub const RAW_ADDRESS_WARNING: &str = "WARNING: Addresses are passed unchanged and validated only by the agent. Erase and dump use memory-mapped addresses (main flash at 0x00800000); the address alone selects the flash.";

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
impl From<ImageType> for crate::ImageKind {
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
impl From<Storage> for crate::FlashStorage {
    fn from(value: Storage) -> Self {
        match value {
            Storage::ApFlash => Self::ApFlash,
            Storage::CpFlash => Self::CpFlash,
        }
    }
}

#[derive(Debug, Args)]
pub struct ExtractArgs {
    /// Firmware package, identified by validated contents rather than suffix
    pub file: PathBuf,
    /// Exact, case-sensitive package entry names (repeat or comma-separated)
    #[arg(short, long, value_delimiter = ',', required_unless_present_any = ["entry_index", "all_entries"])]
    pub entry: Vec<String>,
    /// Stable zero-based entry indices shown by inspect (repeat or comma-separated)
    #[arg(short = 'x', long, value_delimiter = ',')]
    pub entry_index: Vec<usize>,
    /// Extract every entry, including metadata
    #[arg(short, long, conflicts_with_all = ["entry", "entry_index", "output"])]
    pub all_entries: bool,
    /// Output file, for a single entry only [default: named after the entry, in
    /// the current directory]
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// Replace existing output files instead of failing
    #[arg(long)]
    pub overwrite: bool,
}

#[derive(Debug, Args)]
pub struct FlashArgs {
    /// Firmware package, identified by validated contents rather than suffix
    pub file: PathBuf,
    #[command(flatten)]
    pub selection: SelectionArgs,
}

#[derive(Debug, Args)]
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

#[derive(Debug, Args)]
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

#[derive(Debug, Args)]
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

#[derive(Debug, Args, Default)]
pub struct SelectionArgs {
    /// Exact, case-sensitive package entry names (repeat or comma-separated)
    #[arg(short, long, value_delimiter = ',', conflicts_with_all = ["class", "interactive"])]
    pub entry: Vec<String>,
    /// Stable zero-based entry indices shown by inspect (repeat or comma-separated)
    #[arg(short = 'x', long, value_delimiter = ',', conflicts_with_all = ["class", "interactive"])]
    pub entry_index: Vec<usize>,
    /// Firmware classes to include (repeat or comma-separated)
    #[arg(long, value_enum, value_delimiter = ',', conflicts_with_all = ["entry", "entry_index", "interactive"])]
    pub class: Vec<FirmwareClass>,
    /// Terminal checkbox selector, followed by plan review and confirmation
    #[arg(short, long, conflicts_with_all = ["entry", "entry_index", "class"])]
    pub interactive: bool,
}

pub const SHELL_HELP: &str = "Each line takes the same syntax as the one-shot command, without the connection and AgentBoot options: flash, flash-image, erase, dump, inspect, extract. Raw writes and erases still need --unsafe. `help` lists commands; `exit`, Ctrl-D or Ctrl-C leaves AgentBoot and boots the normal firmware. A failed command reports its error and keeps AgentBoot running. With --script or piped input, the shell stops at the first failure.";

/// One line typed into the shell.
#[derive(Debug, Parser)]
#[command(
    name = "shell",
    about = "Commands run on the loaded AgentBoot",
    no_binary_name = true,
    disable_version_flag = true
)]
pub struct ShellLine {
    #[command(subcommand)]
    pub command: ShellCommand,
}

#[derive(Debug, Subcommand)]
pub enum ShellCommand {
    /// Validate a package and list every entry, including metadata
    Inspect { file: PathBuf },
    /// Save package entries, including metadata, to files
    Extract(ExtractArgs),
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

fn parse_u32(value: &str, label: &str) -> Result<u32> {
    let value = value.trim();
    let (digits, radix) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map(|digits| (digits, 16))
        .unwrap_or((value, 10));
    u32::from_str_radix(digits, radix).with_context(|| format!("Invalid {label} value: {value}"))
}

/// Read and fully validate a package.
pub fn load_package(path: &Path) -> Result<BinpkgResult> {
    let data = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    parse_binpkg(&data, true).with_context(|| format!("Failed to parse {}", path.display()))
}

/// Read a caller-chosen AgentBoot image.
pub fn read_agentboot(path: &Path) -> Result<Vec<u8>> {
    let agent =
        fs::read(path).with_context(|| format!("Failed to read agentboot {}", path.display()))?;
    if agent.is_empty() {
        bail!("agentboot {} is empty", path.display());
    }
    Ok(agent)
}

/// The planner selection these options describe.
pub fn package_selection(args: &SelectionArgs) -> EntrySelection {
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

/// Left-aligned columns separated by two spaces.
fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let mut out = String::new();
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
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

/// List every package entry, including metadata.
pub fn inspect(package: &BinpkgResult) -> String {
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
    let mut problems = String::new();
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
                        problems.push_str(&format!("Entry {index} is invalid: {error}\n"));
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
    format!(
        "Product: {} | physical flash capacity: UNKNOWN\n{}{problems}Target addresses are passed unchanged from package entries; agent storage mappings are unverified. Declared allocations are not total physical capacity.\n",
        package.product_name,
        table(&rows)
    )
}

/// Refuse an output path that already exists.
fn ensure_new_file(path: &Path, hint: &str) -> Result<()> {
    if path
        .try_exists()
        .with_context(|| format!("Failed to check {}", path.display()))?
    {
        bail!("Output {} already exists; {hint}", path.display());
    }
    Ok(())
}

/// Write a file that must not exist yet.
fn write_new_file(path: &Path, data: &[u8]) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(data))
        .with_context(|| {
            format!(
                "Failed to write {} (existing files are not overwritten)",
                path.display()
            )
        })
}

/// File names for extracted entries: flashable classes end in `.bin`, others
/// keep their name. All names that would collide, also on case-insensitive file
/// systems, get their entry index appended.
fn output_names(package: &BinpkgResult, indices: &BTreeSet<usize>) -> Vec<String> {
    let mut names: Vec<(usize, String, &str)> = indices
        .iter()
        .map(|&index| {
            let entry = &package.entries[index];
            let mut stem = if entry.name.trim().is_empty() {
                index.to_string()
            } else {
                entry
                    .name
                    .replace(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c), "_")
            };
            let mut suffix = "";
            if !matches!(
                entry_class(entry),
                EntryClass::Metadata | EntryClass::Unsupported
            ) {
                suffix = ".bin";
                if stem.to_ascii_lowercase().ends_with(suffix) {
                    stem.truncate(stem.len() - suffix.len());
                }
            }
            // Windows drops trailing dots and spaces; this also covers "." and "..".
            let kept = stem.trim_end_matches(['.', ' ']).len();
            let trailing = stem.len() - kept;
            stem.truncate(kept);
            stem.push_str(&"_".repeat(trailing));
            (index, stem, suffix)
        })
        .collect();
    // Repeat, because an appended index can match another entry's own name.
    loop {
        let full: Vec<String> = names
            .iter()
            .map(|(_, stem, suffix)| format!("{stem}{suffix}"))
            .collect();
        let mut uses = HashMap::new();
        for name in &full {
            *uses.entry(name.to_lowercase()).or_insert(0) += 1;
        }
        if uses.len() == full.len() {
            return full;
        }
        for ((index, stem, _), name) in names.iter_mut().zip(&full) {
            if uses[&name.to_lowercase()] > 1 {
                stem.push_str(&format!("_{index}"));
            }
        }
    }
}

/// Save the exact payloads of package entries of any class to files.
/// Nothing is written if any selection is invalid, or if any output exists and
/// `overwrite` is not set. The package itself is never overwritten.
pub fn extract(args: &ExtractArgs) -> Result<()> {
    extract_with(args, load_package)
}

/// [`extract`], reading the package with `load`. The file the user named is
/// never overwritten, whatever `load` reads.
pub fn extract_with(
    args: &ExtractArgs,
    load: impl FnOnce(&Path) -> Result<BinpkgResult>,
) -> Result<()> {
    let package = load(&args.file)?;
    let mut indices = BTreeSet::new();
    if args.all_entries {
        indices.extend(0..package.entries.len());
    } else {
        for name in &args.entry {
            indices.insert(unique_entry_index(&package, name)?);
        }
        indices.extend(&args.entry_index);
    }
    if let Some(index) = indices.iter().find(|&&i| i >= package.entries.len()) {
        bail!("entry index {index} is out of range");
    }
    if indices.is_empty() {
        bail!("no package entries to extract");
    }
    let payloads = indices
        .iter()
        .map(|&index| entry_payload(&package.entries[index]))
        .collect::<Result<Vec<_>>>()?;
    let outputs: Vec<PathBuf> = match &args.output {
        Some(_) if indices.len() > 1 => {
            bail!("--output supports a single entry; omit it to name files after their entries")
        }
        Some(output) => vec![output.clone()],
        None => output_names(&package, &indices)
            .into_iter()
            .map(PathBuf::from)
            .collect(),
    };
    let source = fs::canonicalize(&args.file)
        .with_context(|| format!("Failed to resolve {}", args.file.display()))?;
    for output in &outputs {
        if !args.overwrite {
            ensure_new_file(output, "use --overwrite to replace it")?;
        } else if fs::canonicalize(output).is_ok_and(|output| output == source) {
            bail!("Output {} is the package being read", output.display());
        }
    }
    for ((index, data), output) in indices.into_iter().zip(payloads).zip(&outputs) {
        if args.overwrite {
            fs::write(output, data)
                .with_context(|| format!("Failed to write {}", output.display()))?;
        } else {
            write_new_file(output, data)?;
        }
        log::info!(
            "Wrote entry [{index}] {} ({} bytes) to {}",
            package.entries[index].name,
            data.len(),
            output.display()
        );
    }
    Ok(())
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
    print!("{}", inspect(package));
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
pub enum Job {
    Flash {
        package: BinpkgResult,
        selection: EntrySelection,
    },
    Image {
        data: Vec<u8>,
        label: String,
        image_type: crate::ImageKind,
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
    /// Validate a package and its selection, and show the plan. With
    /// `interactive`, also ask for the entries and a confirmation.
    pub fn flash(args: &FlashArgs) -> Result<Job> {
        Self::flash_with(args, load_package)
    }

    /// [`Job::flash`], reading the package with `load`.
    pub fn flash_with(
        args: &FlashArgs,
        load: impl FnOnce(&Path) -> Result<BinpkgResult>,
    ) -> Result<Job> {
        let package = load(&args.file)?;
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

    /// Read a standalone image and check its address range.
    pub fn image(args: &FlashImageArgs) -> Result<Job> {
        let address = parse_u32(&args.address, "address")?;
        let data = fs::read(&args.file)
            .with_context(|| format!("Failed to read {}", args.file.display()))?;
        let size = u32::try_from(data.len()).context("image is too large")?;
        validate_range(address, size)?;
        let label = args.file.display().to_string();
        let image_type: crate::ImageKind = args.image_type.into();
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

    /// Check an erase range.
    pub fn erase(args: &EraseArgs) -> Result<Job> {
        let address = parse_u32(&args.address, "address")?;
        let size = parse_u32(&args.size, "size")?;
        validate_range(address, size)?;
        Ok(Job::Erase { address, size })
    }

    /// Check a dump range, and that its output file does not exist yet.
    pub fn dump(args: &DumpArgs) -> Result<Job> {
        let address = parse_u32(&args.address, "address")?;
        let size = parse_u32(&args.size, "size")?;
        validate_range(address, size)?;
        ensure_new_file(&args.output, "choose a new file")?;
        Ok(Job::Dump {
            address,
            size,
            output: args.output.clone(),
        })
    }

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
            write_new_file(output, &data).context(HostOutputError)?;
            log::info!("Wrote {} bytes to {}", size, output.display());
        }
    }
    Ok(())
}

/// Run one command in its own AgentBoot session and reboot afterwards.
///
/// `start` connects to the device and loads AgentBoot. It receives the package
/// being flashed, whose bundled settings belong in the transfer configuration.
pub fn one_shot(
    job: Job,
    start: impl FnOnce(Option<&BinpkgResult>) -> Result<FlashSession>,
) -> Result<()> {
    let package = match &job {
        Job::Flash { package, .. } => Some(package),
        _ => {
            eprintln!("{RAW_ADDRESS_WARNING}");
            None
        }
    };
    let mut session = start(package)?;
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
    fn next_line(&mut self, prompt: &str) -> Result<Option<String>> {
        match self {
            LineSource::Editor(editor) => match editor.readline(&format!("{prompt} ")) {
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

fn parse_shell_line(
    prompt: &'static str,
    words: &[String],
) -> std::result::Result<ShellLine, clap::Error> {
    let matches = ShellLine::command()
        .name(prompt)
        .try_get_matches_from(words)?;
    ShellLine::from_arg_matches(&matches)
}

/// Parse and run one shell line. Ok(false) means the user asked to exit.
fn run_shell_line(
    session: &mut FlashSession,
    prompt: &'static str,
    words: &[String],
    load: &mut dyn FnMut(&Path) -> Result<BinpkgResult>,
) -> Result<bool> {
    let line = match parse_shell_line(prompt, words) {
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
            print!("{}", inspect(&load(&file)?));
            return Ok(true);
        }
        ShellCommand::Extract(args) => {
            extract_with(&args, load)?;
            return Ok(true);
        }
        ShellCommand::Flash(args) => Job::flash_with(&args, load)?,
        ShellCommand::FlashImage(args) => Job::image(&args)?,
        ShellCommand::Erase(args) => Job::erase(&args)?,
        ShellCommand::Dump(args) => Job::dump(&args)?,
    };
    run_job(session, &job)?;
    Ok(true)
}

/// Load AgentBoot once, run commands from a prompt, stdin or a script, then
/// boot the normal firmware. `start` connects to the device and loads AgentBoot.
pub fn shell(
    prompt: &'static str,
    script: Option<&Path>,
    start: impl FnOnce() -> Result<FlashSession>,
) -> Result<()> {
    shell_with(prompt, script, load_package, start)
}

/// [`shell`], reading the package of every `inspect`, `extract` and `flash`
/// line with `load`.
pub fn shell_with(
    prompt: &'static str,
    script: Option<&Path>,
    mut load: impl FnMut(&Path) -> Result<BinpkgResult>,
    start: impl FnOnce() -> Result<FlashSession>,
) -> Result<()> {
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
    let mut session = start()?;
    session.set_recovery_reset(false);
    if interactive {
        eprintln!("AgentBoot is running. Type `help` for commands; `exit` or Ctrl-D boots the normal firmware.");
    }

    let mut line_number = 0;
    let outcome = loop {
        let line = match source.next_line(prompt) {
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
            Some(words) => run_shell_line(&mut session, prompt, &words, &mut load),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::consts::{AIMG_IDENTIFIER, FLEX_IDENTIFIER, IMGH_IDENTIFIER};
    use crate::flash::session::tests::{start_mock, MockState};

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
    fn extracted_files_get_safe_unique_names() {
        let entries = [
            ("app", "AP"),
            ("boot.BIN", "BL"),
            ("config.json", "XPKGDCMN"),
            ("other", "OTHER"),
            ("../a:b", "CP"),
            ("..", "OTHER"),
            (" ", "PKGFLX"),
            ("", "OTHER"),
            ("APP", "PKGFLX"),
            ("app_0", "AP"),
        ]
        .map(|(name, class)| crate::BinpkgEntry {
            name: name.into(),
            image_type: class.into(),
            addr: 0,
            flash_size: 0,
            offset: 0,
            image_size: 0,
            hash: String::new(),
            vt: 0,
            vtsize: 0,
            rsvd: 0,
            pdata: 0,
            data: None,
        });
        let package = BinpkgResult {
            product_name: String::new(),
            raw_header: vec![],
            entries: entries.into(),
        };
        assert_eq!(
            output_names(&package, &(0..10).collect()),
            [
                "app_0_0.bin",
                "boot.bin",
                "config.json",
                "other",
                ".._a_b.bin",
                "__",
                "6.bin",
                "7",
                "APP_8.bin",
                "app_0_9.bin"
            ]
        );
    }

    #[test]
    fn raw_ranges_reject_zero_and_overflow_before_device_io() {
        assert!(validate_range(0, 0).is_err());
        assert!(validate_range(u32::MAX, 2).is_err());
        assert!(validate_range(u32::MAX, 1).is_ok());
    }

    #[test]
    fn shell_help_shows_the_callers_prompt() {
        let help = parse_shell_line("tool>", &["--help".into()]).unwrap_err();
        assert!(help.to_string().contains("Usage: tool> <COMMAND>"));
        assert!(parse_shell_line("tool>", &["exit".into()]).is_ok());
    }

    fn fake_entry(name: &str, class: &str, addr: u32) -> crate::BinpkgEntry {
        crate::BinpkgEntry {
            name: name.into(),
            image_type: class.into(),
            addr,
            flash_size: 4,
            offset: 0,
            image_size: 4,
            hash: String::new(),
            vt: 0,
            vtsize: 0,
            rsvd: 0,
            pdata: 0,
            data: Some(vec![1, 2, 3, 4]),
        }
    }

    /// Accepts only files holding b"custom", which ectool itself rejects.
    fn fake_load(path: &Path) -> Result<BinpkgResult> {
        if fs::read(path)? != b"custom" {
            bail!("fake loader refused {}", path.display());
        }
        Ok(BinpkgResult {
            product_name: "fake".into(),
            raw_header: vec![],
            entries: vec![
                fake_entry("app", "AP", 0x0088_0000),
                fake_entry("script", "PKGFLX", 0x0090_0000),
            ],
        })
    }

    /// A directory with a file for `fake_load`, and that file's path.
    fn custom_file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("firmware.custom");
        fs::write(&file, b"custom").unwrap();
        (dir, file)
    }

    fn extract_script(file: &Path, output: &Path, overwrite: bool) -> ExtractArgs {
        ExtractArgs {
            file: file.into(),
            entry: vec!["script".into()],
            entry_index: vec![],
            all_entries: false,
            output: Some(output.into()),
            overwrite,
        }
    }

    #[test]
    fn extract_uses_the_callers_loader_and_keeps_the_named_file() {
        let (dir, file) = custom_file();
        let output = dir.path().join("script.bin");
        let args = extract_script(&file, &output, false);
        assert!(extract(&args).is_err());
        extract_with(&args, fake_load).unwrap();
        assert_eq!(fs::read(&output).unwrap(), [1, 2, 3, 4]);
        let error = extract_with(&args, fake_load).unwrap_err();
        assert!(error.to_string().contains("already exists"));

        // Also through another spelling of the path.
        for target in [file.clone(), dir.path().join(".").join("firmware.custom")] {
            let error = extract_with(&extract_script(&file, &target, true), fake_load).unwrap_err();
            assert!(error.to_string().contains("is the package being read"));
        }
        assert_eq!(fs::read(&file).unwrap(), b"custom");

        // A refused source leaves existing output alone.
        fs::write(&file, b"other").unwrap();
        fs::write(&output, b"kept").unwrap();
        let error = extract_with(&extract_script(&file, &output, true), fake_load).unwrap_err();
        assert!(error.to_string().starts_with("fake loader refused"));
        assert_eq!(fs::read(&output).unwrap(), b"kept");
    }

    #[test]
    fn extract_rejects_bad_loaded_payloads_before_writing_anything() {
        let (dir, file) = custom_file();
        let output = dir.path().join("script.bin");
        let args = extract_script(&file, &output, false);
        for (data, message) in [(None, "has no data"), (Some(vec![1]), "declares 4 bytes")] {
            let error = extract_with(&args, |path| {
                let mut package = fake_load(path)?;
                package.entries[1].data = data;
                Ok(package)
            })
            .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert!(!output.exists());
        }
    }

    #[test]
    fn flash_job_plans_and_validates_what_the_callers_loader_returns() {
        let (_dir, file) = custom_file();
        let args = FlashArgs {
            file: file.clone(),
            selection: SelectionArgs::default(),
        };
        assert!(Job::flash(&args).is_err());
        let Job::Flash { package, selection } = Job::flash_with(&args, fake_load).unwrap() else {
            panic!("not a flash job");
        };
        assert_eq!(package.product_name, "fake");
        assert_eq!(selection, EntrySelection::All);

        let error_after = |change: fn(&mut BinpkgResult)| {
            Job::flash_with(&args, |path| {
                let mut package = fake_load(path)?;
                change(&mut package);
                Ok(package)
            })
            .err()
            .unwrap()
        };
        for (change, message) in [
            (
                (|p| p.entries[1].addr = p.entries[0].addr) as fn(&mut BinpkgResult),
                "overlapping",
            ),
            (|p| p.entries[1].data = None, "has no data"),
            (|p| p.entries[1].image_size = 5, "declares 5 bytes"),
            (|p| p.entries[1].flash_size = 3, "declared allocation"),
            (|p| p.entries[1].image_type = "OTHER".into(), "unsupported"),
        ] {
            let error = format!("{:#}", error_after(change));
            assert!(error.contains(message), "{error}");
        }

        fs::write(&file, b"other").unwrap();
        let error = Job::flash_with(&args, fake_load).err().unwrap();
        assert!(error.to_string().starts_with("fake loader refused"));
    }

    /// Run a shell script on a mock device. Returns the result, the paths the
    /// loader was given, and the device state.
    fn run_script(
        dir: &Path,
        lines: &str,
    ) -> (
        Result<()>,
        Vec<PathBuf>,
        std::sync::Arc<std::sync::Mutex<MockState>>,
    ) {
        let script = dir.join("script.txt");
        fs::write(&script, lines).unwrap();
        // Each flashed image selects its header, then its data.
        let images = [
            IMGH_IDENTIFIER,
            AIMG_IDENTIFIER,
            IMGH_IDENTIFIER,
            FLEX_IDENTIFIER,
        ];
        let (session, state) = start_mock(crate::PortType::Usb, images, true, [true]);
        let mut loaded = vec![];
        let result = shell_with(
            "tool>",
            Some(&script),
            |path| {
                loaded.push(path.to_path_buf());
                fake_load(path)
            },
            || Ok(session),
        );
        (result, loaded, state)
    }

    #[test]
    fn every_shell_package_line_uses_the_callers_loader() {
        let (dir, file) = custom_file();
        let output = dir.path().join("script.bin");
        let (result, loaded, state) = run_script(
            dir.path(),
            &format!(
                "inspect '{0}'\nextract '{0}' -e script -o '{1}'\nflash '{0}'\n",
                file.display(),
                output.display()
            ),
        );
        result.unwrap();
        assert_eq!(loaded, vec![file; 3]);
        assert_eq!(fs::read(&output).unwrap(), [1, 2, 3, 4]);
        let state = state.lock().unwrap();
        assert_eq!(state.burned_images(), 2);
        assert_eq!(state.reset_count, 1);
    }

    #[test]
    fn shell_lines_report_loader_errors_and_keep_the_named_file() {
        let (dir, file) = custom_file();
        let bad = dir.path().join("bad.custom");
        fs::write(&bad, b"other").unwrap();
        let output = dir.path().join("script.bin");
        for (line, message) in [
            (
                format!("inspect '{}'", bad.display()),
                "fake loader refused",
            ),
            (
                format!("extract '{}' -a", bad.display()),
                "fake loader refused",
            ),
            (format!("flash '{}'", bad.display()), "fake loader refused"),
            (
                format!(
                    "extract '{0}' -e script -o '{0}' --overwrite",
                    file.display()
                ),
                "is the package being read",
            ),
        ] {
            let (result, loaded, state) = run_script(
                dir.path(),
                &format!(
                    "{line}\nextract '{}' -e script -o '{}'\n",
                    file.display(),
                    output.display()
                ),
            );
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("shell stopped at line 1"), "{error}");
            assert!(error.contains(message), "{error}");
            assert_eq!(loaded.len(), 1);
            assert!(!output.exists());
            assert_eq!(fs::read(&file).unwrap(), b"custom");
            // The session was still usable, so the firmware was booted.
            let state = state.lock().unwrap();
            assert_eq!(state.burned_images(), 0);
            assert_eq!(state.reset_count, 1);
        }
    }
}
