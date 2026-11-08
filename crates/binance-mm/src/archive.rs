//! Sealed-capture archival. Source logs are never deleted by this module.
//! Compression is a cold-worker/CLI operation, never a reactor operation.
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub codec: String,
    pub source_sha256: String,
    pub source_bytes: u64,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub journal_records: u64,
    pub canonical_hash: String,
    pub content_sha256: String,
}
impl Manifest {
    fn digest(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.content_sha256.clear();
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&copy).map_err(|e| e.to_string())?)
        ))
    }
}
fn hash(mut reader: impl Read) -> Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut length = 0_u64;
    let mut buffer = [0_u8; 65536];
    loop {
        let n = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        length = length
            .checked_add(n as u64)
            .ok_or("archive size overflow")?;
        digest.update(&buffer[..n]);
    }
    Ok((format!("{:x}", digest.finalize()), length))
}
fn create(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|e| e.to_string())
}
fn synced_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}
fn decoded_hash(archive: &Path, zstd: &Path) -> Result<(String, u64)> {
    let mut child = Command::new(zstd)
        .args(["-q", "-d", "-c", "--"])
        .arg(archive)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let result = hash(
        child
            .stdout
            .take()
            .ok_or("missing archive decoder stdout")?,
    );
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("archive decompression/checksum failed".into());
    }
    result
}
/// Paths are explicit; no credentials, cloud upload, retention deletion or shell.
pub fn seal(
    source: &Path,
    archive: &Path,
    manifest_path: &Path,
    zstd: &Path,
    max_record: usize,
) -> Result<Manifest> {
    if source == archive || source == manifest_path || archive == manifest_path {
        return Err("archive paths must differ".into());
    }
    let source_lock = File::open(source).map_err(|e| e.to_string())?;
    source_lock
        .try_lock()
        .map_err(|_| "cannot archive an active journal writer")?;
    let stats = crate::capture::replay(source, max_record)?;
    let records =
        crate::journal::Journal::reader(source, max_record)?.try_fold(0_u64, |n, record| {
            record?;
            n.checked_add(1)
                .ok_or("archive record counter overflow".to_string())
        })?;
    let (source_sha256, source_bytes) = hash(File::open(source).map_err(|e| e.to_string())?)?;
    let stage = archive.with_extension("zst.partial");
    let manifest_stage = manifest_path.with_extension("json.partial");
    if archive.exists() || manifest_path.exists() {
        return Err("archive output already exists".into());
    }
    let output = create(&stage)?;
    let status = Command::new(zstd)
        .args(["-q", "-c", "--check", "--"])
        .arg(source)
        .stdout(Stdio::from(output))
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("zstd compression failed; source retained".into());
    }
    File::open(&stage)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    let (archive_sha256, archive_bytes) = hash(File::open(&stage).map_err(|e| e.to_string())?)?;
    if decoded_hash(&stage, zstd)? != (source_sha256.clone(), source_bytes)
        || hash(File::open(source).map_err(|e| e.to_string())?)?
            != (source_sha256.clone(), source_bytes)
    {
        return Err("archive/source verification mismatch; source retained".into());
    }
    let mut manifest = Manifest {
        schema: 1,
        codec: "zstd".into(),
        source_sha256,
        source_bytes,
        archive_sha256,
        archive_bytes,
        journal_records: records,
        canonical_hash: stats.canonical_hash,
        content_sha256: String::new(),
    };
    manifest.content_sha256 = manifest.digest()?;
    let mut manifest_file = create(&manifest_stage)?;
    manifest_file
        .write_all(&serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    manifest_file.sync_all().map_err(|e| e.to_string())?;
    // link is create-only, unlike rename which can overwrite another archive.
    std::fs::hard_link(&stage, archive).map_err(|e| e.to_string())?;
    synced_parent(archive)?;
    std::fs::hard_link(&manifest_stage, manifest_path).map_err(|e| e.to_string())?;
    synced_parent(manifest_path)?;
    std::fs::remove_file(&stage).map_err(|e| e.to_string())?;
    std::fs::remove_file(&manifest_stage).map_err(|e| e.to_string())?;
    synced_parent(manifest_path)?;
    Ok(manifest)
}
pub fn verify(archive: &Path, manifest_path: &Path, zstd: &Path) -> Result<Manifest> {
    let file = File::open(manifest_path).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    file.take(65537)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() > 65536 {
        return Err("archive manifest capacity".into());
    }
    let m: Manifest = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let digest_valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if m.schema != 1
        || m.codec != "zstd"
        || !digest_valid(&m.source_sha256)
        || !digest_valid(&m.archive_sha256)
        || (!m.canonical_hash.is_empty() && !digest_valid(&m.canonical_hash))
        || m.journal_records == 0
        || m.content_sha256 != m.digest()?
    {
        return Err("invalid archive manifest".into());
    }
    if hash(File::open(archive).map_err(|e| e.to_string())?)?
        != (m.archive_sha256.clone(), m.archive_bytes)
        || decoded_hash(archive, zstd)? != (m.source_sha256.clone(), m.source_bytes)
    {
        return Err("archive integrity mismatch".into());
    }
    Ok(m)
}
