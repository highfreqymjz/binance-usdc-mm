//! Sample instance storage outside the decision loop. A failed sample is sticky.
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub directory: PathBuf,
    pub maximum_instance_bytes: u64,
    pub minimum_free_bytes: u64,
}

impl Config {
    pub(crate) fn validate(&self) -> crate::Result<()> {
        if !self.directory.is_absolute()
            || self.maximum_instance_bytes == 0
            || self.minimum_free_bytes == 0
        {
            return Err(
                "storage budget requires an absolute instance directory and positive byte limits"
                    .into(),
            );
        }
        Ok(())
    }
}

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const MAXIMUM_SAMPLE_AGE: Duration = Duration::from_secs(10);

pub(crate) struct Monitor {
    _stop: mpsc::Sender<()>,
    fault: mpsc::Receiver<String>,
    last_sample: Arc<Mutex<Instant>>,
}

impl Monitor {
    pub(crate) fn start<'a>(
        config: &Config,
        files: &[&Path],
        diagnostic_dirs: impl IntoIterator<Item = &'a Path>,
    ) -> crate::Result<Self> {
        let root = config.directory.canonicalize().map_err(|e| e.to_string())?;
        let mut directories = vec![root.clone()];
        for file in files {
            // If a WAL already exists, check the actual destination as well as
            // the parent where new segments and checkpoints will be created.
            let parent = parent_dir(file);
            add_directory(&root, &mut directories, parent)?;
            match file.canonicalize() {
                Ok(target) => add_directory(&root, &mut directories, parent_dir(&target))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("storage path {}: {error}", file.display())),
            }
        }
        for path in diagnostic_dirs {
            // The diagnostic writer creates its directory after this check.
            let mut existing = path;
            while !existing.try_exists().map_err(|e| e.to_string())? {
                existing = parent_dir(existing);
            }
            add_directory(&root, &mut directories, existing)?;
        }
        let config = config.clone();
        sample(&config, &root, &directories)?;
        let last_sample = Arc::new(Mutex::new(Instant::now()));
        let worker_sample = last_sample.clone();
        let (stop, stopped) = mpsc::channel();
        let (report, fault) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("storage-budget".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(SAMPLE_INTERVAL)
                {
                    if let Err(reason) = sample(&config, &root, &directories) {
                        let _ = report.send(reason);
                        break;
                    }
                    let Ok(mut last) = worker_sample.lock() else {
                        break;
                    };
                    *last = Instant::now();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            _stop: stop,
            fault,
            last_sample,
        })
    }

    pub(crate) fn fault(&self) -> Option<String> {
        match self.fault.try_recv() {
            Ok(reason) => Some(reason),
            Err(mpsc::TryRecvError::Disconnected) => Some("storage budget monitor stopped".into()),
            Err(mpsc::TryRecvError::Empty) => match self.last_sample.lock() {
                Ok(last) if last.elapsed() <= MAXIMUM_SAMPLE_AGE => None,
                _ => Some("storage budget sample unavailable or stale".into()),
            },
        }
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn add_directory(root: &Path, directories: &mut Vec<PathBuf>, path: &Path) -> crate::Result<()> {
    let directory = path
        .canonicalize()
        .map_err(|e| format!("storage path {}: {e}", path.display()))?;
    if !directory.is_dir() || !directory.starts_with(root) {
        return Err(format!(
            "storage path {} must be a directory below {}",
            directory.display(),
            root.display()
        ));
    }
    if !directories.contains(&directory) {
        directories.push(directory);
    }
    Ok(())
}

fn sample(config: &Config, root: &Path, directories: &[PathBuf]) -> crate::Result<()> {
    for directory in directories {
        let available =
            available_bytes(directory).map_err(|e| format!("storage free space: {e}"))?;
        if available <= config.minimum_free_bytes {
            return Err(format!(
                "storage free bytes {available} reached reserve {} at {}",
                config.minimum_free_bytes,
                directory.display()
            ));
        }
    }
    let bytes = allocated_bytes(root, config.maximum_instance_bytes)
        .map_err(|e| format!("instance storage scan: {e}"))?;
    if bytes >= config.maximum_instance_bytes {
        return Err(format!(
            "instance allocated bytes {bytes} reached budget {}",
            config.maximum_instance_bytes
        ));
    }
    Ok(())
}

fn available_bytes(path: &Path) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the output on success. The path is NUL-terminated.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let bytes = u128::from(stats.f_bavail) * u128::from(stats.f_frsize);
    Ok(u64::try_from(bytes).unwrap_or(u64::MAX))
}

fn allocated_bytes(root: &Path, limit: u64) -> io::Result<u64> {
    let mut dirs = vec![root.to_owned()];
    let mut hardlinks = std::collections::HashSet::new();
    let mut bytes = fs::metadata(root)?.blocks().saturating_mul(512);
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if dir != root && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_dir() {
                dirs.push(entry.path());
            } else if metadata.nlink() > 1 && !hardlinks.insert((metadata.dev(), metadata.ino())) {
                continue;
            }
            bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
            if bytes >= limit {
                return Ok(bytes);
            }
        }
    }
    Ok(bytes)
}
