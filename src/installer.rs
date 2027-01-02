//! Full macOS installers, from Apple's software update catalog: `InstallAssistant.pkg`, which
//! holds `Install macOS <name>.app` whole, for macOS 11 Big Sur and later.
//!
//! The catalog (an XML plist, gzipped, over HTTPS) lists products. A full installer is a product
//! with `ExtendedMetaInfo > InstallAssistantPackageIdentifiers` and an `InstallAssistant.pkg`
//! package, which has its size, its URL and its chunklist's (`IntegrityDataURL`, the SHA-256 of
//! each 10 MiB). The product's distribution file names the macOS (`<title>`, and `VERSION` and
//! `BUILD` under `<auxinfo>`) and, in its installation check, the board IDs of the Macs it
//! installs on: Intel Macs' are `Mac-` and 16 hex digits, Apple silicon Macs' model names
//! (`J413AP`). A product that names no Intel board installs on Apple silicon alone, as macOS 27
//! does, and is left out.
//!
//! A VM cannot boot the package, so the offline installer ([`offline_installer`]) is a disk
//! image holding it and the recovery image of the same macOS, from which Recovery installs it
//! without the network.

use crate::chunklist::{ChunkCheck, Chunklist};
use crate::http::{self, Check, Dest, Download, Headers};
use crate::image::{self, Data, Disk, Fs, Volume};
use crate::progress::{self, Reporter};
use crate::recovery;
use anyhow::{Context, Result, bail, ensure};
use plist::Value;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The catalog that lists every release from 10.5 to 26, where x86-64 macOS ends.
pub const CATALOG: &str = "https://swscan.apple.com/content/catalogs/others/index-26-15-14-13-12-10.16-10.15-10.14-10.13-10.12-10.11-10.10-10.9-mountainlion-lion-snowleopard-leopard.merged-1.sucatalog.gz";

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Installer {
    /// Apple's product ID: "142-28081".
    pub product: String,
    /// "macOS Tahoe".
    pub title: String,
    pub version: String,
    pub build: String,
    /// When Apple posted it, as the catalog says: "2026-09-28".
    pub posted: String,
    pub size: u64,
    pub url: String,
    pub integrity_url: Option<String>,
    /// The SHA-1 of the package's table of contents, the catalog's `Digest`.
    pub digest: Option<String>,
}

impl Installer {
    pub fn label(&self) -> String {
        format!("{} {} ({})", self.title, self.version, self.build)
    }

    pub fn offline_installer_name(&self) -> String {
        format!(
            "{}-{}-{}-offline-installer.img",
            self.title.replace(' ', "-"),
            self.version,
            self.build
        )
    }
}

/// A full installer in the catalog, before its distribution file is read.
struct Candidate {
    product: String,
    posted: String,
    size: u64,
    url: String,
    integrity_url: Option<String>,
    digest: Option<String>,
    dist_url: String,
}

/// The installers that run on Intel Macs, newest first.
pub fn list(r: &dyn Reporter) -> Result<Vec<Installer>> {
    let agent = http::agent();
    r.step("Reading Apple's software update catalog");
    let gz = http::get(&agent, CATALOG, &Vec::new(), 64 << 20)?;
    let mut xml = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz[..]), &mut xml)
        .context("unpack the software update catalog")?;
    let candidates = parse_catalog(&xml)?;

    r.step("Reading each installer's details");
    let next = AtomicUsize::new(0);
    let found: Mutex<Vec<Installer>> = Mutex::new(Vec::new());
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(c) = candidates.get(i) else {
                        break;
                    };
                    if r.cancelled() {
                        break;
                    }
                    match http::get(&agent, &c.dist_url, &Vec::new(), 4 << 20) {
                        Ok(d) => {
                            if let Some(info) = parse_dist(&String::from_utf8_lossy(&d))
                                && info.intel
                                && let Ok(mut f) = found.lock()
                            {
                                f.push(Installer {
                                    product: c.product.clone(),
                                    title: info.title,
                                    version: info.version,
                                    build: info.build,
                                    posted: c.posted.clone(),
                                    size: c.size,
                                    url: c.url.clone(),
                                    integrity_url: c.integrity_url.clone(),
                                    digest: c.digest.clone(),
                                });
                            }
                        }
                        Err(e) => {
                            if let Ok(mut f) = failed.lock() {
                                f.get_or_insert(e);
                            }
                        }
                    }
                }
            });
        }
    });
    crate::progress::check(r)?;
    if let Ok(mut f) = failed.lock()
        && let Some(e) = f.take()
    {
        return Err(e.context("read an installer's distribution file"));
    }
    let mut found = found.into_inner().unwrap_or_default();
    found.sort_by(|a, b| {
        version_key(&b.version)
            .cmp(&version_key(&a.version))
            .then(b.posted.cmp(&a.posted))
    });
    Ok(found)
}

fn parse_catalog(xml: &[u8]) -> Result<Vec<Candidate>> {
    let root: Value = plist::from_bytes(xml).context("read the software update catalog")?;
    let products = root
        .as_dictionary()
        .and_then(|d| d.get("Products"))
        .and_then(Value::as_dictionary)
        .context("the catalog lists no products")?;
    let mut out = Vec::new();
    for (id, p) in products {
        let Some(p) = p.as_dictionary() else {
            continue;
        };
        let is_full = p
            .get("ExtendedMetaInfo")
            .and_then(Value::as_dictionary)
            .is_some_and(|e| e.contains_key("InstallAssistantPackageIdentifiers"));
        if !is_full {
            continue;
        }
        let Some(pkg) = p
            .get("Packages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_dictionary)
            .find(|k| {
                k.get("URL")
                    .and_then(Value::as_string)
                    .is_some_and(|u| u.ends_with("/InstallAssistant.pkg"))
            })
        else {
            continue;
        };
        let dists = p.get("Distributions").and_then(Value::as_dictionary);
        let Some(dist_url) = dists
            .and_then(|d| d.get("English").or_else(|| d.get("en")))
            .and_then(Value::as_string)
        else {
            continue;
        };
        let s = |k: &str| pkg.get(k).and_then(Value::as_string).map(str::to_string);
        let posted = match p.get("PostDate") {
            Some(Value::Date(d)) => {
                let st: std::time::SystemTime = (*d).into();
                date_string(st)
            }
            _ => String::new(),
        };
        out.push(Candidate {
            product: id.clone(),
            posted,
            size: pkg
                .get("Size")
                .and_then(Value::as_unsigned_integer)
                .unwrap_or(0),
            url: s("URL").unwrap_or_default(),
            integrity_url: s("IntegrityDataURL"),
            digest: s("Digest"),
            dist_url: dist_url.to_string(),
        });
    }
    Ok(out)
}

#[derive(Debug, PartialEq)]
struct DistInfo {
    title: String,
    version: String,
    build: String,
    intel: bool,
}

fn parse_dist(s: &str) -> Option<DistInfo> {
    let between = |from: &str, open: &str, close: &str| -> Option<String> {
        let i = s.find(from)? + from.len();
        let rest = &s[i..];
        let a = rest.find(open)? + open.len();
        let b = rest[a..].find(close)?;
        Some(rest[a..a + b].trim().to_string())
    };
    let title = between("<title", ">", "</title>").unwrap_or_default();
    let version = between("<key>VERSION</key>", "<string>", "</string>")?;
    let build = between("<key>BUILD</key>", "<string>", "</string>")?;
    Some(DistInfo {
        title,
        version,
        build,
        intel: has_intel_board(s),
    })
}

/// Whether the text names an Intel Mac's board ID: `Mac-` and 16 hex digits.
fn has_intel_board(s: &str) -> bool {
    s.match_indices("Mac-").any(|(i, _)| {
        let id = &s.as_bytes()[i + 4..];
        id.len() >= 16 && id[..16].iter().all(u8::is_ascii_hexdigit)
    })
}

fn version_key(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// A UTC date as YYYY-MM-DD.
fn date_string(t: std::time::SystemTime) -> String {
    let days = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0);
    let (y, m, d) = crate::image::fat32::civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// An installer by version ("26.7.1", or "26" for the newest 26), build ("25G241"), product ID,
/// name ("tahoe", the newest Tahoe) or "latest".
pub fn find<'a>(list: &'a [Installer], q: &str) -> Option<&'a Installer> {
    let q = q.trim().to_ascii_lowercase();
    if q == "latest" {
        return list.first();
    }
    let q = q.strip_prefix("macos").unwrap_or(&q).trim().to_string();
    // A name matches without its spaces and hyphens: "big sur", "big-sur" and "bigsur".
    let squash = |s: &str| s.replace([' ', '-'], "");
    let name = squash(&q);
    list.iter()
        .find(|i| i.version == q || i.build.to_ascii_lowercase() == q || i.product == q)
        .or_else(|| {
            list.iter().find(|i| {
                i.version.split('.').next() == Some(q.as_str())
                    || i.title
                        .to_ascii_lowercase()
                        .strip_prefix("macos ")
                        .is_some_and(|t| squash(t) == name)
            })
        })
}

/// Checks that the package at `offset` in `f` is the one the catalog lists: a xar archive whose
/// table of contents has the SHA-1 the catalog gives as the package's `Digest` (the xar header's
/// 28 bytes, then the zlib-compressed table of contents, whose SHA-1 also opens the heap).
fn check_toc(f: &mut File, offset: u64, digest: &str) -> Result<()> {
    use sha1::Digest;
    f.seek(SeekFrom::Start(offset))?;
    let mut h = [0u8; 28];
    f.read_exact(&mut h)?;
    if &h[0..4] != b"xar!" {
        bail!("the installer package is not a package");
    }
    let header_size = u16::from_be_bytes([h[4], h[5]]) as u64;
    let toc_size = u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
    if toc_size > 64 << 20 {
        bail!("the installer package's table of contents is {toc_size} bytes");
    }
    f.seek(SeekFrom::Start(offset + header_size))?;
    let mut toc = vec![0u8; toc_size as usize];
    f.read_exact(&mut toc)?;
    let got = http::hex(&sha1::Sha1::digest(&toc));
    if !got.eq_ignore_ascii_case(digest) {
        bail!(
            "the installer package's table of contents has SHA-1 {got}, the catalog says {digest}"
        );
    }
    Ok(())
}

/// The command that installs macOS from an installer image, in Recovery's Terminal: the image's
/// HFS Plus volume, labelled `Installer`, mounts at `/Volumes/Installer`.
pub const IMAGE_COMMAND: &str = "sh /Volumes/Installer/install-macos.sh";

/// Why the VM has no network while macOS installs from an offline installer, and how it gets one
/// afterwards.
pub const NO_NETWORK: &str = "The image holds all of macOS. With a network, Apple's installer can \
    still download an update while it installs, so this VM has none. Once macOS is installed, \
    `reims-ctl set mac --network` turns it on from the VM's next start.";

/// The command that makes a VM with reims-ctl to install macOS from the offline installer
/// `image`, given as a shell word.
pub fn create_command(image: &str) -> String {
    format!("reims-ctl create mac --opencore OpenCore.qcow2 --installer {image} --network false")
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Outputs {
    pub installer: Installer,
    /// The product of the recovery image it boots, or None for an image made before Apple's
    /// current recovery image came out, which boots the earlier one.
    pub recovery: Option<String>,
    pub image: PathBuf,
    /// VMware's descriptor of the image, when one was asked for (`--vmdk`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vmdk: Option<PathBuf>,
}

const PACKAGE: &str = "InstallAssistant.pkg";
const BASE_SYSTEM: &str = "BaseSystem.dmg";

/// Makes `inst`'s offline installer in `dir`: a disk image, which reims-ctl attaches as the VM's
/// installer, named `macOS-<name>-<version>-<build>-offline-installer.img`, of two volumes:
/// - HFS Plus `Installer` (FAT32 holds no file of 4 GiB, and the Recovery of macOS 14 and 15
///   mounts no exFAT volume by itself): `InstallAssistant.pkg`, and
///   `install-macos.sh`, which Recovery's Terminal runs to put the package's Install macOS app on
///   the VM's disk and start the app's `startosinstall`;
/// - FAT32 `RECOVERY`: the recovery image of the same macOS (major version), as
///   `com.apple.recovery.boot/BaseSystem.dmg` and its chunklist, which OpenCore boots, checking
///   Apple's signature, as it would from a USB stick.
///
/// Both files are downloaded straight into their places in the image, checked against their
/// chunklists, so the package is never on disk twice; an interrupted run is continued, and an
/// image already there is checked, and repaired if it needs it. An image already there whose
/// install-macos.sh is another, such as an earlier reims-util's, gets this one's in place
/// ([`refresh_script`]), unless a VM has the image open.
///
/// With `package`, an `InstallAssistant.pkg` downloaded some other way (a download manager, from
/// [`Installer::url`]), the package is copied from that file instead, checked against the same
/// chunklist as it is copied ([`import`]); the recovery image is still downloaded.
pub fn offline_installer(
    inst: &Installer,
    dir: &Path,
    package: Option<&Path>,
    r: &dyn Reporter,
) -> Result<Outputs> {
    if let Some(src) = package {
        // Before anything is downloaded.
        let len = std::fs::metadata(src)
            .with_context(|| format!("read {}", src.display()))?
            .len();
        ensure!(
            len == inst.size,
            "{} is {len} bytes, and {}'s InstallAssistant.pkg {}",
            src.display(),
            inst.label(),
            inst.size
        );
    }
    let major = inst.version.split('.').next().unwrap_or_default();
    let v = recovery::find(major)
        .with_context(|| format!("no recovery image for macOS {major} to boot the installer"))?;
    let rec = recovery::ask(v, r)?;
    let agent = http::agent();
    let mut pkg_check: Box<dyn Check> = match &inst.integrity_url {
        Some(u) => {
            r.step(&format!("Reading {}'s chunklist", inst.label()));
            let raw = http::get(&agent, u, &Headers::new(), 16 << 20)?;
            let list = Chunklist::parse(&raw).context("the installer's chunklist")?;
            if list.total() != inst.size {
                bail!(
                    "the installer's chunklist covers {} bytes, the catalog says {}",
                    list.total(),
                    inst.size
                );
            }
            Box::new(ChunkCheck::new(list))
        }
        // The size, and the table of contents below, are all there is to check.
        None => Box::new(http::NoCheck),
    };

    if let Some(src) = package {
        checkable(src, pkg_check.as_ref())?;
    }

    let disk = image_layout(inst, &install_script(inst), rec.size(), &rec.chunklist)?;
    let (Some(pkg_at), Some(dmg_at)) = (disk.place(PACKAGE), disk.place(BASE_SYSTEM)) else {
        bail!("the image has no place for its files");
    };

    let path = dir.join(inst.offline_installer_name());
    let mut out = Outputs {
        installer: inst.clone(),
        recovery: Some(rec.product.clone()),
        image: path.clone(),
        vmdk: None,
    };
    let mut rec_check = rec.check();
    if path.exists() {
        // Read only: a VM may be running from it.
        let mut f = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        // The package's place doesn't depend on the recovery image, so it's checked first.
        let package = holds(&mut f, pkg_at, inst.size, pkg_check.as_mut(), r)?
            && inst
                .digest
                .as_deref()
                .is_none_or(|d| check_toc(&mut f, pkg_at, d).is_ok());
        if package {
            // The script an earlier reims-util wrote is replaced with this one's.
            drop(f);
            let script_at = pkg_at + inst.size.next_multiple_of(image::hfsplus::BLOCK);
            match refresh_script(&path, &disk, script_at)? {
                Refresh::Same => {}
                Refresh::Replaced => {
                    // Checked again as it was before the write.
                    let mut f = File::open(&path)?;
                    ensure!(
                        holds(&mut f, pkg_at, inst.size, pkg_check.as_mut(), r)?
                            && inst
                                .digest
                                .as_deref()
                                .is_none_or(|d| check_toc(&mut f, pkg_at, d).is_ok()),
                        "{}'s installer does not check out after its install-macos.sh was \
                         replaced",
                        path.display()
                    );
                    r.note(&format!(
                        "Replaced {}'s install-macos.sh with this reims-util's",
                        path.display()
                    ));
                }
                Refresh::InUse => r.note(&format!(
                    "{} is open in a VM, so its install-macos.sh, which may be an earlier \
                     reims-util's, stays as it is: run this again once no VM has it, or give the \
                     volume to install onto after the script's path",
                    path.display()
                )),
                Refresh::OtherLayout => r.note(&format!(
                    "{}'s Installer volume is not where this reims-util puts it, so its \
                     install-macos.sh stays as it is",
                    path.display()
                )),
            }
            let mut f = File::open(&path).with_context(|| format!("open {}", path.display()))?;
            if f.metadata()?.len() == disk.size
                && holds(&mut f, dmg_at, rec.size(), &mut rec_check, r)?
            {
                r.note(&format!(
                    "{} is already here and checks out",
                    path.display()
                ));
            } else {
                // Apple has a newer recovery image than the one the image was made with. The
                // image is whole as it is (it was checked when it was made, and OpenCore checks
                // its recovery image against its chunklist as it boots), and a VM may be running
                // from it, so it's left alone.
                r.note(&format!(
                    "{} is already here; its installer checks out, and its recovery image is \
                     an earlier one of Apple's",
                    path.display()
                ));
                out.recovery = None;
            }
            return Ok(out);
        }
        if let Some(old) = exfat_file(&mut f, PACKAGE, inst.size) {
            // An image an earlier reims-util made, the package on an exFAT volume, which the
            // Recovery of macOS 14 and 15 doesn't mount. Its package goes into a new image of
            // this layout, and so does its recovery image, at the same place in both; both are
            // checked and finished below as any download is, and the new image replaces the
            // old one only once it checks out.
            r.step(&format!(
                "Moving {}'s installer from {} onto an HFS Plus volume",
                inst.label(),
                path.display()
            ));
            let mut new = image::open_raw(&disk, &http::part_path(&path))?;
            copy_range(&mut f, old, &mut new, pkg_at, inst.size)?;
            copy_range(&mut f, dmg_at, &mut new, dmg_at, rec.size())?;
        } else {
            std::fs::rename(&path, http::part_path(&path))
                .with_context(|| format!("rename {}", path.display()))?;
        }
    }

    let part = http::part_path(&path);
    let mut f = image::open_raw(&disk, &part)?;
    let dmg = Dest::Region {
        file: &mut f,
        offset: dmg_at,
        len: rec.size(),
    };
    rec.download(dmg, &mut rec_check, r)?;
    progress::check(r)?;
    if let Some(src) = package {
        import(src, &mut f, pkg_at, inst.size, pkg_check.as_mut(), r)?;
    } else {
        let mut d = Download::new(&inst.url, format!("Downloading {}", inst.label()));
        d.size = Some(inst.size);
        let pkg = Dest::Region {
            file: &mut f,
            offset: pkg_at,
            len: inst.size,
        };
        http::download(&agent, d, pkg, pkg_check.as_mut(), r)?;
    }
    if let Some(digest) = &inst.digest {
        check_toc(&mut f, pkg_at, digest)?;
    }
    f.sync_all()?;
    drop(f);
    std::fs::rename(&part, &path).with_context(|| format!("write {}", path.display()))?;
    r.note(&format!("Wrote {}", path.display()));
    Ok(out)
}

/// Refuses `src`, a package downloaded some other way, where Apple gives no chunklist to check it
/// against: a download comes from Apple's server over HTTPS, and a file from anywhere.
fn checkable(src: &Path, check: &dyn Check) -> Result<()> {
    ensure!(
        check.verifies(),
        "Apple gives no chunklist for this installer, so {} can't be checked: run this without \
         --package, which downloads it from Apple",
        src.display()
    );
    Ok(())
}

/// Copies `src`, a package downloaded some other way, to `len` bytes at `offset` in `f`, feeding
/// `check` as a download does: each 10 MiB is checked against Apple's SHA-256 of it, and a file
/// that differs anywhere (damaged, cut short, or another release's) is refused at the first chunk
/// that does.
fn import(
    src: &Path,
    f: &mut File,
    offset: u64,
    len: u64,
    check: &mut dyn Check,
    r: &dyn Reporter,
) -> Result<()> {
    use std::io::Write;
    checkable(src, check)?;
    let mut from = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let have = from.metadata()?.len();
    ensure!(
        have == len,
        "{} is {have} bytes, the installer {len}",
        src.display()
    );
    r.step(&format!(
        "Copying {} into the image, checking it against Apple's chunklist",
        src.display()
    ));
    check.restart_at(0);
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; 8 << 20];
    let mut done = 0u64;
    while done < len {
        progress::check(r)?;
        let n = usize::try_from((len - done).min(buf.len() as u64))?;
        from.read_exact(&mut buf[..n])
            .with_context(|| format!("read {}", src.display()))?;
        if let Err(at) = check.feed(&buf[..n]) {
            bail!(
                "{} does not match Apple's chunklist from byte {at} on: it is damaged, or \
                 another release's; download it again",
                src.display()
            );
        }
        f.write_all(&buf[..n])?;
        done += n as u64;
        r.progress(done, Some(len));
    }
    check
        .finish()
        .with_context(|| format!("{} against Apple's chunklist", src.display()))
}

/// Whether `len` bytes at `offset` in `f` pass `check` whole (a check that reads nothing passes
/// them); leaves `check` ready for a download from the start.
fn holds(
    f: &mut File,
    offset: u64,
    len: u64,
    check: &mut dyn Check,
    r: &dyn Reporter,
) -> Result<bool> {
    if f.metadata()?.len() < offset + len {
        return Ok(false);
    }
    let good = check.resume(f, offset, len, r)?;
    check.restart_at(0);
    Ok(good == len)
}

/// Where an image of the earlier layout holds file `name` of `len` bytes: reims-util wrote its
/// first partition as exFAT, the file's entry in the root folder, the root folder in one
/// cluster, and each file in consecutive clusters. None for any other image.
fn exfat_file(f: &mut File, name: &str, len: u64) -> Option<u64> {
    let mut read = |at: u64, n: usize| -> Option<Vec<u8>> {
        let mut b = vec![0u8; n];
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut b).ok()?;
        Some(b)
    };
    let le32 = |b: &[u8], at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    // The first GPT entry's first sector, then that volume's boot sector.
    let entry = read(1024, 128)?;
    let start = (u64::from(le32(&entry, 32)) | u64::from(le32(&entry, 36)) << 32) * 512;
    let boot = read(start, 512)?;
    if &boot[3..11] != b"EXFAT   " || boot[108] > 12 || boot[109] > 25 {
        return None;
    }
    let sector = 1u64 << boot[108];
    let per_cluster = 1u64 << boot[109];
    let heap = u64::from(le32(&boot, 88));
    let at = |c: u32| start + (heap + u64::from(c).saturating_sub(2) * per_cluster) * sector;
    let root = read(
        at(le32(&boot, 96)),
        usize::try_from(per_cluster * sector).ok()?,
    )?;
    let want: Vec<u16> = name.encode_utf16().collect();
    let (entries, _) = root.as_chunks::<32>();
    for (i, e) in entries.iter().enumerate() {
        // A file's entry set: the file entry, its stream extension, its name in 15s.
        if e[0] != 0x85 || i + 2 >= entries.len() || entries[i + 1][0] != 0xc0 {
            continue;
        }
        let stream = &entries[i + 1][..];
        let units = usize::from(stream[3]);
        let got: Vec<u16> = entries[i + 2..]
            .iter()
            .take_while(|n| n[0] == 0xc1)
            .flat_map(|n| n[2..].as_chunks().0.iter().copied().map(u16::from_le_bytes))
            .take(units)
            .collect();
        let size = u64::from(le32(stream, 24)) | u64::from(le32(stream, 28)) << 32;
        if got == want && size == len {
            return Some(at(le32(stream, 20)));
        }
    }
    None
}

/// Copies up to `len` bytes at `from` in `src` to `to` in `dst`, as many as `src` has (by
/// copy_file_range on Linux, which shares the blocks where the file system can).
fn copy_range(src: &mut File, from: u64, dst: &mut File, to: u64, len: u64) -> Result<()> {
    src.seek(SeekFrom::Start(from))?;
    dst.seek(SeekFrom::Start(to))?;
    std::io::copy(&mut Read::by_ref(src).take(len), dst)?;
    Ok(())
}

/// An offline installer image's layout: the package and `script` on the HFS Plus `Installer`
/// volume, and a recovery image of `rec_size` bytes and its `chunklist` on the FAT32 `RECOVERY`
/// volume.
fn image_layout(inst: &Installer, script: &str, rec_size: u64, chunklist: &[u8]) -> Result<Disk> {
    let install_files = [
        (
            PACKAGE.to_string(),
            Data::Reserved {
                name: PACKAGE,
                len: inst.size,
            },
        ),
        (
            "install-macos.sh".to_string(),
            Data::Bytes(script.as_bytes().to_vec()),
        ),
    ];
    let recovery_files = [
        (
            format!("com.apple.recovery.boot/{BASE_SYSTEM}"),
            Data::Reserved {
                name: BASE_SYSTEM,
                len: rec_size,
            },
        ),
        (
            "com.apple.recovery.boot/BaseSystem.chunklist".to_string(),
            Data::Bytes(chunklist.to_vec()),
        ),
    ];
    // The package's volume first, so its place stays where it is when Apple's recovery image
    // changes size between runs.
    image::data_disk(&[
        Volume {
            fs: Fs::HfsPlus,
            label: "Installer",
            name: "macOS Installer",
            files: &install_files,
        },
        Volume {
            fs: Fs::Fat32,
            label: "RECOVERY",
            name: "macOS Recovery",
            files: &recovery_files,
        },
    ])
}

/// What [`refresh_script`] found in a kept offline image, and did to it.
#[derive(Debug, PartialEq)]
enum Refresh {
    /// It holds the script already, and was not written.
    Same,
    /// It held another script, and now holds this one.
    Replaced,
    /// A VM has it open, so it was not written.
    InUse,
    /// Its Installer volume is not the one the layout makes, so it was not written.
    OtherLayout,
}

/// Gives the offline image at `path` the install-macos.sh `disk` lays out at `script_at`, where
/// it holds another, such as an earlier reims-util's. The script follows the package on the
/// Installer volume, and any script up to 128 KiB gives that volume the same size, so the image
/// keeps its layout: the Installer volume's structures and the script are written again in
/// place, as `disk` lays them out, and nothing else is (the package, the partition table and
/// the RECOVERY volume stay as they are). It writes only where the image's first partition is
/// the Installer volume `disk` makes, never while a VM has the image open, and reads the
/// script back after the write.
fn refresh_script(path: &Path, disk: &Disk, script_at: u64) -> Result<Refresh> {
    let want = disk
        .bytes_at(script_at)
        .context("the layout has no script after the package")?;
    let (first, last) = disk
        .partition(0)
        .context("the layout has no first partition")?;
    let read = |f: &mut File, at: u64, len: usize| -> Result<Vec<u8>> {
        let mut b = vec![0u8; len];
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut b)?;
        Ok(b)
    };
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let entries = read(&mut f, 2 * image::gpt::SECTOR, 128)?;
    if image::gpt::sectors_of(&entries, 0) != Some((first, last)) {
        return Ok(Refresh::OtherLayout);
    }
    if read(&mut f, script_at, want.len())? == want {
        return Ok(Refresh::Same);
    }
    drop(f);
    let Some(mut f) = open_exclusive(path)? else {
        return Ok(Refresh::InUse);
    };
    let sector = image::gpt::SECTOR;
    disk.write_within(&mut f, first * sector, (last + 1) * sector)?;
    f.sync_all()?;
    ensure!(
        read(&mut f, script_at, want.len())? == want,
        "{}'s install-macos.sh does not read back as written",
        path.display()
    );
    Ok(Refresh::Replaced)
}

/// Opens the image at `path` to write, held against QEMU until the file is closed, or None
/// where a QEMU (a VM) has it open. QEMU takes file locks on bytes of an image it opens (bytes
/// 100 to 299, with open file description locks: its block/file-posix.c), so a write lock over
/// the whole file is refused while one has the image, and keeps one from opening it until this
/// file is closed.
#[cfg(unix)]
fn open_exclusive(path: &Path) -> Result<Option<File>> {
    use rustix::fs::{FlockOperation, fcntl_lock};
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open {} to write", path.display()))?;
    match fcntl_lock(&f, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(f)),
        Err(e) if e == rustix::io::Errno::AGAIN || e == rustix::io::Errno::ACCESS => Ok(None),
        Err(e) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

/// Opens the image at `path` to write, shared with no other process until the file is closed,
/// or None where a QEMU (a VM) has it open: QEMU opens images sharing reading and writing (its
/// block/file-win32.c), so an open that shares neither is refused while it has the image.
#[cfg(windows)]
fn open_exclusive(path: &Path) -> Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    // ERROR_SHARING_VIOLATION.
    const SHARING_VIOLATION: i32 = 32;
    match OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("open {} to write", path.display())),
    }
}

/// The script on an installer image that installs its macOS from Recovery's Terminal.
fn install_script(inst: &Installer) -> String {
    install_script_over(inst, "/Volumes")
}

/// [`install_script`], finding volumes in `volumes`, where macOS mounts them in /Volumes.
fn install_script_over(inst: &Installer, volumes: &str) -> String {
    format!(
        r#"#!/bin/sh
# Installs {label} from the InstallAssistant.pkg beside this script, with no
# network needed. In macOS Recovery, erase the VM's disk in Disk Utility (APFS), then open
# Utilities > Terminal and run:
#
#   {command}
#
# It installs onto the volume named Macintosh HD, or else Untitled (Disk Utility's name for
# it), or else the one empty volume it can write to; for another, give its path after the
# script's. It never installs onto a link to / (Recovery's own system), this installer's own
# volumes or a read-only volume. Where it finds no volume, or several empty ones, it lists
# what /Volumes holds and installs nothing.
#
# It installs the package's Install macOS app onto that volume, then runs the app's
# startosinstall, which restarts the VM into the installer.

set -e
# This script's directory, without dirname, which the Recovery of macOS 11 and 12 lacks, with
# its links resolved, as the volumes' are below.
case $0 in
    */*) here=${{0%/*}} ;;
    *) here=. ;;
esac
here=$(cd -P "$here" && pwd -P)
volumes='{volumes}'

# Why $1 is no volume to install onto, or nothing where it is one: a link, such as one to /,
# Recovery's own system, which is read-only; this installer's own volumes; or a read-only
# volume. Recovery runs this as root, and test -w asks access(2), which says no to root as well
# on a read-only volume.
why_not() {{
    real=$(cd -P "$1" 2>/dev/null && pwd -P) || real=
    if [ -L "$1" ] && [ "$real" = / ]; then
        echo "a link to /, Recovery's own system"
    elif [ -L "$1" ]; then
        echo "a link to ${{real:-nothing}}, not a volume"
    elif [ -z "$real" ]; then
        echo "not a folder"
    elif [ "$real" = / ]; then
        echo "Recovery's own system"
    elif [ "$real" = "$here" ]; then
        echo "this installer's own volume"
    elif [ -d "$1/com.apple.recovery.boot" ]; then
        echo "the installer's Recovery volume"
    elif [ ! -w "$1" ]; then
        echo "read-only"
    fi
}}

# Whether the volume $1 holds only hidden files, as one Disk Utility has just erased does.
empty() {{
    for f in "$1"/*; do
        if [ -e "$f" ] || [ -L "$f" ]; then return 1; fi
    done
    return 0
}}

# Says why there is no volume to install onto ($1) and what /Volumes holds, then stops,
# before anything is installed.
refuse() {{
    echo "$1" >&2
    echo "In $volumes:" >&2
    for v in "$volumes"/*; do
        if [ -e "$v" ] || [ -L "$v" ]; then
            why=$(why_not "$v")
            if [ -z "$why" ] && empty "$v"; then
                why="empty; to install onto it, run: sh $0 \"$v\""
            elif [ -z "$why" ]; then
                why="not empty; to install onto it anyway, run: sh $0 \"$v\""
            fi
            printf '  %s: %s\n' "${{v##*/}}" "$why" >&2
        fi
    done
    echo "To install onto a volume, give its path after the script's: sh $0 \"$volumes/NAME\"" >&2
    exit 1
}}

target=${{1:-}}
if [ -n "$target" ]; then
    if [ "$target" != / ]; then target=${{target%/}}; fi
    why=$(why_not "$target")
    if [ -n "$why" ]; then refuse "Not installing onto $target: $why."; fi
else
    # Disk Utility names an erased disk Untitled unless told otherwise.
    for v in "$volumes/Macintosh HD" "$volumes/Untitled"; do
        if [ -d "$v" ] && [ -z "$(why_not "$v")" ]; then target=$v; break; fi
    done
fi
if [ -z "$target" ]; then
    # Neither, as where the disk was erased under another name or Untitled is a link to /: the
    # one empty volume to install onto. A volume with files, such as the Data volume of a
    # macOS already there, is taken only when given.
    n=0
    for v in "$volumes"/*; do
        if [ -d "$v" ] && [ -z "$(why_not "$v")" ] && empty "$v"; then
            n=$((n + 1))
            target=$v
        fi
    done
    if [ "$n" = 0 ]; then
        refuse "There is no volume to install onto: erase the VM's disk in Disk Utility (APFS) first."
    elif [ "$n" != 1 ]; then
        refuse "There are $n empty volumes to install onto: give the one to install onto."
    fi
fi

# The package's postinstall script copies the package into the app as $3Applications/...,
# which is the app's folder only when $3, the target, is /. For a volume it is a path beside
# the volume, here on Recovery's small RAM disk, so a link puts it on the volume. (mist-cli,
# installing to a disk image, moves <volume>Applications into <volume>/Applications after.)
link="${{target}}Applications"
mkdir -p "$target/Applications"
ln -sfn "$target/Applications" "$link"
trap 'rm -f "$link"' EXIT

echo "Installing the Install macOS app onto $target, which takes a few minutes"
# CM_BUILD as mist-cli sets it, installing the package anywhere but /.
status=0
CM_BUILD=CM_BUILD installer -pkg "$here/InstallAssistant.pkg" -target "$target" || status=$?
app=
for a in "$target"/Applications/Install\ macOS*.app; do
    if [ -d "$a" ]; then app=$a; fi
done
if [ -z "$app" ] || [ ! -f "$app/Contents/Resources/startosinstall" ]; then
    echo "The package left no Install macOS app in $target/Applications" >&2
    exit 1
fi
shared="$app/Contents/SharedSupport"
if [ ! -f "$shared/SharedSupport.dmg" ]; then
    # The package placed the app, and its postinstall did not copy the package into it, as
    # SharedSupport.dmg: Big Sur's runs with zsh, which Big Sur's Recovery lacks. Do the copy
    # as the postinstall does, from another device.
    echo "The package's postinstall did not finish (installer's status $status): copying the package into the app"
    mkdir -p "$shared"
    chmod 0755 "$shared"
    cp "$here/InstallAssistant.pkg" "$shared/SharedSupport.dmg"
    chflags -h norestricted "$shared/SharedSupport.dmg" 2>/dev/null || true
elif [ "$status" != 0 ]; then
    echo "installer failed (status $status)" >&2
    exit 1
fi
rm -f "$link"
# As mist-cli does: the app's files can come out without the modes they need.
chmod -R 755 "$app"
# macOS 13's installer sets the flag restricted on the root of the volume it installs a package
# onto, and every folder made there after takes it: the installed macOS's /Users, /Applications,
# /Library and /Volumes, where System Integrity Protection then lets nobody make anything, not
# even the first account's home folder. startosinstall lays macOS out on that volume, so the flag
# goes first. Where it isn't set, as with the other releases, this changes nothing.
chflags norestricted "$target" "$target/Applications" "$target/Library" 2>/dev/null || true
echo "Starting $app; the VM restarts when it is ready"
exec "$app/Contents/Resources/startosinstall" --agreetolicense --volume "$target"
"#,
        label = inst.label(),
        command = IMAGE_COMMAND,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIST: &str = r#"<installer-gui-script minSpecVersion="2">
    <title>macOS Tahoe</title>
    <script>var boardIds = ['Mac-CFF7D910A743CAAF','Mac-AF89B6D9451A490B']; var models = ['J413AP'];</script>
    <auxinfo>
        <dict>
            <key>BUILD</key>
            <string>25G241</string>
            <key>VERSION</key>
            <string>26.7.1</string>
        </dict>
    </auxinfo></installer-gui-script>"#;

    #[test]
    fn finds_the_package_in_an_earlier_exfat_image() {
        // The earlier layout as reims-util wrote it: the first GPT entry at 1 MiB, an exFAT boot
        // sector there (512-byte sectors, 4 KiB clusters, the heap at sector 256, the root folder
        // in cluster 4), and the package's entry set in the root folder.
        let mut img = vec![0u8; 3 << 20];
        img[1024 + 32..1024 + 40].copy_from_slice(&2048u64.to_le_bytes());
        let v = 1 << 20;
        img[v + 3..v + 11].copy_from_slice(b"EXFAT   ");
        img[v + 88..v + 92].copy_from_slice(&256u32.to_le_bytes());
        img[v + 96..v + 100].copy_from_slice(&4u32.to_le_bytes());
        img[v + 108] = 9;
        img[v + 109] = 3;
        let root = v + (256 + 2 * 8) * 512;
        let e = |i: usize| root + i * 32;
        let name: Vec<u16> = PACKAGE.encode_utf16().collect();
        let len = 5u64 << 30;
        img[e(0)] = 0x85;
        img[e(0) + 1] = 3;
        img[e(1)] = 0xc0;
        img[e(1) + 3] = name.len() as u8;
        img[e(1) + 20..e(1) + 24].copy_from_slice(&9u32.to_le_bytes());
        img[e(1) + 24..e(1) + 32].copy_from_slice(&len.to_le_bytes());
        for (k, part) in name.chunks(15).enumerate() {
            let at = e(2 + k);
            img[at] = 0xc1;
            for (j, c) in part.iter().enumerate() {
                img[at + 2 + 2 * j..at + 4 + 2 * j].copy_from_slice(&c.to_le_bytes());
            }
        }
        let dir = std::env::temp_dir().join(format!("reims-util-exfat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.img");
        std::fs::write(&path, &img).unwrap();
        let mut f = File::open(&path).unwrap();
        // Cluster 9: the heap's start, then 7 clusters of 8 sectors.
        let want = (1u64 << 20) + (256 + 7 * 8) * 512;
        assert_eq!(exfat_file(&mut f, PACKAGE, len), Some(want));
        assert_eq!(exfat_file(&mut f, PACKAGE, len + 1), None);
        assert_eq!(exfat_file(&mut f, "install-macos.sh", len), None);
        // An image of this layout has no exFAT volume.
        img[v + 3..v + 11].fill(0);
        std::fs::write(&path, &img).unwrap();
        assert_eq!(
            exfat_file(&mut File::open(&path).unwrap(), PACKAGE, len),
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An image that holds all of macOS looks broken where its install downloads macOS again.
    #[test]
    fn an_offline_install_is_told_to_have_no_network() {
        let c = create_command("'a b.img'");
        assert!(c.contains(" --installer 'a b.img'") && c.contains(" --network false"));
        assert!(crate::cli::OFFLINE_HELP.contains(" --network false"));
    }

    #[test]
    fn install_script_is_valid_sh() {
        let i = Installer {
            product: "142-28081".into(),
            title: "macOS Tahoe".into(),
            version: "26.7.1".into(),
            build: "25G241".into(),
            posted: "2026-09-28".into(),
            size: 0,
            url: String::new(),
            integrity_url: None,
            digest: None,
        };
        let script = install_script(&i);
        assert!(script.contains("# Installs macOS Tahoe 26.7.1 (25G241) from"));
        assert!(script.contains(IMAGE_COMMAND));
        let mut sh = std::process::Command::new("sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut sh.stdin.take().unwrap(), script.as_bytes()).unwrap();
        assert!(sh.wait().unwrap().success());
    }

    /// The script runs in a Recovery with no dirname and no zsh, by its path or by its name from
    /// its own directory: where the package's postinstall copies the package into the app (as
    /// macOS 12's and 26's do, through `<target>Applications`), and where it fails after placing
    /// the app (as Big Sur's does, needing zsh), the app gets the package as SharedSupport.dmg
    /// and the script starts its startosinstall on the volume, once the volume's root has lost the
    /// flag `restricted`.
    #[test]
    #[cfg(unix)]
    fn install_script_runs_without_dirname_or_zsh() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let i = Installer {
            product: "001-00001".into(),
            title: "macOS Big Sur".into(),
            version: "11.7.10".into(),
            build: "20G1427".into(),
            posted: "2023-09-21".into(),
            size: 0,
            url: String::new(),
            integrity_url: None,
            digest: None,
        };
        // The tools the script and the fake installer run, and no others.
        let tools = ["mkdir", "ln", "rm", "chmod", "cp", "cat"];
        let tool = |t: &str| {
            ["/bin", "/usr/bin"]
                .iter()
                .map(|d| Path::new(d).join(t))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("no {t}"))
        };
        // The fake installer places the app; with POSTINSTALL=ok it then copies the package as
        // the postinstall does, through "$3Applications", and with POSTINSTALL=zsh it fails as
        // Big Sur's does in a Recovery without zsh.
        let installer = r#"#!/bin/sh
pkg=$2 target=$4
app="$target/Applications/Install macOS Big Sur.app"
mkdir -p "$app/Contents/Resources"
echo restricted > "$target/flag"
printf '#!/bin/sh\necho "$@" > "%s/started"\ncat "%s/flag" > "%s/flag-then"\n' "$target" "$target" "$target" > "$app/Contents/Resources/startosinstall"
chmod 755 "$app/Contents/Resources/startosinstall"
if [ "$POSTINSTALL" = ok ]; then
    ss="${target}Applications/Install macOS Big Sur.app/Contents/SharedSupport"
    mkdir -p "$ss" && cp "$pkg" "$ss/SharedSupport.dmg"
    exit 0
fi
echo "Couldn't posix_spawn: error 2" >&2
exit 1
"#;
        // The volume's flag `restricted`, which macOS 13's installer sets, is the file `flag` here,
        // and this chflags clears it.
        let chflags = r#"#!/bin/sh
[ "$1" = norestricted ] || exit 1
echo "norestricted $2" > "$2/flag"
"#;
        for (n, (postinstall, by_name)) in [("ok", false), ("zsh", false), ("zsh", true)]
            .into_iter()
            .enumerate()
        {
            let root = std::env::temp_dir().join(format!(
                "reims-util-test-install-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            let (bin, here, vol) = (
                root.join("bin"),
                root.join("Installer"),
                root.join("Untitled"),
            );
            for d in [&bin, &here, &vol] {
                std::fs::create_dir_all(d).unwrap();
            }
            for t in tools {
                symlink(tool(t), bin.join(t)).unwrap();
            }
            for (name, tool) in [("installer", installer), ("chflags", chflags)] {
                std::fs::write(bin.join(name), tool).unwrap();
                std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            std::fs::write(here.join("install-macos.sh"), install_script(&i)).unwrap();
            std::fs::write(here.join(PACKAGE), "the package").unwrap();
            let mut sh = std::process::Command::new("/bin/sh");
            if by_name {
                sh.arg("install-macos.sh").current_dir(&here);
            } else {
                sh.arg(here.join("install-macos.sh")).current_dir(&root);
            }
            let out = sh
                .arg(&vol)
                .env_clear()
                .env("PATH", &bin)
                .env("POSTINSTALL", postinstall)
                .output()
                .unwrap();
            let app = vol.join("Applications/Install macOS Big Sur.app");
            let dmg = std::fs::read_to_string(app.join("Contents/SharedSupport/SharedSupport.dmg"));
            let started = std::fs::read_to_string(vol.join("started"));
            let flag = std::fs::read_to_string(vol.join("flag-then"));
            let link_left = root.join("UntitledApplications").symlink_metadata().is_ok();
            let _ = std::fs::remove_dir_all(&root);
            let case = format!("{postinstall}, by name {by_name}: {out:?}");
            assert!(out.status.success(), "{case}");
            assert_eq!(dmg.ok().as_deref(), Some("the package"), "{case}");
            assert_eq!(
                started.ok().as_deref().map(str::trim),
                Some(format!("--agreetolicense --volume {}", vol.display()).as_str()),
                "{case}"
            );
            assert!(!link_left, "{case}");
            assert_eq!(
                flag.ok().as_deref().map(str::trim),
                Some(format!("norestricted {}", vol.display()).as_str()),
                "{case}"
            );
        }
    }

    /// Puts `tools` in `bin`, each running the system's tool only on absolute paths inside `root`
    /// once links are resolved, so a script that follows a link to / fails there instead of
    /// writing to the host's own folders.
    #[cfg(unix)]
    fn guarded_tools(bin: &Path, root: &Path, tools: &[&str]) {
        use std::os::unix::fs::PermissionsExt;
        for t in tools {
            let real = ["/bin", "/usr/bin"]
                .iter()
                .map(|d| Path::new(d).join(t))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("no {t}"));
            let guard = format!(
                r#"#!/bin/sh
for a do
    case $a in
    /*)
        d=$a
        while [ -n "$d" ] && [ ! -d "$d" ]; do d=${{d%/*}}; done
        r=$(cd -P "${{d:-/}}" && pwd -P)
        case $r/ in
        '{root}'/*) ;;
        *) echo "{t}: $a is outside the test's folder" >&2; exit 1 ;;
        esac
        ;;
    esac
done
exec '{real}' "$@"
"#,
                root = root.display(),
                real = real.display(),
            );
            std::fs::write(bin.join(t), guard).unwrap();
            std::fs::set_permissions(bin.join(t), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// The volume the script installs onto with none given, and the ones it refuses, given or
    /// not. It never takes a link to / (here, Untitled), this installer's own volumes or a
    /// read-only volume. With neither Macintosh HD nor Untitled to install onto, it takes the one
    /// empty volume it can write to; where there is none, or more than one, or the volume given
    /// is not one, it says what /Volumes holds, with the command for each volume it can write
    /// to, and installs nothing.
    #[test]
    #[cfg(unix)]
    fn install_script_picks_a_volume_it_can_install_onto() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        #[derive(Clone, Copy, PartialEq)]
        enum V {
            Empty,
            Full,
            ReadOnly,
            ToRoot,
        }
        let i = Installer {
            product: "142-28081".into(),
            title: "macOS Tahoe".into(),
            version: "26.7.1".into(),
            build: "25G241".into(),
            posted: "2026-09-28".into(),
            size: 0,
            url: String::new(),
            integrity_url: None,
            digest: None,
        };
        let none = "There is no volume to install onto: erase the VM's disk in Disk Utility (APFS) \
                    first.";
        let to_root = "  Untitled: a link to /, Recovery's own system";
        // What it is; what /Volumes holds beside Installer and RECOVERY; the volume given; the
        // volume it installs onto, or none where it refuses; and what it says where it refuses.
        // {script} and {volumes} stand for the script's path and the folder of volumes.
        #[allow(clippy::type_complexity)]
        let cases: &[(&str, &[(&str, V)], Option<&str>, Option<&str>, &[&str])] = &[
            (
                "the disk erased under another name",
                &[("Mac", V::Empty)],
                None,
                Some("Mac"),
                &[],
            ),
            (
                "Untitled a link to /",
                &[("Untitled", V::ToRoot), ("Mac", V::Empty)],
                None,
                Some("Mac"),
                &[],
            ),
            (
                "Macintosh HD before any other",
                &[
                    ("Untitled", V::ToRoot),
                    ("Macintosh HD", V::Full),
                    ("Mac", V::Empty),
                ],
                None,
                Some("Macintosh HD"),
                &[],
            ),
            (
                "two empty volumes",
                &[("Untitled", V::ToRoot), ("A", V::Empty), ("B", V::Empty)],
                None,
                None,
                &[
                    "There are 2 empty volumes to install onto: give the one to install onto.",
                    "  A: empty; to install onto it, run: sh {script} \"{volumes}/A\"",
                    "  B: empty; to install onto it, run: sh {script} \"{volumes}/B\"",
                    to_root,
                ],
            ),
            (
                "no volume",
                &[("Untitled", V::ToRoot)],
                None,
                None,
                &[
                    none,
                    "In {volumes}:",
                    "  Installer: this installer's own volume",
                    "  RECOVERY: the installer's Recovery volume",
                    to_root,
                    "To install onto a volume, give its path after the script's: sh {script} \
                     \"{volumes}/NAME\"",
                ],
            ),
            (
                "a kept system",
                &[
                    ("Macintosh HD", V::ReadOnly),
                    ("Macintosh HD - Data", V::Full),
                ],
                None,
                None,
                &[
                    none,
                    "  Macintosh HD: read-only",
                    "  Macintosh HD - Data: not empty; to install onto it anyway, run: \
                     sh {script} \"{volumes}/Macintosh HD - Data\"",
                ],
            ),
            (
                "a link to / given",
                &[("Untitled", V::ToRoot), ("Mac", V::Empty)],
                Some("{volumes}/Untitled"),
                None,
                &["Not installing onto {volumes}/Untitled: a link to /, Recovery's own system."],
            ),
            (
                "/ given",
                &[("Mac", V::Empty)],
                Some("/"),
                None,
                &["Not installing onto /: Recovery's own system."],
            ),
            (
                "a read-only volume given",
                &[("Mac", V::ReadOnly)],
                Some("{volumes}/Mac/"),
                None,
                &["Not installing onto {volumes}/Mac: read-only."],
            ),
        ];
        // Each case's installer: it notes that it ran, refuses a target outside the test's
        // folder, and places the app with the package in it, as 26's does.
        let installer = |root: &Path| {
            format!(
                r#"#!/bin/sh
pkg=$2 target=$4
: > '{root}/ran'
case $(cd -P "$target" && pwd -P)/ in
'{root}'/*) ;;
*) echo "installer: $target is outside the test's folder" >&2; exit 1 ;;
esac
app="$target/Applications/Install macOS Tahoe.app"
ss="${{target}}Applications/Install macOS Tahoe.app/Contents/SharedSupport"
mkdir -p "$app/Contents/Resources" "$ss"
printf '#!/bin/sh\necho "$@" > "%s/started"\n' "$target" > "$app/Contents/Resources/startosinstall"
chmod 755 "$app/Contents/Resources/startosinstall"
cp "$pkg" "$ss/SharedSupport.dmg"
"#,
                root = root.display()
            )
        };
        let tmp = |n: usize| {
            let t = std::env::temp_dir().join(format!(
                "reims-util-test-volumes-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&t);
            std::fs::create_dir_all(&t).unwrap();
            std::fs::canonicalize(&t).unwrap()
        };
        // Root writes to a read-only folder of its own, so it runs no read-only case.
        let probe = tmp(cases.len());
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o555)).unwrap();
        let root_user = std::fs::write(probe.join("f"), "").is_ok();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&probe).unwrap();
        let mut failed = Vec::new();
        for (n, &(what, vols, given, want, says)) in cases.iter().enumerate() {
            if root_user && vols.iter().any(|&(_, k)| k == V::ReadOnly) {
                eprintln!("{what}: not run, as root writes to read-only folders");
                continue;
            }
            let root = tmp(n);
            let (bin, volumes) = (root.join("bin"), root.join("Volumes"));
            let here = volumes.join("Installer");
            let recovery = volumes.join("RECOVERY/com.apple.recovery.boot");
            for d in [&bin, &here, &recovery] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(recovery.join("BaseSystem.dmg"), "").unwrap();
            guarded_tools(&bin, &root, &["mkdir", "ln", "rm", "chmod", "cp"]);
            std::fs::write(bin.join("installer"), installer(&root)).unwrap();
            std::fs::set_permissions(
                bin.join("installer"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let script = here.join("install-macos.sh");
            let vol_dir = volumes.display().to_string();
            std::fs::write(&script, install_script_over(&i, &vol_dir)).unwrap();
            std::fs::write(here.join(PACKAGE), "the package").unwrap();
            for &(name, kind) in vols {
                let v = volumes.join(name);
                match kind {
                    V::ToRoot => symlink("/", &v).unwrap(),
                    _ => std::fs::create_dir(&v).unwrap(),
                }
                match kind {
                    V::Full => std::fs::write(v.join("Users"), "").unwrap(),
                    V::ReadOnly => {
                        std::fs::set_permissions(&v, std::fs::Permissions::from_mode(0o555))
                            .unwrap()
                    }
                    _ => {}
                }
            }
            let fill = |s: &str| {
                s.replace("{script}", &script.display().to_string())
                    .replace("{volumes}", &vol_dir)
            };
            let mut sh = std::process::Command::new("/bin/sh");
            sh.arg(&script);
            if let Some(g) = given {
                sh.arg(fill(g));
            }
            let out = sh
                .env_clear()
                .env("PATH", &bin)
                .current_dir(&root)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            let ran = root.join("ran").exists();
            // Every Applications folder the script made in a volume, and every link beside one.
            let mut made = Vec::new();
            for e in std::fs::read_dir(&volumes).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with("Applications") {
                    made.push(name);
                } else if !e.file_type().unwrap().is_symlink()
                    && e.path().join("Applications").symlink_metadata().is_ok()
                {
                    made.push(format!("{name}/Applications"));
                }
            }
            made.sort();
            let started = want.and_then(|v| {
                std::fs::read_to_string(volumes.join(v).join("started"))
                    .ok()
                    .map(|s| s.trim().to_string())
            });
            for &(name, kind) in vols {
                if kind == V::ReadOnly {
                    let v = volumes.join(name);
                    std::fs::set_permissions(&v, std::fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            std::fs::remove_dir_all(&root).unwrap();
            let mut wrong = Vec::new();
            match want {
                Some(v) => {
                    let target = volumes.join(v);
                    if !out.status.success() {
                        wrong.push("it failed".to_string());
                    }
                    let start = format!("--agreetolicense --volume {}", target.display());
                    if started.as_deref() != Some(start.as_str()) {
                        wrong.push(format!("startosinstall ran with {started:?}"));
                    }
                    if made != [format!("{v}/Applications")] {
                        wrong.push(format!("it made {made:?}"));
                    }
                }
                None => {
                    if out.status.success() {
                        wrong.push("it succeeded".to_string());
                    }
                    if ran {
                        wrong.push("installer ran".to_string());
                    }
                    if !made.is_empty() {
                        wrong.push(format!("it made {made:?}"));
                    }
                    for s in says {
                        let line = fill(s);
                        if !err.lines().any(|l| l == line) {
                            wrong.push(format!("it did not say {line:?}"));
                        }
                    }
                }
            }
            if !wrong.is_empty() {
                failed.push(format!("{what}: {}; stderr:\n{err}", wrong.join("; ")));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }

    /// An installer of 3 MiB for the kept image tests.
    fn small_installer() -> Installer {
        Installer {
            product: "142-28081".into(),
            title: "macOS Tahoe".into(),
            version: "26.7.1".into(),
            build: "25G241".into(),
            posted: "2026-09-28".into(),
            size: 3 << 20,
            url: String::new(),
            integrity_url: None,
            digest: None,
        }
    }

    /// Writes at `path` an offline image of `i` holding `script`, as offline_installer lays it
    /// out, its package bytes 0x5a and its recovery image a MiB of 0xa5.
    fn kept_image(i: &Installer, script: &str, path: &Path) {
        use std::io::Write;
        let disk = image_layout(i, script, 1 << 20, b"a chunklist").unwrap();
        let mut f = image::open_raw(&disk, path).unwrap();
        for (name, byte, len) in [(PACKAGE, 0x5a, i.size), (BASE_SYSTEM, 0xa5, 1 << 20)] {
            f.seek(SeekFrom::Start(disk.place(name).unwrap())).unwrap();
            f.write_all(&vec![byte; len as usize]).unwrap();
        }
    }

    /// This reims-util's layout of `i`'s image, and where it puts the script.
    fn layout_and_script(i: &Installer) -> (Disk, u64) {
        let disk = image_layout(i, &install_script(i), 1 << 20, b"a chunklist").unwrap();
        let at = disk.place(PACKAGE).unwrap() + i.size.next_multiple_of(image::hfsplus::BLOCK);
        (disk, at)
    }

    fn refresh_dir(what: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "reims-util-test-refresh-{what}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A kept image whose script an earlier reims-util wrote gets this one's in place: only the
    /// Installer volume's structures and the script are written, the package, the partition
    /// table and the RECOVERY volume stay byte for byte, and the volume reads as macOS would.
    #[test]
    fn a_kept_image_gets_this_script_in_place() {
        let i = small_installer();
        let dir = refresh_dir("replace");
        let path = dir.join("kept.img");
        kept_image(&i, "#!/bin/sh\necho an earlier script\n", &path);
        let before = std::fs::read(&path).unwrap();
        let (disk, script_at) = layout_and_script(&i);
        assert_eq!(disk.size, before.len() as u64, "the same size class");
        assert_eq!(
            refresh_script(&path, &disk, script_at).unwrap(),
            Refresh::Replaced
        );
        let after = std::fs::read(&path).unwrap();
        let (first, last) = disk.partition(0).unwrap();
        let (from, to) = ((first * 512) as usize, ((last + 1) * 512) as usize);
        assert!(before[..from] == after[..from], "the table was written");
        assert!(before[to..] == after[to..], "RECOVERY was written");
        let files = image::hfsplus::tests::list(&after[from..to]);
        let file = |n: &str| files.iter().find(|(f, _)| f == n).map(|(_, b)| b.clone());
        assert_eq!(files.len(), 2);
        assert_eq!(
            file("install-macos.sh").unwrap(),
            install_script(&i).as_bytes()
        );
        let pkg = file(PACKAGE).unwrap();
        assert!(pkg.len() == 3 << 20 && pkg.iter().all(|&b| b == 0x5a));
        // Once is enough: the image holds this script now.
        assert_eq!(
            refresh_script(&path, &disk, script_at).unwrap(),
            Refresh::Same
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A kept image is not written where it holds this script already, or where its Installer
    /// volume is not the one this layout makes (here, with an earlier script, one whose partition
    /// table ends its first partition a sector early).
    #[test]
    fn a_kept_image_with_this_script_or_another_layout_is_not_written() {
        use std::io::Write;
        let i = small_installer();
        let dir = refresh_dir("same");
        let (disk, script_at) = layout_and_script(&i);
        let earlier = "#!/bin/sh\necho an earlier script\n".to_string();
        for (script, moved, want) in [
            (install_script(&i), false, Refresh::Same),
            (earlier, true, Refresh::OtherLayout),
        ] {
            let path = dir.join("kept.img");
            kept_image(&i, &script, &path);
            if moved {
                // Entry 0, at sector 2, holds the partition's last sector at 40.
                let (_, last) = disk.partition(0).unwrap();
                let mut f = OpenOptions::new().write(true).open(&path).unwrap();
                f.seek(SeekFrom::Start(2 * 512 + 40)).unwrap();
                f.write_all(&(last - 1).to_le_bytes()).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(refresh_script(&path, &disk, script_at).unwrap(), want);
            assert!(
                std::fs::read(&path).unwrap() == before,
                "{want:?}: it was written"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                modified,
                "{want:?}"
            );
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The other process of `a_kept_image_a_vm_has_open_keeps_its_script`: with
    /// REIMS_UTIL_TEST_LOCK naming a file, it holds a read lock on it, as a VM's QEMU holds
    /// locks on its images, until its stdin closes. Otherwise it does nothing.
    #[test]
    #[cfg(unix)]
    fn hold_a_lock_as_a_vm_does() {
        let Some(path) = std::env::var_os("REIMS_UTIL_TEST_LOCK") else {
            return;
        };
        let f = File::open(path).unwrap();
        rustix::fs::fcntl_lock(&f, rustix::fs::FlockOperation::NonBlockingLockShared).unwrap();
        println!("REIMS_UTIL_TEST_LOCKED");
        let mut b = [0u8; 1];
        while std::io::stdin().read(&mut b).unwrap_or(0) > 0 {}
    }

    /// A kept image another process holds a lock on, as a VM's QEMU does, keeps its script, and
    /// gets this one once the lock is gone.
    #[test]
    #[cfg(unix)]
    fn a_kept_image_a_vm_has_open_keeps_its_script() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let i = small_installer();
        let dir = refresh_dir("locked");
        let path = dir.join("kept.img");
        kept_image(&i, "#!/bin/sh\necho an earlier script\n", &path);
        let before = std::fs::read(&path).unwrap();
        let (disk, script_at) = layout_and_script(&i);
        let mut vm = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::tests::hold_a_lock_as_a_vm_does",
                "--nocapture",
            ])
            .env("REIMS_UTIL_TEST_LOCK", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(vm.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("REIMS_UTIL_TEST_LOCKED") {
            line.clear();
            assert!(
                out.read_line(&mut line).unwrap() > 0,
                "the lock was not taken"
            );
        }
        let held = refresh_script(&path, &disk, script_at).unwrap();
        drop(vm.stdin.take());
        assert!(vm.wait().unwrap().success());
        assert_eq!(held, Refresh::InUse);
        assert!(
            std::fs::read(&path).unwrap() == before,
            "it was written while locked"
        );
        assert_eq!(
            refresh_script(&path, &disk, script_at).unwrap(),
            Refresh::Replaced
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_a_distribution_file() {
        assert_eq!(
            parse_dist(DIST),
            Some(DistInfo {
                title: "macOS Tahoe".into(),
                version: "26.7.1".into(),
                build: "25G241".into(),
                intel: true,
            })
        );
        let arm_only = DIST
            .replace("Mac-CFF7D910A743CAAF", "J414AP")
            .replace("Mac-AF89B6D9451A490B", "J415AP");
        assert!(!parse_dist(&arm_only).unwrap().intel);
        assert!(!has_intel_board("Mac-XYZ"));
    }

    #[test]
    fn finds_installers() {
        let mk = |v: &str, b: &str, t: &str| Installer {
            product: format!("p-{b}"),
            title: t.into(),
            version: v.into(),
            build: b.into(),
            posted: String::new(),
            size: 0,
            url: String::new(),
            integrity_url: None,
            digest: None,
        };
        let list = vec![
            mk("26.7.1", "25G241", "macOS Tahoe"),
            mk("26.7", "25G229", "macOS Tahoe"),
            mk("15.8.1", "24H32", "macOS Sequoia"),
            mk("11.7.11", "20G1443", "macOS Big Sur"),
        ];
        assert_eq!(find(&list, "latest").unwrap().build, "25G241");
        assert_eq!(find(&list, "26.7").unwrap().build, "25G229");
        assert_eq!(find(&list, "26").unwrap().build, "25G241");
        assert_eq!(find(&list, "24h32").unwrap().version, "15.8.1");
        assert_eq!(find(&list, "sequoia").unwrap().version, "15.8.1");
        assert_eq!(find(&list, "macOS Tahoe").unwrap().version, "26.7.1");
        assert!(find(&list, "27").is_none());
        for q in ["big sur", "Big Sur", "big-sur", "bigsur"] {
            assert_eq!(find(&list, q).unwrap().version, "11.7.11", "{q}");
        }
    }

    #[test]
    fn sorts_versions_numerically() {
        assert!(version_key("26.10") > version_key("26.9"));
        assert!(version_key("11.7.10") > version_key("11.7.9"));
    }

    #[test]
    fn formats_dates() {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        assert_eq!(date_string(t), "2026-09-21");
    }

    struct Quiet;
    impl Reporter for Quiet {
        fn event(&self, _: progress::Event) {}
    }

    /// A package from a download manager is copied into its place whole, and refused at the
    /// first chunk that differs from Apple's chunklist, or when it is not the package's size.
    #[test]
    fn imports_a_package_only_as_its_chunklist_has_it() {
        use crate::chunklist::Signature;
        use sha2::{Digest, Sha256};
        let chunk = 64 << 10;
        let data: Vec<u8> = (0..5 * chunk).map(|i| (i * 13 + i / 509) as u8).collect();
        let list = || Chunklist {
            chunks: data
                .chunks(chunk)
                .map(|c| (c.len() as u32, Sha256::digest(c).into()))
                .collect(),
            signature: Signature::Digest,
        };
        let dir = std::env::temp_dir().join(format!("reims-util-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (src, image) = (dir.join("InstallAssistant.pkg"), dir.join("image"));
        let offset = 4096u64;
        let len = data.len() as u64;
        let open = || {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&image)
                .unwrap();
            f.set_len(offset + len).unwrap();
            f
        };

        std::fs::write(&src, &data).unwrap();
        let mut f = open();
        let mut check = ChunkCheck::new(list());
        import(&src, &mut f, offset, len, &mut check, &Quiet).unwrap();
        let got = std::fs::read(&image).unwrap();
        assert!(got[..offset as usize].iter().all(|&b| b == 0));
        assert!(got[offset as usize..] == data[..]);

        let mut bad = data.clone();
        bad[3 * chunk + 100] ^= 1;
        std::fs::write(&src, &bad).unwrap();
        let mut check = ChunkCheck::new(list());
        let e = import(&src, &mut open(), offset, len, &mut check, &Quiet).unwrap_err();
        assert!(
            format!("{e:#}").contains(&format!("from byte {}", 3 * chunk)),
            "{e:#}"
        );

        std::fs::write(&src, &data[..data.len() - 1]).unwrap();
        let mut check = ChunkCheck::new(list());
        let e = import(&src, &mut open(), offset, len, &mut check, &Quiet).unwrap_err();
        assert!(format!("{e:#}").contains("bytes, the installer"), "{e:#}");

        // The right size, and no chunklist to check it against.
        std::fs::write(&src, &data).unwrap();
        let e = import(&src, &mut open(), offset, len, &mut http::NoCheck, &Quiet).unwrap_err();
        assert!(format!("{e:#}").contains("can't be checked"), "{e:#}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
