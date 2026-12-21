use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

pub const UNKNOWN_PRODUCT: &str = "unknown";

/// A single entry parsed from a binpkg file.
#[derive(Debug, Clone)]
pub struct BinpkgEntry {
    pub name: String,
    pub addr: u32,
    /// Entry-declared allocation, never proof of total physical flash capacity.
    pub flash_size: u32,
    pub offset: u32,
    pub image_size: u32,
    pub hash: String,
    pub image_type: String,
    pub vt: u16,
    pub vtsize: u16,
    pub rsvd: u32,
    pub pdata: u32,
    pub data: Option<Vec<u8>>,
}

/// Result of parsing a binpkg file.
#[derive(Debug)]
pub struct BinpkgResult {
    pub product_name: String,
    /// Raw header before the first entry (serializer refreshes its entry count).
    pub raw_header: Vec<u8>,
    /// Entries in order as they appear in the binpkg.
    pub entries: Vec<BinpkgEntry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BundledFlashConfig {
    pub agent_baud: Option<u32>,
    pub pullup_qspi: Option<bool>,
    pub dribble_download: Option<bool>,
}

impl BinpkgResult {
    /// Find an entry by name.
    pub fn find_entry(&self, name: &str) -> Option<&BinpkgEntry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// Find a mutable entry by name.
    pub fn find_entry_mut(&mut self, name: &str) -> Option<&mut BinpkgEntry> {
        self.entries.iter_mut().find(|e| e.name == name)
    }

    /// Parse the transport-specific base INI embedded in the package.
    ///
    /// Missing files and keys use caller-owned documented defaults. Recognized
    /// keys with malformed values are rejected rather than silently changing a
    /// low-level boot control.
    pub fn flash_config(&self, transport: &str) -> Result<BundledFlashConfig> {
        let suffix = format!("_{transport}.baseini");
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.name.to_ascii_lowercase().ends_with(&suffix))
        else {
            return Ok(BundledFlashConfig::default());
        };
        let Some(data) = entry.data.as_deref() else {
            return Ok(BundledFlashConfig::default());
        };
        parse_flash_config(data)
            .with_context(|| format!("invalid bundled configuration {}", entry.name))
    }
}

fn parse_flash_config(data: &[u8]) -> Result<BundledFlashConfig> {
    let text = String::from_utf8_lossy(data);
    let mut config = BundledFlashConfig::default();

    for (line_index, line) in text.lines().enumerate() {
        let line = line.split([';', '#']).next().unwrap_or_default().trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("agbaud") {
            let baud = value.parse::<u32>().with_context(|| {
                format!(
                    "line {}: agbaud must be an unsigned integer",
                    line_index + 1
                )
            })?;
            if baud == 0 {
                bail!("line {}: agbaud must be greater than zero", line_index + 1);
            }
            config.agent_baud = Some(baud);
        } else if key.eq_ignore_ascii_case("pullup_qspi") {
            config.pullup_qspi = Some(parse_bool_control(key, value, line_index + 1)?);
        } else if key.eq_ignore_ascii_case("dribble_dld_en") {
            config.dribble_download = Some(parse_bool_control(key, value, line_index + 1)?);
        }
    }

    Ok(config)
}

fn parse_bool_control(key: &str, value: &str, line: usize) -> Result<bool> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => bail!("line {line}: {key} must be 0 or 1, got {value:?}"),
    }
}

// Supported fcelf extended-header layouts: the 52-byte base header with
// zero or known 140-byte attributes, followed by interleaved metadata/payloads.
const BASE_HEADER_SIZE: usize = 0x34;
const ATTRIBUTE_SIZE: usize = 140;
const ENTRY_META_SIZE: usize = 364;

fn word(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn text_field<'a>(data: &'a [u8], label: &str) -> Result<&'a str> {
    let end = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len());
    if data[end..].iter().any(|byte| *byte != 0) {
        bail!("{label} has nonzero bytes after its terminator");
    }
    let value =
        std::str::from_utf8(&data[..end]).with_context(|| format!("{label} is not UTF-8"))?;
    if value.chars().any(char::is_control) {
        bail!("{label} contains control characters");
    }
    Ok(value)
}

fn parse_header(data: &[u8]) -> Result<(usize, usize, String)> {
    if data.len() < BASE_HEADER_SIZE {
        bail!("truncated binpkg header");
    }
    if &data[..8] != b"111\0\0\0\0\0" || &data[8..12] != b"bpkg" {
        bail!("unsupported binpkg header (expected fcelf 111/bpkg)");
    }
    if &data[20..28] != b"SHA256\0\0" {
        bail!("unsupported binpkg payload hash algorithm");
    }
    if data[32..BASE_HEADER_SIZE].iter().any(|byte| *byte != 0) {
        bail!("unsupported reserved binpkg header fields");
    }
    let attributes = u16::from_le_bytes(data[28..30].try_into().unwrap()) as usize;
    let extension_size = u16::from_le_bytes(data[30..32].try_into().unwrap()) as usize;
    if extension_size != attributes * ATTRIBUTE_SIZE {
        bail!("invalid header attribute count/size");
    }
    let entries_start = BASE_HEADER_SIZE + extension_size;
    if data.len() < entries_start {
        bail!("truncated binpkg header attributes");
    }
    let mut product = UNKNOWN_PRODUCT.to_string();
    let mut seen = std::collections::HashSet::new();
    for attribute in data[BASE_HEADER_SIZE..entries_start].chunks(ATTRIBUTE_SIZE) {
        let kind = word(attribute, 0);
        let name = text_field(&attribute[4..68], "header attribute name")?;
        if !seen.insert(kind) {
            bail!("duplicate header attribute {name}");
        }
        match (kind, name) {
            (1, "pkgmode") | (4, "banoldtool") => {
                if word(attribute, 68) > 1 || attribute[72..].iter().any(|byte| *byte != 0) {
                    bail!("unsupported {name} header attribute value");
                }
                if kind == 1 && word(attribute, 68) != 1 {
                    bail!("unsupported pkgmode (expected 1)");
                }
            }
            (2, "productname") => {
                let value = text_field(&attribute[68..], "product name")?;
                if !value.trim().is_empty() {
                    product = value.to_string();
                }
            }
            _ => bail!("unsupported header attribute {kind}/{name}"),
        }
    }
    if attributes != 0 && !seen.contains(&1) {
        bail!("extended header is missing pkgmode");
    }
    let count = word(data, 16) as usize;
    if count > (data.len() - entries_start) / ENTRY_META_SIZE {
        bail!("declared entry count exceeds package bounds");
    }
    Ok((entries_start, count, product))
}

/// Parse and validate a supported fcelf package independently of its suffix.
///
/// Recognizes 111/bpkg SHA256 headers, including the 52-byte layout and known
/// pkgmode=1 attributes. Checks declared counts, record offsets, bounds, UTF-8
/// fields, and every payload hash even when `keep_data` is false. Unknown
/// extensions and all trailing bytes/padding are rejected. Payload hashes
/// detect corruption; they do not authenticate the package or establish chip
/// compatibility, target mappings, or physical flash capacity.
pub fn parse_binpkg(fdata: &[u8], keep_data: bool) -> Result<BinpkgResult> {
    let (entries_start, count, product_name) = parse_header(fdata)?;
    let raw_header = fdata[..entries_start].to_vec();
    let mut entries = Vec::with_capacity(count);
    let mut cursor = entries_start;
    for index in 0..count {
        let meta_end = cursor
            .checked_add(ENTRY_META_SIZE)
            .context("entry metadata offset overflow")?;
        let meta = fdata
            .get(cursor..meta_end)
            .with_context(|| format!("truncated entry {index} metadata"))?;
        let name = text_field(&meta[..64], "entry name")?.to_string();
        if name.is_empty() {
            bail!("entry {index} has an empty name");
        }
        let addr = word(meta, 64);
        let flash_size = word(meta, 68);
        let offset = word(meta, 72);
        let image_size = word(meta, 76);
        if offset as usize != cursor {
            bail!("entry {index} ({name}) offset does not match its record position");
        }
        let hash = text_field(&meta[80..336], "payload hash")?.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("entry {index} ({name}) has an invalid SHA256 payload hash");
        }
        let image_type = text_field(&meta[336..352], "entry class")?.to_string();
        if image_type.is_empty() {
            bail!("entry {index} ({name}) has an empty class");
        }
        let vt = u16::from_le_bytes(meta[352..354].try_into().unwrap());
        let vtsize = u16::from_le_bytes(meta[354..356].try_into().unwrap());
        let rsvd = word(meta, 356);
        let pdata = word(meta, 360);
        if vt != 0 || vtsize != 0 || rsvd != 0 || pdata != 0 {
            bail!("entry {index} ({name}) has unsupported record extensions/reserved fields");
        }
        let data_end = meta_end
            .checked_add(image_size as usize)
            .context("payload size overflow")?;
        let payload = fdata.get(meta_end..data_end).with_context(|| {
            format!("entry {index} ({name}) extends past the end of the package")
        })?;
        if hex::encode(Sha256::digest(payload)) != hash {
            bail!("entry {index} ({name}) payload hash mismatch");
        }
        entries.push(BinpkgEntry {
            name,
            addr,
            flash_size,
            offset,
            image_size,
            hash,
            image_type,
            vt,
            vtsize,
            rsvd,
            pdata,
            data: keep_data.then(|| payload.to_vec()),
        });
        cursor = data_end;
    }
    if cursor != fdata.len() {
        bail!("unexpected trailing bytes/padding after {count} entries");
    }
    Ok(BinpkgResult {
        product_name,
        raw_header,
        entries,
    })
}

/// Serialize a BinpkgResult back to binary format.
pub fn serialize_binpkg(result: &BinpkgResult) -> Vec<u8> {
    let mut out = result.raw_header.clone();
    if out.len() >= BASE_HEADER_SIZE {
        out[16..20].copy_from_slice(&(result.entries.len() as u32).to_le_bytes());
    }

    for entry in &result.entries {
        let record_offset = out.len() as u32;
        // 64-byte name
        let mut name_buf = [0u8; 64];
        let name_bytes = entry.name.as_bytes();
        let copy_len = name_bytes.len().min(63);
        name_buf[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        out.extend_from_slice(&name_buf);

        out.extend_from_slice(&entry.addr.to_le_bytes());
        out.extend_from_slice(&entry.flash_size.to_le_bytes());
        out.extend_from_slice(&record_offset.to_le_bytes());
        out.extend_from_slice(&entry.image_size.to_le_bytes());

        // 256-byte hash
        let mut hash_buf = [0u8; 256];
        let hash_bytes = entry.hash.as_bytes();
        let copy_len = hash_bytes.len().min(255);
        hash_buf[..copy_len].copy_from_slice(&hash_bytes[..copy_len]);
        out.extend_from_slice(&hash_buf);

        // 16-byte image_type
        let mut type_buf = [0u8; 16];
        let type_bytes = entry.image_type.as_bytes();
        let copy_len = type_bytes.len().min(15);
        type_buf[..copy_len].copy_from_slice(&type_bytes[..copy_len]);
        out.extend_from_slice(&type_buf);

        out.extend_from_slice(&entry.vt.to_le_bytes());
        out.extend_from_slice(&entry.vtsize.to_le_bytes());
        out.extend_from_slice(&entry.rsvd.to_le_bytes());
        out.extend_from_slice(&entry.pdata.to_le_bytes());

        // Image data
        if let Some(ref data) = entry.data {
            out.extend_from_slice(data);
        }
    }

    out
}

/// Recalculate the SHA256 hash for an entry's data.
pub fn rehash_entry(entry: &mut BinpkgEntry) {
    if let Some(ref data) = entry.data {
        entry.hash = hex::encode(Sha256::digest(data));
        entry.image_size = data.len() as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_binpkg, serialize_binpkg, BinpkgEntry, BinpkgResult, BundledFlashConfig};
    use sha2::Digest;

    fn test_header() -> Vec<u8> {
        let mut header = vec![0; 52];
        header[..8].copy_from_slice(b"111\0\0\0\0\0");
        header[8..12].copy_from_slice(b"bpkg");
        header[20..28].copy_from_slice(b"SHA256\0\0");
        header
    }

    fn encoded() -> Vec<u8> {
        serialize_binpkg(&BinpkgResult {
            product_name: "test".into(),
            raw_header: test_header(),
            entries: vec![entry("app", "AP", b"payload")],
        })
    }

    #[test]
    fn parses_transport_config_case_insensitively() {
        let package = BinpkgResult {
            product_name: "test".to_string(),
            raw_header: test_header(),
            entries: vec![entry(
                "board_UsB.BaSeInI",
                "CFG",
                b"[config]\nAgBaud = 460800 ; comment\n[control]\nPULLUP_QSPI=1\nDribble_Dld_En=0 # safe\n",
            )],
        };
        assert_eq!(
            package.flash_config("usb").unwrap(),
            BundledFlashConfig {
                agent_baud: Some(460800),
                pullup_qspi: Some(true),
                dribble_download: Some(false),
            }
        );
    }

    #[test]
    fn parses_pkgmode_product_name() {
        let mut package = test_header();
        package[28..30].copy_from_slice(&1u16.to_le_bytes());
        package[30..32].copy_from_slice(&140u16.to_le_bytes());
        package.resize(192, 0);
        package[52..56].copy_from_slice(&1u32.to_le_bytes());
        package[56..63].copy_from_slice(b"pkgmode");
        package[120..124].copy_from_slice(&1u32.to_le_bytes());
        package[28..30].copy_from_slice(&2u16.to_le_bytes());
        package[30..32].copy_from_slice(&280u16.to_le_bytes());
        package.resize(332, 0);
        package[192..196].copy_from_slice(&2u32.to_le_bytes());
        package[196..207].copy_from_slice(b"productname");
        package[260..270].copy_from_slice(b"YCOM_718PM");

        let parsed = parse_binpkg(&package, false).unwrap();

        assert_eq!(parsed.product_name, "YCOM_718PM");
        assert!(parsed.entries.is_empty());
    }

    #[test]
    fn self_contained_package_selects_usb_and_uart_configs() {
        let package = BinpkgResult {
            product_name: "fixture".to_string(),
            raw_header: test_header(),
            entries: vec![
                entry(
                    "board_usb.baseini",
                    "CFG",
                    b"agbaud=3000000\npullup_qspi=1\ndribble_dld_en=0\n",
                ),
                entry(
                    "board_uart.baseini",
                    "CFG",
                    b"agbaud=921600\npullup_qspi=0\ndribble_dld_en=1\n",
                ),
                entry("ap.bin", "AP", &[1, 2, 3, 4]),
            ],
        };
        let encoded = serialize_binpkg(&package);
        let parsed = parse_binpkg(&encoded, true).unwrap();

        assert_eq!(
            parsed.flash_config("usb").unwrap(),
            BundledFlashConfig {
                agent_baud: Some(3_000_000),
                pullup_qspi: Some(true),
                dribble_download: Some(false),
            }
        );
        assert_eq!(
            parsed.flash_config("uart").unwrap(),
            BundledFlashConfig {
                agent_baud: Some(921_600),
                pullup_qspi: Some(false),
                dribble_download: Some(true),
            }
        );
        let ap = parsed.find_entry("ap.bin").unwrap();
        assert_eq!(ap.image_type, "AP");
        assert_eq!(ap.image_size, 4);
        assert_eq!(ap.data.as_deref(), Some(&[1, 2, 3, 4][..]));
    }

    #[test]
    fn missing_optional_config_uses_defaults() {
        let package = BinpkgResult {
            product_name: "fixture".to_string(),
            raw_header: test_header(),
            entries: vec![entry("ap.bin", "AP", &[1])],
        };
        assert_eq!(
            package.flash_config("uart").unwrap(),
            BundledFlashConfig::default()
        );
    }

    #[test]
    fn malformed_recognized_config_values_are_rejected() {
        let package = BinpkgResult {
            product_name: "fixture".to_string(),
            raw_header: test_header(),
            entries: vec![entry(
                "board_uart.baseini",
                "CFG",
                b"dribble_dld_en=maybe\n",
            )],
        };
        let error = package.flash_config("uart").unwrap_err().to_string();
        assert!(error.contains("invalid bundled configuration"));
    }

    fn entry(name: &str, image_type: &str, data: &[u8]) -> BinpkgEntry {
        BinpkgEntry {
            name: name.to_string(),
            addr: 0x0080_0000,
            flash_size: data.len() as u32,
            offset: 0,
            image_size: data.len() as u32,
            hash: hex::encode(sha2::Sha256::digest(data)),
            image_type: image_type.to_string(),
            vt: 0,
            vtsize: 0,
            rsvd: 0,
            pdata: 0,
            data: Some(data.to_vec()),
        }
    }
    #[test]
    fn validates_payload_hash_without_retaining_data() {
        let mut bytes = encoded();
        assert!(parse_binpkg(&bytes, false).unwrap().entries[0]
            .data
            .is_none());
        *bytes.last_mut().unwrap() ^= 1;
        assert!(parse_binpkg(&bytes, false)
            .unwrap_err()
            .to_string()
            .contains("hash mismatch"));
    }

    #[test]
    fn rejects_unknown_headers_counts_offsets_extensions_and_trailing_data() {
        for (offset, value) in [
            (0, 0),
            (8, 0),
            (20, 0),
            (16, 2),
            (52 + 72, 0),
            (52 + 352, 1),
        ] {
            let mut bytes = encoded();
            bytes[offset] = value;
            assert!(
                parse_binpkg(&bytes, true).is_err(),
                "accepted mutation at {offset}"
            );
        }
        for suffix in [vec![0], vec![0xff; 364]] {
            let mut bytes = encoded();
            bytes.extend(suffix);
            assert!(parse_binpkg(&bytes, true)
                .unwrap_err()
                .to_string()
                .contains("trailing"));
        }
    }

    #[test]
    fn truncated_and_malformed_packages_never_parse() {
        let bytes = encoded();
        for end in 0..bytes.len() {
            assert!(
                parse_binpkg(&bytes[..end], true).is_err(),
                "accepted truncated length {end}"
            );
        }
        let mut bytes = bytes.clone();
        bytes[52 + 76..52 + 80].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_binpkg(&bytes, true).is_err());
        let mut bytes = encoded();
        bytes[52] = 0xff;
        assert!(parse_binpkg(&bytes, true).is_err());
    }

    #[test]
    fn serializer_refreshes_count_and_record_offsets() {
        let bytes = encoded();
        let parsed = parse_binpkg(&bytes, true).unwrap();
        assert_eq!(parsed.entries[0].offset, 52);
        assert_eq!(serialize_binpkg(&parsed), bytes);
    }
    #[test]
    fn rejects_unverified_attributes_and_inconsistent_extension_sizes() {
        let mut valid = test_header();
        valid[28..30].copy_from_slice(&1u16.to_le_bytes());
        valid[30..32].copy_from_slice(&140u16.to_le_bytes());
        valid.resize(192, 0);
        valid[52..56].copy_from_slice(&1u32.to_le_bytes());
        valid[56..63].copy_from_slice(b"pkgmode");
        valid[120..124].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse_binpkg(&valid, false).is_ok());
        for (offset, value) in [(28, 2), (30, 139), (52, 99), (56, b'x'), (120, 2), (124, 1)] {
            let mut bytes = valid.clone();
            bytes[offset] = value;
            assert!(
                parse_binpkg(&bytes, false).is_err(),
                "attribute mutation {offset}"
            );
        }
        valid[28..30].copy_from_slice(&2u16.to_le_bytes());
        valid[30..32].copy_from_slice(&280u16.to_le_bytes());
        valid.extend_from_within(52..192);
        assert!(parse_binpkg(&valid, false)
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
    }
}
