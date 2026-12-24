use super::*;

/// An open summary segment: the file, its path, its size and the UTC day
/// (days since the epoch) of its records.
struct SummarySegment {
    file: std::io::BufWriter<std::fs::File>,
    path: PathBuf,
    bytes: u64,
    day: u64,
}
const SUMMARY_PREFIX: &str = "runlog-summary-";
const DAY_MS: u64 = 86_400_000;

pub(super) struct Writer {
    config: Config,
    file: Option<(std::io::BufWriter<std::fs::File>, PathBuf, u64, Instant)>,
    file_index: u64,
    summary: Option<SummarySegment>,
    summary_index: u64,
    last_dropped: u64,
    pending_debug: u64,
    pending_summary: u64,
    pending_notice: bool,
    pub(super) stats: Stats,
    prefix: String,
    summary_prefix: String,
    shared: Arc<Shared>,
    debug_failed: bool,
    summary_failed: bool,
    last_maintenance: Instant,
}
impl Writer {
    pub(super) fn new(config: Config, shared: Arc<Shared>) -> Self {
        let started = wall_ms();
        let prefix = format!("runlog-{:013}-{}-", started, std::process::id());
        let summary_prefix = format!("{SUMMARY_PREFIX}{:013}-{}-", started, std::process::id());
        Self {
            config,
            file: None,
            file_index: 0,
            summary: None,
            summary_index: 0,
            last_dropped: 0,
            pending_debug: 0,
            pending_summary: 0,
            pending_notice: false,
            stats: Stats::default(),
            prefix,
            summary_prefix,
            shared,
            debug_failed: false,
            summary_failed: false,
            last_maintenance: Instant::now(),
        }
    }
    /// Bytes the directory may hold besides the debug segment being written.
    fn reserve_floor(&self) -> u64 {
        self.config.maximum_total_bytes - self.config.maximum_file_bytes
    }
    /// Keep room for two summary segments alongside a full debug file.
    fn summary_segment_bytes(&self) -> u64 {
        self.config.maximum_file_bytes.min(self.reserve_floor() / 2)
    }
    pub(super) fn run(&mut self, rx: mpsc::Receiver<Message>) {
        drop(self.prune(0));
        let age = Duration::from_millis(self.config.maximum_file_age_ms);
        let mut open = true;
        while open {
            let until_maintenance = age.saturating_sub(self.last_maintenance.elapsed());
            let first = match rx.recv_timeout(until_maintenance) {
                Ok(message) => Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    open = false;
                    None
                }
            };
            for message in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
                .take(self.config.queue_capacity)
            {
                match message {
                    Message::Entry(record) => {
                        let (mut entry, values) = *record;
                        entry.values = values.into_iter().collect();
                        self.write_entry(&entry);
                    }
                    Message::Close => open = false,
                }
                if !open {
                    break;
                }
            }
            self.note_drops();
            self.flush();
            if !open || self.last_maintenance.elapsed() >= age {
                self.last_maintenance = Instant::now();
                self.debug_failed = false;
                self.summary_failed = false;
                if self
                    .file
                    .as_ref()
                    .is_some_and(|(_, _, _, opened)| opened.elapsed() >= age)
                {
                    self.file = None;
                }
                drop(self.prune(0));
            }
        }
    }
    fn note_drops(&mut self) {
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        if !self.debug_failed && dropped > self.last_dropped {
            let entry = Entry {
                seq: self.shared.seq.fetch_add(1, Ordering::Relaxed),
                mono_ns: self.shared.mono_ns(),
                wall_ms: wall_ms(),
                category: Category::Runlog,
                reason: Reason::RunlogDropped,
                stream: None,
                epoch: None,
                command: None,
                wal_seq: None,
                state_sequence: None,
                values: [
                    (
                        "dropped",
                        i128::from(dropped - self.last_dropped),
                    ),
                    ("dropped_total", i128::from(dropped)),
                ]
                .into_iter()
                .collect(),
                detail: None,
                hash: None,
                diagnostic: None,
            };
            self.write_entry(&entry);
            if self.pending_notice {
                self.flush();
                if !self.debug_failed {
                    self.last_dropped = dropped;
                }
            }
        }
    }
    fn drop_entry(&self, entry: &QueuedEntry) {
        if entry.reason != Reason::RunlogDropped {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn write_entry(&mut self, entry: &QueuedEntry) {
        let Ok(line) = serde_json::to_string(entry) else {
            self.drop_entry(entry);
            self.write_failure();
            return;
        };
        let bytes = line.len() as u64 + 1;
        if retained(entry.category, entry.reason) {
            self.write_summary(entry, &line, bytes);
            return;
        }
        if bytes > self.config.maximum_file_bytes {
            self.drop_entry(entry);
            return;
        }
        let rotate = self.file.as_ref().is_some_and(|(_, _, size, opened)| {
            size.saturating_add(bytes) > self.config.maximum_file_bytes
                || opened.elapsed()
                    >= Duration::from_millis(self.config.maximum_file_age_ms)
        });
        if rotate {
            self.flush();
            self.file = None;
        }
        // A full or unavailable directory must not trigger a directory
        // scan for every queued line. Retry each class at maintenance.
        if self.file.is_none() && !self.debug_failed {
            self.open();
            self.debug_failed = self.file.is_none();
        }
        let Some((file, _, size, _)) = &mut self.file else {
            self.drop_entry(entry);
            return;
        };
        if file.write_all(line.as_bytes()).is_ok() && file.write_all(b"\n").is_ok() {
            *size = size.saturating_add(bytes);
            self.pending_debug += 1;
            self.pending_notice |= entry.reason == Reason::RunlogDropped;
        } else {
            self.drop_entry(entry);
            self.fail_segment(false);
        }
    }
    /// A record of the summary class, into the current summary segment.
    fn write_summary(&mut self, entry: &QueuedEntry, line: &str, bytes: u64) {
        let limit = self.summary_segment_bytes();
        if bytes > limit {
            self.drop_entry(entry);
            if entry.category == Category::Fault {
                self.write_failure();
            }
            return;
        }
        let day = entry.wall_ms / DAY_MS;
        if self.summary.as_ref().is_some_and(|segment| {
            segment.day != day || segment.bytes.saturating_add(bytes) > limit
        }) {
            self.flush();
            self.summary = None;
        }
        if self.summary.is_none() && !self.summary_failed {
            self.open_summary(day);
            self.summary_failed = self.summary.is_none();
        }
        let Some(segment) = &mut self.summary else {
            self.drop_entry(entry);
            return;
        };
        if segment.file.write_all(line.as_bytes()).is_ok() && segment.file.write_all(b"\n").is_ok() {
            segment.bytes = segment.bytes.saturating_add(bytes);
            self.pending_summary += 1;
        } else {
            self.drop_entry(entry);
            self.fail_segment(true);
        }
    }
    fn create(&mut self, path: &std::path::Path) -> Option<std::io::BufWriter<std::fs::File>> {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) if file.try_lock().is_ok() => {
                self.stats.files += 1;
                Some(std::io::BufWriter::new(file))
            }
            _ => None,
        }
    }
    fn open(&mut self) {
        let Some(_directory) = self.prune(self.config.maximum_file_bytes) else { return };
        let path = self
            .config
            .directory
            .join(format!("{}{:020}-cap{}.ndjson", self.prefix, self.file_index, self.config.maximum_file_bytes));
        self.file_index += 1;
        if let Some(file) = self.create(&path) {
            self.file = Some((file, path, 0, Instant::now()));
        } else {
            self.write_failure();
        }
    }
    fn open_summary(&mut self, day: u64) {
        let Some(_directory) = self.prune(self.summary_segment_bytes()) else { return };
        let path = self
            .config
            .directory
            .join(format!("{}{:020}-cap{}.ndjson", self.summary_prefix, self.summary_index, self.summary_segment_bytes()));
        self.summary_index += 1;
        if let Some(file) = self.create(&path) {
            self.summary = Some(SummarySegment { file, path, bytes: 0, day });
        } else {
            self.write_failure();
        }
    }
    // A successful write into BufWriter does not confirm that its batch
    // reached the file. Count unconfirmed rows on either write or flush
    // failure, excluding the retryable loss notice itself.
    fn fail_segment(&mut self, summary: bool) {
        let lost = if summary {
            self.summary_failed = true;
            self.summary = None;
            std::mem::take(&mut self.pending_summary)
        } else {
            self.debug_failed = true;
            self.file = None;
            std::mem::take(&mut self.pending_debug) - u64::from(std::mem::take(&mut self.pending_notice))
        };
        self.shared.dropped.fetch_add(lost, Ordering::Relaxed);
        self.write_failure();
    }

    fn flush(&mut self) {
        if let Some((file, _, _, _)) = &mut self.file {
            if file.flush().is_err() {
                self.fail_segment(false);
            } else {
                self.stats.written += std::mem::take(&mut self.pending_debug);
                self.pending_notice = false;
            }
        }
        if let Some(segment) = &mut self.summary {
            if segment.file.flush().is_err() {
                self.fail_segment(true);
            } else {
                self.stats.written += std::mem::take(&mut self.pending_summary);
            }
        }
    }
    /// Serialize directory accounting through creation and acquisition
    /// of the segment lock. Only the writer thread waits here. Existing
    /// writers can continue appending up to the cap in their filenames.
    fn prune(&mut self, opening: u64) -> Option<std::fs::File> {
        self.flush();
        let directory = std::fs::File::open(&self.config.directory)
            .and_then(|dir| { dir.lock()?; Ok(dir) })
            .inspect_err(|_| self.write_failure()).ok()?;
        let current = self.file.as_ref().map(|(_, p, _, _)| p.clone());
        let current_summary = self.summary.as_ref().map(|segment| segment.path.clone());
        let Ok(dir) = std::fs::read_dir(&self.config.directory) else {
            self.write_failure();
            return None;
        };
        let reserve_floor = self.config.maximum_total_bytes.checked_sub(opening)?;
        let mut incomplete = false;
        // name, path, bytes, summary, removable, expired
        let mut files: Vec<(String, PathBuf, u64, bool, bool, bool)> = dir
            .filter_map(|e| {
                let e = e.inspect_err(|_| incomplete = true).ok()?;
                let name = e.file_name().into_string().ok()?;
                if !name.starts_with("runlog-") || !name.ends_with(".ndjson") {
                    return None;
                }
                let meta = match e.metadata() {
                    Ok(meta) if meta.is_file() => meta,
                    Ok(_) => return None,
                    Err(error) => {
                        if error.kind() != std::io::ErrorKind::NotFound { incomplete = true; }
                        return None;
                    }
                };
                let path = e.path();
                let summary = name.starts_with(SUMMARY_PREFIX);
                let own = current_summary.as_ref() == Some(&path) || current.as_ref() == Some(&path);
                let cap = if summary { self.summary_segment_bytes() } else { self.config.maximum_file_bytes };
                if own { return Some((name, path, cap.max(meta.len()), summary, false, false)); }
                let mut len = meta.len();
                // A different process may have buffered bytes or may
                // close between stat and the lock probe. Re-read the
                // closed size under the lock in the latter case.
                if len == 0 || (opening != 0 && !name.starts_with(&self.prefix) && !name.starts_with(&self.summary_prefix)) {
                    use std::os::unix::fs::OpenOptionsExt;
                    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW)
                        .open(&path).inspect_err(|_| incomplete = true).ok()?;
                    match file.try_lock() {
                        Ok(()) => {
                            len = file.metadata().inspect_err(|_| incomplete = true).ok()?.len();
                            // Abandoned empty segments never consume the byte quota.
                            if len == 0 {
                                if std::fs::remove_file(&path).is_err() { incomplete = true; }
                                return None;
                            }
                        }
                        Err(std::fs::TryLockError::WouldBlock) => {
                            let other_cap = name.strip_suffix(".ndjson")?.rsplit_once("-cap")
                                .and_then(|(_, value)| value.parse::<u64>().ok()).unwrap_or(cap);
                            return Some((name, path, len.max(other_cap), summary, false, false));
                        }
                        Err(_) => { incomplete = true; return None; }
                    }
                }
                let expired = !summary && meta.modified().ok().and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age >= Duration::from_millis(self.config.debug_window_ms));
                Some((name, path, len, summary, true, expired))
            })
            .collect();
        // Names order each class by start time and segment index.
        files.sort();
        if incomplete { self.write_failure(); return None; }
        // If active segments alone exclude the opening, pruning
        // historical summaries cannot make it possible.
        let active = files.iter().filter(|f| !f.4).fold(0u64, |sum, f| sum.saturating_add(f.2));
        if active > reserve_floor { self.write_failure(); return None; }
        let mut total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.2));
        let passes: [fn(bool, bool) -> bool; 3] = [
            |summary, expired| !summary && expired,
            |summary, _| summary,
            |summary, _| !summary,
        ];
        for (pass, selects) in passes.iter().enumerate() {
            for (_, path, len, summary, removable, expired) in &mut files {
                if !*removable || !selects(*summary, *expired) || (pass > 0 && total <= reserve_floor) {
                    continue;
                }
                // A second writer can share this directory. Hold the
                // lease through unlink, even for an old summary segment.
                let removed = std::fs::File::open(&*path).and_then(|file| {
                    match file.try_lock() {
                        Ok(()) => std::fs::remove_file(&*path).map(|_| true),
                        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                        Err(std::fs::TryLockError::Error(error)) => Err(error),
                    }
                });
                match removed {
                    Ok(false) => continue,
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        self.write_failure();
                        continue;
                    }
                    _ => {
                        total = total.saturating_sub(*len);
                        *removable = false;
                        *len = 0;
                    }
                }
            }
        }
        if total > reserve_floor && opening > 0 { self.write_failure(); }
        (total <= reserve_floor).then_some(directory)
    }
    fn write_failure(&mut self) {
        self.stats.write_errors += 1;
        self.shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
    }
}
