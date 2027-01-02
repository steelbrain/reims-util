//! VMware's disk descriptor for a raw image (`createType="monolithicFlat"`): a few lines of text
//! that name the image as the disk's one extent, so VMware Workstation attaches a raw image as it
//! is, with nothing converted or copied.

use anyhow::{Context, Result, ensure};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where the raw image of a disk written as `<name>.vmdk` goes: `<name>-flat.vmdk` beside it, as
/// VMware names a flat disk's extent.
pub fn flat_path(descriptor: &Path) -> PathBuf {
    let stem = descriptor.file_stem().unwrap_or_default().to_string_lossy();
    descriptor.with_file_name(format!("{stem}-flat.vmdk"))
}

/// The descriptor of a disk of `size` bytes that `extent`, a file in the descriptor's folder,
/// holds whole. `cid` is the content ID, which a snapshot's delta disk records as its parent's.
pub fn descriptor(extent: &str, size: u64, cid: u32) -> Result<String> {
    ensure!(
        size > 0 && size.is_multiple_of(512),
        "a disk of {size} bytes is not whole sectors"
    );
    ensure!(
        !extent.is_empty() && !extent.contains(['"', '\n', '\r', '/', '\\']),
        "a descriptor cannot name the file {extent:?}"
    );
    let sectors = size / 512;
    // The geometry VMware gives a disk on an LSI Logic adapter; macOS reads none of it.
    let cylinders = (sectors / (255 * 63)).clamp(1, 65535);
    Ok(format!(
        "# Disk DescriptorFile\n\
         version=1\n\
         encoding=\"UTF-8\"\n\
         CID={cid:08x}\n\
         parentCID=ffffffff\n\
         createType=\"monolithicFlat\"\n\
         \n\
         # Extent description\n\
         RW {sectors} FLAT \"{extent}\" 0\n\
         \n\
         # The Disk Data Base\n\
         #DDB\n\
         \n\
         ddb.adapterType = \"lsilogic\"\n\
         ddb.geometry.cylinders = \"{cylinders}\"\n\
         ddb.geometry.heads = \"255\"\n\
         ddb.geometry.sectors = \"63\"\n\
         ddb.virtualHWVersion = \"4\"\n"
    ))
}

/// The sectors a descriptor gives the image `extent`, where that is the disk's one extent.
fn sectors_of(descriptor: &str, extent: &str) -> Option<u64> {
    let mut extents = descriptor.lines().filter(|l| {
        ["RW ", "RDONLY ", "NOACCESS "]
            .iter()
            .any(|a| l.starts_with(a))
    });
    let (line, None) = (extents.next()?, extents.next()) else {
        return None;
    };
    let (_, rest) = line.split_once(' ')?;
    let (sectors, what) = rest.split_once(' ')?;
    (what.trim_end() == format!("FLAT \"{extent}\" 0"))
        .then(|| sectors.parse().ok())
        .flatten()
}

/// The sectors the file at `path` gives `image`, where it is a descriptor of it, or None where
/// there is no file. Any other file is refused: a descriptor's name beside an installer image is
/// reims-util's choice, and the person may keep a disk there, such as the image converted with
/// another tool.
pub fn described(path: &Path, image: &Path) -> Result<Option<u64>> {
    let mut head = Vec::new();
    match std::fs::File::open(path) {
        Ok(f) => f.take(64 << 10).read_to_end(&mut head),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => Err(e),
    }
    .with_context(|| format!("read {}", path.display()))?;
    let extent = image.file_name().and_then(|n| n.to_str());
    let sectors = String::from_utf8(head)
        .ok()
        .zip(extent)
        .and_then(|(text, extent)| sectors_of(&text, extent))
        .with_context(|| {
            format!(
                "{} is there already and is no descriptor of {}: move it away, or make the image \
                 in another folder",
                path.display(),
                image.display()
            )
        })?;
    Ok(Some(sectors))
}

/// Writes at `path` a descriptor of the installer image `image`, of `size` bytes, unless one is
/// there: the image a run finds whole is left as it is, and so is its descriptor, whose content
/// ID a snapshot of the VM names. A file that is no descriptor of the image is refused
/// ([`described`]).
pub fn describe_installer(path: &Path, image: &Path, size: u64) -> Result<()> {
    if described(path, image)? == Some(size / 512) {
        return Ok(());
    }
    write_descriptor(path, image, size)
}

/// Writes at `path`, through a `.part` file renamed over it, a descriptor of `image`, a raw image
/// of `size` bytes in the same folder.
pub fn write_descriptor(path: &Path, image: &Path, size: u64) -> Result<()> {
    let extent = image
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} has no name a descriptor can hold", image.display()))?;
    let folder = |p: &Path| {
        p.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
            .ok()
    };
    ensure!(
        folder(path).is_some() && folder(path) == folder(image),
        "{} is not in {}'s folder",
        image.display(),
        path.display()
    );
    // Any but the two values that mean "none".
    let cid = getrandom::u32().map_err(|e| anyhow::anyhow!("random: {e}"))? % 0xffff_fffe;
    let text = descriptor(extent, size, cid)?;
    let part = crate::http::part_path(path);
    std::fs::write(&part, text).with_context(|| format!("write {}", part.display()))?;
    std::fs::rename(&part, path).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_a_flat_image() {
        let d = descriptor("OpenCore-flat.vmdk", 128 << 20, 0x1234abcd).unwrap();
        assert!(d.starts_with("# Disk DescriptorFile\nversion=1\n"));
        assert!(d.contains("\nCID=1234abcd\nparentCID=ffffffff\n"));
        assert!(d.contains("\ncreateType=\"monolithicFlat\"\n"));
        assert!(d.contains("\nRW 262144 FLAT \"OpenCore-flat.vmdk\" 0\n"));
        assert!(d.contains("\nddb.geometry.cylinders = \"16\"\n"));
        assert!(descriptor("a.img", 1000, 1).is_err());
        assert!(descriptor("a\".img", 512, 1).is_err());
        assert!(descriptor("../a.img", 512, 1).is_err());
    }

    #[test]
    fn names_the_flat_file_beside_the_descriptor() {
        assert_eq!(
            flat_path(Path::new("vms/mac/OpenCore.vmdk")),
            Path::new("vms/mac/OpenCore-flat.vmdk")
        );
    }

    #[test]
    fn writes_a_descriptor_only_for_an_image_beside_it() {
        let dir = std::env::temp_dir().join(format!("reims-util-vmdk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let image = dir.join("installer.img");
        std::fs::write(&image, vec![0u8; 4096]).unwrap();
        let path = dir.join("installer.vmdk");
        write_descriptor(&path, &image, 4096).unwrap();
        let d = std::fs::read_to_string(&path).unwrap();
        assert!(d.contains("\nRW 8 FLAT \"installer.img\" 0\n"), "{d}");
        assert!(!d.contains("\nCID=ffffffff") && !d.contains("\nCID=fffffffe"));
        assert!(write_descriptor(&dir.join("other/installer.vmdk"), &image, 4096).is_err());
        assert!(!dir.join("installer.vmdk.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The descriptor's name beside an installer image is reims-util's choice, so what is there
    /// stays: a disk of the person's own, and the descriptor an earlier run wrote, whose content
    /// ID a VM's snapshot names.
    #[test]
    fn keeps_what_an_installers_descriptor_would_replace() {
        let dir = std::env::temp_dir().join(format!("reims-util-vmdk-k-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("installer.img");
        let path = dir.join("installer.vmdk");
        // The image converted to VMware's own format, and a descriptor of its parts.
        let parts = descriptor("installer-f001.vmdk", 4096, 1).unwrap();
        for other in [b"KDMV\x01\0\0\0\xff".as_slice(), parts.as_bytes()] {
            std::fs::write(&path, other).unwrap();
            let e = describe_installer(&path, &image, 4096).unwrap_err();
            assert!(e.to_string().contains("no descriptor of"), "{e}");
            assert_eq!(std::fs::read(&path).unwrap(), other);
        }
        std::fs::remove_file(&path).unwrap();
        describe_installer(&path, &image, 4096).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        describe_installer(&path, &image, 4096).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        // An image of another size gets a new one.
        describe_installer(&path, &image, 8192).unwrap();
        assert_eq!(described(&path, &image).unwrap(), Some(16));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
