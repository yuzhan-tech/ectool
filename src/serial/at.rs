use anyhow::{Context, Result};
use std::time::Duration;

/// Reboot into USB download mode, which a delay in milliseconds ending in 99
/// selects.
pub const ENTER_DOWNLOAD_COMMAND: &[u8] = b"AT+ECRST=delay,599\r\n";

/// Reboot with the boot ROM listening on UART, as delays not ending in 99 do.
/// It waits only briefly before booting the firmware, so synchronize right
/// after the reset. 650 is the vendor's EC718PM UART value.
pub const ENTER_UART_DOWNLOAD_COMMAND: &[u8] = b"AT+ECRST=delay,650\r\n";

/// Ask a running EigenComm firmware to reboot into its USB download handshake.
///
/// The AT port is deliberately never auto-detected. Callers must supply the
/// exact port that should receive the command.
pub fn enter_download_mode(port_name: &str, baud: u32) -> Result<()> {
    send_download_command(port_name, baud, ENTER_DOWNLOAD_COMMAND)
}

/// Like [`enter_download_mode`], but for downloading over UART.
pub fn enter_uart_download_mode(port_name: &str, baud: u32) -> Result<()> {
    send_download_command(port_name, baud, ENTER_UART_DOWNLOAD_COMMAND)
}

fn send_download_command(port_name: &str, baud: u32, command: &[u8]) -> Result<()> {
    use crate::transport::{CancellationToken, Connector, SerialConnector};
    let mut connector = SerialConnector::new(port_name, baud, Duration::from_millis(800));
    let mut port = connector
        .connect(&CancellationToken::new())
        .with_context(|| format!("Failed to open AT port {port_name}"))?;
    write_download_command(port.as_mut(), command)?;

    log::info!(
        "Sent {} on {}",
        String::from_utf8_lossy(command).trim(),
        port_name
    );
    Ok(())
}

/// Send the USB download-entry command through caller-owned bounded I/O.
/// The caller arranges connection, timeouts and any expected device disappearance.
pub fn enter_download_mode_with_transport(
    port: &mut dyn crate::transport::Transport,
) -> Result<()> {
    write_download_command(port, ENTER_DOWNLOAD_COMMAND)
}

fn write_download_command(
    port: &mut dyn crate::transport::Transport,
    command: &[u8],
) -> Result<()> {
    port.write_all(command).context("write download command")?;
    port.flush().context("flush download command")
}

/// Execute one line and return the response through a complete terminal
/// OK/ERROR/+CME ERROR/+CMS ERROR line. A remote ERROR is a received response,
/// not a transport failure. Returns all bytes consumed, including any suffix in
/// the final read. Sets bounded I/O timeouts; the caller owns the stream.
pub fn transact(
    port: &mut dyn crate::transport::Transport,
    command: &str,
    timeout: Duration,
    cancel: &crate::transport::CancellationToken,
) -> Result<Vec<u8>> {
    use std::{io, time::Instant};
    anyhow::ensure!(
        !command.is_empty() && !command.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')),
        "command must be one nonempty line"
    );
    anyhow::ensure!(!timeout.is_zero(), "timeout must be positive");
    anyhow::ensure!(!cancel.is_cancelled(), "AT transaction cancelled");
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("timeout too large")?;
    port.set_timeout(timeout.min(Duration::from_millis(100)))?;
    port.write_all(format!("{command}\r\n").as_bytes())
        .context("write AT command")?;
    port.flush().context("flush AT command")?;
    let mut response = Vec::new();
    let mut buf = [0; 1024];
    loop {
        anyhow::ensure!(!cancel.is_cancelled(), "AT transaction cancelled");
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "AT response timed out");
        port.set_timeout(remaining.min(Duration::from_millis(100)))?;
        match port.read(&mut buf) {
            Ok(0) => anyhow::bail!("AT transport closed before terminal response"),
            Ok(n) => {
                response.extend_from_slice(&buf[..n]);
                anyhow::ensure!(response.len() <= 65536, "AT response exceeds 64 KiB");
                let mut start = 0;
                for (i, &byte) in response.iter().enumerate() {
                    if byte != b'\n' {
                        continue;
                    }
                    let line = response[start..i]
                        .strip_suffix(b"\r")
                        .unwrap_or(&response[start..i]);
                    if line == b"OK"
                        || line == b"ERROR"
                        || line.starts_with(b"+CME ERROR:")
                        || line.starts_with(b"+CMS ERROR:")
                    {
                        return Ok(response);
                    }
                    start = i + 1;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e).context("read AT response"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ENTER_DOWNLOAD_COMMAND, ENTER_UART_DOWNLOAD_COMMAND};

    #[test]
    fn uses_the_ec_download_reset_commands() {
        assert_eq!(ENTER_DOWNLOAD_COMMAND, b"AT+ECRST=delay,599\r\n");
        assert_eq!(ENTER_UART_DOWNLOAD_COMMAND, b"AT+ECRST=delay,650\r\n");
    }
}
