//! A process-local event chain and one permanent account ledger file.
//! Market data never enters the ledger file.
//!
//! The file is one base frame followed by delta frames:
//!
//! ```text
//! base   MMACCT02 | body bytes u64 | sequence u64 | chain hash [32] | body    | sha256(all before)
//! delta  MMDELT02 | patch bytes u64 | sequence u64 | chain hash [32] | patch   | sha256(previous check | all before)
//! ```
//!
//! Integers are little-endian. The base body is the whole account as one
//! JSON object and is published by atomic replacement. A delta is appended
//! to the file its base was published in and made durable by one data sync.
//! Its check covers the check of the frame before it, so a delta is valid
//! only directly after the frame it was written after. A reader applies
//! every complete delta whose check holds, in order, and stops at the first
//! that does not. An append is one write of one frame after the previous
//! one was synced, so an interrupted append leaves at most one incomplete
//! or unchecked frame at the end of the file, and only that is dropped: a
//! failed frame that is not the last one is damage, and the file is
//! refused (`only_torn`). The body a reader returns is the base with the
//! patches applied: the account a full base would carry.
use crate::Result;
use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize, de::{MapAccess, Visitor}, ser::{SerializeMap, SerializeSeq}};
use serde_json::value::RawValue;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};
/// 64 lowercase hex digits.
pub fn parse_hex(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; 32];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
/// Admission class against the byte budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Can add or enable exposure. Refused beyond the soft watermark.
    Risk,
    /// Ordinary records. Refused inside the safety reserve.
    Routine,
    /// Cancel, reduce, reconciliation and halt records. Refused only at the
    /// hard limit.
    Safety,
}
pub(crate) fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
/// Bytes an unprivileged writer can still allocate on the file system of `path`.
fn available_bytes(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(err)?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs fills the output on success; the path is NUL-terminated.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let stats = unsafe { stats.assume_init() };
    Ok(u64::try_from(u128::from(stats.f_bavail) * u128::from(stats.f_frsize)).unwrap_or(u64::MAX))
}
pub(crate) fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    File::open(path).and_then(|f| f.sync_all()).map_err(err)
}

const BASE: &[u8; 8] = b"MMACCT02";
const DELTA: &[u8; 8] = b"MMDELT02";
/// Magic, payload length, sequence and chain hash.
const HEADER: usize = 8 + 8 + 8 + 32;
/// Header and check.
const FRAME: usize = HEADER + 32;

/// What one persisted record writes.
pub(crate) enum Body {
    /// The whole account: replaces the file.
    Base(Vec<u8>),
    /// The members the record changed (`Patch`): appended to the file.
    Delta(Vec<u8>),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    /// Set the object member at the path, creating it when absent.
    Put,
    /// Remove the object member at the path.
    Del,
    /// Append the elements of the value to the array at the path.
    Push,
    /// Remove from the array at the path each element of the value.
    Pull,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Op<P, V> {
    k: Kind,
    p: P,
    v: V,
}

/// Changes to the account body, addressed by member names from the root.
/// The values are JSON produced from typed, finite-checked values; a reader
/// keeps their text as written.
pub(crate) struct Patch {
    text: Vec<u8>,
}

impl Default for Patch {
    fn default() -> Self {
        Self { text: vec![b'['] }
    }
}

impl Patch {
    fn op(&mut self, k: Kind, path: &[&str], v: &RawValue) -> Result<()> {
        if path.is_empty() {
            return Err("ledger patch without a path".into());
        }
        if self.text.len() > 1 {
            self.text.push(b',');
        }
        serde_json::to_writer(&mut self.text, &Op { k, p: path, v }).map_err(err)
    }
    pub(crate) fn put(&mut self, path: &[&str], value: &RawValue) -> Result<()> {
        self.op(Kind::Put, path, value)
    }
    pub(crate) fn del(&mut self, path: &[&str]) -> Result<()> {
        let null = serde_json::value::to_raw_value(&()).map_err(err)?;
        self.op(Kind::Del, path, &null)
    }
    /// `elements`: a JSON array.
    pub(crate) fn push(&mut self, path: &[&str], elements: &RawValue) -> Result<()> {
        self.op(Kind::Push, path, elements)
    }
    /// `elements`: a JSON array.
    pub(crate) fn pull(&mut self, path: &[&str], elements: &RawValue) -> Result<()> {
        self.op(Kind::Pull, path, elements)
    }
    /// The payload of a delta frame.
    pub(crate) fn delta(mut self) -> Vec<u8> {
        self.text.push(b']');
        self.text
    }
    /// The body these changes produce from an empty account: a base body.
    pub(crate) fn base(self) -> Result<Vec<u8>> {
        let mut root = Node::Object(Object::default());
        root.apply(&self.delta())?;
        serde_json::to_vec(&root).map_err(err)
    }
}

/// A JSON object in member order: a replaced member keeps its place and a
/// new one goes last, so an appended key stays behind the keys before it.
#[derive(Default)]
struct Object {
    members: Vec<Option<(String, Node)>>,
    index: HashMap<String, usize>,
}

impl Object {
    fn get_mut(&mut self, key: &str) -> Option<&mut Node> {
        let &at = self.index.get(key)?;
        self.members[at].as_mut().map(|member| &mut member.1)
    }
    fn put(&mut self, key: &str, node: Node) {
        if let Some(&at) = self.index.get(key) {
            self.members[at] = Some((key.to_owned(), node));
        } else {
            self.index.insert(key.to_owned(), self.members.len());
            self.members.push(Some((key.to_owned(), node)));
        }
    }
    fn remove(&mut self, key: &str) -> bool {
        match self.index.remove(key) {
            Some(at) => {
                self.members[at] = None;
                true
            }
            None => false,
        }
    }
}

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Members;
        impl<'de> Visitor<'de> for Members {
            type Value = Object;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with distinct members")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Object, M::Error> {
                let mut object = Object::default();
                while let Some((key, value)) = map.next_entry::<String, Box<RawValue>>()? {
                    if object.index.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate ledger member"));
                    }
                    object.put(&key, Node::Raw(value));
                }
                Ok(object)
            }
        }
        d.deserialize_map(Members)
    }
}

/// The members of a JSON object in the order they are written, each as its
/// own text.
pub(crate) fn object_members(value: &RawValue) -> Result<Vec<(String, Box<RawValue>)>> {
    let object: Object = serde_json::from_str(value.get()).map_err(err)?;
    Ok(object.members.into_iter().flatten().filter_map(|(key, node)| match node {
        Node::Raw(raw) => Some((key, raw)),
        _ => None,
    }).collect())
}

/// The account body while patches are applied. Only the objects and arrays
/// a patch reaches into are opened; everything else stays the text it was
/// written as, so no number is ever reparsed.
enum Node {
    Raw(Box<RawValue>),
    Object(Object),
    Array(Vec<Box<RawValue>>),
}

impl Node {
    fn object(&mut self) -> Result<&mut Object> {
        if let Node::Raw(raw) = self {
            *self = Node::Object(serde_json::from_str(raw.get()).map_err(err)?);
        }
        match self {
            Node::Object(object) => Ok(object),
            _ => Err("ledger delta reaches into a member that is not an object".into()),
        }
    }
    fn array(&mut self) -> Result<&mut Vec<Box<RawValue>>> {
        if let Node::Raw(raw) = self {
            *self = Node::Array(serde_json::from_str(raw.get()).map_err(err)?);
        }
        match self {
            Node::Array(array) => Ok(array),
            _ => Err("ledger delta reaches into a member that is not an array".into()),
        }
    }
    /// Apply one delta payload. Any inconsistency is an error: the frame
    /// passed its check, so it is what the writer wrote.
    fn apply(&mut self, patch: &[u8]) -> Result<()> {
        let ops: Vec<Op<Vec<String>, Box<RawValue>>> = serde_json::from_slice(patch).map_err(err)?;
        for op in ops {
            let (last, parents) = op.p.split_last().ok_or("ledger delta without a path")?;
            let mut node = &mut *self;
            for key in parents {
                node = node.object()?.get_mut(key).ok_or("ledger delta names an absent member")?;
            }
            let object = node.object()?;
            match op.k {
                Kind::Put => object.put(last, Node::Raw(op.v)),
                Kind::Del => {
                    if !object.remove(last) {
                        return Err("ledger delta removes an absent member".into());
                    }
                }
                Kind::Push | Kind::Pull => {
                    let array = object.get_mut(last).ok_or("ledger delta names an absent member")?.array()?;
                    let elements: Vec<Box<RawValue>> = serde_json::from_str(op.v.get()).map_err(err)?;
                    for element in elements {
                        if matches!(op.k, Kind::Push) {
                            array.push(element);
                        } else {
                            let at = array.iter().position(|old| old.get() == element.get())
                                .ok_or("ledger delta removes an absent element")?;
                            array.remove(at);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Serialize for Node {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Node::Raw(raw) => raw.serialize(s),
            Node::Object(object) => {
                let mut map = s.serialize_map(Some(object.index.len()))?;
                for (key, node) in object.members.iter().flatten() {
                    map.serialize_entry(key, node)?;
                }
                map.end()
            }
            Node::Array(array) => {
                let mut seq = s.serialize_seq(Some(array.len()))?;
                for element in array {
                    seq.serialize_element(element)?;
                }
                seq.end()
            }
        }
    }
}

pub(crate) struct Journal {
    path: PathBuf,
    owner: Option<File>,
    head: (u64, [u8; 32]),
    durable: u64,
    max_record: usize,
    limit: u64,
    /// Bytes of the file: its base and the deltas appended to it.
    bytes: u64,
    /// Bytes of the base frame of the file.
    base: u64,
    /// Check of the last frame of the file.
    check: [u8; 32],
    /// The base of the file was published through `owner`, whose cursor is
    /// at the end of the file: a delta can be appended.
    appendable: bool,
    written: u64,
    syncs: u64,
    latencies: Vec<u64>,
    failed: bool,
}

fn regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(err)?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err("invalid account ledger".into());
    }
    Ok(file)
}

fn word(bytes: &[u8]) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(word)
}

/// One frame at the start of `bytes`: its sequence, chain hash, payload and
/// check, when it is complete and its check holds.
fn frame<'a>(bytes: &'a [u8], magic: &[u8; 8], previous: Option<&[u8; 32]>) -> Option<(u64, [u8; 32], &'a [u8], [u8; 32])> {
    if bytes.len() < FRAME || &bytes[..8] != magic {
        return None;
    }
    let end = HEADER.checked_add(usize::try_from(word(&bytes[8..])).ok()?)?;
    let check = bytes.get(end..end.checked_add(32)?)?;
    let mut digest = Sha256::new();
    if let Some(previous) = previous {
        digest.update(previous);
    }
    digest.update(&bytes[..end]);
    let computed: [u8; 32] = digest.finalize().into();
    (computed[..] == *check).then(|| {
        let mut hash = [0; 32];
        hash.copy_from_slice(&bytes[24..HEADER]);
        (word(&bytes[16..]), hash, &bytes[HEADER..end], computed)
    })
}

/// What may follow the valid frames: the remains of one interrupted append.
///
/// Records accepted after a damaged frame must not be dropped with it, so
/// the tail is refused when it holds more than one frame can: when its
/// first frame has an intact header and ends before the file does, or when
/// a later frame in it checks. A delta's check covers the check of the
/// frame before it, which is the 32 bytes in front of it, so a frame that
/// was once valid is recognised wherever it lies. An interrupted append
/// wrote one frame and nothing behind it, so neither holds for it.
fn only_torn(tail: &[u8]) -> Result<()> {
    let damaged = || Err("account ledger damaged before its last frame".to_owned());
    if tail.len() >= HEADER && &tail[..8] == DELTA
        && usize::try_from(word(&tail[8..])).ok().and_then(|patch| patch.checked_add(FRAME))
            .is_some_and(|end| end < tail.len())
    {
        return damaged();
    }
    for at in 32..tail.len().saturating_sub(FRAME - 1) {
        if &tail[at..at + 8] == DELTA {
            let mut previous = [0; 32];
            previous.copy_from_slice(&tail[at - 32..at]);
            if frame(&tail[at..], DELTA, Some(&previous)).is_some() {
                return damaged();
            }
        }
    }
    Ok(())
}

/// The body a delta payload produces from a body.
pub(crate) fn patched(body: &[u8], patch: &[u8]) -> Result<Vec<u8>> {
    let mut account = Node::Raw(serde_json::from_slice(body).map_err(err)?);
    account.apply(patch)?;
    serde_json::to_vec(&account).map_err(err)
}

/// Where two bodies differ, by member names from the root; `None` when
/// they hold the same members with the same values in any member order.
/// Numbers compare as written.
pub(crate) fn difference(left: &[u8], right: &[u8]) -> Result<Option<String>> {
    fn locate(left: &serde_json::Value, right: &serde_json::Value, depth: usize) -> Option<String> {
        if left == right {
            return None;
        }
        if let (serde_json::Value::Object(left), serde_json::Value::Object(right), 1..) = (left, right, depth) {
            for (key, value) in left {
                match right.get(key) {
                    Some(other) => {
                        if let Some(inner) = locate(value, other, depth - 1) {
                            return Some(if inner.is_empty() { key.clone() } else { format!("{key}.{inner}") });
                        }
                    }
                    None => return Some(key.clone()),
                }
            }
            return right.keys().find(|key| !left.contains_key(*key)).cloned();
        }
        Some(String::new())
    }
    let left: serde_json::Value = serde_json::from_slice(left).map_err(err)?;
    let right: serde_json::Value = serde_json::from_slice(right).map_err(err)?;
    // Account, composite, member, entry.
    Ok(locate(&left, &right, 4))
}

/// The account a ledger file carries: sequence and chain hash of its last
/// valid frame, the body, and the bytes of the base frame.
fn decode(file: &mut File) -> Result<(u64, [u8; 32], Vec<u8>, u64)> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() < FRAME || &bytes[..8] != BASE {
        return Err("invalid permanent ledger format".into());
    }
    // The base was published whole: nothing excuses a base that fails.
    let (mut sequence, mut hash, body, mut check) =
        frame(&bytes, BASE, None).ok_or("account ledger checksum mismatch")?;
    if sequence == 0 || sequence == u64::MAX {
        return Err("invalid ledger sequence".into());
    }
    let base = body.len() + FRAME;
    let mut at = base;
    let mut account = None;
    while let Some((next, chain, patch, checked)) = frame(&bytes[at..], DELTA, Some(&check)) {
        if next <= sequence || next == u64::MAX {
            return Err("ledger delta out of sequence".into());
        }
        let account = match &mut account {
            Some(account) => account,
            None => account.insert(Node::Raw(serde_json::from_slice(body).map_err(err)?)),
        };
        account.apply(patch)?;
        (sequence, hash, check) = (next, chain, checked);
        at += patch.len() + FRAME;
    }
    only_torn(&bytes[at..])?;
    let body = match account {
        Some(account) => serde_json::to_vec(&account).map_err(err)?,
        None => body.to_vec(),
    };
    Ok((sequence, hash, body, base as u64))
}

impl Journal {
    pub(crate) fn read(path: &Path) -> Result<(u64, [u8; 32], Vec<u8>)> {
        let (sequence, hash, body, _) = decode(&mut regular(path)?)?;
        Ok((sequence, hash, body))
    }
    pub(crate) fn new(path: &Path, max_record: usize, head: (u64, [u8; 32])) -> Self {
        Self {
            path: path.into(),
            owner: None,
            head,
            durable: 0,
            max_record,
            limit: u64::MAX,
            bytes: 0,
            base: 0,
            check: [0; 32],
            appendable: false,
            written: 0,
            syncs: 0,
            latencies: vec![],
            failed: false,
        }
    }
    /// The file is only read here. The first record this writer persists
    /// replaces it with a base of its own, so a torn tail left by the
    /// previous writer is never appended to.
    pub(crate) fn open(path: &Path, max_record: usize) -> Result<(Self, Vec<u8>)> {
        let mut file = regular(path)?;
        file.try_lock().map_err(err)?;
        let (seq, hash, body, base) = decode(&mut file)?;
        let mut j = Self::new(path, max_record, (seq + 1, hash));
        j.bytes = file.metadata().map_err(err)?.len();
        j.base = base;
        j.owner = Some(file);
        j.durable = seq;
        j.check_owner()?;
        Ok((j, body))
    }
    fn check_owner(&self) -> Result<()> {
        if let Some(owner) = &self.owner {
            let m = owner.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&self.path).map_err(err)?;
            if !n.is_file() || (m.dev(), m.ino()) != (n.dev(), n.ino()) {
                return Err("ledger writer lost ownership".into());
            }
        } else if self.path.try_exists().map_err(err)? {
            return Err("ledger already exists".into());
        }
        Ok(())
    }
    pub(crate) fn head(&self) -> (u64, [u8; 32]) {
        self.head
    }
    pub(crate) fn ensure_ready(&self) -> Result<()> {
        if self.failed {
            return Err("account ledger write failed".into());
        }
        Ok(())
    }
    pub(crate) fn propose(&self, pieces: &[&str]) -> Result<(u64, [u8; 32])> {
        self.ensure_ready()?;
        let (seq, prev) = self.head;
        seq.checked_add(1).ok_or("commit sequence overflow")?;
        let mut digest = Sha256::new();
        digest.update(prev);
        digest.update(seq.to_le_bytes());
        let mut remaining = self.max_record;
        for piece in pieces {
            remaining = remaining
                .checked_sub(piece.len())
                .ok_or("record capacity exceeded")?;
            digest.update(piece.as_bytes());
        }
        Ok((seq, digest.finalize().into()))
    }
    /// The next persisted record must carry a base: the file has none this
    /// writer can append to, or its deltas have grown as large as its base.
    /// Rewriting then costs no more than the deltas already written, so the
    /// bytes written stay within a constant factor of the bytes changed and
    /// a reader never applies more delta bytes than the base it starts from.
    pub(crate) fn base_due(&self) -> bool {
        !self.appendable || self.bytes - self.base >= self.base
    }
    /// A delta can be appended: a base may be put off for one record.
    pub(crate) fn appendable(&self) -> bool {
        self.appendable
    }
    /// The record joins the chain. With a body it is durable on return: a
    /// base after its replacement and the directory are synced, a delta
    /// after its append is synced.
    pub(crate) fn accept(
        &mut self,
        seq: u64,
        hash: [u8; 32],
        class: Class,
        body: Option<Body>,
    ) -> Result<()> {
        self.ensure_ready()?;
        if seq != self.head.0 || seq == u64::MAX {
            return Err("ledger commit discontinuity".into());
        }
        if let Some(body) = body {
            let (payload, retained) = match &body {
                Body::Base(body) => (body, 0),
                Body::Delta(_) if !self.appendable => return Err("ledger delta without its base".into()),
                Body::Delta(patch) => (patch, self.bytes),
            };
            let frame = (payload.len() as u64)
                .checked_add(FRAME as u64)
                .ok_or("ledger size overflow")?;
            let size = retained.checked_add(frame).ok_or("ledger size overflow")?;
            let reserve = match class {
                Class::Risk => self.limit / 8,
                Class::Routine => self.limit / 16,
                Class::Safety => 0,
            };
            if size > self.limit - reserve {
                return Err("account ledger budget exceeded".into());
            }
            let start = Instant::now();
            self.failed = true;
            match body {
                Body::Base(body) => {
                    self.publish(seq, hash, body)?;
                    self.base = size;
                }
                Body::Delta(patch) => self.append(seq, hash, patch)?,
            }
            self.failed = false;
            self.bytes = size;
            self.written = self.written.saturating_add(frame);
            self.durable = seq;
            self.syncs += 1;
            self.latencies
                .push(start.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        }
        self.head = (seq + 1, hash);
        Ok(())
    }
    /// One frame as written, and its check.
    fn encode(magic: &[u8; 8], previous: Option<&[u8; 32]>, seq: u64, hash: [u8; 32], payload: &[u8]) -> (Vec<u8>, [u8; 32]) {
        let mut frame = Vec::with_capacity(payload.len() + FRAME);
        frame.extend_from_slice(magic);
        frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        frame.extend_from_slice(&seq.to_le_bytes());
        frame.extend_from_slice(&hash);
        frame.extend_from_slice(payload);
        let mut digest = Sha256::new();
        if let Some(previous) = previous {
            digest.update(previous);
        }
        digest.update(&frame);
        let check: [u8; 32] = digest.finalize().into();
        frame.extend_from_slice(&check);
        (frame, check)
    }
    /// Append one delta frame to the file this writer published and sync
    /// its data. The file keeps its name and inode: no rename, no directory
    /// sync. A failure leaves the journal failed, whatever reached the disk:
    /// a complete frame is the record, anything less fails its check.
    fn append(&mut self, seq: u64, hash: [u8; 32], patch: Vec<u8>) -> Result<()> {
        self.check_owner()?;
        let (frame, check) = Self::encode(DELTA, Some(&self.check), seq, hash, &patch);
        let file = self.owner.as_mut().ok_or("ledger delta without its base")?;
        file.write_all(&frame).map_err(err)?;
        // fdatasync(2) flushes the data and the metadata needed to read it
        // back, which includes the file size an append changed; it leaves
        // out only the timestamps. The frame is therefore durable on
        // return, as the frame of a base is after fsync.
        file.sync_data().map_err(err)?;
        self.check = check;
        Ok(())
    }
    fn publish(&mut self, seq: u64, hash: [u8; 32], body: Vec<u8>) -> Result<()> {
        self.appendable = false;
        let mut name = self.path.as_os_str().to_owned();
        // Never open or truncate a leftover path from a failed publication.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(err)?
            .as_nanos();
        name.push(format!(".{}.{seq}.{stamp}.pending", std::process::id()));
        let tmp = PathBuf::from(name);
        let mut file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o640)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&tmp)
            .map_err(err)?;
        file.try_lock().map_err(err)?;
        let verify = |f: &File| -> Result<()> {
            let m = f.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&tmp).map_err(err)?;
            if !m.is_file()
                || m.nlink() != 1
                || !n.is_file()
                || (m.dev(), m.ino()) != (n.dev(), n.ino())
            {
                return Err("ledger staging file replaced or aliased".into());
            }
            Ok(())
        };
        verify(&file)?;
        self.check_owner()?;
        let (frame, check) = Self::encode(BASE, None, seq, hash, &body);
        file.write_all(&frame).map_err(err)?;
        file.sync_all().map_err(err)?;
        verify(&file)?;
        self.check_owner()?;
        if self.owner.is_none() {
            std::fs::hard_link(&tmp, &self.path).map_err(err)?;
            std::fs::remove_file(&tmp).map_err(err)?;
        } else {
            std::fs::rename(&tmp, &self.path).map_err(err)?;
        }
        sync_directory(directory(&self.path))?;
        self.owner = Some(file);
        self.check = check;
        self.appendable = true;
        Ok(())
    }
    pub(crate) fn fit_to_disk(&mut self, configured: u64) -> Result<()> {
        let free = available_bytes(directory(&self.path))?;
        self.limit = configured.min(free);
        if self.bytes > self.limit {
            return Err("insufficient room for atomic ledger replacement".into());
        }
        Ok(())
    }
    pub(crate) fn risk_headroom_exhausted(&self) -> bool {
        self.bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 8
    }
    pub(crate) fn routine_headroom_exhausted(&self) -> bool {
        self.bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 16
    }
    pub(crate) fn appended_bytes(&self) -> u64 {
        self.written
    }
    pub(crate) fn retained_wal_bytes(&self) -> u64 {
        self.bytes
    }
    pub(crate) fn fsyncs(&self) -> u64 {
        self.syncs
    }
    pub(crate) fn take_fsync_ns(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.latencies)
    }
    pub(crate) fn sequence_durable(&self, sequence: u64) -> Result<bool> {
        self.ensure_ready()?;
        Ok(sequence <= self.durable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> Box<RawValue> {
        RawValue::from_string(text.to_owned()).unwrap()
    }

    #[test]
    fn deltas_rebuild_the_body_and_a_torn_tail_is_not_state() {
        let dir = std::env::temp_dir().join(format!("mm-journal-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("core.wal");
        let copy = dir.join("copy.wal");
        let _ = std::fs::remove_file(&path);
        let mut journal = Journal::new(&path, 1024, (1, [0; 32]));
        assert!(journal.base_due());
        let mut patch = Patch::default();
        patch.put(&["orders"], &raw(r#"{"1":{"q":1}}"#)).unwrap();
        patch.put(&["seen"], &raw("[1,2]")).unwrap();
        patch.put(&["clock"], &raw("7")).unwrap();
        let (first, first_hash) = journal.propose(&["a"]).unwrap();
        journal.accept(first, first_hash, Class::Safety, Some(Body::Base(patch.base().unwrap()))).unwrap();
        assert!(!journal.base_due());
        let base = std::fs::read(&path).unwrap();

        let mut patch = Patch::default();
        patch.put(&["orders", "2"], &raw(r#"{"q":2}"#)).unwrap();
        patch.del(&["orders", "1"]).unwrap();
        patch.push(&["seen"], &raw("[3]")).unwrap();
        patch.pull(&["seen"], &raw("[1]")).unwrap();
        patch.put(&["clock"], &raw("170141183460469231731687303715884105727")).unwrap();
        // A record without a body leaves a gap in the persisted sequences.
        let (skipped, skipped_hash) = journal.propose(&["b"]).unwrap();
        journal.accept(skipped, skipped_hash, Class::Safety, None).unwrap();
        let (second, second_hash) = journal.propose(&["c"]).unwrap();
        journal.accept(second, second_hash, Class::Safety, Some(Body::Delta(patch.delta()))).unwrap();
        assert!(journal.sequence_durable(second).unwrap());

        let (sequence, hash, body) = Journal::read(&path).unwrap();
        assert_eq!((sequence, hash), (second, second_hash));
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"orders":{"2":{"q":2}},"seen":[2,3],"clock":170141183460469231731687303715884105727}"#
        );

        // Any prefix that keeps the base, and any damage to the delta,
        // reads as the base alone.
        let whole = std::fs::read(&path).unwrap();
        assert!(whole.len() > base.len() && whole.starts_with(&base));
        for cut in base.len()..whole.len() {
            std::fs::write(&copy, &whole[..cut]).unwrap();
            assert_eq!(Journal::read(&copy).unwrap().0, first);
        }
        for at in base.len()..whole.len() {
            let mut damaged = whole.clone();
            damaged[at] ^= 1;
            std::fs::write(&copy, &damaged).unwrap();
            assert_eq!(Journal::read(&copy).unwrap().0, first);
        }
        // A delta is valid only behind the frame it was written after.
        let mut moved = base.clone();
        moved.extend_from_slice(&whole[base.len()..]);
        moved.extend_from_slice(&whole[base.len()..]);
        std::fs::write(&copy, &moved).unwrap();
        assert_eq!(Journal::read(&copy).unwrap().0, second);

        // Damage to a frame that is not the last one is not a torn tail:
        // the records behind it were accepted, and the file is refused.
        let mut patch = Patch::default();
        patch.put(&["clock"], &raw("9")).unwrap();
        let (later, later_hash) = journal.propose(&["e"]).unwrap();
        journal.accept(later, later_hash, Class::Safety, Some(Body::Delta(patch.delta()))).unwrap();
        let longer = std::fs::read(&path).unwrap();
        assert!(longer.starts_with(&whole));
        for at in base.len()..whole.len() {
            let mut damaged = longer.clone();
            damaged[at] ^= 1;
            std::fs::write(&copy, &damaged).unwrap();
            assert!(Journal::read(&copy).is_err(), "byte {at}");
        }
        for cut in whole.len()..longer.len() {
            std::fs::write(&copy, &longer[..cut]).unwrap();
            assert_eq!(Journal::read(&copy).unwrap().0, second);
        }
        assert_eq!(Journal::read(&path).unwrap().0, later);

        // A new writer reads the deltas and replaces the file with a base.
        drop(journal);
        let (mut reopened, body) = Journal::open(&path, 1024).unwrap();
        assert!(reopened.base_due() && !reopened.appendable());
        let (third, third_hash) = reopened.propose(&["d"]).unwrap();
        assert!(reopened.accept(third, third_hash, Class::Safety, Some(Body::Delta(b"[]".to_vec()))).is_err());
        reopened.accept(third, third_hash, Class::Safety, Some(Body::Base(body.clone()))).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (third, third_hash, body));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
