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

// Changes to learner inputs or their representation invalidate only the
// derived checkpoint. Hash the files being built, including unstaged edits.
fn learning_identity() -> String {
    use sha2::{Digest, Sha256};
    use std::path::Path;
    fn add(hash: &mut Sha256, path: &Path) {
        if path.is_dir() {
            let mut entries: Vec<_> = path.read_dir().unwrap()
                .map(|entry| entry.unwrap().path()).collect();
            entries.sort();
            for entry in entries { add(hash, &entry); }
        } else {
            hash.update(path.to_str().unwrap().as_bytes());
            hash.update([0]);
            hash.update(Sha256::digest(std::fs::read(path).unwrap()));
        }
    }
    let mut hash = Sha256::new();
    for input in [
        "src/model_lifecycle", "src/model_lifecycle.rs", "src/learning_window.rs",
        "../mm-core/src/control", "../mm-core/src/joint", "../../Cargo.lock",
    ] {
        add(&mut hash, Path::new(input));
    }
    format!("{:x}", hash.finalize())
}

fn main() {
    println!("cargo:rustc-env=MM_LEARNING_ID={}", learning_identity());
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
