//! Embeds the program icon in the Windows executable.
//!
//! The linker reads compiled `.res` files itself, so the icon needs no resource compiler.

use std::path::{Path, PathBuf};
use std::{env, fs, io};

const ICON: &str = "assets/fyrun.ico";
/// `fyrun-host` loads the window icon by this ID.
const ICON_GROUP_ID: u16 = 1;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const ICON_DIR_LEN: usize = 6;
const ICON_ENTRY_LEN: usize = 16;

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    let target = |name: &str| env::var(name).unwrap_or_default();
    // GNU ld reads no `.res` file, so a windows-gnu build goes without the icon.
    let linker_reads_res =
        target("CARGO_CFG_TARGET_ENV") == "msvc" || target("CARGO_CFG_TARGET_ABI") == "llvm";
    if target("CARGO_CFG_TARGET_OS") != "windows" || !linker_reads_res {
        return Ok(());
    }
    let dir = |name: &str| env::var_os(name).map(PathBuf::from).ok_or_else(invalid);
    let icon = fs::read(dir("CARGO_MANIFEST_DIR")?.join(ICON))?;
    let out = dir("OUT_DIR")?.join("fyrun.res");
    write_resources(&icon, &out)?;
    println!("cargo:rustc-link-arg-bins={}", out.display());
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid icon or build environment",
    )
}

/// Splits an `.ico` file into one resource per image and the group that lists them.
fn write_resources(icon: &[u8], out: &Path) -> io::Result<()> {
    let count = icon.get(4..6).ok_or_else(invalid)?;
    let count = u16::from_le_bytes([count[0], count[1]]);
    let mut group = icon[..ICON_DIR_LEN].to_vec();
    let mut res = Vec::new();
    push_resource(&mut res, 0, 0, 0, &[]); // every .res file opens with an empty entry
    for id in 1..=count {
        let at = ICON_DIR_LEN + usize::from(id - 1) * ICON_ENTRY_LEN;
        let entry = icon.get(at..at + ICON_ENTRY_LEN).ok_or_else(invalid)?;
        let field = |i: usize| {
            u32::from_le_bytes([entry[i], entry[i + 1], entry[i + 2], entry[i + 3]]) as usize
        };
        let (len, offset) = (field(8), field(12));
        let image = icon.get(offset..offset + len).ok_or_else(invalid)?;
        push_resource(&mut res, RT_ICON, id, 0x1010, image);
        // The group entry is the file's, with the image's ID in place of its offset.
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_resource(&mut res, RT_GROUP_ICON, ICON_GROUP_ID, 0x1030, &group);
    fs::write(out, res)
}

fn push_resource(res: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32_u32.to_le_bytes()); // header length
    for ordinal in [kind, id] {
        res.extend_from_slice(&0xffff_u16.to_le_bytes());
        res.extend_from_slice(&ordinal.to_le_bytes());
    }
    res.extend_from_slice(&0_u32.to_le_bytes()); // data version
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&0_u16.to_le_bytes()); // language neutral
    res.extend_from_slice(&[0; 8]); // version and characteristics
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}
