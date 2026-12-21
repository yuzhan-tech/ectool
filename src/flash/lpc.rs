use super::transport::FlashTransport;
use anyhow::Result;

use super::commands::{send_recv_lpc_cmd, send_recv_lpc_cmd_patient};
use super::consts::*;
use super::protocol::LpcCmd;

/// LPC burn one: tell the agent to prepare for a specific image type.
pub fn lpc_burn_one(
    port: &mut (impl FlashTransport + ?Sized),
    img_type: BurnImageType,
    stor_type: u8,
) -> Result<i32> {
    let mut cmd = LpcCmd::new(LPC_BURN_ONE);
    let img_id = img_type.identifier();

    let data = if stor_type == STYPE_CP_FLASH {
        cmd.len = 6;
        let mut d = img_id.to_le_bytes().to_vec();
        d.extend_from_slice(&CP_FLASH_MARKER.to_le_bytes());
        d
    } else {
        cmd.len = 4;
        img_id.to_le_bytes().to_vec()
    };

    log::debug!("lpc burn one {:?} len={}", img_type, cmd.len);
    send_recv_lpc_cmd(port, &cmd, &data)?;
    log::debug!("lpc_burn_one success");
    Ok(0)
}

/// LPC get burn status: check if the previous burn completed successfully.
/// Expects response data of b'\0\0\0\0'.
pub fn lpc_get_burn_status(port: &mut (impl FlashTransport + ?Sized)) -> Result<i32> {
    let cmd = LpcCmd::new(LPC_GET_BURN_STATUS);
    let data = send_recv_lpc_cmd(port, &cmd, &[])?;
    log::debug!("lpc_get_burn_status response {}", hex::encode(&data));
    if data == LPC_BURN_STATUS_OK {
        return Ok(0);
    }
    Ok(-1)
}

/// LPC flash erase. Payload is `size: u32 LE, address: u32 LE`; the agent
/// answers any failure (bad address, misalignment, erase error) with one
/// generic NAK code, so the error alone does not say which check failed.
pub fn lpc_flash_erase(
    port: &mut (impl FlashTransport + ?Sized),
    addr: u32,
    size: u32,
) -> Result<i32> {
    let mut cmd = LpcCmd::new(LPC_FLASH_ERASE);
    cmd.len = 8;
    let mut data = size.to_le_bytes().to_vec();
    data.extend_from_slice(&addr.to_le_bytes());
    let sectors = u64::from(size.div_ceil(ERASE_SECTOR_SIZE));
    let patience = ERASE_BASE_PATIENCE + ERASE_SECTOR_PATIENCE * sectors as u32;
    send_recv_lpc_cmd_patient(port, &cmd, &data, Some(patience))?;
    Ok(0)
}

/// Read at most 240 bytes from an address through the LPC agent.
pub fn lpc_read_mem(
    port: &mut (impl FlashTransport + ?Sized),
    addr: u32,
    size: u32,
) -> Result<Vec<u8>> {
    if size as usize > MAX_READ_MEM_SIZE {
        anyhow::bail!(
            "LPC read size {} exceeds protocol maximum {}",
            size,
            MAX_READ_MEM_SIZE
        );
    }

    let mut cmd = LpcCmd::new(LPC_READ_MEM);
    cmd.len = 8;
    let mut data = size.to_le_bytes().to_vec();
    data.extend_from_slice(&addr.to_le_bytes());
    let response = send_recv_lpc_cmd(port, &cmd, &data)?;
    if response.len() != size as usize {
        anyhow::bail!(
            "LPC read at 0x{addr:08X} returned {} bytes, expected {}",
            response.len(),
            size
        );
    }
    Ok(response)
}

/// LPC system reset. Expects response data of b'ZzZzZzZz'.
pub fn lpc_sys_reset(port: &mut (impl FlashTransport + ?Sized)) -> Result<i32> {
    let cmd = LpcCmd::new(LPC_SYS_RST);
    let data = send_recv_lpc_cmd(port, &cmd, &[])?;
    log::debug!("lpc_sys_reset response {}", hex::encode(&data));
    if data == LPC_SYS_RESET_ACK {
        return Ok(0);
    }
    Ok(-1)
}
