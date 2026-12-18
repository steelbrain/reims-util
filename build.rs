//! Gives `reims-util --version` its build's version, its commit's (src/build_version.rs), in
//! `REIMS_UTIL_VERSION`.

#[path = "src/build_version.rs"]
mod build_version;

fn main() -> Result<(), String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    println!("cargo::rerun-if-env-changed={}", build_version::VERSION_VAR);
    for f in build_version::git_files(root) {
        println!("cargo::rerun-if-changed={}", f.display());
    }
    let version = build_version::read_version(root)?;
    println!("cargo::rustc-env=REIMS_UTIL_VERSION={version}");
    Ok(())
}
