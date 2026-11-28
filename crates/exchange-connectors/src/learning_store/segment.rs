use super::*;
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;

const MAGIC: &[u8; 8] = b"MMLRNZ01";

pub(super) struct Reader {
    pub(super) input: Box<dyn BufRead>,
    pub(super) logical_bytes: u64,
    pub(super) stored_bytes: u64,
    compressed: bool,
}

impl Reader {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Self::open_at(path, 0)
    }

    pub(super) fn open_at(path: &Path, offset: u64) -> Result<Self> {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        let stored_bytes = metadata.len();
        if !metadata.is_file() || stored_bytes > MAXIMUM_FILE_BYTES {
            return Err(format!(
                "{}: invalid learning segment type or size",
                path.display()
            ));
        }
        let mut input = BufReader::new(file.take(stored_bytes));
        if !input
            .fill_buf()
            .map_err(|e| e.to_string())?
            .starts_with(MAGIC)
        {
            if offset > stored_bytes {
                return Err("learning bookmark outside the segment".into());
            }
            if offset != 0 {
                let mut file = input.into_inner().into_inner();
                file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
                input = BufReader::new(file.take(stored_bytes - offset));
            }
            return Ok(Self {
                input: Box::new(input),
                logical_bytes: stored_bytes,
                stored_bytes,
                compressed: false,
            });
        }
        input.consume(MAGIC.len());
        let mut length = [0; 8];
        let mut checksum = [0; 32];
        input
            .read_exact(&mut length)
            .and_then(|()| input.read_exact(&mut checksum))
            .map_err(|e| format!("{}: compressed learning header: {e}", path.display()))?;
        let logical_bytes = u64::from_le_bytes(length);
        if logical_bytes == 0 || logical_bytes > MAXIMUM_FILE_BYTES {
            return Err(format!(
                "{}: invalid uncompressed learning size",
                path.display()
            ));
        }
        let mut decoder = flate2::bufread::GzDecoder::new(input);
        let mut decoded = Vec::new();
        decoder
            .by_ref()
            .take(logical_bytes + 1)
            .read_to_end(&mut decoded)
            .map_err(|e| format!("{}: compressed learning segment: {e}", path.display()))?;
        let mut tail = decoder.into_inner();
        if decoded.len() as u64 != logical_bytes
            || Sha256::digest(&decoded)[..] != checksum
            || !tail.fill_buf().map_err(|e| e.to_string())?.is_empty()
            || tail.get_ref().limit() != 0
        {
            return Err(format!(
                "{}: compressed learning segment checksum or length mismatch",
                path.display()
            ));
        }
        if offset > logical_bytes {
            return Err("learning bookmark outside the segment".into());
        }
        let mut cursor = ByteCursor::new(decoded);
        cursor.set_position(offset);
        Ok(Self {
            input: Box::new(cursor),
            logical_bytes,
            stored_bytes,
            compressed: true,
        })
    }
}

pub(super) fn lock(directory: &Path) -> Result<File> {
    let path = directory.join("writer.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("learning writer lock is not a regular file".into());
    }
    file.try_lock()
        .map_err(|e| format!("{}: learning writer lock: {e}", path.display()))?;
    Ok(file)
}

#[derive(Default, Serialize)]
pub struct CompactionReport {
    pub segments_compacted: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub through: Option<CoreWatermark>,
}

pub fn compact(directory: &Path) -> Result<CompactionReport> {
    let _lock = lock(directory)?;
    let paths = files(directory)?;
    let index = PendingIndex::load(directory)?.unwrap_or_default();
    // Check the persisted cursor and verify the whole retained batch chain
    // before overwriting any segment. Pending labels remain byte-identical.
    let recovered = recover(directory, &paths)?;
    let mut archive = RecordReader::open(directory)?;
    while archive.next_record()?.is_some() {}
    if archive.watermark() != recovered.core_watermark.as_ref() {
        return Err("learning archive does not reach the recovered Core watermark".into());
    }
    let mut report = CompactionReport {
        through: index.core_watermark,
        ..Default::default()
    };
    let Some(cursor) = index.cursor else {
        return Ok(report);
    };
    for path in paths {
        if path.file_name().and_then(|name| name.to_str()) == Some(&cursor.file) {
            break;
        }
        let reader = Reader::open(&path)?;
        if reader.compressed || reader.logical_bytes == 0 {
            continue;
        }
        if let Some(bytes) = compact_segment(directory, &path, reader)? {
            report.segments_compacted += 1;
            report.bytes_before += bytes.0;
            report.bytes_after += bytes.1;
        }
    }
    Ok(report)
}

fn compact_segment(
    directory: &Path,
    path: &Path,
    mut reader: Reader,
) -> Result<Option<(u64, u64)>> {
    let mut bytes = Vec::new();
    reader
        .input
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != reader.logical_bytes {
        return Err(format!(
            "{}: learning segment shortened while reading",
            path.display()
        ));
    }
    let checksum = Sha256::digest(&bytes);
    let mut header = Vec::from(*MAGIC);
    header.extend_from_slice(&reader.logical_bytes.to_le_bytes());
    header.extend_from_slice(&checksum);
    let mut encoder = flate2::write::GzEncoder::new(header, flate2::Compression::fast());
    encoder.write_all(&bytes).map_err(|e| e.to_string())?;
    let compressed = encoder.finish().map_err(|e| e.to_string())?;
    if compressed.len() >= bytes.len() {
        return Ok(None);
    }
    let tmp = path.with_extension("ndjson.compact.tmp");
    // A previous interrupted compaction can leave only this scratch file.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    file.write_all(&compressed)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    drop(file);
    Reader::open(&tmp)?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(Some((bytes.len() as u64, compressed.len() as u64)))
}
