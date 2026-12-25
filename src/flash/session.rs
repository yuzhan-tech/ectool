//! High-level ownership of an active EigenComm download session.

use super::transport::{FlashTransport, SerialFlashTransport};
use anyhow::{bail, Context, Result};
use serialport::SerialPort;

use super::burn::{
    burn_agboot, burn_img, erase_flash_range_with_progress, read_memory_range, sys_reset,
    ImageTarget, ImageTransferOptions,
};
use super::consts::SyncType;
use super::sync::{burn_sync, burn_sync_attempts};
use crate::package::binpkg::BinpkgResult;
use crate::serial::port::PortType;

/// Caller-provided AgentBoot image and its explicit boot controls.
#[derive(Debug, Clone, Copy)]
pub struct AgentBootConfig<'a> {
    /// AgentBoot bytes selected and validated by the caller.
    pub data: &'a [u8],
    /// Baud requested in the AgentBoot image header.
    pub baud: u32,
    /// Compatibility control placed in the AgentBoot image header.
    pub pullup_qspi: bool,
}

/// Transfer controls retained for every image written by a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferConfig {
    /// Explicitly selected USB or UART download transport.
    pub port_type: PortType,
    /// Whether image headers enable vendor dribble-download controls.
    pub dribble_download: bool,
}

/// Optional caller overrides used when resolving generic package transfer
/// settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransferOverrides {
    /// Explicit AgentBoot baud, if supplied by the caller.
    pub agent_baud: Option<u32>,
    /// Explicit QSPI pull-up override.
    pub pullup_qspi: Option<bool>,
    /// Explicit dribble-download override.
    pub dribble_download: Option<bool>,
}

/// Fully resolved boot and transfer settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTransferConfig {
    /// Final AgentBoot baud after applying precedence.
    pub agent_baud: u32,
    /// Final QSPI pull-up control.
    pub pullup_qspi: bool,
    /// Final per-image transfer controls.
    pub transfer: TransferConfig,
}

/// Resolve transport-specific bundled settings and caller overrides.
///
/// Precedence is caller override, matching bundled `_usb.baseini` or
/// `_uart.baseini`, then the generic compatibility defaults. Only the
/// explicitly selected transport is inspected. Recognized malformed bundled
/// values are returned as errors.
pub fn resolve_transfer_config(
    package: Option<&BinpkgResult>,
    port_type: PortType,
    overrides: TransferOverrides,
) -> Result<ResolvedTransferConfig> {
    let transport = match port_type {
        PortType::Usb => "usb",
        PortType::Uart => "uart",
    };
    let bundled = package
        .map(|package| package.flash_config(transport))
        .transpose()?
        .unwrap_or_default();

    let agent_baud = overrides
        .agent_baud
        .or(bundled.agent_baud)
        .unwrap_or(921_600);
    if agent_baud == 0 {
        bail!("AgentBoot baud must be greater than zero");
    }

    Ok(ResolvedTransferConfig {
        agent_baud,
        pullup_qspi: overrides
            .pullup_qspi
            .or(bundled.pullup_qspi)
            .unwrap_or(true),
        transfer: TransferConfig {
            port_type,
            dribble_download: overrides
                .dribble_download
                .or(bundled.dribble_download)
                .unwrap_or(false),
        },
    })
}

/// An active AgentBoot session over a caller-provided download transport.
///
/// The session performs no transport I/O when dropped. Call [`Self::finish_reset`]
/// explicitly after successful work. Failed diagnostic reads and erases
/// attempt a recovery reset while retaining the original operation error.
pub struct FlashSession {
    port: Box<dyn FlashTransport>,
    transfer: TransferConfig,
    recovery_reset: bool,
}

impl FlashSession {
    /// Synchronize with DLBOOT, load caller-provided AgentBoot bytes, and switch
    /// a UART transport to the negotiated AgentBoot baud.
    pub fn start(
        port: Box<dyn SerialPort>,
        agent: AgentBootConfig<'_>,
        transfer: TransferConfig,
    ) -> Result<Self> {
        Self::start_with_transport(Box::new(SerialFlashTransport::new(port)), agent, transfer)
    }

    /// Start over a caller-opened transport without serial-port emulation.
    ///
    /// The caller configures finite I/O timeouts and any device-specific setup.
    /// USB transfers never request baud changes. UART transfers require a
    /// working baud-change implementation. All subsequent image, erase, read
    /// and reset exchanges use this same transport, with no automatic reconnect.
    pub fn start_with_transport(
        mut port: Box<dyn FlashTransport>,
        agent: AgentBootConfig<'_>,
        transfer: TransferConfig,
    ) -> Result<Self> {
        if agent.data.is_empty() {
            bail!("AgentBoot data must not be empty");
        }
        u32::try_from(agent.data.len()).context("AgentBoot image is too large")?;
        if agent.baud == 0 {
            bail!("AgentBoot baud must be greater than zero");
        }

        burn_sync(port.as_mut(), SyncType::DlBoot, 2)
            .context("initial DLBOOT synchronization failed")?;
        let ret = burn_agboot(port.as_mut(), agent.data, agent.baud, agent.pullup_qspi)
            .context("AgentBoot transfer failed")?;
        if ret != 0 {
            bail!("AgentBoot transfer returned device code {ret}");
        }

        if transfer.port_type == PortType::Uart {
            port.set_baud_rate(agent.baud).with_context(|| {
                format!("failed to switch UART to AgentBoot baud {}", agent.baud)
            })?;
        }

        Ok(Self {
            port,
            transfer,
            recovery_reset: true,
        })
    }

    /// Choose whether a failed read or erase resets the device (default: on).
    ///
    /// One-shot callers keep the default so a failure leaves the device
    /// rebooted. Interactive callers turn it off to report the error and keep
    /// using the running agent.
    pub fn set_recovery_reset(&mut self, enabled: bool) {
        self.recovery_reset = enabled;
    }

    /// Check briefly whether AgentBoot still answers the LPC handshake.
    pub fn is_responsive(&mut self) -> bool {
        burn_sync_attempts(self.port.as_mut(), SyncType::Lpc, 2, 3).is_ok()
    }

    /// Flash one caller-defined image target.
    pub fn flash_image(
        &mut self,
        target: ImageTarget<'_>,
        data: &[u8],
        progress: Option<&mut dyn FnMut(u64, u64)>,
    ) -> Result<()> {
        let tag = target.tag.to_string();
        let ret = burn_img(
            self.port.as_mut(),
            data,
            target,
            ImageTransferOptions {
                port_type: self.transfer.port_type,
                dribble_download: self.transfer.dribble_download,
            },
            progress,
        )
        .with_context(|| format!("failed to flash {tag}"))?;
        if ret != 0 {
            bail!("{tag} flash returned device code {ret}");
        }
        Ok(())
    }

    /// Erase a raw AP-flash range.
    ///
    /// A failed operation triggers one recovery reset attempt. A successful
    /// operation leaves the session active so the caller can explicitly reset
    /// with [`Self::finish_reset`].
    pub fn erase(&mut self, address: u32, size: u32) -> Result<()> {
        self.erase_with_progress(address, size, None)
    }

    /// Erase a raw AP-flash range with caller-owned progress reporting.
    pub fn erase_with_progress(
        &mut self,
        address: u32,
        size: u32,
        progress: Option<&mut dyn FnMut(u64, u64)>,
    ) -> Result<()> {
        let operation =
            erase_flash_range_with_progress(self.port.as_mut(), address, size, "range", progress)
                .and_then(|ret| {
                    if ret != 0 {
                        bail!("erase returned device code {ret}");
                    }
                    Ok(())
                });
        self.recover_failed_diagnostic(operation, "erase")
    }

    /// Read a raw memory range.
    ///
    /// A failed operation triggers one recovery reset attempt. A successful
    /// operation leaves the session active so the caller can explicitly reset
    /// with [`Self::finish_reset`].
    pub fn read(&mut self, address: u32, size: u32) -> Result<Vec<u8>> {
        let operation = read_memory_range(self.port.as_mut(), address, size);
        self.recover_failed_diagnostic(operation, "read")
    }

    /// Explicitly reset the device after successful work and consume the
    /// session.
    pub fn finish_reset(mut self) -> Result<()> {
        reset_port(self.port.as_mut()).context("final device reset failed")
    }

    fn recover_failed_diagnostic<T>(&mut self, operation: Result<T>, label: &str) -> Result<T> {
        let operation_error = match operation {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if !self.recovery_reset {
            return Err(operation_error);
        }

        match reset_port(self.port.as_mut()) {
            Ok(()) => Err(operation_error)
                .with_context(|| format!("{label} failed; device reset after the failure")),
            Err(reset_error) => Err(operation_error).with_context(|| {
                format!("{label} failed; the recovery device reset also failed: {reset_error:#}")
            }),
        }
    }
}

fn reset_port(port: &mut dyn FlashTransport) -> Result<()> {
    let ret = sys_reset(port)?;
    if ret != 0 {
        bail!("device reset returned device code {ret}");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::flash::consts::{
        AGBT_IDENTIFIER, AIMG_IDENTIFIER, CMD_DATA_HEAD, CMD_DONE, CMD_DOWNLOAD_DATA,
        CMD_GET_VERSION, CMD_SEL_IMAGE, CMD_VERIFY_IMAGE, DLBOOT_HANDSHAKE, IMGH_IDENTIFIER,
        LPC_BURN_ONE, LPC_FLASH_ERASE, LPC_GET_BURN_STATUS, LPC_HANDSHAKE, LPC_READ_MEM,
        LPC_SYS_RST,
    };
    use crate::package::binpkg::{BinpkgEntry, BinpkgResult};
    use serialport::{ClearBuffer, DataBits, Error, ErrorKind, FlowControl, Parity, StopBits};
    use std::collections::VecDeque;
    use std::io::{self, Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    pub(crate) struct MockState {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
        pending_handshake: Option<u32>,
        handshakes: Vec<u32>,
        commands: Vec<u8>,
        lpc_commands: Vec<u8>,
        selected_images: VecDeque<u32>,
        dlboot_mode: bool,
        dlboot_done_count: usize,
        burn_status_ok: bool,
        reset_acks: VecDeque<bool>,
        pub(crate) reset_count: usize,
        baud_changes: Vec<u32>,
        requests: Vec<(u8, u8, Vec<u8>)>,
        // Scripted agent contract, independent of the host's block-size helper.
        expected_blocks: VecDeque<usize>,
        outer_blocks: Vec<usize>,
        image_header_pending: bool,
        image_prepared: bool,
        reject_after_done: bool,
        refuse_agboot: bool,
        agboot_sync_count: usize,
        fail_agboot_sync_from: Option<usize>,
        reject_preparation: bool,
    }

    impl MockState {
        #[cfg(feature = "cli")]
        pub(crate) fn burned_images(&self) -> usize {
            let burns = self.lpc_commands.iter();
            burns.filter(|&&command| command == LPC_BURN_ONE).count()
        }
    }

    struct ProtocolMockPort {
        state: Arc<Mutex<MockState>>,
    }

    impl ProtocolMockPort {
        fn new(
            selected_images: impl IntoIterator<Item = u32>,
            burn_status_ok: bool,
            reset_acks: impl IntoIterator<Item = bool>,
        ) -> (Self, Arc<Mutex<MockState>>) {
            let state = Arc::new(Mutex::new(MockState {
                selected_images: selected_images.into_iter().collect(),
                dlboot_mode: true,
                burn_status_ok,
                reset_acks: reset_acks.into_iter().collect(),
                ..MockState::default()
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl Read for ProtocolMockPort {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let mut state = self.state.lock().unwrap();
            if state.rx.is_empty() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "mock timeout"));
            }
            let count = output.len().min(state.rx.len());
            for byte in output.iter_mut().take(count) {
                *byte = state.rx.pop_front().unwrap();
            }
            Ok(count)
        }
    }

    impl Write for ProtocolMockPort {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            let mut state = self.state.lock().unwrap();

            if state.tx.is_empty() && input.len() == 4 {
                let value = u32::from_le_bytes(input.try_into().unwrap());
                if matches!(
                    value,
                    crate::flash::consts::DLBOOT_HANDSHAKE
                        | crate::flash::consts::AGBOOT_HANDSHAKE
                        | crate::flash::consts::LPC_HANDSHAKE
                ) {
                    state.handshakes.push(value);
                    if state.pending_handshake == Some(value) {
                        let mut refuse = false;
                        if value == crate::flash::consts::AGBOOT_HANDSHAKE {
                            state.agboot_sync_count += 1;
                            refuse = state.refuse_agboot
                                || state
                                    .fail_agboot_sync_from
                                    .is_some_and(|stage| state.agboot_sync_count >= stage);
                        }
                        if !refuse {
                            state.rx.extend(value.to_le_bytes());
                        }
                        state.pending_handshake = None;
                    } else {
                        state.pending_handshake = Some(value);
                    }
                    return Ok(input.len());
                }
            }

            state.tx.extend_from_slice(input);
            loop {
                if state.tx.len() < 8 {
                    break;
                }
                let command = state.tx[0];
                let wire_length = u32::from_le_bytes(state.tx[4..8].try_into().unwrap());
                let payload_length = (wire_length & 0x00ff_ffff) as usize;
                let request_is_dlboot = state.dlboot_mode;
                let trailer_length = if request_is_dlboot {
                    usize::from(command == CMD_DOWNLOAD_DATA) * 4
                } else {
                    4
                };
                let frame_length = 8 + payload_length + trailer_length;
                if state.tx.len() < frame_length {
                    break;
                }

                let frame = state.tx.drain(..frame_length).collect::<Vec<_>>();
                respond_to_frame(&mut state, &frame, request_is_dlboot);
            }

            Ok(input.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn respond_to_frame(state: &mut MockState, frame: &[u8], dlboot: bool) {
        let command = frame[0];
        let index = frame[1];
        let order_id = frame[2];
        let inverse_order_id = frame[3];
        let payload_length =
            (u32::from_le_bytes(frame[4..8].try_into().unwrap()) & 0x00ff_ffff) as usize;
        let payload = &frame[8..8 + payload_length];
        state.commands.push(command);
        state.requests.push((command, order_id, payload.to_vec()));
        if order_id == crate::flash::consts::LPC_COMMAND_ID {
            state.lpc_commands.push(command);
        }

        let response_payload = if order_id == crate::flash::consts::LPC_COMMAND_ID {
            match command {
                LPC_BURN_ONE => {
                    state.image_header_pending = true;
                    state.image_prepared = true;
                    Vec::new()
                }
                LPC_FLASH_ERASE => Vec::new(),
                LPC_GET_BURN_STATUS => {
                    if state.burn_status_ok {
                        vec![0, 0, 0, 0]
                    } else {
                        vec![1, 0, 0, 0]
                    }
                }
                LPC_READ_MEM => {
                    let size = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                    let address = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    (0..size)
                        .map(|offset| address.wrapping_add(offset as u32) as u8)
                        .collect()
                }
                LPC_SYS_RST => {
                    state.reset_count += 1;
                    if state.reset_acks.pop_front().unwrap_or(true) {
                        b"ZzZzZzZz".to_vec()
                    } else {
                        b"badreset".to_vec()
                    }
                }
                other => panic!("unexpected mock LPC command 0x{other:02X}"),
            }
        } else {
            match command {
                CMD_GET_VERSION => vec![1, 0, 0, 0],
                CMD_SEL_IMAGE => state
                    .selected_images
                    .pop_front()
                    .expect("mock SEL_IMAGE response was not configured")
                    .to_le_bytes()
                    .to_vec(),
                CMD_VERIFY_IMAGE => Vec::new(),
                CMD_DOWNLOAD_DATA => {
                    if !dlboot && state.image_header_pending {
                        state.image_header_pending = false;
                    }
                    Vec::new()
                }
                CMD_DATA_HEAD => {
                    if !dlboot && state.image_prepared && !state.image_header_pending {
                        let size = u32::from_le_bytes(payload.try_into().unwrap()) as usize;
                        state.outer_blocks.push(size);
                        if let Some(expected) = state.expected_blocks.pop_front() {
                            state.reject_after_done = expected != size;
                        }
                    }
                    payload.to_vec()
                }
                CMD_DONE => {
                    if dlboot {
                        state.dlboot_done_count += 1;
                        if state.dlboot_done_count == 2 {
                            state.dlboot_mode = false;
                        }
                    }
                    // The agent's receive wrapper checks the completed byte count
                    // after acknowledging DONE, then returns to LPC on mismatch.
                    if state.reject_after_done {
                        state.refuse_agboot = true;
                    }
                    Vec::new()
                }
                other => panic!("unexpected mock command 0x{other:02X}"),
            }
        };

        let response_index = if command == CMD_DOWNLOAD_DATA {
            index.wrapping_add(1)
        } else {
            index
        };
        let mut response = vec![
            command,
            response_index,
            order_id,
            inverse_order_id,
            u8::from(command == LPC_BURN_ONE && state.reject_preparation),
            response_payload.len() as u8,
        ];
        response.extend_from_slice(&response_payload);
        if !dlboot {
            response.extend_from_slice(&crc32fast::hash(&response).to_le_bytes());
        }
        state.rx.extend(response);
    }

    impl SerialPort for ProtocolMockPort {
        fn name(&self) -> Option<String> {
            Some("protocol-mock".to_string())
        }

        fn baud_rate(&self) -> serialport::Result<u32> {
            Ok(115_200)
        }

        fn data_bits(&self) -> serialport::Result<DataBits> {
            Ok(DataBits::Eight)
        }

        fn flow_control(&self) -> serialport::Result<FlowControl> {
            Ok(FlowControl::None)
        }

        fn parity(&self) -> serialport::Result<Parity> {
            Ok(Parity::None)
        }

        fn stop_bits(&self) -> serialport::Result<StopBits> {
            Ok(StopBits::One)
        }

        fn timeout(&self) -> Duration {
            Duration::from_millis(1)
        }

        fn set_baud_rate(&mut self, baud_rate: u32) -> serialport::Result<()> {
            self.state.lock().unwrap().baud_changes.push(baud_rate);
            Ok(())
        }

        fn set_data_bits(&mut self, _: DataBits) -> serialport::Result<()> {
            Ok(())
        }

        fn set_flow_control(&mut self, _: FlowControl) -> serialport::Result<()> {
            Ok(())
        }

        fn set_parity(&mut self, _: Parity) -> serialport::Result<()> {
            Ok(())
        }

        fn set_stop_bits(&mut self, _: StopBits) -> serialport::Result<()> {
            Ok(())
        }

        fn set_timeout(&mut self, _: Duration) -> serialport::Result<()> {
            Ok(())
        }

        fn write_request_to_send(&mut self, _: bool) -> serialport::Result<()> {
            Ok(())
        }

        fn write_data_terminal_ready(&mut self, _: bool) -> serialport::Result<()> {
            Ok(())
        }

        fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
            Ok(true)
        }

        fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
            Ok(true)
        }

        fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
            Ok(false)
        }

        fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
            Ok(true)
        }

        fn bytes_to_read(&self) -> serialport::Result<u32> {
            Ok(self.state.lock().unwrap().rx.len() as u32)
        }

        fn bytes_to_write(&self) -> serialport::Result<u32> {
            Ok(0)
        }

        fn clear(&self, buffer: ClearBuffer) -> serialport::Result<()> {
            if matches!(buffer, ClearBuffer::Input | ClearBuffer::All) {
                self.state.lock().unwrap().rx.clear();
            }
            Ok(())
        }

        fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
            Err(Error::new(ErrorKind::Unknown, "clone is not supported"))
        }

        fn set_break(&self) -> serialport::Result<()> {
            Ok(())
        }

        fn clear_break(&self) -> serialport::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn start_mock(
        port_type: PortType,
        additional_selected_images: impl IntoIterator<Item = u32>,
        burn_status_ok: bool,
        reset_acks: impl IntoIterator<Item = bool>,
    ) -> (FlashSession, Arc<Mutex<MockState>>) {
        let selected_images = [IMGH_IDENTIFIER, AGBT_IDENTIFIER]
            .into_iter()
            .chain(additional_selected_images);
        let (port, state) = ProtocolMockPort::new(selected_images, burn_status_ok, reset_acks);
        let session = FlashSession::start(
            Box::new(port),
            AgentBootConfig {
                data: &[0x11, 0x22, 0x33, 0x44],
                baud: 460_800,
                pullup_qspi: true,
            },
            TransferConfig {
                port_type,
                dribble_download: false,
            },
        )
        .unwrap();
        (session, state)
    }

    #[derive(Default)]
    struct NativeState {
        reads: usize,
        writes: usize,
        flushes: usize,
        clears: usize,
        baud_requests: Vec<u32>,
        dropped: usize,
        fail_write: bool,
        fail_clear: bool,
        eof: bool,
        timeout: Option<Duration>,
    }

    // Implements only the public transport capabilities, not SerialPort. The
    // protocol fixture below it is shared with the serial compatibility tests.
    // Three-byte writes require write_all; buffered output requires flush.
    struct NativeTransport {
        device: ProtocolMockPort,
        observed: Arc<Mutex<NativeState>>,
        pending: Vec<u8>,
        supports_baud: bool,
    }
    impl Read for NativeTransport {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            let mut observed = self.observed.lock().unwrap();
            observed.reads += 1;
            if observed.eof {
                return Ok(0);
            }
            drop(observed);
            let len = data.len().min(3);
            self.device.read(&mut data[..len]).map_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut {
                    io::Error::new(io::ErrorKind::WouldBlock, "native idle")
                } else {
                    error
                }
            })
        }
    }
    impl Write for NativeTransport {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut observed = self.observed.lock().unwrap();
            observed.writes += 1;
            if observed.fail_write {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected disconnect",
                ));
            }
            let len = data.len().min(3);
            self.pending.extend_from_slice(&data[..len]);
            Ok(len)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.observed.lock().unwrap().flushes += 1;
            self.device.write_all(&self.pending)?;
            self.pending.clear();
            Ok(())
        }
    }
    impl crate::Transport for NativeTransport {
        fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
            self.observed.lock().unwrap().timeout = Some(timeout);
            Ok(())
        }
    }
    impl FlashTransport for NativeTransport {
        fn clear_input(&mut self) -> io::Result<()> {
            let mut observed = self.observed.lock().unwrap();
            observed.clears += 1;
            if observed.fail_clear {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "input discard unavailable",
                ));
            }
            self.device.state.lock().unwrap().rx.clear();
            Ok(())
        }
        fn set_baud_rate(&mut self, baud: u32) -> io::Result<()> {
            self.observed.lock().unwrap().baud_requests.push(baud);
            if !self.supports_baud {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no UART baud control",
                ));
            }
            self.device.state.lock().unwrap().baud_changes.push(baud);
            Ok(())
        }
    }
    impl Drop for NativeTransport {
        fn drop(&mut self) {
            self.observed.lock().unwrap().dropped += 1;
        }
    }

    fn native_fixture(
        supports_baud: bool,
        burn_status_ok: bool,
    ) -> (
        NativeTransport,
        Arc<Mutex<MockState>>,
        Arc<Mutex<NativeState>>,
    ) {
        let (device, state) = ProtocolMockPort::new(
            [
                IMGH_IDENTIFIER,
                AGBT_IDENTIFIER,
                IMGH_IDENTIFIER,
                AIMG_IDENTIFIER,
            ],
            burn_status_ok,
            [true],
        );
        state.lock().unwrap().rx.extend([0xde, 0xad]); // Must be discarded before sync.
        let observed = Arc::new(Mutex::new(NativeState::default()));
        let transport = NativeTransport {
            device,
            observed: observed.clone(),
            pending: Vec::new(),
            supports_baud,
        };
        (transport, state, observed)
    }

    fn start_native(transport: NativeTransport, port_type: PortType) -> Result<FlashSession> {
        FlashSession::start_with_transport(
            Box::new(transport),
            AgentBootConfig {
                data: &[0x11, 0x22, 0x33, 0x44],
                baud: 460_800,
                pullup_qspi: true,
            },
            TransferConfig {
                port_type,
                dribble_download: false,
            },
        )
    }

    #[test]
    fn native_transport_runs_full_lifecycle_with_fragmented_buffered_io() {
        for port_type in [PortType::Usb, PortType::Uart] {
            let (mut transport, state, observed) =
                native_fixture(port_type == PortType::Uart, true);
            crate::Transport::set_timeout(&mut transport, Duration::from_millis(25)).unwrap();
            let mut session = start_native(transport, port_type).unwrap();
            let mut progress = Vec::new();
            session
                .flash_image(
                    ImageTarget {
                        image_type: crate::ImageKind::Ap,
                        storage: crate::FlashStorage::ApFlash,
                        address: 0x82000,
                        tag: "native AP",
                    },
                    &[0x5a; 129],
                    Some(&mut |done, total| progress.push((done, total))),
                )
                .unwrap();
            assert_eq!(progress.last(), Some(&(129, 129)));
            assert_eq!(session.read(0x1234, 241).unwrap()[0], 0x34);
            session.erase(0x802000, 0x2000).unwrap();
            assert_eq!(state.lock().unwrap().reset_count, 0);
            session.finish_reset().unwrap();
            let state = state.lock().unwrap();
            assert_eq!(state.reset_count, 1);
            assert!(state.handshakes.contains(&DLBOOT_HANDSHAKE));
            assert!(state.handshakes.contains(&LPC_HANDSHAKE));
            let observed = observed.lock().unwrap();
            assert_eq!(observed.timeout, Some(Duration::from_millis(25)));
            assert!(observed.clears > 0);
            assert!(observed.reads > 0);
            assert!(observed.flushes > 0);
            assert!(observed.writes > observed.flushes); // Short writes, not single-frame writes.
            assert_eq!(observed.dropped, 1);
            assert_eq!(
                observed.baud_requests,
                if port_type == PortType::Uart {
                    vec![460_800]
                } else {
                    vec![]
                }
            );
        }
    }

    #[test]
    fn native_uart_requires_baud_control_and_reports_its_error() {
        let (transport, state, observed) = native_fixture(false, true);
        let error = start_native(transport, PortType::Uart).err().unwrap();
        assert!(format!("{error:#}").contains("failed to switch UART to AgentBoot baud 460800"));
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(observed.lock().unwrap().baud_requests, [460_800]);
        assert_eq!(observed.lock().unwrap().dropped, 1);
        assert_eq!(state.lock().unwrap().reset_count, 0);
    }

    #[test]
    fn native_start_validates_arguments_before_any_io() {
        for (data, baud) in [(&[][..], 460_800), (&[1][..], 0)] {
            let (transport, state, observed) = native_fixture(false, true);
            let result = FlashSession::start_with_transport(
                Box::new(transport),
                AgentBootConfig {
                    data,
                    baud,
                    pullup_qspi: true,
                },
                TransferConfig {
                    port_type: PortType::Usb,
                    dribble_download: false,
                },
            );
            assert!(result.is_err());
            let observed = observed.lock().unwrap();
            assert_eq!(
                (observed.reads, observed.writes, observed.clears),
                (0, 0, 0)
            );
            assert_eq!(observed.dropped, 1);
            assert!(state.lock().unwrap().requests.is_empty());
        }
    }

    #[test]
    fn native_clear_failure_stops_start_without_sending_or_resetting() {
        let (transport, state, observed) = native_fixture(false, true);
        observed.lock().unwrap().fail_clear = true;
        let error = start_native(transport, PortType::Usb).err().unwrap();
        assert!(format!("{error:#}").contains("input discard unavailable"));
        let observed = observed.lock().unwrap();
        assert_eq!(observed.writes, 0);
        assert_eq!(observed.dropped, 1);
        assert_eq!(state.lock().unwrap().reset_count, 0);
    }

    #[test]
    fn native_failed_flash_and_drop_never_reset_or_reconnect() {
        for disconnect in [false, true] {
            let (transport, state, observed) = native_fixture(false, false);
            let mut session = start_native(transport, PortType::Usb).unwrap();
            observed.lock().unwrap().fail_write = disconnect;
            let error = session
                .flash_image(
                    ImageTarget {
                        image_type: crate::ImageKind::Ap,
                        storage: crate::FlashStorage::ApFlash,
                        address: 0x82000,
                        tag: "native AP",
                    },
                    &[0x5a; 4],
                    None,
                )
                .unwrap_err();
            let chain = format!("{error:#}");
            assert!(
                chain.contains(if disconnect {
                    "injected disconnect"
                } else {
                    "device code -1"
                }),
                "{chain}"
            );
            let writes = observed.lock().unwrap().writes;
            drop(session);
            assert_eq!(observed.lock().unwrap().writes, writes);
            assert_eq!(observed.lock().unwrap().dropped, 1);
            assert_eq!(state.lock().unwrap().reset_count, 0);
        }
    }

    #[test]
    fn native_diagnostic_failure_keeps_existing_recovery_reset_contract() {
        let (transport, state, observed) = native_fixture(false, true);
        let mut session = start_native(transport, PortType::Usb).unwrap();
        let error = session.read(0, 0).unwrap_err();
        assert!(format!("{error:#}").contains("read failed; device reset after the failure"));
        assert_eq!(state.lock().unwrap().reset_count, 1);
        drop(session);
        assert_eq!(state.lock().unwrap().reset_count, 1);
        assert_eq!(observed.lock().unwrap().dropped, 1);
    }

    #[test]
    fn native_eof_in_optional_sync_read_is_not_treated_as_idle() {
        let (mut transport, _, observed) = native_fixture(false, true);
        observed.lock().unwrap().eof = true;
        let error = crate::serial::port::com_read(&mut transport, 1).unwrap_err();
        assert!(format!("{error:#}").contains("ended after 0 of 1 expected bytes"));
        assert_eq!(observed.lock().unwrap().reads, 1);
    }

    fn entry(name: &str, data: &[u8]) -> BinpkgEntry {
        BinpkgEntry {
            name: name.to_string(),
            addr: 0,
            flash_size: data.len() as u32,
            offset: 0,
            image_size: data.len() as u32,
            hash: String::new(),
            image_type: "CFG".to_string(),
            vt: 0,
            vtsize: 0,
            rsvd: 0,
            pdata: 0,
            data: Some(data.to_vec()),
        }
    }

    fn package(entries: Vec<BinpkgEntry>) -> BinpkgResult {
        BinpkgResult {
            product_name: "fixture".to_string(),
            raw_header: vec![0; 0x34],
            entries,
        }
    }

    #[test]
    fn transfer_settings_use_override_then_transport_bundle_then_defaults() {
        let package = package(vec![
            entry(
                "board_usb.baseini",
                b"agbaud=3000000\npullup_qspi=0\ndribble_dld_en=1\n",
            ),
            entry(
                "board_uart.baseini",
                b"agbaud=460800\npullup_qspi=1\ndribble_dld_en=0\n",
            ),
        ]);

        let usb = resolve_transfer_config(
            Some(&package),
            PortType::Usb,
            TransferOverrides {
                agent_baud: Some(115_200),
                pullup_qspi: None,
                dribble_download: Some(false),
            },
        )
        .unwrap();
        assert_eq!(
            usb,
            ResolvedTransferConfig {
                agent_baud: 115_200,
                pullup_qspi: false,
                transfer: TransferConfig {
                    port_type: PortType::Usb,
                    dribble_download: false,
                },
            }
        );

        let uart =
            resolve_transfer_config(Some(&package), PortType::Uart, TransferOverrides::default())
                .unwrap();
        assert_eq!(uart.agent_baud, 460_800);
        assert!(uart.pullup_qspi);
        assert!(!uart.transfer.dribble_download);

        let defaults =
            resolve_transfer_config(None, PortType::Usb, TransferOverrides::default()).unwrap();
        assert_eq!(defaults.agent_baud, 921_600);
        assert!(defaults.pullup_qspi);
        assert!(!defaults.transfer.dribble_download);
    }

    #[test]
    fn malformed_matching_configuration_fails() {
        let package = package(vec![entry("board_uart.baseini", b"agbaud=not-a-number\n")]);

        let error =
            resolve_transfer_config(Some(&package), PortType::Uart, TransferOverrides::default())
                .unwrap_err();
        assert!(format!("{error:#}").contains("agbaud"));
    }

    #[test]
    fn start_runs_dlboot_agentboot_sequence_and_switches_uart_baud() {
        let (session, state) =
            start_mock(PortType::Uart, std::iter::empty(), true, std::iter::empty());

        {
            let state = state.lock().unwrap();
            assert_eq!(&state.handshakes[..2], [DLBOOT_HANDSHAKE, DLBOOT_HANDSHAKE]);
            assert_eq!(state.dlboot_done_count, 2);
            assert_eq!(state.baud_changes, [460_800]);
            assert!(state.commands.starts_with(&[
                CMD_GET_VERSION,
                CMD_SEL_IMAGE,
                CMD_VERIFY_IMAGE,
                CMD_DATA_HEAD,
            ]));
            assert_eq!(state.reset_count, 0);
        }

        drop(session);
        assert_eq!(state.lock().unwrap().reset_count, 0);
    }

    #[test]
    fn flash_image_reports_progress_and_converts_device_status_to_error() {
        let (mut success, success_state) = start_mock(
            PortType::Usb,
            [IMGH_IDENTIFIER, AIMG_IDENTIFIER],
            true,
            [true],
        );
        let target = ImageTarget {
            image_type: crate::flash::burn::ImageKind::Ap,
            storage: crate::flash::burn::FlashStorage::ApFlash,
            address: 0x0008_2000,
            tag: "AP",
        };
        let mut events = Vec::new();
        let mut progress = |completed, total| events.push((completed, total));

        success
            .flash_image(target, &[1, 2, 3, 4], Some(&mut progress))
            .unwrap();
        success.finish_reset().unwrap();

        assert_eq!(events.last(), Some(&(4, 4)));
        assert_eq!(success_state.lock().unwrap().reset_count, 1);

        let (mut failed, _) = start_mock(
            PortType::Usb,
            [IMGH_IDENTIFIER, AIMG_IDENTIFIER],
            false,
            std::iter::empty(),
        );
        let error = failed.flash_image(target, &[1, 2, 3, 4], None).unwrap_err();
        assert!(format!("{error:#}").contains("device code -1"));
    }

    #[test]
    fn standalone_image_kinds_and_storage_preserve_wire_fields_and_address() {
        use crate::flash::burn::{FlashStorage, ImageKind};
        use crate::flash::consts::{CIMG_IDENTIFIER, FLEX_IDENTIFIER, LPC_COMMAND_ID};
        for (kind, identifier) in [
            (ImageKind::Bootloader, AGBT_IDENTIFIER),
            (ImageKind::Ap, AIMG_IDENTIFIER),
            (ImageKind::Cp, CIMG_IDENTIFIER),
            (ImageKind::FlexFile, FLEX_IDENTIFIER),
        ] {
            for storage in [FlashStorage::ApFlash, FlashStorage::CpFlash] {
                let (mut session, state) =
                    start_mock(PortType::Usb, [IMGH_IDENTIFIER, identifier], true, []);
                session
                    .flash_image(
                        ImageTarget {
                            image_type: kind,
                            storage,
                            address: 0x123456,
                            tag: "raw",
                        },
                        &[1, 2, 3, 4],
                        None,
                    )
                    .unwrap();
                let state = state.lock().unwrap();
                let (_, _, burn) = state
                    .requests
                    .iter()
                    .find(|(command, order, _)| {
                        *command == LPC_BURN_ONE && *order == LPC_COMMAND_ID
                    })
                    .unwrap();
                let mut expected = identifier.to_le_bytes().to_vec();
                if storage == FlashStorage::CpFlash {
                    expected.extend_from_slice(&[0x01, 0xe1]);
                }
                assert_eq!(burn, &expected);
                let headers: Vec<u8> = state
                    .requests
                    .iter()
                    .filter(|(command, order, _)| {
                        *command == CMD_DOWNLOAD_DATA && *order != LPC_COMMAND_ID
                    })
                    .flat_map(|(_, _, payload)| payload.iter().copied())
                    .collect();
                // AgentBoot's header precedes this image header; find the latter
                // by its body identifier and unchanged address at offsets 64/68.
                assert!(headers
                    .windows(72)
                    .any(|header| header[64..68] == identifier.to_le_bytes()
                        && header[68..72] == 0x123456u32.to_le_bytes()));
            }
        }
    }

    #[test]
    fn uart_and_usb_blocks_follow_the_encoded_dribble_mode() {
        use crate::flash::burn::{FlashStorage, ImageKind};
        use crate::flash::consts::FLEX_IDENTIFIER;

        for (kind, identifier) in [
            (ImageKind::Ap, AIMG_IDENTIFIER),
            (ImageKind::FlexFile, FLEX_IDENTIFIER),
        ] {
            for port_type in [PortType::Uart, PortType::Usb] {
                for dribble in [false, true] {
                    let (mut session, state) = start_mock(
                        port_type,
                        [IMGH_IDENTIFIER, identifier, identifier, identifier],
                        true,
                        [],
                    );
                    session.transfer.dribble_download = dribble;
                    let expected = if port_type == PortType::Uart && dribble {
                        vec![0xe000, 0x10000, 0x2004]
                    } else {
                        vec![0x10000, 0x10000, 4]
                    };
                    state.lock().unwrap().expected_blocks = expected.iter().copied().collect();
                    let data = vec![0x5a; 0x20004];
                    let mut events = Vec::new();
                    session
                        .flash_image(
                            ImageTarget {
                                image_type: kind,
                                storage: FlashStorage::ApFlash,
                                address: 0x82000,
                                tag: "unaligned",
                            },
                            &data,
                            Some(&mut |done, total| events.push((done, total))),
                        )
                        .unwrap();
                    let state = state.lock().unwrap();
                    assert_eq!(state.outer_blocks, expected);
                    assert!(state.expected_blocks.is_empty());
                    assert!(!state.refuse_agboot);
                    assert_eq!(state.agboot_sync_count, 5); // Two handoffs, three data blocks.
                    assert_eq!(state.lpc_commands, [LPC_BURN_ONE, LPC_GET_BURN_STATUS]);
                    assert_eq!(events.len(), 3);
                    assert_eq!(events[0], (expected[0] as u64, data.len() as u64));
                    assert_eq!(events.last(), Some(&(data.len() as u64, data.len() as u64)));
                    let header = &state
                        .requests
                        .iter()
                        .find(|(cmd, order, payload)| {
                            *cmd == CMD_DOWNLOAD_DATA
                                && *order != crate::flash::consts::LPC_COMMAND_ID
                                && payload.len() == 272
                                && payload[64..68] == identifier.to_le_bytes()
                                && payload[68..72] == 0x82000u32.to_le_bytes()
                        })
                        .unwrap()
                        .2;
                    assert_eq!(
                        header[24],
                        if port_type == PortType::Usb {
                            0
                        } else if dribble {
                            6
                        } else {
                            4
                        }
                    );
                    assert_eq!(state.reset_count, 0);
                }
            }
        }
    }

    #[test]
    fn short_dribble_image_crossing_boundary_uses_one_outer_block() {
        let (mut session, state) =
            start_mock(PortType::Uart, [IMGH_IDENTIFIER, AIMG_IDENTIFIER], true, []);
        session.transfer.dribble_download = true;
        state.lock().unwrap().expected_blocks = [0xf000].into();
        session
            .flash_image(
                ImageTarget {
                    image_type: crate::flash::burn::ImageKind::Ap,
                    storage: crate::flash::burn::FlashStorage::ApFlash,
                    address: 0x82000,
                    tag: "short AP",
                },
                &vec![0x5a; 0xf000],
                None,
            )
            .unwrap();
        assert_eq!(state.lock().unwrap().outer_blocks, [0xf000]);
    }

    #[test]
    fn sync_failures_identify_handoff_or_data_stage_and_never_reset() {
        for stage in 1..=3 {
            let (mut session, state) = start_mock(PortType::Uart, [IMGH_IDENTIFIER], true, []);
            state.lock().unwrap().fail_agboot_sync_from = Some(stage);
            let error = session
                .flash_image(
                    ImageTarget {
                        image_type: crate::flash::burn::ImageKind::Ap,
                        storage: crate::flash::burn::FlashStorage::ApFlash,
                        address: 0x82000,
                        tag: "AP",
                    },
                    &[0x5a; 4],
                    None,
                )
                .unwrap_err();
            let chain = format!("{error:#}");
            assert!(
                chain.contains("LPC_BURN_ONE acknowledged for AP"),
                "{chain}"
            );
            assert!(
                chain.contains("flash may already be erased or partially written"),
                "{chain}"
            );
            assert!(
                chain.contains("no automatic reset was attempted"),
                "{chain}"
            );
            assert!(chain.contains("Sync failed for AgBoot"), "{chain}");
            if stage < 3 {
                assert!(
                    chain.contains(&format!("handoff sync {stage}/2")),
                    "{chain}"
                );
            } else {
                assert!(
                    chain.contains(
                        "data-block sync failed for AP at offset 0x0 after 0/4 bytes sent"
                    ),
                    "{chain}"
                );
            }
            drop(session);
            let state = state.lock().unwrap();
            assert_eq!(state.reset_count, 0);
            assert_eq!(state.lpc_commands, [LPC_BURN_ONE]);
            assert!(state.outer_blocks.is_empty());
        }
    }

    #[test]
    fn agent_leaving_after_done_reports_sent_bytes_without_claiming_verification() {
        let (mut session, state) =
            start_mock(PortType::Uart, [IMGH_IDENTIFIER, AIMG_IDENTIFIER], true, []);
        // Deliberately incompatible contract: receive wrapper rejects a block
        // AFTER DONE, as the agent does for the old short first block.
        state.lock().unwrap().expected_blocks = [0xe000].into();
        let mut progress = Vec::new();
        let error = session
            .flash_image(
                ImageTarget {
                    image_type: crate::flash::burn::ImageKind::Ap,
                    storage: crate::flash::burn::FlashStorage::ApFlash,
                    address: 0x82000,
                    tag: "AP",
                },
                &vec![0x5a; 0x20000],
                Some(&mut |done, total| progress.push((done, total))),
            )
            .unwrap_err();
        let chain = format!("{error:#}");
        assert!(chain.contains("data-block sync failed for AP at offset 0x10000 after 65536/131072 bytes sent (not verified)"), "{chain}");
        assert!(chain.contains("LPC_BURN_ONE acknowledged"), "{chain}");
        assert_eq!(progress, [(65536, 131072)]);
        drop(session);
        let state = state.lock().unwrap();
        assert_eq!(state.lpc_commands, [LPC_BURN_ONE]);
        assert_eq!(state.reset_count, 0);
    }

    #[test]
    fn rejected_preparation_stops_before_handoff_and_preserves_device_error() {
        let (mut session, state) = start_mock(PortType::Uart, [], true, []);
        state.lock().unwrap().reject_preparation = true;
        let error = session
            .flash_image(
                ImageTarget {
                    image_type: crate::flash::burn::ImageKind::Ap,
                    storage: crate::flash::burn::FlashStorage::ApFlash,
                    address: 0x82000,
                    tag: "AP",
                },
                &[0x5a; 4],
                None,
            )
            .unwrap_err();
        let chain = format!("{error:#}");
        assert!(chain.contains("LPC_BURN_ONE failed for AP"), "{chain}");
        assert!(chain.contains("rejected by the device"), "{chain}");
        assert!(!chain.contains("LPC_BURN_ONE acknowledged"), "{chain}");
        let state = state.lock().unwrap();
        assert_eq!(state.agboot_sync_count, 0);
        assert_eq!(state.reset_count, 0);
        assert_eq!(state.lpc_commands, [LPC_BURN_ONE]);
    }

    #[test]
    fn read_and_erase_remain_active_until_explicit_reset() {
        let (mut session, state) = start_mock(PortType::Usb, std::iter::empty(), true, [true]);
        let data = session.read(0x0000_1234, 241).unwrap();
        let mut erase_events = Vec::new();
        let mut progress = |completed, total| erase_events.push((completed, total));
        session
            .erase_with_progress(0x0080_2000, 0x2000, Some(&mut progress))
            .unwrap();

        assert_eq!(data.len(), 241);
        assert_eq!(data[0], 0x34);
        assert_eq!(erase_events, [(0x2000, 0x2000)]);
        assert_eq!(state.lock().unwrap().reset_count, 0);

        session.finish_reset().unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.reset_count, 1);
        assert_eq!(
            state
                .lpc_commands
                .iter()
                .filter(|command| **command == LPC_READ_MEM)
                .count(),
            2
        );
        assert_eq!(
            state
                .lpc_commands
                .iter()
                .filter(|command| **command == LPC_FLASH_ERASE)
                .count(),
            1
        );
        assert!(state.handshakes.contains(&LPC_HANDSHAKE));
    }

    #[test]
    fn erase_and_read_wire_addresses_are_unchanged_across_the_old_bias_threshold() {
        use crate::flash::consts::LPC_COMMAND_ID;
        for address in [
            0,
            0x1000,
            0x7ff000,
            0x800000,
            0xa58000,
            0xa5f000,
            0x0800_0000,
            u32::MAX - 0x1fff,
        ] {
            let (mut session, state) = start_mock(PortType::Usb, [], true, []);
            session.erase(address, 0x2000).unwrap();
            session.read(address, 1).unwrap();
            let state = state.lock().unwrap();
            let erases: Vec<_> = state
                .requests
                .iter()
                .filter(|(command, order, _)| {
                    *command == LPC_FLASH_ERASE && *order == LPC_COMMAND_ID
                })
                .map(|(_, _, payload)| {
                    (
                        u32::from_le_bytes(payload[4..8].try_into().unwrap()),
                        u32::from_le_bytes(payload[..4].try_into().unwrap()),
                    )
                })
                .collect();
            let first = (0x10000 - address % 0x10000).min(0x2000);
            let mut expected = vec![(address, first)];
            if first < 0x2000 {
                expected.push((address + first, 0x2000 - first));
            }
            assert_eq!(erases, expected);
            let (_, _, read) = state
                .requests
                .iter()
                .find(|(command, order, _)| *command == LPC_READ_MEM && *order == LPC_COMMAND_ID)
                .unwrap();
            assert_eq!(u32::from_le_bytes(read[4..8].try_into().unwrap()), address);
        }
    }

    #[test]
    fn erase_rejects_unaligned_ranges_before_sending_any_erase() {
        // A sub-sector erase command still wipes the whole sector, and the
        // agent rejects the next unaligned one. Refuse such ranges up front.
        for (address, size) in [
            (0x803000, 0x400),
            (0x803000, 0x1001),
            (0x803400, 0x1000),
            (0x802000, 0x401),
        ] {
            let (mut session, state) = start_mock(PortType::Usb, std::iter::empty(), true, [true]);
            let error = session.erase(address, size).unwrap_err();
            assert!(format!("{error:#}").contains("4 KiB sector aligned"));
            let state = state.lock().unwrap();
            assert!(!state.lpc_commands.contains(&LPC_FLASH_ERASE));
        }
    }

    #[test]
    fn erase_splits_at_block_boundaries() {
        use crate::flash::consts::LPC_COMMAND_ID;
        let (mut session, state) = start_mock(PortType::Usb, [], true, []);
        session.erase(0x80_e000, 0x2_4000).unwrap();
        let state = state.lock().unwrap();
        let erases: Vec<_> = state
            .requests
            .iter()
            .filter(|(command, order, _)| *command == LPC_FLASH_ERASE && *order == LPC_COMMAND_ID)
            .map(|(_, _, p)| {
                (
                    u32::from_le_bytes(p[4..8].try_into().unwrap()),
                    u32::from_le_bytes(p[..4].try_into().unwrap()),
                )
            })
            .collect();
        assert_eq!(
            erases,
            [
                (0x80_e000, 0x2000),
                (0x81_0000, 0x1_0000),
                (0x82_0000, 0x1_0000),
                (0x83_0000, 0x2000),
            ]
        );
    }

    #[test]
    fn disabled_recovery_reset_keeps_the_agent_running_after_a_failure() {
        let (mut session, state) = start_mock(PortType::Usb, std::iter::empty(), true, [true]);
        session.set_recovery_reset(false);

        let error = session.erase(0, 0).unwrap_err();

        assert!(format!("{error:#}").contains("erase size must be greater than zero"));
        assert!(!format!("{error:#}").contains("device reset"));
        assert_eq!(state.lock().unwrap().reset_count, 0);
        assert!(session.is_responsive());
        session.read(0x1234, 1).unwrap();
    }

    #[test]
    fn failed_diagnostic_preserves_error_after_recovery_reset() {
        let (mut session, state) = start_mock(PortType::Usb, std::iter::empty(), true, [true]);

        let error = session.erase(0, 0).unwrap_err();
        let chain = format!("{error:#}");

        assert!(chain.contains("erase failed; device reset after the failure"));
        assert!(chain.contains("erase size must be greater than zero"));
        assert_eq!(state.lock().unwrap().reset_count, 1);
    }

    #[test]
    fn failed_diagnostic_reports_failed_recovery_without_hiding_original() {
        let (mut session, state) = start_mock(PortType::Usb, std::iter::empty(), true, [false]);

        let error = session.read(0, 0).unwrap_err();
        let chain = format!("{error:#}");

        assert!(chain.contains("read failed; the recovery device reset also failed"));
        assert!(chain.contains("read size must be greater than zero"));
        assert!(chain.contains("device code -1"));
        assert_eq!(state.lock().unwrap().reset_count, 1);
    }
}
