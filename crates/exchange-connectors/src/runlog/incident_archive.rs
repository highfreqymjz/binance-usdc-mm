//! Move sealed incident evidence out of the active writer's quota.

use crate::Result;
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn archive(dir: &Path, name: &str) -> Result<PathBuf> {
    let valid = name
        .strip_prefix("incident-")
        .and_then(|stem| stem.strip_suffix(".json"))
        .is_some_and(|stem| {
            !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-')
        });
    if !valid {
        return Err("expected an exact incident snapshot filename".into());
    }

    let archive = dir.join("archive");
    match DirBuilder::new().mode(0o700).create(&archive) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    if !fs::symlink_metadata(&archive)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_dir()
    {
        return Err("incident archive must be a directory".into());
    }
    let archive_dir = File::open(&archive).map_err(|e| e.to_string())?;
    let source_dir = File::open(dir).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(archive.join(".archive.lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;

    let after_name = format!("{name}.after.ndjson");
    let source_snapshot = dir.join(name);
    let source_after = dir.join(&after_name);
    let archived_snapshot = archive.join(name);
    let archived_after = archive.join(after_name);

    let after = if regular_file(&source_after)?.is_some() {
        &source_after
    } else {
        &archived_after
    };
    if regular_file(after)?.is_none() || !has_closed_footer(after)? {
        return Err("incident after-window has no durable closure record".into());
    }
    link_evidence(&source_snapshot, &archived_snapshot)?;
    link_evidence(&source_after, &archived_after)?;
    archive_dir.sync_all().map_err(|e| e.to_string())?;
    source_dir.sync_all().map_err(|e| e.to_string())?;

    for source in [&source_after, &source_snapshot] {
        match fs::remove_file(source) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    source_dir.sync_all().map_err(|e| e.to_string())?;
    Ok(archived_snapshot)
}

fn regular_file(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(format!("expected a regular evidence file: {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn link_evidence(source: &Path, target: &Path) -> Result<()> {
    if let Some(source_meta) = regular_file(source)? {
        match fs::hard_link(source, target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let target_meta = regular_file(target)?.ok_or("incident archive entry disappeared")?;
                if (source_meta.dev(), source_meta.ino()) != (target_meta.dev(), target_meta.ino()) {
                    return Err("incident archive entry belongs to different evidence".into());
                }
            }
            Err(error) => return Err(error.to_string()),
        }
    } else if regular_file(target)?.is_none() {
        return Err(format!("incident evidence is missing: {}", source.display()));
    }
    File::open(target).and_then(|file| file.sync_all()).map_err(|e| e.to_string())
}

fn has_closed_footer(path: &Path) -> Result<bool> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    // The writer reserves 512 bytes for the footer.
    let tail_len = size.min(512);
    file.seek(SeekFrom::Start(size - tail_len))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0; tail_len as usize];
    file.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let Some(body) = tail.strip_suffix(b"\n") else {
        return Ok(false);
    };
    let footer = match body.iter().rposition(|&byte| byte == b'\n') {
        Some(start) => &body[start + 1..],
        None if size == tail_len => body,
        None => return Ok(false),
    };
    Ok(serde_json::from_slice::<serde_json::Value>(footer)
        .is_ok_and(|record| {
            record["kind"] == "incident_after_closed"
                && matches!(record["status"].as_str(),
                    Some("window_elapsed" | "capacity_exceeded" | "process_exit_available_window_only"))
        }))
}
