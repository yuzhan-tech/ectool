//! Capabilities required by the download protocol, without serial emulation.
use std::io::{self, Read, Write};
use std::time::Duration;

use crate::transport::Transport;

/// A byte transport with explicit download-protocol controls.
///
/// Configure a finite I/O timeout before starting a session. Input clearing
/// must discard stale input (including any backend buffers) and return within
/// that timeout. Baud changes are requested only for UART transfers; a USB-only
/// backend should return `Unsupported` instead of silently accepting them.
/// Device selection, DTR/RTS, opening and reconnect policy belong to the caller.
/// A flash session never reconnects or retries the entire flash automatically.
pub trait FlashTransport: Transport {
    fn clear_input(&mut self) -> io::Result<()>;
    fn set_baud_rate(&mut self, baud: u32) -> io::Result<()>;

    /// Send a complete protocol frame. The default supports short writes and
    /// flushes buffered output. Backends may override this for transfer pacing.
    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.write_all(frame)?;
        self.flush()
    }
}

impl<T: serialport::SerialPort + ?Sized> FlashTransport for T {
    fn clear_input(&mut self) -> io::Result<()> {
        self.clear(serialport::ClearBuffer::Input)
            .map_err(io::Error::from)
    }
    fn set_baud_rate(&mut self, baud: u32) -> io::Result<()> {
        serialport::SerialPort::set_baud_rate(self, baud).map_err(io::Error::from)
    }
    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        // Keep the existing serial-only chunking and pacing policy.
        crate::serial::port::com_write(self, frame).map_err(|error| {
            error
                .downcast::<io::Error>()
                .unwrap_or_else(io::Error::other)
        })
    }
}

/// Adapt an already-open serial port for [`super::session::FlashSession`].
/// Retains the supplied timeout, control-line state and serial write pacing.
pub struct SerialFlashTransport(Box<dyn serialport::SerialPort>);
impl SerialFlashTransport {
    pub fn new(port: Box<dyn serialport::SerialPort>) -> Self {
        Self(port)
    }
}
impl Read for SerialFlashTransport {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl Write for SerialFlashTransport {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Transport for SerialFlashTransport {
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.0.set_timeout(timeout).map_err(io::Error::from)
    }
}
impl FlashTransport for SerialFlashTransport {
    fn clear_input(&mut self) -> io::Result<()> {
        FlashTransport::clear_input(self.0.as_mut())
    }
    fn set_baud_rate(&mut self, baud: u32) -> io::Result<()> {
        FlashTransport::set_baud_rate(self.0.as_mut(), baud)
    }
    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        FlashTransport::write_frame(self.0.as_mut(), frame)
    }
}
