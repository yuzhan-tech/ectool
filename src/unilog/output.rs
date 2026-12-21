//! Render UniLog records to lines of stdout (both raw and decoded forms).

use crate::unilog::capture::{DeviceTime, Record};
use crate::unilog::comdb::Level;
use crate::unilog::decode::DecodedLine;
use chrono::Local;

const TS_WIDTH: usize = 12; // "HH:MM:SS.mmm"

/// Stand-in for a replayed record with no device timestamp. Same width as
/// [`DeviceTime::format_ue`]; never a wall-clock time.
pub const NO_DEVICE_TIME: &str = "--:----:--:-----";

fn ts_now() -> String {
    Local::now().format("%H:%M:%S%.3f").to_string()
}

/// Timestamp for a replayed record: the device `UE Time` recovered from the
/// capture, or [`NO_DEVICE_TIME`]. Replay never shows the host clock, since
/// that would pass the replay time off as the capture time.
fn ts_replay(device_time: Option<DeviceTime>) -> String {
    match device_time {
        Some(t) => t.format_ue(),
        None => NO_DEVICE_TIME.to_string(),
    }
}

fn level_short(level: Option<Level>) -> &'static str {
    match level {
        Some(l) => l.short(),
        None => "???",
    }
}

fn level_color(level: Option<Level>) -> &'static str {
    if !is_tty() {
        return "";
    }
    match level {
        Some(Level::Error) => "\x1b[31m",
        Some(Level::Warning) => "\x1b[33m",
        Some(Level::Debug) => "\x1b[2m",
        None => "\x1b[2m",
        _ => "",
    }
}

fn reset() -> &'static str {
    if is_tty() {
        "\x1b[0m"
    } else {
        ""
    }
}

fn is_tty() -> bool {
    use std::io::IsTerminal;
    use std::sync::OnceLock;
    static IS_TTY: OnceLock<bool> = OnceLock::new();
    *IS_TTY.get_or_init(|| std::io::stdout().is_terminal())
}

/// Format a live record as `[HH:MM:SS.mmm] raw(O/M/S, len=N) <hex>`, stamped
/// with the host clock at the time it is printed.
pub fn render_raw(record: &Record) -> String {
    render_raw_with(record, &ts_now())
}

/// Format a replayed record as `[f1:f2:f3:f4] raw(O/M/S, len=N) <hex>`, stamped
/// with the record's device time (or [`NO_DEVICE_TIME`]).
pub fn render_raw_replay(record: &Record) -> String {
    render_raw_with(record, &ts_replay(record.device_time))
}

fn render_raw_with(record: &Record, ts: &str) -> String {
    let mut hex = String::with_capacity(record.payload.len() * 3);
    for (i, b) in record.payload.iter().enumerate() {
        use std::fmt::Write as _;
        if i > 0 {
            hex.push(' ');
        }
        let _ = write!(hex, "{:02x}", b);
    }
    format!(
        "[{:>width$}] raw({}/{}/{}, len={}) {}",
        ts,
        record.owner_id(),
        record.mod_id(),
        record.sub_id(),
        record.payload_len(),
        hex,
        width = TS_WIDTH
    )
}

/// Format a live comdb-resolved line, stamped with the host clock.
pub fn render_decoded(line: &DecodedLine) -> String {
    render_decoded_with(line, &ts_now())
}

/// Format a replayed comdb-resolved line, stamped with the device time of the
/// record it came from (or [`NO_DEVICE_TIME`]).
pub fn render_decoded_replay(line: &DecodedLine, device_time: Option<DeviceTime>) -> String {
    render_decoded_with(line, &ts_replay(device_time))
}

fn render_decoded_with(line: &DecodedLine, ts: &str) -> String {
    let color = level_color(line.level);
    let reset = reset();
    let level = level_short(line.level);
    let prefix = if line.unmapped {
        format!("raw({}/{}/{})", line.owner, line.module, line.site)
    } else {
        format!("{}/{}/{}", line.owner, line.module, line.site)
    };
    format!(
        "{color}[{ts:>width$}] {level}  {prefix:<40}  {body}{reset}",
        color = color,
        ts = ts,
        level = level,
        prefix = prefix,
        body = line.body,
        reset = reset,
        width = TS_WIDTH
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_time() -> DeviceTime {
        DeviceTime {
            f1: 0,
            f2: 59,
            f3: 0,
            f4: 16032,
        }
    }

    fn line() -> DecodedLine {
        DecodedLine {
            level: None,
            owner: "PS1".into(),
            module: "RRC".into(),
            site: "site".into(),
            body: "hello".into(),
            unmapped: false,
        }
    }

    #[test]
    fn raw_replay_uses_device_time() {
        let mut rec = Record::new(0x4000_0002, vec![0xab, 0xcd]);
        rec.device_time = Some(device_time());
        assert_eq!(
            render_raw_replay(&rec),
            "[00:0059:00:16032] raw(4/0/0, len=2) ab cd"
        );
    }

    #[test]
    fn raw_replay_without_device_time_uses_placeholder() {
        let rec = Record::new(0x4000_0001, vec![0x01]);
        assert_eq!(
            render_raw_replay(&rec),
            "[--:----:--:-----] raw(4/0/0, len=1) 01"
        );
    }

    #[test]
    fn decoded_replay_uses_device_time_or_placeholder() {
        let with = render_decoded_replay(&line(), Some(device_time()));
        assert!(
            with.contains("[00:0059:00:16032] ???  PS1/RRC/site"),
            "{with}"
        );
        let without = render_decoded_replay(&line(), None);
        assert!(
            without.contains("[--:----:--:-----] ???  PS1/RRC/site"),
            "{without}"
        );
    }

    #[test]
    fn live_render_keeps_wall_clock_format() {
        let rec = Record::new(0x4000_0000, vec![]);
        let out = render_raw(&rec);
        // "[HH:MM:SS.mmm] raw(...)"
        assert_eq!(out.as_bytes()[0], b'[');
        assert_eq!(&out[13..15], "] ");
        assert_eq!(&out[3..4], ":");
        assert_eq!(&out[9..10], ".");
    }
}
