//! Reusable EigenComm flashing, package, serial, and optional UniLog support.
//!
//! Most downstream tools should use the crate-root re-exports instead of
//! sequencing packet-level modules directly.
//!
//! ```no_run
//! use ectool::{
//!     AgentBootConfig, FlashSession, FlashStorage, ImageKind, ImageTarget, PortType,
//!     TransferConfig,
//! };
//!
//! # fn main() -> anyhow::Result<()> {
//! let agentboot = std::fs::read("agentboot_usb.bin")?;
//! let application = std::fs::read("ap.bin")?;
//! let port = serialport::new("/dev/cu.eigencomm-download", PortType::Usb.baudrate())
//!     .open()?;
//!
//! let mut session = FlashSession::start(
//!     port,
//!     AgentBootConfig {
//!         data: &agentboot,
//!         baud: 921_600,
//!         pullup_qspi: true,
//!     },
//!     TransferConfig {
//!         port_type: PortType::Usb,
//!         dribble_download: false,
//!     },
//! )?;
//! session.flash_image(
//!     ImageTarget {
//!         image_type: ImageKind::Ap,
//!         storage: FlashStorage::ApFlash,
//!         address: 0x0008_2000,
//!         tag: "AP",
//!     },
//!     &application,
//!     None,
//! )?;
//! session.finish_reset()?;
//! # Ok(())
//! # }
//! ```

//! Caller-opened byte backends can use the same lifecycle without implementing
//! serial-port emulation:
//!
//! ```no_run
//! use ectool::{AgentBootConfig, FlashSession, FlashTransport, TransferConfig};
//!
//! fn start(
//!     transport: Box<dyn FlashTransport>,
//!     agent: AgentBootConfig<'_>,
//!     config: TransferConfig,
//! ) -> anyhow::Result<FlashSession> {
//!     FlashSession::start_with_transport(transport, agent, config)
//! }
//! ```

#[cfg(feature = "cli")]
pub mod commands;
pub mod flash;
pub mod package;
pub mod serial;
pub mod transport;
#[cfg(feature = "unilog")]
pub mod unilog;
pub mod util;

pub use flash::burn::{FlashStorage, ImageKind, ImageTarget};
pub use flash::session::{
    resolve_transfer_config, AgentBootConfig, FlashSession, ResolvedTransferConfig, TransferConfig,
    TransferOverrides,
};
pub use package::binpkg::{
    parse_binpkg, rehash_entry, serialize_binpkg, BinpkgEntry, BinpkgResult, BundledFlashConfig,
};
pub use package::plan::{
    binpkg_entry_target, entry_class, plan_binpkg_images, plan_selected_binpkg_images, EntryClass,
    EntrySelection, PackageSelection, PlannedImage,
};
pub use serial::detect::{
    find_download_port_now, wait_for_download_port, DownloadPort, DOWNLOAD_PID, DOWNLOAD_VID,
};
pub use serial::port::{open_port, PortType};

pub use flash::transport::{FlashTransport, SerialFlashTransport};
pub use transport::{CancellationToken, Connector, SerialConnector, Transport};
