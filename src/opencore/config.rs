//! OpenCore's `config.plist`, made from the `Sample.plist` of the release it boots with, so its
//! keys are always that release's.
//!
//! What changes from the sample is what a q35 VM on KVM needs, following the configuration the
//! reims-vgpu x86-64 guests were measured with (docs/qemu.md in reims-vgpu): an image built with
//! ULTMOS, whose kexts and settings for hardware a VM does not have (Bluetooth, audio codecs, GPU
//! power management, USB port maps, Intel graphics) are left out:
//! - the drivers a VM boots with: OpenRuntime, OpenHfsPlus (recovery images and installers are
//!   HFS+), OpenPartitionDxe (older recovery images' Apple partition maps) and ResetNvramEntry;
//! - the graphical picker, OpenCanopy, with the `Acidanthera\GoldenGate` icons (or the text
//!   picker, when asked for);
//! - the boot chime, which AudioDxe plays on the first Intel HDA controller and codec it finds,
//!   when the VM has one, unless macOS's "Play sound on startup" is off (`StartupMute`);
//! - the kexts given with `--add-kext` (added.rs), in their order and on the Darwin versions
//!   given, or on every one; no others, as QEMU's `isa-applesmc` is the SMC;
//! - one ACPI table, the `EC` and `USBX` devices macOS looks for (acpi.rs);
//! - CPUID leaf 1 reported as a Skylake-SP (family 6, model 85, stepping 4), a CPU every x86-64
//!   macOS from 10.13 to 26 knows, whatever `-cpu` model the VM has;
//! - the kernel quirks a hypervisor needs (`ProvideCurrentCpuInfo`, `DummyPowerManagement`,
//!   `ForceSecureBootScheme`), with Apple Secure Boot off, any volume scanned, no vault;
//! - optionally, the kernel's `kern.hv_vmm_present` swapped with `kern.hibernatecount`, so macOS
//!   does not see it runs in a VM and lets iCloud and the App Store sign in;
//! - the picker hidden, so OpenCore boots the default entry, unless asked to show it;
//! - the SMBIOS identity (smbios.rs), and the picker's timeout and boot arguments;
//! - last, the keys of any plist given with `--merge-config` ([`merge`]), for what a VM other
//!   than q35 on KVM needs, such as VMware's.

use super::added;
use super::smbios::Smbios;
use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};

/// The graphical picker's icon set, under `EFI\OC\Resources\Image`.
pub const PICKER_VARIANT: &str = "Acidanthera\\GoldenGate";

/// The drivers the image carries and loads, in order.
pub fn drivers(o: &Options) -> Vec<&'static str> {
    let mut d = vec!["OpenRuntime.efi", "OpenHfsPlus.efi"];
    if o.graphical_picker {
        d.push("OpenCanopy.efi");
    }
    d.extend([
        "AudioDxe.efi",
        "OpenPartitionDxe.efi",
        "ResetNvramEntry.efi",
    ]);
    d
}

/// Arguments for every boot: kernel symbols in panic logs, no panics on a TLB shootdown or a
/// timeout a vCPU took because the host descheduled it, and pages handed out in clumps of 16
/// (`clump_size`), so the guest memory the host imports for its GPU comes in fewer separate runs.
pub const DEFAULT_BOOT_ARGS: &str = "keepsyms=1 tlbto_us=0 vti=9 clump_size=16";

/// Apple's NVRAM variables' GUID.
const APPLE_NVRAM: &str = "7C436110-AB2A-4BBB-A880-FE41995C9F82";

#[derive(Clone, Debug)]
pub struct Options {
    pub smbios: Smbios,
    /// Seconds the picker waits before it boots the default entry; 0 waits for a choice.
    pub timeout: u32,
    pub boot_args: String,
    /// The installer's language, as macOS's `prev-lang:kbd` holds it (`en-US:0`, `zh-Hans:252`).
    /// Empty leaves it unset, so the installer asks which language to use.
    pub prev_lang: String,
    /// System Integrity Protection on (`csr-active-config` 0), or off (0x67, as the measured
    /// guests ran).
    pub sip: bool,
    pub cpuid_spoof: bool,
    pub hide_vm: bool,
    /// OpenCanopy's graphical picker, or OpenCore's text one.
    pub graphical_picker: bool,
    /// The picker at every boot, or none: OpenCore boots the default entry.
    pub show_picker: bool,
    /// Keys put over the made config last ([`merge`]): empty for none.
    pub merge: Dictionary,
}

/// `--prev-lang`'s value, trimmed: empty for none, or a language, a colon and a keyboard
/// layout's number, as macOS's `prev-lang:kbd` holds it (`en-US:0`, `zh-Hans:252`). Anything
/// else is refused here, so it never reaches an image.
pub fn prev_lang(given: &str) -> Result<String> {
    let s = given.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    let well_formed = s.split_once(':').is_some_and(|(lang, layout)| {
        let digits = layout.strip_prefix('-').unwrap_or(layout);
        lang.starts_with(|c: char| c.is_ascii_alphabetic())
            && lang
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
    });
    if !well_formed {
        bail!(
            "--prev-lang is a language, a colon and a keyboard layout's number, such as en-US:0 \
             or zh-Hans:252, not {s:?}"
        );
    }
    Ok(s.to_string())
}

/// The config.plist for `o`, from the release's `sample`, loading the kexts `added` (added.rs).
pub fn make(sample: &[u8], o: &Options, added: &[added::Kext]) -> Result<Vec<u8>> {
    let mut root: Value = plist::from_bytes(sample).context("read Sample.plist")?;
    let c = root
        .as_dictionary_mut()
        .context("Sample.plist is not a dictionary")?;

    // ACPI: our table alone.
    let acpi_entry = {
        let mut e = template(c, &["ACPI", "Add"])?;
        e.insert(
            "Comment".into(),
            "EC and USBX devices macOS looks for".into(),
        );
        e.insert("Enabled".into(), true.into());
        e.insert("Path".into(), super::acpi::FILE_NAME.into());
        e
    };
    set(c, &["ACPI"], "Add", vec![acpi_entry.into()].into())?;
    set(c, &["ACPI"], "Delete", Value::Array(vec![]))?;
    set(c, &["ACPI"], "Patch", Value::Array(vec![]))?;

    set(c, &["Booter"], "MmioWhitelist", Value::Array(vec![]))?;
    set(c, &["Booter"], "Patch", Value::Array(vec![]))?;
    set(
        c,
        &["Booter", "Quirks"],
        "FixupAppleEfiImages",
        false.into(),
    )?;
    set(c, &["Booter", "Quirks"], "SetupVirtualMap", false.into())?;

    set(
        c,
        &["DeviceProperties"],
        "Add",
        Value::Dictionary(Dictionary::new()),
    )?;
    set(
        c,
        &["DeviceProperties"],
        "Delete",
        Value::Dictionary(Dictionary::new()),
    )?;

    let kexts = kernel_add(&template(c, &["Kernel", "Add"])?, added);
    set(c, &["Kernel"], "Add", Value::Array(kexts))?;
    set(c, &["Kernel"], "Block", Value::Array(vec![]))?;
    set(c, &["Kernel"], "Force", Value::Array(vec![]))?;
    let (data, mask) = if o.cpuid_spoof {
        (
            [0x54, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].to_vec(),
            [0xff, 0xff, 0xff, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].to_vec(),
        )
    } else {
        (vec![], vec![])
    };
    set(c, &["Kernel", "Emulate"], "Cpuid1Data", Value::Data(data))?;
    set(c, &["Kernel", "Emulate"], "Cpuid1Mask", Value::Data(mask))?;
    set(
        c,
        &["Kernel", "Emulate"],
        "DummyPowerManagement",
        true.into(),
    )?;
    let mut patches = Vec::new();
    if o.hide_vm {
        for (comment, find, replace) in [
            (
                "Hide the VM: kern.hibernatecount reads kern.hv_vmm_present (1 of 2)",
                &b"hibernatehidready\0hibernatecount\0"[..],
                &b"hibernatehidready\0hv_vmm_present\0"[..],
            ),
            (
                "Hide the VM: kern.hv_vmm_present reads kern.hibernatecount (2 of 2)",
                &b"boot session UUID\0hv_vmm_present\0"[..],
                &b"boot session UUID\0hibernatecount\0"[..],
            ),
        ] {
            let mut p = template(c, &["Kernel", "Patch"])?;
            p.insert("Arch".into(), "x86_64".into());
            p.insert("Base".into(), "".into());
            p.insert("Comment".into(), comment.into());
            p.insert("Count".into(), 1.into());
            p.insert("Enabled".into(), true.into());
            p.insert("Find".into(), Value::Data(find.to_vec()));
            p.insert("Identifier".into(), "kernel".into());
            p.insert("Limit".into(), 0.into());
            p.insert("Mask".into(), Value::Data(vec![]));
            p.insert("MaxKernel".into(), "".into());
            p.insert("MinKernel".into(), "".into());
            p.insert("Replace".into(), Value::Data(replace.to_vec()));
            p.insert("ReplaceMask".into(), Value::Data(vec![]));
            p.insert("Skip".into(), 0.into());
            patches.push(Value::Dictionary(p));
        }
    }
    set(c, &["Kernel"], "Patch", Value::Array(patches))?;
    set(
        c,
        &["Kernel", "Quirks"],
        "ForceSecureBootScheme",
        true.into(),
    )?;
    set(
        c,
        &["Kernel", "Quirks"],
        "ProvideCurrentCpuInfo",
        true.into(),
    )?;
    set(c, &["Kernel", "Quirks"], "SetApfsTrimTimeout", 0.into())?;

    set(c, &["Misc", "Boot"], "HideAuxiliary", false.into())?;
    let mode = if o.graphical_picker {
        "External"
    } else {
        "Builtin"
    };
    set(c, &["Misc", "Boot"], "PickerMode", mode.into())?;
    set(c, &["Misc", "Boot"], "PickerVariant", PICKER_VARIANT.into())?;
    set(c, &["Misc", "Boot"], "PollAppleHotKeys", true.into())?;
    set(c, &["Misc", "Boot"], "ShowPicker", o.show_picker.into())?;
    set(c, &["Misc", "Boot"], "Timeout", (o.timeout as i64).into())?;
    set(c, &["Misc"], "Entries", Value::Array(vec![]))?;
    set(c, &["Misc"], "Tools", Value::Array(vec![]))?;
    set(c, &["Misc", "Security"], "AllowSetDefault", true.into())?;
    set(c, &["Misc", "Security"], "ScanPolicy", 0.into())?;
    set(
        c,
        &["Misc", "Security"],
        "SecureBootModel",
        "Disabled".into(),
    )?;
    set(c, &["Misc", "Security"], "Vault", "Optional".into())?;

    apple_nvram(c, o)?;

    let g = &["PlatformInfo", "Generic"];
    set(c, &["PlatformInfo"], "Automatic", true.into())?;
    set(c, g, "SystemProductName", o.smbios.model.as_str().into())?;
    set(c, g, "SystemSerialNumber", o.smbios.serial.as_str().into())?;
    set(c, g, "MLB", o.smbios.mlb.as_str().into())?;
    set(c, g, "SystemUUID", o.smbios.uuid.as_str().into())?;
    set(c, g, "ROM", Value::Data(unhex(&o.smbios.rom)?))?;

    set(c, &["UEFI", "APFS"], "MinDate", (-1i64).into())?;
    set(c, &["UEFI", "APFS"], "MinVersion", (-1i64).into())?;
    // The chime: an empty device path is the first HDA controller and codec AudioDxe finds, and a
    // mask of -1 every output of that codec. Auto stays silent when `StartupMute` is set.
    set(c, &["UEFI", "Audio"], "AudioSupport", true.into())?;
    set(c, &["UEFI", "Audio"], "AudioDevice", "".into())?;
    set(c, &["UEFI", "Audio"], "AudioOutMask", (-1i64).into())?;
    set(c, &["UEFI", "Audio"], "PlayChime", "Auto".into())?;
    set(c, &["UEFI", "Output"], "Resolution", "".into())?;
    let sample_drivers: Vec<Value> = match dict(c, &["UEFI"])?.get("Drivers") {
        Some(Value::Array(a)) => a.clone(),
        _ => bail!("Sample.plist has no UEFI > Drivers"),
    };
    let mut entries = Vec::new();
    for name in drivers(o) {
        let mut e = sample_drivers
            .iter()
            .filter_map(Value::as_dictionary)
            .find(|d| d.get("Path").and_then(Value::as_string) == Some(name))
            .cloned()
            .or_else(|| {
                sample_drivers
                    .first()
                    .and_then(Value::as_dictionary)
                    .cloned()
            })
            .context("Sample.plist lists no drivers")?;
        e.insert("Path".into(), name.into());
        e.insert("Arguments".into(), "".into());
        e.insert("Enabled".into(), true.into());
        e.insert("LoadEarly".into(), false.into());
        entries.push(Value::Dictionary(e));
    }
    set(c, &["UEFI"], "Drivers", Value::Array(entries))?;
    set(c, &["UEFI"], "ReservedMemory", Value::Array(vec![]))?;

    merge(c, &o.merge);

    let mut out = Vec::new();
    root.to_writer_xml(&mut out).context("write config.plist")?;
    Ok(out)
}

/// Puts `over`'s keys into `base`: a dictionary both have is merged the same way, key by key,
/// and anything else of `over`'s (a value, an array) takes the place of `base`'s. So a plist of
/// `PlatformInfo > Generic > ProcessorType` changes that one key, and one of `UEFI >
/// ReservedMemory` gives the whole list.
pub fn merge(base: &mut Dictionary, over: &Dictionary) {
    for (k, v) in over {
        match (base.get_mut(k), v) {
            (Some(Value::Dictionary(b)), Value::Dictionary(o)) => merge(b, o),
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The Mac the made config presents: `o`'s, with what a merged plist puts in its place, so that
/// what reims-util prints is what the image holds.
pub fn presented(o: &Options) -> Smbios {
    let mut id = o.smbios.clone();
    let Some(generic) = (o.merge.get("PlatformInfo"))
        .and_then(Value::as_dictionary)
        .and_then(|p| p.get("Generic")?.as_dictionary())
    else {
        return id;
    };
    for (key, field) in [
        ("SystemProductName", &mut id.model),
        ("SystemSerialNumber", &mut id.serial),
        ("MLB", &mut id.mlb),
        ("SystemUUID", &mut id.uuid),
    ] {
        if let Some(v) = generic.get(key).and_then(Value::as_string) {
            *field = v.to_string();
        }
    }
    if let Some(rom) = generic.get("ROM").and_then(Value::as_data) {
        id.rom = rom.iter().map(|b| format!("{b:02X}")).collect();
    }
    id
}

/// The Apple NVRAM variables the image sets. A language is only set when one is asked for: left
/// out, macOS's installer asks which language to use.
fn apple_nvram(c: &mut Dictionary, o: &Options) -> Result<()> {
    let nvram = &["NVRAM", "Add", APPLE_NVRAM];
    set(c, nvram, "boot-args", o.boot_args.trim().into())?;
    let csr: u32 = if o.sip { 0 } else { 0x67 };
    set(
        c,
        nvram,
        "csr-active-config",
        Value::Data(csr.to_le_bytes().to_vec()),
    )?;
    let lang = o.prev_lang.trim();
    // The sample's comment on its own value (ru-RU:252), which no longer describes the image's.
    dict(c, nvram)?.remove("#INFO (prev-lang:kbd)");
    if lang.is_empty() {
        // OpenCore's sample sets one (ru-RU:252): left in, it would decide the language and the
        // installer could not ask.
        dict(c, nvram)?.remove("prev-lang:kbd");
    } else {
        set(
            c,
            nvram,
            "prev-lang:kbd",
            Value::Data(lang.as_bytes().to_vec()),
        )?;
    }
    // Deleted before they are added, so the image's values win over what NVRAM holds. A
    // language is deleted only where this image sets one: a name Delete lists but Add lacks is
    // deleted at every boot, which would erase the language the installer put in NVRAM.
    let delete = dict(c, &["NVRAM", "Delete"])?;
    let mut names: Vec<Value> = match delete.get(APPLE_NVRAM) {
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    names.retain(|v| v.as_string() != Some("prev-lang:kbd"));
    for n in ["boot-args", "csr-active-config"] {
        if !names.iter().any(|v| v.as_string() == Some(n)) {
            names.push(n.into());
        }
    }
    if !lang.is_empty() {
        names.push("prev-lang:kbd".into());
    }
    delete.insert(APPLE_NVRAM.into(), Value::Array(names));
    Ok(())
}

/// Kernel > Add's entries, made from the sample's first: `added`, in its order, on the Darwin
/// versions each was given (an empty bound is none).
fn kernel_add(template: &Dictionary, added: &[added::Kext]) -> Vec<Value> {
    added
        .iter()
        .map(|k| {
            let mut e = template.clone();
            e.insert("Arch".into(), "x86_64".into());
            e.insert("BundlePath".into(), k.bundle.as_str().into());
            e.insert("Comment".into(), k.identifier.as_str().into());
            e.insert("Enabled".into(), true.into());
            // A kext with no code has an empty path.
            let path = k.executable.as_ref().map(|x| format!("Contents/MacOS/{x}"));
            e.insert("ExecutablePath".into(), path.unwrap_or_default().into());
            e.insert("MaxKernel".into(), k.max_kernel.as_str().into());
            e.insert("MinKernel".into(), k.min_kernel.as_str().into());
            e.insert("PlistPath".into(), "Contents/Info.plist".into());
            Value::Dictionary(e)
        })
        .collect()
}

fn dict<'a>(root: &'a mut Dictionary, path: &[&str]) -> Result<&'a mut Dictionary> {
    let mut d = root;
    for (i, k) in path.iter().enumerate() {
        d = d
            .get_mut(k)
            .and_then(Value::as_dictionary_mut)
            .with_context(|| format!("Sample.plist has no {}", path[..=i].join(" > ")))?;
    }
    Ok(d)
}

/// Sets a key that the sample has, so a key a later release renamed fails here, not at boot.
fn set(root: &mut Dictionary, path: &[&str], key: &str, value: Value) -> Result<()> {
    let d = dict(root, path)?;
    if !d.contains_key(key) {
        bail!("Sample.plist has no {} > {key}", path.join(" > "));
    }
    d.insert(key.into(), value);
    Ok(())
}

/// The first entry of an array of dictionaries: a new entry has its keys.
fn template(root: &mut Dictionary, path: &[&str]) -> Result<Dictionary> {
    let (parent, key) = path.split_at(path.len() - 1);
    let d = dict(root, parent)?;
    d.get(key[0])
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_dictionary)
        .cloned()
        .with_context(|| format!("Sample.plist has no entry in {}", path.join(" > ")))
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| {
            s.get(i..i + 2)
                .and_then(|b| u8::from_str_radix(b, 16).ok())
                .with_context(|| format!("not hex: {s}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(v: &Value, keys: &[&str]) -> Vec<String> {
        let d = v.as_dictionary().unwrap();
        keys.iter()
            .map(|k| d.get(k).and_then(Value::as_string).unwrap().to_string())
            .collect()
    }

    fn added(bundle: &str, executable: Option<&str>, min: &str, max: &str) -> added::Kext {
        let plist = added::tests::info(&format!("t.{bundle}"), executable, &[]);
        let mut files: Vec<(&str, &[u8])> = vec![("Contents/Info.plist", &plist)];
        let path = executable.map(|x| format!("Contents/MacOS/{x}"));
        if let Some(p) = &path {
            files.push((p, &[0xcf]));
        }
        let b = added::tests::Bundle::new(&format!("{bundle}.kext"), &files);
        let s = added::parse(&format!("{},{min},{max}", b.path.display())).unwrap();
        added::read(&s).unwrap()
    }

    #[test]
    fn kernel_add_entries() {
        let mut template = Dictionary::new();
        template.insert("BundlePath".into(), "Sample.kext".into());
        template.insert("Enabled".into(), false.into());
        let keys = [
            "BundlePath",
            "ExecutablePath",
            "PlistPath",
            "MinKernel",
            "MaxKernel",
            "Arch",
        ];
        let want = |b: &str, x: &str, min: &str, max: &str| {
            [b, x, "Contents/Info.plist", min, max, "x86_64"].map(str::to_string)
        };
        let entries = |added: &[added::Kext]| -> Vec<[String; 6]> {
            kernel_add(&template, added)
                .iter()
                .map(|e| {
                    assert_eq!(e.as_dictionary().unwrap()["Enabled"], Value::Boolean(true));
                    fields(e, &keys).try_into().unwrap()
                })
                .collect()
        };
        // No kexts, no entries: the sample's own go.
        assert!(entries(&[]).is_empty());

        // Added kexts, in their order, on their own bounds; one with no code has no path.
        let set = [
            added("Loader", Some("Loader"), "25.4.0", "25.99.99"),
            added("Shim", None, "25.4.0", "25.6.0"),
            added("Gfx", Some("ReimsGraphics"), "25.0.0", "25.99.99"),
        ];
        let want_set = [
            want("Loader.kext", "Contents/MacOS/Loader", "25.4.0", "25.99.99"),
            want("Shim.kext", "", "25.4.0", "25.6.0"),
            want(
                "Gfx.kext",
                "Contents/MacOS/ReimsGraphics",
                "25.0.0",
                "25.99.99",
            ),
        ];
        assert_eq!(entries(&set), want_set);
        let e = &kernel_add(&template, &set)[0];
        assert_eq!(fields(e, &["Comment"]), ["t.Loader"]);
    }

    /// reims-ctl's command line: reims-vgpu's kexts, each by its path alone, Graft first.
    #[test]
    fn kernel_add_from_the_command_line() {
        use clap::Parser;
        let graft = added::tests::info("t.graft", Some("Graft"), &[]);
        let gfx = added::tests::info("t.gfx", Some("ReimsGraphics"), &[]);
        let gate = added::tests::info("t.gate", Some("RgfxGate"), &["t.graft"]);
        let bundles = [
            ("Graft", &graft),
            ("ReimsGraphics", &gfx),
            ("RgfxGate", &gate),
        ]
        .map(|(name, plist)| {
            added::tests::Bundle::new(
                &format!("{name}.kext"),
                &[
                    ("Contents/Info.plist", plist),
                    (&format!("Contents/MacOS/{name}"), &[0xcf]),
                ],
            )
        });
        let mut argv = vec!["reims-util".to_string(), "opencore".to_string()];
        for b in &bundles {
            argv.push("--add-kext".into());
            argv.push(b.path.display().to_string());
        }
        let Some(crate::cli::Command::Opencore(a)) =
            crate::cli::Cli::try_parse_from(argv).unwrap().command
        else {
            panic!("not the opencore command");
        };
        let o = crate::cli::opencore_options(&a).unwrap();
        let kexts = o
            .add_kexts
            .iter()
            .map(added::read)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        added::check(&kexts).unwrap();

        let mut template = Dictionary::new();
        template.insert("BundlePath".into(), "Sample.kext".into());
        template.insert("Enabled".into(), false.into());
        let got: Vec<Vec<String>> = kernel_add(&template, &kexts)
            .iter()
            .map(|e| {
                assert_eq!(e.as_dictionary().unwrap()["Enabled"], Value::Boolean(true));
                fields(
                    e,
                    &["BundlePath", "ExecutablePath", "MinKernel", "MaxKernel"],
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ["Graft.kext", "Contents/MacOS/Graft", "", ""],
                ["ReimsGraphics.kext", "Contents/MacOS/ReimsGraphics", "", ""],
                ["RgfxGate.kext", "Contents/MacOS/RgfxGate", "", ""],
            ]
        );
    }

    fn nvram_sample() -> Dictionary {
        let mut add = Dictionary::new();
        add.insert("boot-args".into(), "".into());
        add.insert("csr-active-config".into(), Value::Data(vec![]));
        add.insert("prev-lang:kbd".into(), Value::Data(b"ru-RU:252".to_vec()));
        add.insert(
            "#INFO (prev-lang:kbd)".into(),
            "en:252 (ABC), set 656e3a323532".into(),
        );
        let mut apple = Dictionary::new();
        apple.insert(APPLE_NVRAM.into(), Value::Dictionary(add));
        // As an image an earlier reims-util made lists them, without csr-active-config: the
        // test checks it is added back.
        let deleted: Vec<Value> = ["boot-args", "prev-lang:kbd"]
            .iter()
            .map(|n| Value::String(n.to_string()))
            .collect();
        let mut deletes = Dictionary::new();
        deletes.insert(APPLE_NVRAM.into(), Value::Array(deleted));
        let mut nvram = Dictionary::new();
        nvram.insert("Add".into(), Value::Dictionary(apple));
        nvram.insert("Delete".into(), Value::Dictionary(deletes));
        let mut root = Dictionary::new();
        root.insert("NVRAM".into(), Value::Dictionary(nvram));
        root
    }

    fn nvram_options(prev_lang: &str) -> Options {
        Options {
            smbios: Smbios {
                model: "iMac20,1".into(),
                serial: "C02JT8YJPN5T".into(),
                mlb: "C02123456789ABCDE".into(),
                uuid: "00000000-0000-0000-0000-000000000000".into(),
                rom: "001122334455".into(),
            },
            timeout: 5,
            boot_args: "keepsyms=1".into(),
            prev_lang: prev_lang.into(),
            sip: true,
            cpuid_spoof: true,
            hide_vm: true,
            graphical_picker: true,
            show_picker: false,
            merge: Dictionary::new(),
        }
    }

    /// A merged dictionary changes the keys it has and keeps the others; an array or a value
    /// replaces what was there, and a key the config lacks is added.
    #[test]
    fn a_merged_plist_changes_only_its_keys() {
        let dict = |xml: &str| -> Dictionary {
            plist::from_bytes::<Value>(
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\">{xml}</plist>"
                )
                .as_bytes(),
            )
            .unwrap()
            .into_dictionary()
            .unwrap()
        };
        let mut base = dict(
            "<dict><key>Booter</key><dict><key>Quirks</key><dict>\
             <key>ProtectUefiServices</key><false/><key>SetupVirtualMap</key><false/>\
             </dict></dict><key>UEFI</key><dict><key>ReservedMemory</key><array>\
             <string>old</string></array><key>Audio</key><dict><key>AudioDevice</key>\
             <string></string></dict></dict></dict>",
        );
        let over = dict(
            "<dict><key>Booter</key><dict><key>Quirks</key><dict>\
             <key>ProtectUefiServices</key><true/></dict></dict><key>UEFI</key><dict>\
             <key>ReservedMemory</key><array><string>a</string><string>b</string></array>\
             <key>Output</key><dict><key>Resolution</key><string>1440x900@32</string></dict>\
             </dict></dict>",
        );
        merge(&mut base, &over);
        let at = |path: &[&str]| -> Value {
            let mut v = Value::Dictionary(base.clone());
            for k in path {
                v = v.as_dictionary().unwrap().get(k).unwrap().clone();
            }
            v
        };
        assert_eq!(
            at(&["Booter", "Quirks", "ProtectUefiServices"]),
            true.into()
        );
        assert_eq!(at(&["Booter", "Quirks", "SetupVirtualMap"]), false.into());
        assert_eq!(
            at(&["UEFI", "ReservedMemory"]),
            Value::Array(vec!["a".into(), "b".into()])
        );
        assert_eq!(at(&["UEFI", "Audio", "AudioDevice"]), "".into());
        assert_eq!(at(&["UEFI", "Output", "Resolution"]), "1440x900@32".into());
    }

    /// The identity reims-util prints, for the next image to be given, is the one the image holds.
    #[test]
    fn the_identity_told_is_the_merged_one() {
        let mut o = nvram_options("");
        assert_eq!(presented(&o), o.smbios);
        let mut generic = Dictionary::new();
        generic.insert("SystemSerialNumber".into(), "C02AAAAAPN5T".into());
        generic.insert("ROM".into(), Value::Data(vec![0x0a, 0xff, 0, 1, 2, 3]));
        generic.insert("ProcessorType".into(), 0.into());
        let mut info = Dictionary::new();
        info.insert("Generic".into(), Value::Dictionary(generic));
        o.merge
            .insert("PlatformInfo".into(), Value::Dictionary(info));
        let told = presented(&o);
        assert_eq!(told.serial, "C02AAAAAPN5T");
        assert_eq!(told.rom, "0AFF00010203");
        assert_eq!(told.mlb, o.smbios.mlb);
        assert_eq!(told.uuid, o.smbios.uuid);
    }

    #[test]
    fn prev_lang_empty_asks_the_installer() {
        // Whitespace alone is no language: it is trimmed to none.
        for lang in ["", " "] {
            let mut root = nvram_sample();
            apple_nvram(&mut root, &nvram_options(lang)).unwrap();
            let add = dict(&mut root, &["NVRAM", "Add", APPLE_NVRAM]).unwrap();
            assert!(!add.contains_key("prev-lang:kbd"), "{lang:?}");
            assert!(!add.contains_key("#INFO (prev-lang:kbd)"), "{lang:?}");
            // A name Delete lists but Add lacks is deleted at every boot, and the installer puts
            // the language it asked about in NVRAM: it must survive them.
            let delete = dict(&mut root, &["NVRAM", "Delete"]).unwrap();
            let names = delete.get(APPLE_NVRAM).and_then(Value::as_array).unwrap();
            assert!(
                !names.iter().any(|v| v.as_string() == Some("prev-lang:kbd")),
                "{lang:?}"
            );
            assert!(names.iter().any(|v| v.as_string() == Some("boot-args")));
            assert!(
                names
                    .iter()
                    .any(|v| v.as_string() == Some("csr-active-config"))
            );
        }
    }

    #[test]
    fn prev_lang_given_is_written_trimmed() {
        let mut root = nvram_sample();
        apple_nvram(&mut root, &nvram_options(" zh-Hans:252 ")).unwrap();
        let add = dict(&mut root, &["NVRAM", "Add", APPLE_NVRAM]).unwrap();
        assert!(!add.contains_key("#INFO (prev-lang:kbd)"));
        match add.get("prev-lang:kbd") {
            Some(Value::Data(d)) => assert_eq!(d.as_slice(), "zh-Hans:252".as_bytes()),
            v => panic!("prev-lang:kbd is {v:?}"),
        }
        // Deleted before it is added, so the image's value wins over what NVRAM holds.
        let delete = dict(&mut root, &["NVRAM", "Delete"]).unwrap();
        let names = delete.get(APPLE_NVRAM).and_then(Value::as_array).unwrap();
        assert_eq!(
            names
                .iter()
                .filter(|v| v.as_string() == Some("prev-lang:kbd"))
                .count(),
            1
        );
        // The rest of the list stays as an image an earlier reims-util made lists it.
        assert!(names.iter().any(|v| v.as_string() == Some("boot-args")));
        assert!(
            names
                .iter()
                .any(|v| v.as_string() == Some("csr-active-config"))
        );
    }

    /// The image's options from `reims-util opencore` and `args`, as reims-ctl runs it.
    fn options_from(args: &[&str]) -> Result<Options> {
        use clap::Parser;
        let argv = ["reims-util", "opencore"]
            .into_iter()
            .chain(args.iter().copied());
        let Some(crate::cli::Command::Opencore(a)) =
            crate::cli::Cli::try_parse_from(argv).unwrap().command
        else {
            panic!("not the opencore command");
        };
        crate::cli::opencore_options(&a).map(|o| o.config)
    }

    fn delete_names(root: &mut Dictionary) -> Vec<String> {
        let delete = dict(root, &["NVRAM", "Delete"]).unwrap();
        let names = delete.get(APPLE_NVRAM).and_then(Value::as_array).unwrap();
        names
            .iter()
            .map(|v| v.as_string().unwrap().to_string())
            .collect()
    }

    /// reims-ctl's two command lines: `--prev-lang <value>` where the image it renews set one,
    /// and no such argument where it set none.
    #[test]
    fn prev_lang_from_the_command_line() {
        let mut root = nvram_sample();
        let o = options_from(&["--prev-lang", "zh-Hans:252"]).unwrap();
        apple_nvram(&mut root, &o).unwrap();
        let add = dict(&mut root, &["NVRAM", "Add", APPLE_NVRAM]).unwrap();
        assert_eq!(
            add.get("prev-lang:kbd"),
            Some(&Value::Data(b"zh-Hans:252".to_vec()))
        );
        assert_eq!(
            delete_names(&mut root),
            ["boot-args", "csr-active-config", "prev-lang:kbd"]
        );

        // No argument, and an empty one, set none.
        for args in [&[][..], &["--prev-lang", ""], &["--prev-lang", " "]] {
            let mut root = nvram_sample();
            let o = options_from(args).unwrap();
            assert_eq!(o.prev_lang, "", "{args:?}");
            apple_nvram(&mut root, &o).unwrap();
            let add = dict(&mut root, &["NVRAM", "Add", APPLE_NVRAM]).unwrap();
            assert!(!add.contains_key("prev-lang:kbd"), "{args:?}");
            assert_eq!(
                delete_names(&mut root),
                ["boot-args", "csr-active-config"],
                "{args:?}"
            );
        }
    }

    #[test]
    fn prev_lang_well_formed_is_taken() {
        for (given, want) in [
            ("en-US:0", "en-US:0"),
            ("zh-Hans:252", "zh-Hans:252"),
            ("en:252", "en:252"),
            ("ru-RU:19456", "ru-RU:19456"),
            ("zh_TW:16896", "zh_TW:16896"),
            // A keyboard layout's number may be negative.
            ("en:-2", "en:-2"),
            (" en-GB:2 ", "en-GB:2"),
        ] {
            let o = options_from(&["--prev-lang", given]).unwrap();
            assert_eq!(o.prev_lang, want, "{given:?}");
        }
    }

    #[test]
    fn prev_lang_malformed_is_refused() {
        for given in [
            "english",
            "en-US",
            "en-US:",
            ":0",
            "en-US:zero",
            "en-US:0x10",
            "en-US:-",
            "en-US:0:1",
            "en US:0",
            "en-US: 0",
            "en-US:0 1",
            "9:0",
            "en\tUS:0",
            "en-US:0\u{7}",
            "ру-RU:252",
            "en-US:٢",
        ] {
            let e = match options_from(&["--prev-lang", given]) {
                Ok(o) => panic!("{given:?} was taken as {:?}", o.prev_lang),
                Err(e) => format!("{e:#}"),
            };
            assert!(e.contains("--prev-lang"), "{given:?}: {e}");
            assert!(e.contains(&format!("{given:?}")), "{given:?}: {e}");
        }
        // The command line takes a leading dash for an argument of its own, and refuses it.
        assert!(prev_lang("-US:0").is_err());
    }

    /// boot-args and csr-active-config are set as they were before a language could be left out,
    /// whether or not the image sets one.
    #[test]
    fn boot_args_and_sip_with_and_without_a_language() {
        for lang in ["", "en-US:0"] {
            for (sip, csr) in [(true, [0u8, 0, 0, 0]), (false, [0x67, 0, 0, 0])] {
                let mut root = nvram_sample();
                let mut o = nvram_options(lang);
                o.boot_args = " -v keepsyms=1 ".into();
                o.sip = sip;
                apple_nvram(&mut root, &o).unwrap();
                let add = dict(&mut root, &["NVRAM", "Add", APPLE_NVRAM]).unwrap();
                assert_eq!(
                    add.get("boot-args"),
                    Some(&Value::String("-v keepsyms=1".into())),
                    "{lang:?}"
                );
                assert_eq!(
                    add.get("csr-active-config"),
                    Some(&Value::Data(csr.to_vec())),
                    "{lang:?} {sip}"
                );
            }
        }
    }

    /// The Delete list as OpenCore 1.0.8's Sample.plist has it (boot-args and a name the image
    /// does not set), and a sample with no list for Apple's variables.
    #[test]
    fn delete_list_from_the_releases_sample() {
        let with = |list: Option<&[&str]>, lang: &str| {
            let mut root = nvram_sample();
            let delete = dict(&mut root, &["NVRAM", "Delete"]).unwrap();
            match list {
                Some(names) => {
                    let names = names.iter().map(|n| Value::String(n.to_string()));
                    delete.insert(APPLE_NVRAM.into(), Value::Array(names.collect()));
                }
                None => {
                    delete.remove(APPLE_NVRAM);
                }
            }
            apple_nvram(&mut root, &nvram_options(lang)).unwrap();
            delete_names(&mut root)
        };
        let sample = &["boot-args", "ForceDisplayRotationInEFI"][..];
        assert_eq!(
            with(Some(sample), ""),
            [
                "boot-args",
                "ForceDisplayRotationInEFI",
                "csr-active-config"
            ]
        );
        assert_eq!(
            with(Some(sample), "en-US:0"),
            [
                "boot-args",
                "ForceDisplayRotationInEFI",
                "csr-active-config",
                "prev-lang:kbd"
            ]
        );
        assert_eq!(with(None, ""), ["boot-args", "csr-active-config"]);
        assert_eq!(
            with(None, "en-US:0"),
            ["boot-args", "csr-active-config", "prev-lang:kbd"]
        );
        // A list that names the language twice names it once after, or not at all.
        let twice = &["prev-lang:kbd", "boot-args", "prev-lang:kbd"][..];
        assert_eq!(with(Some(twice), ""), ["boot-args", "csr-active-config"]);
        assert_eq!(
            with(Some(twice), "en-US:0"),
            ["boot-args", "csr-active-config", "prev-lang:kbd"]
        );
    }
}
