//! The source the binary is built from (#408; final design §6.2: a
//! Decision/Attempt traces to its source and configuration identity): the git commit of the tree and whether that
//! tree had changes or untracked files. A build outside a git work tree
//! fails here rather than naming a source it cannot see.
use std::process::Command;

fn git(arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("git {arguments:?}: {error}"));
    if !output.status.success() {
        panic!("git {arguments:?} failed: the build needs the git work tree it is built from");
    }
    String::from_utf8(output.stdout).expect("git output is not UTF-8").trim().to_owned()
}

fn main() {
    let commit = git(&["rev-parse", "HEAD"]);
    let clean = git(&["status", "--porcelain"]).is_empty();
    println!("cargo:rustc-env=MM_SOURCE_COMMIT={commit}");
    println!("cargo:rustc-env=MM_SOURCE_CLEAN={clean}");
    // Rebuild when the commit or the working tree changes.
    let git_dir = git(&["rev-parse", "--absolute-git-dir"]);
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    println!("cargo:rerun-if-changed={git_dir}/HEAD");
    println!("cargo:rerun-if-changed={git_dir}/index");
    println!("cargo:rerun-if-changed={common}/packed-refs");
    if let Ok(reference) = Command::new("git").args(["symbolic-ref", "-q", "HEAD"]).output()
        && reference.status.success()
    {
        let reference = String::from_utf8_lossy(&reference.stdout).trim().to_owned();
        println!("cargo:rerun-if-changed={common}/{reference}");
    }
    // Whether the tree is clean also follows edits not yet staged in the
    // sources the binary is built from.
    for path in ["src", "Cargo.toml", "../mm-core", "../../Cargo.toml", "../../Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
}
