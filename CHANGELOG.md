# Changelog

## Unreleased

- A download that breaks off (a response cut short, a failed request, a 5xx, a damaged chunk)
  counts against the address its connection was on, and new connections go to the host's other
  addresses first. In China some of the nodes Apple's CDN gives out end every response to a
  recovery image early, while others send it whole.
- Installers download over 4 connections at once (`--connections N`, 1 to 16; 1 downloads in
  order on one, as before). Each connection fetches a run of the file's chunks and checks each
  chunk against Apple's chunklist as it completes; a connection whose run is done takes the
  second half of the longest run left, so none sits idle while another has chunks to fetch. A
  file a parallel download left behind fills out of order: the next run checks it chunk by chunk
  and fetches only the chunks that fail. A server that ignores ranges gets the download on one
  connection.
- reims-util's builds for Linux (x86-64 and arm64), macOS (Apple silicon) and Windows (x86-64)
  are published as GitHub releases: a nightly each day, a pre-release deleted 7 days after it is
  published, and a weekly each Monday, the latest release.
- `reims-util --version` prints the version of the commit it was built from, its committer date
  in UTC and the first 7 characters of its hash, as `2026-12-15.fbf681d`, instead of `0.1.0`. A
  build outside a git checkout prints `unversioned`.
- macOS 13 installed with the offline installer gets its first account's home folder and a desktop.
  Its installer sets the flag `restricted` on the root of the volume it installs a package onto,
  and `/Users`, `/Applications`, `/Library` and `/Volumes` took it from there, so System Integrity
  Protection refused every new folder in them and Setup Assistant didn't finish.
  `install-macos.sh` now clears the flag before it starts `startosinstall`. Run
  `offline-installer` again to give an image you already have this script.
- An offline installer image already there gets this reims-util's `install-macos.sh` when
  `offline-installer` runs again and finds its package whole, so an image made before the fix
  below gets the fixed script without a new download. Only the image's Installer volume's
  structures and the script are written, in place (a few MiB); the package, the partition table
  and the RECOVERY volume are not, and the package is checked again after the write. While a VM
  has the image open (QEMU's file lock, or on Windows its open file) the image is left as it is,
  with a note saying so.
- The offline installer's `install-macos.sh` no longer installs onto a link to `/`: where
  `/Volumes/Untitled` was a link to Recovery's own read-only system and the VM's disk had been
  erased under another name, it took that link and failed. It now takes `Macintosh HD` or
  `Untitled` only where it is a volume it can write to, and not a link, `/` or the installer's
  own volumes; failing both, it takes the one empty volume it can write to. Where there is no
  such volume, or several, or the volume given after the script's path is not one, it lists
  what `/Volumes` holds, with the command that installs onto each volume it can write to, empty
  or not, and installs nothing.
- OpenCore images boot with `clump_size=16` in their default boot-args, now
  `keepsyms=1 tlbto_us=0 vti=9 clump_size=16`: the guest kernel hands out pages in clumps of 16,
  so the guest memory the host imports for its GPU comes in fewer separate runs. A
  `--boot-args` of your own replaces the default, so add `clump_size=16` to it to keep this.
- OpenCore images no longer preset the installer's language: macOS's installer asks which
  language to use (a VM whose NVRAM already holds one keeps it without asking), and the
  language it puts in NVRAM survives the VM's boots. `--prev-lang en-US:0` starts it in
  English without asking, as every image did before; another value, as `prev-lang:kbd` holds
  it, such as `zh-Hans:252`, starts it in that language. A value that is not a language, a
  colon and a keyboard layout's number is refused. An image that sets a language deletes that
  NVRAM variable before it adds its own, so the image's value wins; an image that sets none
  leaves it off the delete list.
- OVMF's package, `edk2-ovmf-202608-1-any.pkg.tar.zst`, has a second source: the Arch Linux
  Archive's mirror at `umea.archive.pkgbuild.com`, tried when `archive.archlinux.org` fails. On
  2026-11-21 the archive answered nothing over IPv4 and a fresh install made no OVMF; the mirror
  served the same file, with the pinned SHA-256. The first source now gives up after 2 failed
  requests in a row instead of 10, so a dead host delays the download by about a minute and a
  half.
- When every source of the package fails, the error names each source and what it answered, and
  says where to put the file by hand: in `~/.cache/reims-util`, where it is used if its SHA-256
  matches the pin.
