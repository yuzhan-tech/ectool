//! Caller-owned byte transports. No device discovery or firmware profiles.
use anyhow::Result;
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

/// Bounded synchronous I/O. Implementations must honor `set_timeout` for reads
/// and writes, including flush. Return TimedOut/WouldBlock for temporary lack of
/// data; a zero-length read is EOF. This is not a serial-port emulation API.
pub trait Transport: Read + Write + Send {
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()>;
}

/// Cooperative cancellation, observed between bounded I/O calls. Cancellation
/// cannot interrupt a connector or transport that violates its timeout contract.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);
impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Owns selection and reconnection policy. Reconnect must return the intended
/// device, not silently select another one. Long retry loops must check cancel.
/// Errors are propagated; the capture loop does not hide errors or retry forever.
/// Start a caller-owned capture without relying on a serial port or device profile.
///
/// ```no_run
/// # #[cfg(feature = "unilog")]
/// fn capture(connector: &mut dyn ectool::Connector) -> anyhow::Result<()> {
///     let cancel = ectool::CancellationToken::new();
///     let options = ectool::unilog::CaptureOptions {
///         raw: true,
///         ..Default::default()
///     };
///     ectool::unilog::run_with_connector(options, connector, &cancel)
/// }
/// ```
pub trait Connector {
    fn connect(&mut self, cancel: &CancellationToken) -> Result<Box<dyn Transport>>;
    fn reconnect(&mut self, cancel: &CancellationToken) -> Result<Box<dyn Transport>> {
        self.connect(cancel)
    }
}

/// Existing explicit serial-port behavior, without device-specific discovery.
pub struct SerialConnector {
    port: String,
    baud: u32,
    timeout: Duration,
}
impl SerialConnector {
    pub fn new(port: impl Into<String>, baud: u32, timeout: Duration) -> Self {
        Self {
            port: port.into(),
            baud,
            timeout,
        }
    }
}
struct SerialTransport(Box<dyn serialport::SerialPort>);
impl Read for SerialTransport {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl Write for SerialTransport {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Transport for SerialTransport {
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.0.set_timeout(timeout).map_err(io::Error::from)
    }
}
impl Connector for SerialConnector {
    fn connect(&mut self, cancel: &CancellationToken) -> Result<Box<dyn Transport>> {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled").into());
        }
        Ok(Box::new(SerialTransport(
            serialport::new(&self.port, self.baud)
                .timeout(self.timeout)
                .open()?,
        )))
    }
    fn reconnect(&mut self, cancel: &CancellationToken) -> Result<Box<dyn Transport>> {
        // Preserve the serial wrapper's exact-name enumeration/retry behavior.
        loop {
            if cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled").into());
            }
            if serialport::available_ports()?
                .iter()
                .any(|p| p.port_name == self.port)
            {
                match self.connect(cancel) {
                    Ok(port) => return Ok(port),
                    Err(e) => {
                        log::warn!("Failed to reopen {}: {e}", self.port);
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

// Existing serial transports can also use generic protocol primitives.
impl<T: serialport::SerialPort + ?Sized> Transport for T {
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        serialport::SerialPort::set_timeout(self, timeout).map_err(io::Error::from)
    }
}
