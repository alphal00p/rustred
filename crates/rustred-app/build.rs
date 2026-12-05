//! pbatch1 (route (B), FORMAT.md §8, F8): the full commit this binary is built from (`RUSTRED_BUILD_COMMIT`, 40 hex
//! or empty when unknown) and whether tracked files differed from it (`RUSTRED_BUILD_DIRTY`, 1 or 0; 1 when unknown).
//! `rustred p-batch run` binds the commit in every result and refuses to run from a dirty or unknown tree. The
//! script reruns when the checkout's HEAD, index or branch ref moves, or any tracked source of the workspace changes.
use std::process::Command;

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    let commit = git(&["rev-parse", "HEAD"])
        .filter(|commit| commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_default();
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_none_or(|status| !status.is_empty());
    println!("cargo:rustc-env=RUSTRED_BUILD_COMMIT={commit}");
    println!(
        "cargo:rustc-env=RUSTRED_BUILD_DIRTY={}",
        u8::from(dirty || commit.is_empty())
    );
    if let Some(directory) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={directory}/HEAD");
        println!("cargo:rerun-if-changed={directory}/index");
    }
    if let (Some(common), Some(reference)) = (
        git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        git(&["symbolic-ref", "-q", "HEAD"]),
    ) {
        println!("cargo:rerun-if-changed={common}/{reference}");
        println!("cargo:rerun-if-changed={common}/packed-refs");
    }
    // Any change of a source makes the tree dirty: rerun then.
    for path in ["../../crates", "../../Cargo.toml", "../../Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
}
