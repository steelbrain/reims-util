# Changelog

## Unreleased

- Installers download over 4 connections at once. Each connection fetches a run of the file's
  chunks and checks each chunk against Apple's chunklist before it writes it to the file; one
  whose run is done takes the second half of the longest run left. Where the server or the
  network refuses some of the connections, the others take their runs, down to one. An
  interrupted download has gaps: the next run checks every chunk that is there and fetches only
  the ones that fail. A server that ignores ranges gets the download on one connection.
- A connection that breaks off (a response cut short, a failed request, a 5xx, a damaged chunk)
  counts against its address, and new connections go to the host's other addresses first. In
  China some of the nodes Apple's CDN gives out end every response to a recovery image early,
  while others send it whole.
- Once two of a recovery image's addresses are bad, downloads go to the other CDNs Apple uses for
  these images. In China Apple's name for them is one CDN or another by turns, and the nodes of
  one of them end every response early. Only a download whose name server gave a node in China
  goes to other nodes there. If a node of another CDN refuses the file, the download goes on to
  the next.
- An OpenCore image named `.vmdk` is written as VMware attaches it: the raw image as
  `<name>-flat.vmdk` and VMware's descriptor of it (`monolithicFlat`) as `<name>.vmdk`.
  `offline-installer --vmdk` writes such a descriptor beside the installer image, naming the
  image where it is, so nothing is copied. It keeps one an earlier run wrote, and
  refuses a file of that name that is something else before it downloads anything.
- `opencore --merge-config PLIST` puts a plist's keys over the made config.plist last:
  dictionaries merge key by key, and anything else replaces what was there. It can be given more
  than once, merged in order.
- `offline-installer` says to install with the VM's network off: with one, Apple's installer can
  download an update while it installs, though the image holds all of macOS.
- `offline-installer --print-urls` prints the URLs of the installer's package and its chunklist,
  to download the package with a download manager, and `--package FILE` copies that file into the
  image instead of downloading it, checked chunk by chunk against Apple's chunklist. A file of
  another size is refused before anything is downloaded, one that differs is refused at the first
  chunk that does, and so is any file where Apple gives no chunklist to check it against.
- `opencore --add-dir DIR[,DEST]` copies a folder onto the image's volume, as `DEST` (a path from
  its root), for files to use from Recovery. It refuses links, a folder larger than the image, a
  file the image already has, and names FAT32 can't hold.
- An OpenCore image made again over an existing one keeps its disk and partition GUIDs, so the
  firmware's boot entry for it still finds it (VMware's firmware otherwise boots macOS from the
  VM's disk without OpenCore).
- On Windows the cache is `%LOCALAPPDATA%\reims-util` (unless `XDG_CACHE_HOME` is set), so
  reims-util runs from PowerShell and cmd, which set no `HOME`, and shares one cache with Git
  Bash. A cache Git Bash made before, `~/.cache/reims-util`, is no longer used: its files are
  downloaded again, and you can delete it.
- On Windows, with no `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY` set, downloads go through the
  proxy set in Windows (Internet Options, or a proxy tool's "system proxy" switch), if it is one
  address for all protocols. A setup script (PAC) is not read.
- The tests build and run on Windows: the ones that run `install-macos.sh` or hold a file lock
  as QEMU does run on Linux and macOS only.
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
