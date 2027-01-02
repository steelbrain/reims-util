# reims-util

[![License: GPL-2.0-or-later OR LGPL-3.0-or-later](https://img.shields.io/badge/License-GPL--2.0--or--later%20OR%20LGPL--3.0--or--later-blue.svg)](LICENSE)

reims-util gets an x86-64 macOS VM ready to boot. It makes:

- **An OpenCore boot image**, with the OVMF firmware to boot it, set up for a q35 VM on KVM.
- **macOS installers** that `reims-ctl` takes as they are, from Apple and checked against Apple's
  own checksums and signatures:
  - an **online installer**, which installs the newest release of macOS 10.13 to 26 over the
    network;
  - an **offline installer**, which installs one exact release of macOS 11 to 26 with no network
    at all.

Downloads pick up where they stopped when they're interrupted.

It's made for [reims-vgpu](https://github.com/steelbrain/reims-vgpu)'s `reims-ctl`, and does the
job you'd otherwise use OSX-KVM or ULTMOS for. It's a single program with no other tools to
install, and it runs on Linux and macOS.

## Install

You need Rust 1.98.1 or later ([rustup.rs](https://rustup.rs)). Then:

```sh
cargo install --locked --git https://github.com/steelbrain/reims-util
```

Or, from a checkout, `cargo install --locked --path .`.

Or download a build from [Releases](https://github.com/steelbrain/reims-util/releases), for
Linux (x86-64 and arm64), macOS (Apple silicon) and Windows (x86-64). The latest release is the
weekly one, built from master each Monday; the pre-releases are nightly builds, each deleted 7
days after it's published. Each archive holds `reims-util`, and `SHA256SUMS` lists their hashes.
The Linux builds need glibc 2.41 or later (Debian 13's). On macOS, after unpacking, remove the
quarantine mark a browser gives a download, or macOS won't run it:
`xattr -dr com.apple.quarantine reims-util-<version>-macos-arm64`.

`reims-util --version` prints the version of the commit it's built from: its date in UTC and
the start of its hash, `2026-12-15.fbf681d`, which is a release's name too.

## Make a VM with reims-ctl

```sh
mkdir -p ~/vms/mac && cd ~/vms/mac
reims-util opencore                     # OpenCore.qcow2, OVMF_CODE.fd and OVMF_VARS.fd
reims-util online-installer tahoe       # macOS-Tahoe-online-installer.dmg
reims-ctl create mac --opencore OpenCore.qcow2 \
  --installer macOS-Tahoe-online-installer.dmg --start
```

`reims-ctl` copies the OpenCore image into the VM, finds OVMF beside it, and takes the installer
as it is. OpenCore boots "macOS Base System" with no picker, and you're in macOS
Recovery: erase the VM's disk in Disk Utility, then pick Reinstall macOS, which downloads the rest
from Apple.

## Use it interactively

Run `reims-util` with no arguments. A small interface opens at the bottom of your terminal (it
doesn't take over the screen): pick a job, fill in its form, and press Enter to start it. Esc
stops a download (press it again to leave without waiting), and starting it again picks up where
it left off. What each job wrote, or why it failed, stays in your terminal once you quit.

## Use it from the command line

Everything the interface does is a command too, which is what scripts and `reims-ctl` use.

### OpenCore and OVMF

```sh
reims-util opencore -o OpenCore.qcow2
```

This writes a 128 MiB disk image with OpenCore 1.0.8 on its EFI partition: qcow2 for a `.qcow2`
name, and a raw disk image for anything else (`.img`) but a `.vmdk` name. That one gives VMware
Workstation a disk of two files, which have to stay in one folder: `OpenCore-flat.vmdk`, the raw
image, and `OpenCore.vmdk`, VMware's descriptor of it, which you attach. `reims-ctl` takes a qcow2
or raw image, not the descriptor. Beside the image go `OVMF_CODE.fd` and
`OVMF_VARS.fd`, with OVMF's licenses. What goes in them is downloaded from pinned sources
(OpenCore's release and a commit of its picker icons and boot chime, OcBinaryData, from GitHub;
OVMF from Arch Linux's `edk2-ovmf` package), checked against the hashes reims-util knows, and
cached in `~/.cache/reims-util` (on Windows `%LOCALAPPDATA%\reims-util`), so it's only
downloaded once.

Each image gets a Mac identity of its own: a serial number, logic board serial (MLB), system UUID
and ROM, which it prints when it's done. Keep them if you'll want the same identity in another
image (`--serial`, `--mlb`, `--uuid`, `--rom`). The model is an iMac20,1 unless you ask for
another with `--model`:

| Model      | Runs                 |
| ---------- | -------------------- |
| iMac20,1   | macOS 10.15.6 to 26  |
| iMacPro1,1 | macOS 10.13 to 15    |

What's in the image, and why:

- **Only the kexts you add** with `--add-kext` ([below](#adding-kexts)), such as reims-vgpu's
  guest kexts. There are no others: QEMU's `isa-applesmc` is the SMC.
- **The drivers a VM boots with**: OpenRuntime, OpenHfsPlus (recovery images and installers are
  HFS+), OpenPartitionDxe (for older recovery images) and ResetNvramEntry.
- **No boot picker**: OpenCore boots the default entry, the disk macOS last chose as its startup
  disk. `--show-picker` shows it at every boot: the graphical one, OpenCanopy, with the GoldenGate
  icons. Pick with the arrow keys, Tab and Enter; it has no mouse pointer in a VM.
  `--text-picker` gives OpenCore's text list instead.
- **The boot chime**, which plays on the VM's Intel HD Audio controller when it has one (QEMU's
  `ich9-intel-hda` with an `hda-output` codec). Turning off "Play sound on startup" in macOS's
  Sound settings silences it.
- **One ACPI table**, with the `EC` and `USBX` devices macOS looks for.
- **The CPU reported as a Skylake-SP**, which every macOS from 10.13 to 26 knows, whatever CPU
  model the VM has. `--no-cpuid-spoof` turns that off.
- **macOS doesn't see it runs in a VM**, so iCloud and the App Store let you sign in.
  `--show-vm` turns that off.
- **System Integrity Protection on**, as on a real Mac. `--disable-sip` turns it off.
- **The installer's language left to it**: macOS's installer asks which language to use, and
  puts the answer in NVRAM, which keeps it through the VM's boots — a VM whose NVRAM holds one
  already boots in it without asking. `--prev-lang en-US:0` starts a fresh installer in one
  instead, as a Mac's `prev-lang:kbd` names it (`zh-Hans:252` for a Chinese one).

`--timeout` sets how long a shown picker waits (0 waits for you), `--boot-args` the kernel's boot
arguments, and `--verbose-boot` shows the kernel's messages while it boots.
`reims-util opencore --help` lists the rest.

#### Changing config.plist

`--merge-config` puts the keys of a plist of your own over the config.plist reims-util makes, for
what a VM other than q35 on KVM needs. A dictionary merges key by key, so a plist that sets
`Booter > Quirks > ProtectUefiServices` changes that key and keeps the others; anything else, a
value or an array, takes the place of what was there, so one that gives `UEFI > ReservedMemory`
gives the whole list. Repeat it for more plists, merged in the order you give them.

reims-util doesn't check these keys: a misspelled one or a value of the wrong type goes into the
image as it is, and OpenCore may ignore it or not boot. A list of yours also takes the place of what
other options put there: `Kernel > Add` replaces the kexts of `--add-kext`, and `Kernel > Patch` the
patches that hide the VM. When `reims-ctl` makes a VM's OpenCore image again, the new one is without
your keys.

```sh
reims-util opencore -o OpenCore.qcow2 --merge-config mine.plist
```

#### Adding kexts

`--add-kext` puts a kext bundle of your own in the image. Repeat it for more: they load in the
order you give them, so give a kext after the ones it links against.

```sh
reims-util opencore -o OpenCore.qcow2 \
  --add-kext ~/kexts/Loader.kext --add-kext ~/kexts/Plugin.kext,25.4.0
```

Each value is `PATH[,MIN[,MAX]]`: the bundle, then the Darwin versions it loads on, as OpenCore's
MinKernel and MaxKernel take them (25.4.0 is macOS 26.4). A version left out is no bound, so
Loader.kext above loads on every macOS, and Plugin.kext on macOS 26.4 and later. The bundle is
copied whole into `EFI/OC/Kexts`, without its dotfiles, and OpenCore loads the executable its
Info.plist names, or none for a kext with no code. reims-util refuses a kext with the name or
bundle identifier of one given before it (the image's FAT32 partition doesn't tell names apart by
case), and one that links against a kext given after it.

#### Adding files

`--add-dir` copies a folder onto the image's volume, such as scripts to run from Recovery:

```sh
reims-util opencore -o OpenCore.qcow2 --add-dir ~/vm-setup,Setup
```

The value is `DIR[,DEST]`: the folder, and its path on the volume, by default the folder's own
name at the volume's root. A folder with a comma in its path needs a DEST. Repeat it for more
folders; several can go into one. In Recovery, `diskutil mount OPENCORE` mounts the volume.

The folder may hold files and folders, up to the image's 128 MiB, and no links. reims-util
refuses a file the image already has (FAT32 doesn't tell names apart by case) and a name FAT32
can't hold, such as one with a colon.

### Online installers

```sh
reims-util online-installer list
reims-util online-installer sonoma -o ~/vms/mac
```

An online installer is Apple's recovery image for a macOS, as a Mac's Internet Recovery gets it:
about 1 GB, written as `macOS-<name>-online-installer.dmg`. A VM boots it into macOS Recovery,
whose Reinstall macOS downloads and installs the newest release of that macOS. Name a version by
name (`sonoma`, `big-sur`), number (`14`, `10.15`) or `latest`. The image is checked against its
chunklist, which Apple signs, 10 MiB at a time, so what you get is byte for byte what Apple made.

### Offline installers

```sh
reims-util offline-installer list
reims-util offline-installer 26.6.2 -o ~/vms/mac
```

Recovery always installs the newest release of its macOS, downloaded as it goes. To install a
particular one, such as 26.6.2 when 26.7.1 is out, or to install with no network, make an offline
installer: a disk image, `macOS-<name>-<version>-<build>-offline-installer.img`, of 13 to 20 GB.
It holds the recovery image of that macOS, which OpenCore boots as it would from a USB stick, and
Apple's full installer for that release, with a script that installs it, on an HFS+ volume named
Installer: Recovery mounts HFS+ by itself on every macOS from 11 to 26, while the Recovery of
macOS 14 and 15 mounts no exFAT or FAT32 volume by itself.

`offline-installer list` shows the releases Apple's software update catalog has for Intel Macs;
macOS 27 runs on Apple silicon only, so it isn't there. Name one by version (`26.6.2`, or `26` for
the newest 26), build (`25G83`), name (`tahoe`, for the newest Tahoe), Apple's product ID
(`140-93587`) or `latest`. Both of its files are downloaded straight into their places in the
image, each checked against Apple's chunklist for it, so the installer, up to 18 GB, is never on
your disk twice.

```sh
reims-ctl create mac --opencore OpenCore.qcow2 --network false \
  --installer macOS-Tahoe-26.6.2-25G83-offline-installer.img --start
```

The image holds all of macOS, but with a network Apple's installer can still download an update
while it installs, which reims-util can't turn off. `--network false` makes the VM without one. Once
macOS is installed, `reims-ctl set mac --network` turns it on from the VM's next start. In another
VM program, disconnect the VM's network card for the install.

reims-ctl uses the image where it is, read-only, so it isn't copied again. For VMware Workstation,
`--vmdk` also writes `macOS-…-offline-installer.vmdk` beside the image: VMware's descriptor of it,
which attaches the image as a disk where it is. Keep the two in one folder. A file of that name
that is no descriptor of the image is left alone, and the command fails before it downloads
anything. Once you're in Recovery:

1. Open Disk Utility and erase the VM's disk as APFS. You can leave its name as it is.
2. Quit Disk Utility, open Utilities > Terminal, and run:

   ```sh
   sh /Volumes/Installer/install-macos.sh
   ```

The script puts "Install macOS ….app" on the disk you erased and starts it; the VM restarts
into the installer, and goes on from there as any macOS install does.

### Faster downloads

An installer downloads over 4 connections at once. Each fetches its own chunks of the file and
checks each one against Apple's chunklist before it writes it into the file. If the server or
your network refuses some of the connections, the download goes on with the others.

Apple's CDN gives several addresses, and some can be bad: in China, some send only the first
mebibyte of a recovery image, or nothing. When a connection breaks off, the next ones go to the
other addresses first. Once two of a recovery image's addresses are bad, they go to the other
CDNs Apple uses for these images. If every address is bad, the download fails: use a proxy or
another DNS server.

### Proxies

Downloads go through the proxy in `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY`. On Windows, when
none of them is set, they go through the proxy set in Windows, if it is one address for all
protocols. A setup script (PAC) and a proxy set for one protocol alone are not used.

### Download managers

You can download an offline installer's package, the bulk of it, with a download manager.
`--print-urls` prints Apple's URL for it and for its chunklist, and `--package FILE` copies the
file you downloaded into the image. Each chunk is checked against Apple's chunklist, and a file
that differs anywhere is refused. The recovery image is still downloaded.

```sh
reims-util offline-installer 26.7.1 --print-urls
reims-util offline-installer 26.7.1 --package ~/Downloads/InstallAssistant.pkg
```

### Interrupted downloads

An installer is written as a `.part` file next to where it ends up. If it stops, whether you
pressed Ctrl-C, the network dropped or the machine went to sleep, run the same command again:
what's there is checked against Apple's chunklists and the download continues from there. An
installer that's already complete and checks out isn't downloaded again, and one that doesn't is
repaired. An offline installer whose recovery image Apple has since replaced is left as it is: it
still boots, and a VM may be using it. One an earlier reims-util made, with its installer on an
exFAT volume, is made again with the installer it already holds, which is checked as a download
is, rather than downloaded again; the old image is replaced once the new one checks out.

### For scripts

`--json` prints progress and the result as JSON lines on stdout. The last line is either
`{"event":"done","result":{…}}`, with what was written (and for `opencore`, the identity it
made, and in `kexts` the bundles it carries, in the order they load) or, for `list`, the
versions, or `{"event":"error","message":"…"}`.

```sh
reims-util --json online-installer tahoe -o ~/vms/mac
```

## License

reims-util is licensed under GPL-2.0-or-later OR LGPL-3.0-or-later; see [LICENSE](LICENSE). The
serial number tables come from OpenCorePkg's macserial, under its BSD-3-Clause license.
OpenCore, its picker icons and chime (OcBinaryData), and OVMF, which reims-util downloads, keep
their own licenses.
