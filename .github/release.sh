#!/usr/bin/env bash
#
# The steps of the release workflow (.github/workflows/release.yml) that are more than a command:
#
#   .github/release.sh version
#       HEAD's version: its committer date in UTC and the first 7 characters of its hash,
#       2026-12-15.fbf681d, as reims-util's build reads it (src/build_version.rs).
#   .github/release.sh package PLATFORM VERSION STAGE OUT
#       The archive of the reims-util `cargo install --root STAGE` installed, written into OUT as
#       reims-util-VERSION-PLATFORM.tar.gz, or .zip on Windows; prints the archive's path. Beside
#       the program it holds its licence (LICENSE, LICENSES/) and VERSION, which names the commit.
#   .github/release.sh check ARCHIVE PLATFORM VERSION
#       Unpacks ARCHIVE into an empty directory and runs it there, with no checkout: its
#       --version must print VERSION, and `--json online-installer list`, which reims-ctl runs
#       and which reaches no network, must end in its list.
#   .github/release.sh routes ARCHIVE PLATFORM VERSION
#       This commit built as a user builds it, with no version given, so each build reads it from
#       git: by `cargo install --path` of this checkout, as README.md's install from a checkout,
#       and by `cargo install --git --rev` of the commit from GitHub, as reims-vgpu's reims-ctl
#       installs it. Each must print ARCHIVE's version line.
#   .github/release.sh notes weekly|nightly VERSION COMMIT
#       A release's notes.
#   .github/release.sh last-weekly < LISTING
#       The tag of the newest weekly release in LISTING, `gh release list --json
#       tagName,isPrerelease,isDraft,publishedAt`; nothing where there is none.
#   .github/release.sh weekly-due NOW < LISTING
#       Whether a weekly release is due at NOW (seconds since the epoch), true or false: on a
#       Monday in UTC, and on any day once the newest weekly in LISTING was published more than 7
#       days before, so a week whose Monday run failed still gets one. Whether master's head has
#       it already is the workflow's check, by its tag.
#   .github/release.sh prune-select NOW KEEP < LISTING
#       The nightly releases in LISTING to delete at NOW (seconds since the epoch), a tag a line:
#       those published more than 7 days before NOW, but KEEP, the nightly of master's head.
#   .github/release.sh prune-selftest
#       prune-select, last-weekly and weekly-due on listings of weeklies and nightlies of every
#       kind, against their answers.
#   .github/release.sh publish nightly|weekly VERSION COMMIT DIR [--dry-run]
#       Publishes the release of COMMIT with the files in DIR (the four archives and SHA256SUMS
#       over them): the nightly, tagged nightly-VERSION and marked as a pre-release, or the
#       weekly, tagged VERSION, marked as the latest release, with GitHub's notes since the last
#       weekly after its own. With --dry-run, prints the command instead.
#   .github/release.sh prune VERSION [--dry-run]
#       Deletes, with their tags, the nightly releases prune-select picks at this moment, keeping
#       nightly-VERSION, the nightly of master's head. With --dry-run, prints them instead.
#   .github/release.sh rehearse VERSION COMMIT DIR
#       A publish done for real and read back, only in the workflow's run on a push to
#       steelbrain/release-rehearsal: the release rehearsal-VERSION of COMMIT, a pre-release with
#       the files in DIR (as publish takes them) and the nightly's notes; then that it is a
#       pre-release, holds those files at their sizes, its tag is at COMMIT, and the smallest
#       archive, downloaded from it, has the SHA-256 SHA256SUMS lists.
#   .github/release.sh rehearsal-cleanup VERSION
#       Deletes the release rehearsal-VERSION and its tag, where they exist, in that same run
#       alone, and reads back that neither does.
#
# A platform is linux-x86_64, linux-arm64, macos-arm64 or windows-x86_64.
# publish and prune change GitHub's releases only in the workflow's run on its schedule, on
# master (GITHUB_EVENT_NAME and GITHUB_REF, which GitHub sets), whose steps alone run them without
# --dry-run; anywhere else they stop before any change. rehearse and rehearsal-cleanup change them
# only in its run on a push to steelbrain/release-rehearsal, and stop anywhere else. A rehearsal's
# tag, rehearsal-VERSION, is neither a weekly's nor a nightly's, so prune and last-weekly never
# take it.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# A weekly's tag is the version; a nightly's is the version after `nightly-`.
VERSION_RE='[0-9]{4}-[0-9]{2}-[0-9]{2}\.[0-9a-f]{7}'
# The newest glibc a Linux archive may need: Debian 13's, the system release.yml builds the Linux
# archives on, so that they run there and on the distributions with a newer glibc. release.yml
# names Debian 13's image by its digest, which moves with this and only with it.
GLIBC_FLOOR=2.41

die() {
  echo "release.sh: $*" >&2
  exit 1
}

# native PATH: PATH as a Windows program takes it, on Windows; else as it is.
native() {
  if command -v cygpath >/dev/null; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

# unix PATH: PATH as this bash takes it, from a Windows path on Windows; else as it is.
unix() {
  if command -v cygpath >/dev/null; then cygpath -u "$1"; else printf '%s' "$1"; fi
}

# exe PLATFORM: a program's file name's suffix on PLATFORM, .exe on Windows.
exe() {
  if [[ $1 == windows-* ]]; then printf .exe; fi
}

version() {
  local hash time day
  read -r hash time < <(git -C "$ROOT" show -s --no-show-signature --format='%H %ct' HEAD)
  day=$(date -u -d "@$time" +%Y-%m-%d 2>/dev/null || date -u -r "$time" +%Y-%m-%d)
  echo "$day.${hash:0:7}"
}

package() { # PLATFORM VERSION STAGE OUT
  local platform=$1 version=$2 stage out exe name root f
  stage=$(unix "$3") out=$(unix "$4") exe=$(exe "$platform")
  name=reims-util-$version-$platform
  root=$out/$name
  [[ ! -e $root ]] || die "$root exists"
  [[ -f $stage/bin/reims-util$exe ]] || die "the install has no reims-util$exe"
  mkdir -p "$root"
  cp "$stage/bin/reims-util$exe" "$ROOT/LICENSE" "$root/"
  cp -R "$ROOT/LICENSES" "$root/"
  {
    echo "reims-util $version"
    echo "commit $(git -C "$ROOT" rev-parse HEAD)"
    echo "platform $platform"
  } >"$root/VERSION"
  echo "== $name" >&2
  cat "$root/VERSION" >&2
  (cd "$root" && find . -type f | sort | sed 's|^\./||') >&2
  if [[ $platform == windows-* ]]; then
    # Windows' own tar, which writes a zip that Explorer opens.
    /c/Windows/System32/tar.exe -a -c -f "$(native "$out/$name.zip")" -C "$(native "$out")" "$name"
    f=$out/$name.zip
  else
    # macOS' tar with no AppleDouble files and no extended attributes, a quarantine among them.
    local mac=()
    [[ $platform != macos-* ]] || mac=(--no-mac-metadata)
    COPYFILE_DISABLE=1 tar "${mac[@]}" -C "$out" -czf "$out/$name.tar.gz" "$name"
    f=$out/$name.tar.gz
  fi
  echo "$f"
}

# unpack ARCHIVE PLATFORM VERSION DIR: unpacks ARCHIVE into DIR; prints the directory it holds.
unpack() {
  local archive platform=$2 version=$3 dir=$4 root
  archive=$(unix "$1")
  if [[ $platform == windows-* ]]; then
    /c/Windows/System32/tar.exe -x -f "$(native "$archive")" -C "$(native "$dir")"
  else
    tar -C "$dir" -xzf "$archive"
  fi
  root=$dir/reims-util-$version-$platform
  [[ -d $root ]] || die "the archive holds no reims-util-$version-$platform"
  echo "$root"
}

check() { # ARCHIVE PLATFORM VERSION
  local platform=$2 version=$3 dir root bin out
  dir=$(mktemp -d "$(unix "${RUNNER_TEMP:-/tmp}")/unpacked.XXXXXX")
  root=$(unpack "$1" "$platform" "$version" "$dir")
  bin=$root/reims-util$(exe "$platform")
  cd "$dir"
  out=$("$bin" --version)
  echo "$out"
  [[ $out == "reims-util $version" ]] || die "reims-util --version says $out, not reims-util $version"
  out=$("$bin" --json online-installer list)
  out=${out##*$'\n'}
  echo "${out:0:100}..."
  [[ $out == '{"event":"done","result":['*'"slug":"tahoe"'* ]] ||
    die "reims-util --json online-installer list ends in no list of versions: $out"
  if [[ $platform == macos-* ]]; then
    echo "check: built for macOS $(otool -l "$bin" | awk '$1 == "minos" { print $2 }') or later"
  fi
  echo "check: $root is usable as unpacked"
}

routes() { # ARCHIVE PLATFORM VERSION
  local platform=$2 version=$3 dir root exe archive commit repo how line
  exe=$(exe "$platform")
  dir=$(mktemp -d "$(unix "${RUNNER_TEMP:-/tmp}")/routes.XXXXXX")
  mkdir -p "$dir/unpacked"
  root=$(unpack "$1" "$platform" "$version" "$dir/unpacked")
  archive=$("$root/reims-util$exe" --version)
  commit=$(git -C "$ROOT" rev-parse HEAD)
  repo=${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-steelbrain/reims-util}
  # No version given, so each build reads it from git, each in a target directory of its own,
  # built from nothing.
  unset REIMS_UTIL_VERSION
  echo "::group::cargo install --path"
  CARGO_TARGET_DIR=$(native "$dir/path-target") cargo install --locked \
    --path "$(native "$ROOT")" --root "$(native "$dir/path")"
  echo "::endgroup::"
  echo "::group::cargo install --git $repo --rev $commit"
  CARGO_TARGET_DIR=$(native "$dir/git-target") cargo install --locked \
    --git "$repo" --rev "$commit" --root "$(native "$dir/git")" reims-util
  echo "::endgroup::"
  echo "the release archive: $archive"
  for how in path git; do
    line=$("$dir/$how/bin/reims-util$exe" --version)
    echo "cargo install --$how: $line"
    [[ $line == "$archive" ]] || die "cargo install --$how's build prints $line, not $archive"
  done
  echo "routes: the two builds print the release archive's version line"
}

notes() { # weekly|nightly VERSION COMMIT
  local kind=$1 version=$2 commit=$3
  case $kind in
    weekly) echo "reims-util $version, the weekly release, built from master at $commit." ;;
    nightly)
      echo "reims-util $version, a nightly build of master at $commit. Nightly builds are"
      echo "pre-releases, each deleted 7 days after it is published, except the build of master's"
      echo "newest commit, which stays while master does not move."
      ;;
    *) die "notes: $kind is neither weekly nor nightly" ;;
  esac
  cat <<EOF

Each archive holds reims-util, its licence (LICENSE and LICENSES/), and VERSION, which names the
commit. SHA256SUMS lists the archives' SHA-256 hashes.

- Linux binaries are built on Debian 13. They need glibc $GLIBC_FLOOR or later, Debian 13's.
- macOS binaries are for Apple silicon, ad-hoc signed, not notarized. A browser marks a download
  as quarantined, and macOS then refuses to run the program; after unpacking, remove the mark
  with:
  xattr -dr com.apple.quarantine reims-util-$version-macos-arm64
- Windows binaries carry their C runtime, and need nothing else installed.

Source: the source of every binary here is this tag of https://github.com/steelbrain/reims-util.
EOF
}

last_weekly() {
  jq -r --arg re "^$VERSION_RE\$" '
    [.[] | select((.isPrerelease | not) and (.isDraft | not) and (.tagName | test($re)))]
    | sort_by(.publishedAt) | last | .tagName // empty'
}

weekly_due() { # NOW
  jq -r --argjson now "$1" --arg re "^$VERSION_RE\$" '
    [.[] | select((.isPrerelease | not) and (.isDraft | not) and (.tagName | test($re)))]
    | (sort_by(.publishedAt) | last) as $last
    | ($now | gmtime | .[6]) == 1
      or ($last != null and ($last.publishedAt | fromdateiso8601) < $now - 7 * 86400)'
}

prune_select() { # NOW KEEP
  jq -r --argjson now "$1" --arg keep "$2" --arg re "^nightly-$VERSION_RE\$" '
    .[]
    | select(.isPrerelease and (.isDraft | not) and (.tagName | test($re)) and .tagName != $keep)
    | select((.publishedAt | fromdateiso8601) < $now - 7 * 86400)
    | .tagName'
}

prune_selftest() {
  local listing now got want
  # Run at 2026-12-15 08:00 UTC, with master's head at the nightly of 2026-12-01, which an idle
  # master keeps.
  now=1797321600
  listing='[
    {"tagName": "2026-12-01.1111111", "isPrerelease": false, "isDraft": false, "publishedAt": "2026-12-01T08:10:00Z"},
    {"tagName": "2026-11-01.2222222", "isPrerelease": false, "isDraft": false, "publishedAt": "2026-11-01T08:10:00Z"},
    {"tagName": "2026-11-15.3333333", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-11-15T08:10:00Z"},
    {"tagName": "nightly-2026-12-01.aaaaaaa", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-12-01T08:10:00Z"},
    {"tagName": "nightly-2026-12-02.bbbbbbb", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-12-02T08:10:00Z"},
    {"tagName": "nightly-2026-12-07.ccccccc", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-12-07T09:00:00Z"},
    {"tagName": "nightly-2026-12-08.ddddddd", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-12-08T08:30:00Z"},
    {"tagName": "nightly-2026-12-14.eeeeeee", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-12-14T08:10:00Z"},
    {"tagName": "nightly-2026-11-20.fffffff", "isPrerelease": false, "isDraft": false, "publishedAt": "2026-11-20T08:10:00Z"},
    {"tagName": "nightly-manual", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-11-01T08:10:00Z"},
    {"tagName": "nightly-2026-11-02.9999999", "isPrerelease": true, "isDraft": true, "publishedAt": null},
    {"tagName": "v0.1.0", "isPrerelease": false, "isDraft": false, "publishedAt": "2026-10-01T00:00:00Z"},
    {"tagName": "rehearsal-2026-11-01.4444444", "isPrerelease": true, "isDraft": false, "publishedAt": "2026-11-01T08:10:00Z"},
    {"tagName": "rehearsal-2026-12-10.5555555", "isPrerelease": false, "isDraft": false, "publishedAt": "2026-12-10T08:10:00Z"}
  ]'
  got=$(prune_select "$now" nightly-2026-12-01.aaaaaaa <<<"$listing")
  want=$'nightly-2026-12-02.bbbbbbb\nnightly-2026-12-07.ccccccc'
  echo "prune-selftest: of a listing of weeklies, nightlies and other tags, at 2026-12-15 08:00 UTC, it deletes:"
  echo "  ${got//$'\n'/$'\n'  }"
  [[ $got == "$want" ]] || die "prune-selftest: it should delete exactly: ${want//$'\n'/ }"
  got=$(last_weekly <<<"$listing")
  [[ $got == 2026-12-01.1111111 ]] || die "prune-selftest: the last weekly is $got, not 2026-12-01.1111111"
  echo "prune-selftest: the last weekly is $got"
  # When a weekly is due: a listing, a moment, the answer. The listing's newest weekly was
  # published on Tuesday 2026-12-01 at 08:10 UTC; its nightlies, its weekly marked as a
  # pre-release, its draft and its rehearsals never count (one published on 2026-12-10 would
  # make the weekly not due on 2026-12-15).
  local nightlies case at
  nightlies=$(jq -c '[.[] | select(.tagName | startswith("nightly-"))]' <<<"$listing")
  while read -r case at want; do
    case $case in
      listing) got=$(weekly_due "$at" <<<"$listing") ;;
      empty) got=$(weekly_due "$at" <<<'[]') ;;
      nightlies) got=$(weekly_due "$at" <<<"$nightlies") ;;
    esac
    echo "  weekly due at $(date -u -d "@$at" '+%a %F %R' 2>/dev/null || date -u -r "$at" '+%a %F %R') with $case: $got"
    [[ $got == "$want" ]] || die "prune-selftest: a weekly due at $at with $case is $got, not $want"
  done <<'CASES'
listing 1796198400 false
listing 1796630400 true
listing 1796717100 false
listing 1796717700 true
listing 1797148800 true
listing 1797321600 true
empty 1796630400 true
empty 1797321600 false
nightlies 1797321600 false
nightlies 1796630400 true
CASES
  echo "prune-selftest: ok"
}

# scheduled WHAT: stops WHAT unless this runs in the workflow's run on its schedule, on master.
scheduled() {
  [[ ${GITHUB_EVENT_NAME:-} == schedule && ${GITHUB_REF:-} == refs/heads/master ]] ||
    die "$1 changes releases only in the release workflow's run on its schedule, on master; this is ${GITHUB_EVENT_NAME:-no workflow run} on ${GITHUB_REF:-no ref}: give --dry-run"
}

# rehearsing WHAT: stops WHAT unless this is the release workflow's run on a push to
# steelbrain/release-rehearsal, the one run that makes and deletes a rehearsal release.
rehearsing() {
  [[ ${GITHUB_EVENT_NAME:-} == push && ${GITHUB_REF:-} == refs/heads/steelbrain/release-rehearsal ]] ||
    die "$1 makes and deletes a rehearsal release only in the release workflow's run on a push to steelbrain/release-rehearsal; this is ${GITHUB_EVENT_NAME:-no workflow run} on ${GITHUB_REF:-no ref}"
}

# run DRY COMMAND...: COMMAND, or with DRY set, the command printed as a shell would read it.
run() {
  local dry=$1
  shift
  if [[ -n $dry ]]; then
    printf 'would run:'
    printf ' %q' "$@"
    echo
  else
    "$@"
  fi
}

publish() { # nightly|weekly VERSION COMMIT DIR [--dry-run]
  local kind=$1 version=$2 commit=$3 dir=$4 dry='' tag files notes args last
  [[ ${5:-} == --dry-run ]] && dry=1
  [[ -n $dry ]] || scheduled publish
  files=("$dir"/*)
  [[ -f $dir/SHA256SUMS && ${#files[@]} -ge 2 ]] || die "$dir holds no archives and SHA256SUMS"
  notes=$(mktemp)
  notes "$kind" "$version" "$commit" >"$notes"
  case $kind in
    nightly)
      tag=nightly-$version
      args=(--prerelease --latest=false --title "$tag" --notes-file "$notes")
      ;;
    weekly)
      tag=$version
      last=$(gh release list --limit 1000 --exclude-drafts --exclude-pre-releases \
        --json tagName,isPrerelease,isDraft,publishedAt | last_weekly)
      # GitHub's generated notes list the pull requests since the last weekly. The first
      # weekly has none before it, so it carries only its own notes: generated from no
      # start, the list would run over the whole history.
      args=(--latest --title "$tag" --notes-file "$notes")
      [[ -z $last ]] || args+=(--generate-notes --notes-start-tag "$last")
      ;;
    *) die "publish: $kind is neither nightly nor weekly" ;;
  esac
  echo "== the $kind release's notes, before GitHub's"
  cat "$notes"
  run "$dry" gh release create "$tag" "${files[@]}" --target "$commit" "${args[@]}"
  rm -f "$notes"
  [[ -z $dry ]] || return 0
  # Read back: a nightly is a pre-release and a weekly is not.
  local pre
  pre=$(gh release view "$tag" --json isPrerelease --jq .isPrerelease)
  [[ ($kind == nightly && $pre == true) || ($kind == weekly && $pre == false) ]] ||
    die "the $kind release $tag reads isPrerelease $pre"
  echo "published $tag (isPrerelease $pre)"
}

prune() { # VERSION [--dry-run]
  local keep=nightly-$1 dry='' tags tag
  [[ ${2:-} == --dry-run ]] && dry=1
  [[ -n $dry ]] || scheduled prune
  tags=$(gh release list --limit 1000 --json tagName,isPrerelease,isDraft,publishedAt |
    prune_select "$(date -u +%s)" "$keep")
  [[ -n $tags ]] || { echo "no nightly is older than 7 days, but $keep, which stays"; return 0; }
  while read -r tag; do
    run "$dry" gh release delete "$tag" --yes --cleanup-tag
  done <<<"$tags"
}

rehearse() { # VERSION COMMIT DIR
  local version=$1 commit=$2 dir=$3 tag notes files got want pre at small tmp sum listed
  rehearsing rehearse
  tag=rehearsal-$version
  files=("$dir"/*)
  [[ -f $dir/SHA256SUMS && ${#files[@]} == 5 ]] ||
    die "rehearse: $dir holds ${#files[@]} files, not the four archives and SHA256SUMS"
  notes=$(mktemp)
  notes nightly "$version" "$commit" >"$notes"
  gh release create "$tag" "${files[@]}" --target "$commit" --prerelease --latest=false \
    --title "$tag" --notes-file "$notes"
  rm -f "$notes"
  pre=$(gh release view "$tag" --json isPrerelease --jq .isPrerelease)
  [[ $pre == true ]] || die "rehearse: $tag reads isPrerelease $pre"
  # Each file by its name and its size in bytes.
  got=$(gh release view "$tag" --json assets --jq '.assets[] | "\(.name) \(.size)"' | sort)
  want=$(find "$dir" -mindepth 1 -maxdepth 1 -type f -printf '%f %s\n' | sort)
  [[ $got == "$want" ]] || die "rehearse: $tag holds ${got//$'\n'/, }, not ${want//$'\n'/, }"
  at=$(git -C "$ROOT" ls-remote --tags --refs origin "refs/tags/$tag" | cut -f1)
  [[ $at == "$commit" ]] || die "rehearse: the tag $tag is at ${at:-nothing}, not $commit"
  small=$(find "$dir" -name 'reims-util-*' -printf '%s %f\n' | sort -n | awk 'NR == 1 { print $2 }')
  tmp=$(mktemp -d)
  gh release download "$tag" --pattern "$small" --dir "$tmp"
  sum=$(sha256sum "$tmp/$small" | cut -d' ' -f1)
  listed=$(awk -v f="$small" '$2 == f { print $1 }' "$dir/SHA256SUMS")
  [[ -n $listed && $sum == "$listed" ]] ||
    die "rehearse: $small, downloaded from $tag, has the SHA-256 $sum, not ${listed:-none}, SHA256SUMS's"
  echo "rehearse: published $tag, a pre-release, its tag at $commit, with: ${got//$'\n'/ }"
  echo "rehearse: $small, downloaded from it, has the SHA-256 SHA256SUMS lists, $sum"
}

rehearsal_cleanup() { # VERSION
  local tag=rehearsal-$1 releases i
  rehearsing rehearsal-cleanup
  releases=$(gh release list --limit 1000 --json tagName --jq '.[].tagName')
  if grep -qxF "$tag" <<<"$releases"; then
    gh release delete "$tag" --yes --cleanup-tag
  fi
  # A tag with no release: a create that stopped after making it.
  if [[ -n $(git -C "$ROOT" ls-remote --tags --refs origin "refs/tags/$tag") ]]; then
    gh api -X DELETE "repos/$GH_REPO/git/refs/tags/$tag"
  fi
  # Read back, a few times, should GitHub's answers trail the delete.
  for i in 1 2 3 4 5 6; do
    releases=$(gh release list --limit 1000 --json tagName --jq '.[].tagName')
    if ! grep -qxF "$tag" <<<"$releases" &&
      [[ -z $(git -C "$ROOT" ls-remote --tags --refs origin "refs/tags/$tag") ]]; then
      echo "rehearsal-cleanup: neither the release $tag nor its tag exists (read $i)"
      return 0
    fi
    sleep 10
  done
  die "rehearsal-cleanup: $tag is still there after its delete"
}

cmd=${1:-}
[[ $# -gt 0 ]] && shift
case $cmd in
  version) [[ $# == 0 ]] || die "usage: version"; version ;;
  package) [[ $# == 4 ]] || die "usage: package PLATFORM VERSION STAGE OUT"; package "$@" ;;
  check) [[ $# == 3 ]] || die "usage: check ARCHIVE PLATFORM VERSION"; check "$@" ;;
  routes) [[ $# == 3 ]] || die "usage: routes ARCHIVE PLATFORM VERSION"; routes "$@" ;;
  notes) [[ $# == 3 ]] || die "usage: notes weekly|nightly VERSION COMMIT"; notes "$@" ;;
  last-weekly) [[ $# == 0 ]] || die "usage: last-weekly < LISTING"; last_weekly ;;
  weekly-due) [[ $# == 1 ]] || die "usage: weekly-due NOW < LISTING"; weekly_due "$@" ;;
  prune-select) [[ $# == 2 ]] || die "usage: prune-select NOW KEEP < LISTING"; prune_select "$@" ;;
  prune-selftest) [[ $# == 0 ]] || die "usage: prune-selftest"; prune_selftest ;;
  publish)
    [[ $# == 4 || ($# == 5 && $5 == --dry-run) ]] || die "usage: publish nightly|weekly VERSION COMMIT DIR [--dry-run]"
    publish "$@"
    ;;
  prune)
    [[ $# == 1 || ($# == 2 && $2 == --dry-run) ]] || die "usage: prune VERSION [--dry-run]"
    prune "$@"
    ;;
  rehearse) [[ $# == 3 ]] || die "usage: rehearse VERSION COMMIT DIR"; rehearse "$@" ;;
  rehearsal-cleanup) [[ $# == 1 ]] || die "usage: rehearsal-cleanup VERSION"; rehearsal_cleanup "$@" ;;
  *) sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//' >&2; exit 2 ;;
esac
