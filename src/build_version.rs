//! The build's version, which the build script (`build.rs`) gives `reims-util --version`
//! (`REIMS_UTIL_VERSION`); the crate compiles this module for its tests alone. A commit's version
//! is its committer date in UTC and the first 7 characters of its hash, `2026-12-15.fbf681d`: a
//! property of the commit, so every build of one commit has the same. The release workflow
//! (`.github/workflows/release.yml`) gives it in [`VERSION_VAR`]; a build given none reads it from
//! git, and one outside a checkout is [`UNVERSIONED`]. The build script reads it again where the
//! checkout's HEAD moves ([`git_files`]) or the build is given another.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What `git -C <dir> <args>` writes on its stdout, where it runs and succeeds.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The files of the checkout at `root` whose change moves HEAD: its HEAD and index (which a
/// commit rewrites, where its branch's ref was packed and is a new file), the branch's ref HEAD
/// names, and the packed refs, those that exist (Cargo runs a build script again at every build
/// for a path that does not).
#[cfg_attr(test, allow(dead_code))]
pub fn git_files(root: &Path) -> Vec<PathBuf> {
    let dir = |args: &[&str]| git(root, args).map(|d| PathBuf::from(d.trim()));
    let mut files = Vec::new();
    if let Some(own) = dir(&["rev-parse", "--absolute-git-dir"]) {
        files.push(own.join("HEAD"));
        files.push(own.join("index"));
    }
    if let Some(common) = dir(&["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
        if let Some(branch) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
            files.push(common.join(branch.trim()));
        }
        files.push(common.join("packed-refs"));
    }
    files.retain(|f| f.exists());
    files
}

/// The variable a build is given its version in, by the release workflow: a version as
/// [`is_version`] reads one. Empty is the same as unset.
pub const VERSION_VAR: &str = "REIMS_UTIL_VERSION";

/// The version of a build given none, outside a checkout.
const UNVERSIONED: &str = "unversioned";

/// The version of the commit whose `git show -s --format='%H %ct'` answered `show`: its committer
/// date in UTC, `yyyy-mm-dd`, a dot, and the first 7 characters of its hash. `None` where `show`
/// is not such an answer.
fn version_of(show: &str) -> Option<String> {
    let (hash, time) = show.trim().split_once(' ')?;
    let time: i64 = time.parse().ok()?;
    if hash.len() < 7 || !hash.bytes().all(is_hex) {
        return None;
    }
    let (year, month, day) = civil_date(time.div_euclid(86_400));
    Some(format!("{year:04}-{month:02}-{day:02}.{}", &hash[..7]))
}

/// Whether `v` is a version as [`version_of`] writes one: `yyyy-mm-dd.` and 7 lowercase hex digits.
fn is_version(v: &str) -> bool {
    v.len() == 18
        && v.bytes().enumerate().all(|(i, c)| match i {
            4 | 7 => c == b'-',
            10 => c == b'.',
            0..=9 => c.is_ascii_digit(),
            _ => is_hex(c),
        })
}

/// A lowercase hex digit, as git writes a hash.
fn is_hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}

/// The date, (year, month, day), of the day `days` after 1970-01-01 in the proleptic Gregorian
/// calendar (Howard Hinnant's `civil_from_days`).
fn civil_date(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The build's version: `given`, [`VERSION_VAR`]'s value, where the build is given one, which
/// must be a version; else that of the commit whose `git show` answered `show` ([`version_of`]);
/// else [`UNVERSIONED`]. An error names a given value that is not a version.
fn version(given: Option<&str>, show: Option<&str>) -> Result<String, String> {
    match given.filter(|v| !v.is_empty()) {
        Some(v) if is_version(v) => Ok(v.to_owned()),
        Some(v) => Err(format!(
            "{VERSION_VAR} is {v:?}, which is no version: the commit's date in UTC and the first \
             7 characters of its hash, as 2026-12-15.fbf681d"
        )),
        None => Ok(show
            .and_then(version_of)
            .unwrap_or_else(|| UNVERSIONED.to_owned())),
    }
}

/// The version of a build of the tree at `root`: [`version`], of [`VERSION_VAR`] and of git's
/// answer for HEAD: its hash and committer time, in seconds since the epoch, with no signature
/// check a `log.showSignature` setting would print.
pub fn read_version(root: &Path) -> Result<String, String> {
    let given = std::env::var(VERSION_VAR).ok();
    let show = git(
        root,
        &[
            "show",
            "-s",
            "--no-show-signature",
            "--format=%H %ct",
            "HEAD",
        ],
    );
    version(given.as_deref(), show.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit's version is its committer date in UTC, whatever zone it was committed in, and
    /// its hash's first 7 characters.
    #[test]
    fn a_commit_s_version_is_its_utc_date_and_short_hash() {
        // 2026-12-15 00:34:45 -0800, the 15th in UTC too.
        let show = "fbf681d0a988c1fa738de897bc6c75c8158a99ab 1797323685\n";
        assert_eq!(version_of(show).as_deref(), Some("2026-12-15.fbf681d"));
        // 2026-12-04 21:57:39 -0800, the 5th in UTC.
        let show = "c9bab26a5b508db4b6e3c3f6d3b64fad24b3750f 1796450259";
        assert_eq!(version_of(show).as_deref(), Some("2026-12-05.c9bab26"));
        // 2026-12-05 20:38:25 +0800, the 5th in UTC too.
        let show = "b592c6fae9d3f730a7c46b4ace16f17ad27cb0e1 1796474305";
        assert_eq!(version_of(show).as_deref(), Some("2026-12-05.b592c6f"));
    }

    /// The dates of days around the epoch, leap days and century years.
    #[test]
    fn days_are_dated_in_the_gregorian_calendar() {
        let date = |secs: i64| civil_date(secs.div_euclid(86_400));
        assert_eq!(date(0), (1970, 1, 1));
        assert_eq!(date(-1), (1969, 12, 31));
        assert_eq!(date(951_782_400), (2000, 2, 29));
        assert_eq!(date(1_709_164_800), (2024, 2, 29));
        assert_eq!(date(1_709_251_199), (2024, 2, 29));
        assert_eq!(date(1_709_251_200), (2024, 3, 1));
        assert_eq!(date(4_107_542_400), (2100, 3, 1));
        assert_eq!(date(4_107_542_399), (2100, 2, 28));
        assert_eq!(date(1_798_761_599), (2026, 12, 31));
        assert_eq!(date(1_798_761_600), (2027, 1, 1));
    }

    /// What is not git's answer for a commit gives no version.
    #[test]
    fn a_malformed_answer_gives_no_version() {
        for show in [
            "",
            "fbf681d0a988c1fa738de897bc6c75c8158a99ab",
            "fbf681d0a988c1fa738de897bc6c75c8158a99ab yesterday",
            "fbf681 1797323685",
            "FBF681D0A988C1FA738DE897BC6C75C8158A99AB 1797323685",
        ] {
            assert_eq!(version_of(show), None, "{show:?}");
        }
    }

    /// A version given to the build wins over git's, and must be one; a build given none and
    /// outside a checkout is unversioned.
    #[test]
    fn a_given_version_wins_and_must_be_one() {
        let show = Some("fbf681d0a988c1fa738de897bc6c75c8158a99ab 1797323685");
        let given = "2026-12-01.0123abc";
        assert_eq!(version(Some(given), show).as_deref(), Ok(given));
        assert_eq!(version(None, show).as_deref(), Ok("2026-12-15.fbf681d"));
        assert_eq!(version(Some(""), show).as_deref(), Ok("2026-12-15.fbf681d"));
        assert_eq!(version(None, None).as_deref(), Ok(UNVERSIONED));
        assert_eq!(version(None, Some("no commit")).as_deref(), Ok(UNVERSIONED));
        for bad in [
            "0.1.0",
            "2026-12-15",
            "2026-12-15.fbf681",
            "2026-12-15.fbf681d0",
            "2026-12-15.FBF681D",
            "2026-12-15-fbf681d",
            "nightly-2026-12-15.fbf681d",
        ] {
            let e = version(Some(bad), show).expect_err(bad);
            assert!(e.contains(VERSION_VAR) && e.contains(bad), "{e}");
        }
    }

    /// The build gave reims-util the version of this checkout's commit, the one the tests run at,
    /// or the one it was given.
    #[test]
    fn reims_util_carries_its_build_s_version() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            Ok(env!("REIMS_UTIL_VERSION").to_owned()),
            read_version(root)
        );
    }
}
