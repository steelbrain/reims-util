//! The OpenCore boot image: a 128 MiB GPT disk whose EFI system partition holds a pinned
//! OpenCore release, the drivers and ACPI table a VM needs, the picker's icons and the boot chime
//! from a pinned commit of OcBinaryData, the kexts given with `--add-kext` (added.rs), and a
//! `config.plist` made for a q35 VM (config.rs) with an SMBIOS identity of its own (smbios.rs),
//! and any folders given with `--add-dir`. OVMF goes beside it (ovmf.rs), where reims-ctl looks
//! for it.

pub mod acpi;
pub mod added;
pub mod config;
pub mod smbios;

use crate::cache::{self, Pinned};
use crate::image::{self, Data, Format};
use crate::progress::{self, Reporter};
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const VERSION: &str = "1.0.8";

const RELEASE: Pinned = Pinned {
    name: "OpenCore-1.0.8-RELEASE.zip",
    urls: &[
        "https://github.com/acidanthera/OpenCorePkg/releases/download/1.0.8/OpenCore-1.0.8-RELEASE.zip",
    ],
    sha256: "2011e8b7216ecb2645d97ea710df965947edd406846e92050b9bc4190be6d27b",
    what: "OpenCore 1.0.8",
};

/// OcBinaryData, which has no releases: GitHub's archive of a commit.
const RESOURCES: Pinned = Pinned {
    name: "OcBinaryData-32500d5e3313f11cad00351ba1c6f9a4aa6cb0f7.zip",
    urls: &[
        "https://github.com/acidanthera/OcBinaryData/archive/32500d5e3313f11cad00351ba1c6f9a4aa6cb0f7.zip",
    ],
    sha256: "1ced15b42352a3a6c1b76ca95951f337fa79899acfb4ed80f329191716623741",
    what: "OpenCore's picker icons and boot chime",
};

/// The archive's folder that `EFI/OC/Resources` takes from.
const RESOURCES_ROOT: &str = "OcBinaryData-32500d5e3313f11cad00351ba1c6f9a4aa6cb0f7/Resources/";

/// The boot chime, the image's only sound.
const CHIME: &str = "Audio/OCEFIAudio_VoiceOver_Boot.mp3";

/// The image's size: room for OpenCore (about 2 MiB of it here) and for what a person may add.
const DISK_SIZE: u64 = 128 << 20;

#[derive(Clone, Debug)]
pub struct Options {
    pub output: PathBuf,
    pub config: config::Options,
    /// Kexts to load, in this order.
    pub add_kexts: Vec<added::Spec>,
    /// Folders copied onto the volume.
    pub add_dirs: Vec<AddDir>,
    /// Where OVMF's files go, or None to write none.
    pub ovmf_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Outputs {
    pub image: PathBuf,
    pub format: Format,
    pub opencore: &'static str,
    pub smbios: smbios::Smbios,
    /// The kexts the image carries, by their bundle names, in the order they load.
    pub kexts: Vec<String>,
    pub ovmf: Option<crate::ovmf::Outputs>,
}

pub fn build(o: &Options, r: &dyn Reporter) -> Result<Outputs> {
    // Read first, so a kext or a folder that can't go in fails before anything is downloaded.
    let added = o
        .add_kexts
        .iter()
        .map(added::read)
        .collect::<Result<Vec<_>>>()?;
    added::check(&added)?;
    let mut folders = Vec::new();
    for d in &o.add_dirs {
        folders.extend(dir_files(d)?);
    }
    let zip_path = cache::fetch(&RELEASE, r)?;
    progress::check(r)?;
    let resources_path = cache::fetch(&RESOURCES, r)?;
    progress::check(r)?;
    r.step(&format!("Building the OpenCore {VERSION} image"));
    let mut files = files(&zip_path, &o.config, &added)?;
    files.extend(resources(&resources_path, o.config.graphical_picker)?);
    let mut kext_names = Vec::new();
    for k in added {
        for (p, d) in k.files {
            files.push((format!("EFI/OC/Kexts/{}/{p}", k.bundle), d));
        }
        kext_names.push(k.bundle);
    }
    files.extend(folders);
    let mut seen = std::collections::HashSet::new();
    // Two of a folder are one folder.
    for (p, _) in files.iter().filter(|(p, _)| !p.ends_with('/')) {
        if !seen.insert(p.to_lowercase()) {
            bail!("{p} is on the image twice: an --add-dir folder holds a file the image has");
        }
    }
    let files: Vec<(String, Data)> = files
        .into_iter()
        .map(|(p, d)| (p, Data::Bytes(d)))
        .collect();
    let format = Format::for_path(&o.output);
    // An image made again over itself keeps its GUIDs, so the firmware's boot entry for it still
    // finds it.
    let ids = image::existing_ids(&o.output, format);
    let disk = image::esp_disk(DISK_SIZE, "OPENCORE", &files, ids)?;
    image::write(&disk, &o.output, format)?;
    r.note(&match format {
        Format::Vmdk => format!(
            "Wrote {} and the image it names, {}: keep the two in one folder",
            o.output.display(),
            image::vmdk::flat_path(&o.output).display()
        ),
        Format::Raw | Format::Qcow2 => format!("Wrote {}", o.output.display()),
    });
    let ovmf = match &o.ovmf_dir {
        Some(dir) => {
            progress::check(r)?;
            let out = crate::ovmf::write(dir, r)?;
            r.note(&format!(
                "Wrote {} and {}",
                out.code.display(),
                out.vars.display()
            ));
            Some(out)
        }
        None => None,
    };
    Ok(Outputs {
        image: o.output.clone(),
        format,
        opencore: VERSION,
        smbios: config::presented(&o.config),
        kexts: kext_names,
        ovmf,
    })
}

/// A folder `--add-dir` copies onto the image: `src`, as the folder `dest` at the volume's root.
#[derive(Clone, Debug)]
pub struct AddDir {
    pub src: PathBuf,
    pub dest: String,
}

/// `DIR[,DEST]`, DEST being a relative path on the volume, by default DIR's own name. DEST is what
/// follows the last comma, so a DIR with a comma in it needs one.
pub fn parse_dir(s: &str) -> Result<AddDir, String> {
    let (src, dest) = match s.rsplit_once(',') {
        Some((src, dest)) => (src, Some(dest)),
        None => (s, None),
    };
    let src = PathBuf::from(src);
    let dest = match dest {
        Some(d) => d.replace('\\', "/").trim_matches('/').to_string(),
        None => src
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("{s:?} names no folder"))?
            .to_string(),
    };
    if dest.is_empty()
        || dest
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(format!("{dest:?} is no folder on the volume"));
    }
    Ok(AddDir { src, dest })
}

/// The files under `d.src`, at their places under `d.dest`, in name order; an empty folder is a
/// path that ends in `/`. A link to the folder is followed; within it, links and anything else
/// that is neither a file nor a folder are refused, as in a kext (added.rs). More than the image
/// holds is refused before it is read into memory.
fn dir_files(d: &AddDir) -> Result<Vec<(String, Vec<u8>)>> {
    fn walk(dir: &Path, at: &str, room: &mut u64, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        let mut entries = std::fs::read_dir(dir)
            .and_then(|r| r.collect::<std::io::Result<Vec<_>>>())
            .with_context(|| format!("read {}", dir.display()))?;
        if entries.is_empty() {
            out.push((format!("{at}/"), Vec::new()));
        }
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let from = e.path();
            let name = e.file_name();
            let name = name
                .to_str()
                .with_context(|| format!("{} is not UTF-8", from.display()))?;
            let path = format!("{at}/{name}");
            // Of the entry itself, not of what a link names.
            let meta = e
                .metadata()
                .with_context(|| format!("read {}", from.display()))?;
            if meta.is_dir() {
                walk(&from, &path, room, out)?;
            } else if meta.is_file() {
                *room = room.checked_sub(meta.len()).with_context(|| {
                    format!(
                        "the image, {}, has no room for {}",
                        progress::bytes(DISK_SIZE),
                        from.display()
                    )
                })?;
                let data =
                    std::fs::read(&from).with_context(|| format!("read {}", from.display()))?;
                out.push((path, data));
            } else {
                bail!(
                    "{} is neither a file nor a folder (a link?): give a folder of files",
                    from.display()
                );
            }
        }
        Ok(())
    }
    if !d.src.is_dir() {
        bail!("{} is not a folder", d.src.display());
    }
    let mut out = Vec::new();
    let mut room = DISK_SIZE;
    walk(&d.src, &d.dest, &mut room, &mut out)?;
    Ok(out)
}

/// The partition's files, from the release's X64 tree, and the made config.plist and ACPI table.
fn files(
    zip_path: &Path,
    c: &config::Options,
    added: &[added::Kext],
) -> Result<Vec<(String, Vec<u8>)>> {
    let f =
        std::fs::File::open(zip_path).with_context(|| format!("open {}", zip_path.display()))?;
    let mut zip = zip::ZipArchive::new(f).context("read the OpenCore release")?;
    let mut read = |name: &str| -> Result<Vec<u8>> {
        let mut e = zip
            .by_name(name)
            .with_context(|| format!("the OpenCore release has no {name}"))?;
        let mut v = Vec::new();
        e.read_to_end(&mut v)?;
        Ok(v)
    };
    let mut files = Vec::new();
    for p in [
        "EFI/BOOT/BOOTx64.efi",
        "EFI/BOOT/.contentFlavour",
        "EFI/BOOT/.contentVisibility",
        "EFI/OC/OpenCore.efi",
        "EFI/OC/.contentFlavour",
        "EFI/OC/.contentVisibility",
    ] {
        files.push((p.to_string(), read(&format!("X64/{p}"))?));
    }
    for d in config::drivers(c) {
        files.push((
            format!("EFI/OC/Drivers/{d}"),
            read(&format!("X64/EFI/OC/Drivers/{d}"))?,
        ));
    }
    let sample = read("Docs/Sample.plist")?;
    files.push((
        "EFI/OC/config.plist".into(),
        config::make(&sample, c, added)?,
    ));
    files.push((
        format!("EFI/OC/ACPI/{}", acpi::FILE_NAME),
        acpi::ssdt_ec_usbx(),
    ));
    // The release's other folders, for what a person adds.
    for d in ["EFI/OC/Kexts/", "EFI/OC/Resources/", "EFI/OC/Tools/"] {
        files.push((d.to_string(), Vec::new()));
    }
    Ok(files)
}

/// The resources the image carries, from OcBinaryData's archive.
fn resources(zip_path: &Path, graphical: bool) -> Result<Vec<(String, Vec<u8>)>> {
    let f =
        std::fs::File::open(zip_path).with_context(|| format!("open {}", zip_path.display()))?;
    let mut zip = zip::ZipArchive::new(f).context("read OcBinaryData's archive")?;
    let mut files = Vec::new();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i)?;
        let name = e
            .name()
            .context("read OcBinaryData's archive")?
            .into_owned();
        let Some(path) = resource_path(&name, graphical) else {
            continue;
        };
        let mut v = Vec::new();
        e.read_to_end(&mut v)
            .with_context(|| format!("read {name} from OcBinaryData's archive"))?;
        files.push((path, v));
    }
    let chime = format!("EFI/OC/Resources/{CHIME}");
    if !files.iter().any(|(p, _)| *p == chime) {
        bail!("OcBinaryData's archive has no {CHIME}");
    }
    Ok(files)
}

/// Where the archive's entry `name` goes in the image, if it goes there: the chime, and for the
/// graphical picker its fonts, labels and icon set.
fn resource_path(name: &str, graphical: bool) -> Option<String> {
    let rel = name.strip_prefix(RESOURCES_ROOT)?;
    if rel.is_empty() || rel.ends_with('/') {
        return None;
    }
    let icons = format!("Image/{}/", config::PICKER_VARIANT.replace('\\', "/"));
    let take = rel == CHIME
        || (graphical
            && (rel.starts_with("Font/") || rel.starts_with("Label/") || rel.starts_with(&icons)));
    take.then(|| format!("EFI/OC/Resources/{rel}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resources_taken() {
        let at = |rel: &str| format!("{RESOURCES_ROOT}{rel}");
        let image = |rel: &str| Some(format!("EFI/OC/Resources/{rel}"));
        for rel in [
            CHIME,
            "Font/Font_1x.png",
            "Label/EFIBoot.lbl",
            "Image/Acidanthera/GoldenGate/HardDrive.icns",
        ] {
            assert_eq!(resource_path(&at(rel), true), image(rel), "{rel}");
        }
        assert_eq!(resource_path(&at(CHIME), false), image(CHIME));
        for rel in [
            "Font/Font_1x.png",
            "Label/EFIBoot.lbl",
            "Image/Acidanthera/GoldenGate/HardDrive.icns",
        ] {
            assert_eq!(resource_path(&at(rel), false), None, "{rel}");
        }
        for rel in [
            "",
            "Image/Acidanthera/GoldenGate/",
            "Image/Acidanthera/Syrah/HardDrive.icns",
            "Audio/OCEFIAudio_en_Picker.mp3",
        ] {
            assert_eq!(resource_path(&at(rel), true), None, "{rel}");
        }
        assert_eq!(
            resource_path("OcBinaryData-0/Resources/Font/Font_1x.png", true),
            None
        );
        assert_eq!(
            resource_path(
                &RESOURCES_ROOT.replace("Resources/", "Drivers/HfsPlus.efi"),
                true
            ),
            None
        );
    }

    #[test]
    fn added_folders_keep_their_tree_in_name_order() {
        let root = std::env::temp_dir().join(format!("reims-util-add-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tools/sub")).unwrap();
        std::fs::write(root.join("tools/b.sh"), b"b").unwrap();
        std::fs::write(root.join("tools/a.sh"), b"a").unwrap();
        std::fs::write(root.join("tools/sub/c.plist"), b"c").unwrap();
        std::fs::create_dir(root.join("tools/empty")).unwrap();
        let src = root.join("tools");
        let d = parse_dir(src.to_str().unwrap()).unwrap();
        assert_eq!(d.dest, "tools");
        let names: Vec<_> = dir_files(&d).unwrap().into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            names,
            [
                "tools/a.sh",
                "tools/b.sh",
                "tools/empty/",
                "tools/sub/c.plist"
            ]
        );
        let d = parse_dir(&format!("{},VM/Setup/", src.display())).unwrap();
        assert_eq!(d.dest, "VM/Setup");
        assert_eq!(dir_files(&d).unwrap()[0].0, "VM/Setup/a.sh");
        for bad in ["x,", "x,../y", "x,a//b", "x,."] {
            assert!(parse_dir(bad).is_err(), "{bad}");
        }
        assert!(
            dir_files(&parse_dir(&format!("{},t", root.join("none").display())).unwrap()).is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A link in an added folder could name a folder above it, or a device: it is refused, and so
    /// is a folder that holds more than the image, before its files are read.
    #[test]
    #[cfg(unix)]
    fn added_folders_hold_files_that_fit() {
        let root = std::env::temp_dir().join(format!("reims-util-add-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("tools");
        std::fs::create_dir_all(&src).unwrap();
        let link = root.join("tools-link");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        std::fs::write(src.join("a.sh"), b"a").unwrap();
        // The folder itself may be a link.
        let files = dir_files(&parse_dir(link.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(files, [("tools-link/a.sh".to_string(), b"a".to_vec())]);
        for to in ["..", "a.sh", "/dev/zero", "none"] {
            let inner = src.join("link");
            std::os::unix::fs::symlink(to, &inner).unwrap();
            let e = dir_files(&parse_dir(src.to_str().unwrap()).unwrap()).unwrap_err();
            assert!(e.to_string().contains("neither a file nor a folder"), "{e}");
            std::fs::remove_file(inner).unwrap();
        }
        let big = std::fs::File::create(src.join("big")).unwrap();
        big.set_len(DISK_SIZE + 1).unwrap();
        let e = dir_files(&parse_dir(src.to_str().unwrap()).unwrap()).unwrap_err();
        assert!(e.to_string().contains("has no room for"), "{e}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
