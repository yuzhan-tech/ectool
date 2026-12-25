//! Package classification, explicit selection, and validated transfer plans.

use super::binpkg::{BinpkgEntry, BinpkgResult};
use crate::flash::burn::{FlashStorage, ImageKind, ImageTarget};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryClass {
    Bootloader,
    Ap,
    Cp,
    Pkgflx,
    Metadata,
    Unsupported,
}

/// Classify metadata separately from supported and unsupported firmware.
pub fn entry_class(entry: &BinpkgEntry) -> EntryClass {
    let kind = entry.image_type.trim().to_ascii_uppercase();
    let name = entry.name.to_ascii_lowercase();
    match kind.as_str() {
        "BL" => EntryClass::Bootloader,
        "AP" => EntryClass::Ap,
        "CP" => EntryClass::Cp,
        "PKGFLX" => EntryClass::Pkgflx,
        "CFG" | "XPKGDCMN" | "XPKGDPRM" => EntryClass::Metadata,
        _ if [".json", ".ini", ".baseini"]
            .iter()
            .any(|suffix| name.ends_with(suffix)) =>
        {
            EntryClass::Metadata
        }
        _ => EntryClass::Unsupported,
    }
}

/// Supported firmware classes. `flash_size` is never a physical-capacity claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageSelection {
    pub bootloader: bool,
    pub ap: bool,
    pub cp: bool,
    pub pkgflx: bool,
}
impl PackageSelection {
    pub const fn all() -> Self {
        Self {
            bootloader: true,
            ap: true,
            cp: true,
            pkgflx: true,
        }
    }
    pub const fn is_empty(self) -> bool {
        !self.bootloader && !self.ap && !self.cp && !self.pkgflx
    }
    fn includes(self, class: EntryClass) -> bool {
        match class {
            EntryClass::Bootloader => self.bootloader,
            EntryClass::Ap => self.ap,
            EntryClass::Cp => self.cp,
            EntryClass::Pkgflx => self.pkgflx,
            _ => false,
        }
    }
}
impl Default for PackageSelection {
    fn default() -> Self {
        Self::all()
    }
}

/// Names are exact and case-sensitive; indices are stable, zero-based package
/// positions, including metadata. Names and indices form one union.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySelection {
    All,
    Classes(PackageSelection),
    Entries {
        names: Vec<String>,
        indices: Vec<usize>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct PlannedImage<'a> {
    pub index: usize,
    pub entry: &'a BinpkgEntry,
    pub target: ImageTarget<'a>,
}

fn cp_uses_ap_flash(product_name: &str) -> bool {
    let product = product_name.trim().to_ascii_uppercase();
    product.contains("EC7") || product.contains("YCOM_7")
}

/// Resolve protocol image kind and storage while retaining the entry's address
/// verbatim for every firmware class. No XIP conversion or zero-address override
/// is applied; the agent validates addresses. Metadata returns None; unsupported
/// firmware errs.
pub fn binpkg_entry_target<'a>(
    package: &BinpkgResult,
    entry: &'a BinpkgEntry,
) -> Result<Option<ImageTarget<'a>>> {
    let (image_type, storage) = match entry_class(entry) {
        EntryClass::Metadata => return Ok(None),
        EntryClass::Unsupported => bail!(
            "unsupported loadable entry {} (class {})",
            entry.name,
            entry.image_type
        ),
        EntryClass::Bootloader => (ImageKind::Bootloader, FlashStorage::ApFlash),
        EntryClass::Ap => (ImageKind::Ap, FlashStorage::ApFlash),
        EntryClass::Pkgflx => (ImageKind::FlexFile, FlashStorage::ApFlash),
        EntryClass::Cp if cp_uses_ap_flash(&package.product_name) => {
            (ImageKind::Cp, FlashStorage::ApFlash)
        }
        EntryClass::Cp => (ImageKind::Cp, FlashStorage::CpFlash),
    };
    Ok(Some(ImageTarget {
        image_type,
        storage,
        address: entry.addr,
        tag: &entry.name,
    }))
}

/// Index of the only entry with this exact, case-sensitive name.
pub(crate) fn unique_entry_index(package: &BinpkgResult, name: &str) -> Result<usize> {
    let matches: Vec<_> = package
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.name == name)
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [] => bail!("no package entry named {name:?}"),
        [index] => Ok(*index),
        _ => bail!("duplicate package name {name:?} at indices {matches:?}; use --entry-index"),
    }
}

/// Retained payload of an entry, checked against its declared size.
pub(crate) fn entry_payload(entry: &BinpkgEntry) -> Result<&[u8]> {
    let data = entry.data.as_deref().with_context(|| {
        format!(
            "selected package entry {} has no data; parse with data retained",
            entry.name
        )
    })?;
    if entry.image_size as usize != data.len() {
        bail!(
            "selected package entry {} declares {} bytes but contains {}",
            entry.name,
            entry.image_size,
            data.len()
        );
    }
    Ok(data)
}

/// Plan selected supported classes in package order.
pub fn plan_binpkg_images(
    package: &BinpkgResult,
    selection: PackageSelection,
) -> Result<Vec<PlannedImage<'_>>> {
    plan_selected_binpkg_images(package, &EntrySelection::Classes(selection))
}

/// Resolve all selections and validate selected data, sizes, target overflows,
/// and overlapping write ranges before device I/O. Default/all-class selection
/// fails on unsupported loadable entries; explicit selections can exclude them.
/// This validates the plan's internal consistency, not physical flash capacity.
pub fn plan_selected_binpkg_images<'a>(
    package: &'a BinpkgResult,
    selection: &EntrySelection,
) -> Result<Vec<PlannedImage<'a>>> {
    let mut indices = BTreeSet::new();
    match selection {
        EntrySelection::All => {
            for (index, entry) in package.entries.iter().enumerate() {
                if binpkg_entry_target(package, entry).with_context(|| format!("entry index {index}; use explicit selection to exclude unsupported entries"))?.is_some() { indices.insert(index); }
            }
        }
        EntrySelection::Classes(classes) => {
            if classes.is_empty() {
                bail!("package image selection must include BL, AP, CP, or PKGFLX");
            }
            for (index, entry) in package.entries.iter().enumerate() {
                if *classes == PackageSelection::all()
                    && entry_class(entry) == EntryClass::Unsupported
                {
                    bail!("unsupported loadable entry index {index}: {} ({}); select supported entries explicitly", entry.name, entry.image_type);
                }
                if classes.includes(entry_class(entry)) {
                    indices.insert(index);
                }
            }
        }
        EntrySelection::Entries {
            names,
            indices: selected,
        } => {
            for name in names {
                indices.insert(unique_entry_index(package, name)?);
            }
            indices.extend(selected);
        }
    }
    let mut planned: Vec<PlannedImage<'_>> = Vec::new();
    for index in indices {
        let entry = package
            .entries
            .get(index)
            .with_context(|| format!("entry index {index} is out of range"))?;
        let target = binpkg_entry_target(package, entry)?.with_context(|| {
            format!(
                "entry index {index} ({}) is metadata and cannot be flashed",
                entry.name
            )
        })?;
        let data = entry_payload(entry)?;
        if data.is_empty() {
            bail!("selected package entry {} is empty", entry.name);
        }
        if entry.flash_size != 0 && entry.image_size > entry.flash_size {
            bail!(
                "entry {} exceeds its declared allocation (not physical capacity)",
                entry.name
            );
        }
        let image_size = u32::try_from(data.len()).context("image is too large")?;
        let end = target
            .address
            .checked_add(image_size - 1)
            .with_context(|| {
                format!(
                    "selected package entry {} address range overflows",
                    entry.name
                )
            })?;
        for previous in &planned {
            let previous_end = previous.target.address + previous.entry.image_size - 1;
            if previous.target.storage == target.storage
                && target.address <= previous_end
                && previous.target.address <= end
            {
                bail!(
                    "selected entries {} and {} have overlapping target ranges",
                    previous.index,
                    index
                );
            }
        }
        planned.push(PlannedImage {
            index,
            entry,
            target,
        });
    }
    if planned.is_empty() {
        bail!("package contains no selected flashable BL/AP/CP/PKGFLX entries");
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::binpkg::{BinpkgEntry, UNKNOWN_PRODUCT};

    fn entry(image_type: &str, address: u32, size: usize) -> BinpkgEntry {
        BinpkgEntry {
            name: format!("{image_type}.bin"),
            addr: address,
            flash_size: size as u32,
            offset: 0,
            image_size: size as u32,
            hash: String::new(),
            image_type: image_type.to_string(),
            vt: 0,
            vtsize: 0,
            rsvd: 0,
            pdata: 0,
            data: Some(vec![0xA5; size]),
        }
    }

    fn package(product_name: &str, entries: Vec<BinpkgEntry>) -> BinpkgResult {
        BinpkgResult {
            product_name: product_name.to_string(),
            raw_header: vec![0; 0x34],
            entries,
        }
    }

    #[test]
    fn bootloader_targets_ap_flash_at_the_declared_address() {
        let package = package("EC718P", vec![entry("BL", 0x00AB_CDEF, 1)]);
        let plan = plan_binpkg_images(
            &package,
            PackageSelection {
                bootloader: true,
                ap: false,
                cp: false,
                pkgflx: false,
            },
        )
        .unwrap();

        assert_eq!(plan[0].target.image_type, ImageKind::Bootloader);
        assert_eq!(plan[0].target.storage, FlashStorage::ApFlash);
        assert_eq!(plan[0].target.address, package.entries[0].addr);
    }

    #[test]
    fn ap_preserves_high_and_low_addresses_without_conversion() {
        let package = package(
            "EC718P",
            vec![entry("AP", 0x0088_2000, 1), entry("AP", 0x0008_2000, 1)],
        );
        for entry in &package.entries {
            assert_eq!(
                binpkg_entry_target(&package, entry)
                    .unwrap()
                    .unwrap()
                    .address,
                entry.addr
            );
        }
    }

    #[test]
    fn ec7xx_cp_targets_ap_flash_at_package_address() {
        let package = package("YCOM_718PM", vec![entry("CP", 0x0089_0000, 1)]);
        let plan = plan_binpkg_images(
            &package,
            PackageSelection {
                bootloader: false,
                ap: false,
                cp: true,
                pkgflx: false,
            },
        )
        .unwrap();

        assert_eq!(plan[0].target.storage, FlashStorage::ApFlash);
        assert_eq!(plan[0].target.address, 0x0089_0000);
    }

    #[test]
    fn non_ec7xx_cp_keeps_the_declared_address_on_cp_flash() {
        let package = package(UNKNOWN_PRODUCT, vec![entry("CP", 0x0089_0000, 1)]);
        let plan = plan_binpkg_images(
            &package,
            PackageSelection {
                bootloader: false,
                ap: false,
                cp: true,
                pkgflx: false,
            },
        )
        .unwrap();

        assert_eq!(plan[0].target.storage, FlashStorage::CpFlash);
        assert_eq!(plan[0].target.address, package.entries[0].addr);
    }

    #[test]
    fn planner_preserves_order_and_skips_only_known_metadata() {
        let package = package(
            "EC718P",
            vec![
                entry("XPKGDCMN", 0, 1),
                entry("CP", 0x0089_0000, 1),
                entry("PKGFLX", 0x00a5_8000, 1),
                entry("AP", 0x0088_0000, 1),
                entry("BL", 0, 1),
            ],
        );
        let plan = plan_binpkg_images(&package, PackageSelection::all()).unwrap();

        assert_eq!(
            plan.iter()
                .map(|image| image.entry.image_type.as_str())
                .collect::<Vec<_>>(),
            ["CP", "PKGFLX", "AP", "BL"]
        );
    }

    #[test]
    fn empty_or_absent_selection_fails() {
        let package = package("EC718P", vec![entry("XPKGDCMN", 0, 1)]);
        let empty = PackageSelection {
            bootloader: false,
            ap: false,
            cp: false,
            pkgflx: false,
        };

        assert!(plan_binpkg_images(&package, empty)
            .unwrap_err()
            .to_string()
            .contains("must include"));
        assert!(plan_binpkg_images(&package, PackageSelection::all())
            .unwrap_err()
            .to_string()
            .contains("no selected"));
    }
    #[test]
    fn names_are_exact_duplicates_require_indices_and_unions_keep_package_order() {
        let mut package = package(
            "EC718P",
            vec![
                entry("AP", 0x880000, 2),
                entry("PKGFLX", 0xa58000, 3),
                entry("CP", 0x81e000, 2),
            ],
        );
        package.entries[0].name = "app".into();
        package.entries[1].name = "app".into();
        let named = |name: &str| EntrySelection::Entries {
            names: vec![name.into()],
            indices: vec![],
        };
        assert!(plan_selected_binpkg_images(&package, &named("app"))
            .unwrap_err()
            .to_string()
            .contains("--entry-index"));
        assert!(plan_selected_binpkg_images(&package, &named("APP")).is_err());
        let plan = plan_selected_binpkg_images(
            &package,
            &EntrySelection::Entries {
                names: vec!["CP.bin".into()],
                indices: vec![1, 0, 1],
            },
        )
        .unwrap();
        assert_eq!(
            plan.iter().map(|image| image.index).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(plan[1].target.image_type, ImageKind::FlexFile);
        assert_eq!(plan[1].target.address, 0xa58000);
    }

    #[test]
    fn metadata_and_unsupported_entries_cannot_be_explicitly_flashed() {
        let package = package(
            "EC718P",
            vec![
                entry("XPKGDCMN", 0, 1),
                entry("unknown", 1, 1),
                entry("AP", 0x880000, 2),
            ],
        );
        assert!(plan_selected_binpkg_images(&package, &EntrySelection::All)
            .unwrap_err()
            .to_string()
            .contains("entry index 1"));
        for index in [0, 1, 99] {
            assert!(plan_selected_binpkg_images(
                &package,
                &EntrySelection::Entries {
                    names: vec![],
                    indices: vec![index]
                }
            )
            .is_err());
        }
        assert_eq!(
            plan_selected_binpkg_images(
                &package,
                &EntrySelection::Entries {
                    names: vec![],
                    indices: vec![2]
                }
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn rejects_missing_data_invalid_sizes_overflow_and_overlapping_writes() {
        for mode in 0..5 {
            let mut package = package("EC718P", vec![entry("AP", 0x880000, 2)]);
            match mode {
                0 => package.entries[0].data = None,
                1 => package.entries[0].image_size = 3,
                2 => package.entries[0].flash_size = 1,
                3 => {
                    package.entries[0].addr = u32::MAX;
                    package.entries[0].image_type = "PKGFLX".into();
                    package.entries[0].data = Some(vec![0; 2]);
                    package.entries[0].image_size = 2;
                    package.entries[0].flash_size = 2;
                }
                _ => package.entries.push(entry("PKGFLX", 0x880001, 2)),
            }
            assert!(
                plan_selected_binpkg_images(&package, &EntrySelection::All).is_err(),
                "mode {mode}"
            );
        }
    }
    #[test]
    fn firmware_class_is_authoritative_over_a_misleading_filename() {
        let mut entry = entry("AP", 0x880000, 1);
        entry.name = "firmware.json".into();
        assert_eq!(entry_class(&entry), EntryClass::Ap);
        entry.image_type = "CFG".into();
        assert_eq!(entry_class(&entry), EntryClass::Metadata);
        entry.image_type = "VENDOR_CONFIG".into();
        assert_eq!(entry_class(&entry), EntryClass::Metadata);
        entry.name = "unknown.bin".into();
        assert_eq!(entry_class(&entry), EntryClass::Unsupported);
    }
    #[test]
    fn every_package_class_preserves_addresses_across_product_storage_rules() {
        for product in ["EC718P", "YCOM_718PM", UNKNOWN_PRODUCT] {
            for class in ["BL", "AP", "CP", "PKGFLX"] {
                for address in [0, 0x1234, 0x7fffff, 0x800000, 0xa58000, u32::MAX] {
                    let package = package(product, vec![entry(class, address, 1)]);
                    let plan = plan_binpkg_images(&package, PackageSelection::all()).unwrap();
                    assert_eq!(plan[0].target.address, address, "{product}/{class}");
                }
            }
        }
    }
}
