//! The cache holds the bytes and validators of each small file for one second.
//! Disk streams have no strong ETag. The server would have to read them twice.
//! The backend opens files and reads metadata on a runtime thread. Use local storage for the root.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Read, Seek};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use bytes::Bytes;
use http::HeaderValue;
use httpdate::HttpDate;
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
};

/// The server streams larger files from disk.
const MAX_FILE: u64 = 256 * 1024;
/// The memory limit of the shared cache.
const MAX_TOTAL: usize = 16 * 1024 * 1024;
/// The first request after this interval checks the open file again.
const TTL: Duration = Duration::from_secs(1);
/// The cache adds this value to the size of each entry. It covers the entry and the map slot.
/// The bodies alone understate the memory of a root that holds many small files.
const ENTRY_OVERHEAD: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    volume_serial: u32,
    file_index: u64,
}

fn file_identity(file: &std::fs::File) -> io::Result<FileIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let handle: HANDLE = file.as_raw_handle();
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Ok(FileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index,
    })
}

fn open_for_meta(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CachedMeta {
    changed: i64,
    modified: Option<SystemTime>,
    pub len: u64,
    identity: FileIdentity,
}

impl CachedMeta {
    fn from_file(file: &std::fs::File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        // An in-place write can keep both the length and the modification time.
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: The file owns the handle. The buffer matches the FileBasicInfo class.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            changed: info.ChangeTime,
            modified: meta.modified().ok(),
            len: meta.len(),
            identity: file_identity(file)?,
        })
    }

    fn from_vfs(meta: rapira_bundle::VfsMeta) -> Self {
        Self {
            changed: 0,
            modified: UNIX_EPOCH.checked_add(Duration::from_secs(meta.mtime)),
            len: meta.size,
            identity: FileIdentity {
                volume_serial: 0,
                file_index: meta.ino,
            },
        }
    }

    /// httpdate accepts years 1970 through 9999.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified.filter(|t| {
            t.duration_since(UNIX_EPOCH)
                .is_ok_and(|d| d.as_secs() < 253_402_300_800)
        })
    }

    fn last_modified_header(&self) -> Option<HeaderValue> {
        self.modified().map(|time| {
            HeaderValue::from_str(&HttpDate::from(time).to_string()).expect("HTTP date")
        })
    }
}

struct OpenedFile {
    file: std::fs::File,
    meta: CachedMeta,
}

pub(super) enum FileBody {
    Memory(Bytes),
    Disk(tokio::fs::File),
}

pub(super) struct CachedFile {
    pub meta: CachedMeta,
    pub etag: Option<HeaderValue>,
    pub last_modified: Option<HeaderValue>,
    pub body: FileBody,
}

struct Entry {
    body: Bytes,
    meta: CachedMeta,
    etag: Option<HeaderValue>,
    last_modified: Option<HeaderValue>,
    checked: Instant,
}

impl Entry {
    fn file(&self) -> CachedFile {
        CachedFile {
            meta: self.meta,
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
            body: FileBody::Memory(self.body.clone()),
        }
    }
}

struct CachedRoot {
    path: Arc<Path>,
    identity: FileIdentity,
    checked: Instant,
}

#[derive(Default)]
struct Store {
    map: HashMap<PathBuf, Entry>,
    bytes: usize,
    /// No resident entry can expire before this time.
    next_expiry: Option<Instant>,
    /// Last canonical path and file identity of the static root.
    canon_root: Option<CachedRoot>,
}

enum Lookup<'a> {
    Fresh(&'a Entry),
    Stale,
    Absent,
}

impl Store {
    fn lookup(&self, path: &Path, now: Instant) -> Lookup<'_> {
        match self.map.get(path) {
            Some(entry) if now.duration_since(entry.checked) < TTL => Lookup::Fresh(entry),
            Some(_) => Lookup::Stale,
            None => Lookup::Absent,
        }
    }

    fn fresh_root(&self, identity: FileIdentity, now: Instant) -> Option<Arc<Path>> {
        self.canon_root
            .as_ref()
            .filter(|r| r.identity == identity && now.duration_since(r.checked) < TTL)
            .map(|r| Arc::clone(&r.path))
    }

    fn take(&mut self, path: &Path) {
        if let Some((stored, entry)) = self.map.remove_entry(path) {
            self.bytes -= Self::footprint(&stored, entry.body.len());
        }
    }

    fn footprint(path: &Path, body: usize) -> usize {
        body + path.as_os_str().len() + ENTRY_OVERHEAD
    }

    /// Equal paths can have different lengths, for example `a/b` and `a//b`.
    fn fits(&self, path: &Path, body: u64) -> bool {
        let reclaimed = self
            .map
            .get_key_value(path)
            .map_or(0, |(stored, e)| Self::footprint(stored, e.body.len()));
        self.bytes - reclaimed + Self::footprint(path, body as usize) <= MAX_TOTAL
    }

    /// Remove entries that the backend did not check in the last second.
    fn drop_expired(&mut self, now: Instant) {
        let mut freed = 0;
        let mut oldest = now;
        self.map.retain(|path, entry| {
            if now.duration_since(entry.checked) < TTL {
                oldest = oldest.min(entry.checked);
                return true;
            }
            freed += Self::footprint(path, entry.body.len());
            false
        });
        self.bytes -= freed;
        self.next_expiry = Some(oldest + TTL);
    }

    /// A full cache still serves its entries. It removes the stale entries before it refuses
    /// a new file. A cache that holds only fresh entries refuses every new file until the load
    /// decreases.
    fn make_room(&mut self, path: &Path, body: u64, now: Instant) -> bool {
        if self.fits(path, body) {
            return true;
        }
        if self.next_expiry.is_some_and(|expiry| now < expiry) {
            return false;
        }
        self.drop_expired(now);
        self.fits(path, body)
    }

    /// Refreshes an entry that still matches the file. Removes an entry that does not match.
    /// A path with no entry stays out of the map until `fill` has a body for it.
    fn revalidate(&mut self, path: &Path, meta: &CachedMeta, now: Instant) -> Option<CachedFile> {
        match self.map.get_mut(path) {
            Some(entry) if &entry.meta == meta => {
                entry.checked = now;
                self.next_expiry = self.next_expiry.map(|expiry| expiry.min(now + TTL));
                Some(entry.file())
            }
            Some(_) => {
                self.take(path);
                None
            }
            None => None,
        }
    }

    /// The capacity check runs before the removal, so a refused entry leaves the resident one
    /// in place.
    fn put(
        &mut self,
        path: PathBuf,
        body: Bytes,
        meta: CachedMeta,
        etag: Option<HeaderValue>,
        last_modified: Option<HeaderValue>,
        now: Instant,
    ) {
        if !self.make_room(&path, body.len() as u64, now) {
            return;
        }
        self.take(&path);
        self.bytes += Self::footprint(&path, body.len());
        self.map.insert(
            path,
            Entry {
                body,
                meta,
                etag,
                last_modified,
                checked: now,
            },
        );
    }
}

/// Returns true when `file` (after stripping Windows trailing dots and spaces) ends with any
/// ASCII case-insensitive suffix in `forbid`.
pub(crate) fn has_forbidden_suffix(file: &str, forbid: &[String]) -> bool {
    let trimmed = file.trim_end_matches(['.', ' ']).as_bytes();
    forbid.iter().any(|ext| {
        let start = trimmed.len().saturating_sub(ext.len());
        trimmed[start..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

/// Returns true when a canonical target path relative to the static root has no dot-segment,
/// non-UTF-8 segment, Windows separator or ADS marker, or forbidden suffix.
pub(crate) fn is_allowed_target(rel: &Path, forbid: &[String]) -> bool {
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return false;
                };
                if s.starts_with('.') || s.contains(['\\', ':']) {
                    return false;
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    let Some(file) = rel.file_name().and_then(OsStr::to_str) else {
        return true;
    };
    !has_forbidden_suffix(file, forbid)
}

pub(crate) struct CachingBackend {
    store: RwLock<Store>,
    root: Arc<Path>,
    forbid: Arc<[String]>,
}

impl CachingBackend {
    pub(crate) fn new(root: Arc<Path>, forbid: Arc<[String]>) -> Self {
        Self {
            store: RwLock::new(Store::default()),
            root,
            forbid,
        }
    }

    /// The critical section contains only map operations and integer arithmetic. A poisoned
    /// lock therefore cannot mean that the store is in a bad state.
    fn read(&self) -> RwLockReadGuard<'_, Store> {
        self.store.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Store> {
        self.store.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolves `path` canonically and checks that it stays inside the canonical static root
    /// without dot-segments, Windows separators or ADS markers, or forbidden suffixes. Reuses
    /// the cached canonical root when its file identity still matches within `TTL` and refreshes
    /// it on identity or prefix mismatch so deploys and rollbacks take effect immediately.
    fn resolve_allowed(&self, path: &Path, now: Instant) -> io::Result<PathBuf> {
        let canon_target = std::fs::canonicalize(path)?;
        let Ok(root_id) = open_for_meta(self.root.as_ref()).and_then(|f| file_identity(&f)) else {
            if self.read().canon_root.is_some() {
                self.write().canon_root = None;
            }
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let cached = self.read().fresh_root(root_id, now);
        let root = match cached {
            Some(root) if canon_target.starts_with(root.as_ref()) => root,
            _ => {
                let Ok(fresh) = std::fs::canonicalize(self.root.as_ref()) else {
                    self.write().canon_root = None;
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                };
                let Ok(fresh_id) = open_for_meta(&fresh).and_then(|f| file_identity(&f)) else {
                    self.write().canon_root = None;
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                };
                let fresh: Arc<Path> = Arc::from(fresh.as_path());
                self.write().canon_root = Some(CachedRoot {
                    path: Arc::clone(&fresh),
                    identity: fresh_id,
                    checked: now,
                });
                fresh
            }
        };
        let Ok(rel) = canon_target.strip_prefix(root.as_ref()) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        if !is_allowed_target(rel, &self.forbid) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(canon_target)
    }

    pub(super) async fn open(&self, path: PathBuf) -> io::Result<CachedFile> {
        let now = Instant::now();
        let stale = match self.read().lookup(&path, now) {
            Lookup::Fresh(entry) => return Ok(entry.file()),
            Lookup::Stale => true,
            Lookup::Absent => false,
        };
        let opened = match self.open_disk(&path, now) {
            Ok(opened) => opened,
            Err(err) => {
                if stale {
                    self.write().take(&path);
                }
                return Err(err);
            }
        };
        if stale && let Some(file) = self.write().revalidate(&path, &opened.meta, now) {
            return Ok(file);
        }
        if opened.meta.len > MAX_FILE || !self.write().make_room(&path, opened.meta.len, now) {
            return Ok(Self::stream(opened.file, opened.meta));
        }
        self.fill(path, opened.file, opened.meta).await
    }

    fn open_disk(&self, path: &Path, now: Instant) -> io::Result<OpenedFile> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let canon = self.resolve_allowed(path, now)?;
        let file = std::fs::File::open(&canon)?;
        let meta = CachedMeta::from_file(&file)?;
        Ok(OpenedFile { file, meta })
    }

    fn stream(file: std::fs::File, meta: CachedMeta) -> CachedFile {
        CachedFile {
            body: FileBody::Disk(tokio::fs::File::from_std(file)),
            last_modified: meta.last_modified_header(),
            meta,
            etag: None,
        }
    }

    async fn fill(
        &self,
        path: PathBuf,
        file: std::fs::File,
        meta: CachedMeta,
    ) -> io::Result<CachedFile> {
        let snapshot = tokio::task::spawn_blocking(move || {
            let mut file = file;
            let mut buf = Vec::with_capacity(meta.len as usize + 1);
            // Bound the read if the file grows. Stream a file that changed during the read.
            (&file).take(meta.len + 1).read_to_end(&mut buf)?;
            let reread = CachedMeta::from_file(&file)?;
            if reread != meta || buf.len() as u64 != meta.len {
                file.rewind()?;
                return io::Result::Ok(Self::stream(file, reread));
            }
            let last_modified = meta.last_modified_header();
            let etag = last_modified.as_ref().map(|_| {
                let hash = STANDARD_NO_PAD.encode(Sha256::digest(&buf));
                HeaderValue::from_str(&format!(r#""{hash}""#)).expect("base64 ETag")
            });
            Ok(CachedFile {
                body: FileBody::Memory(Bytes::from(buf)),
                meta,
                etag,
                last_modified,
            })
        })
        .await
        .map_err(io::Error::other)??;
        match &snapshot.body {
            FileBody::Memory(body) => self.write().put(
                path,
                body.clone(),
                meta,
                snapshot.etag.clone(),
                snapshot.last_modified.clone(),
                Instant::now(),
            ),
            FileBody::Disk(_) => self.write().take(&path),
        }
        Ok(snapshot)
    }
}

pub(crate) struct VfsBackend {
    vfs: &'static rapira_bundle::Vfs,
    canon_root: Option<&'static Path>,
    forbid: Arc<[String]>,
}

impl VfsBackend {
    pub(crate) fn new(
        vfs: &'static rapira_bundle::Vfs,
        root: &Path,
        forbid: Arc<[String]>,
    ) -> Self {
        let canon_root = root.to_str().and_then(|s| match vfs.lookup(s, None, true) {
            rapira_bundle::VfsLookup::Found { canonical, node } if node.meta().is_dir => {
                Some(Path::new(canonical))
            }
            _ => None,
        });
        Self {
            vfs,
            canon_root,
            forbid,
        }
    }

    fn lookup_allowed(&self, path: &Path) -> io::Result<&'static rapira_bundle::VfsNode> {
        let Some(canon_root) = self.canon_root else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let (canonical, node) = self
            .vfs
            .lookup_io(path)
            .unwrap_or_else(|| Err(io::Error::from(io::ErrorKind::NotFound)))?;
        let Ok(rel) = Path::new(canonical).strip_prefix(canon_root) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        if !is_allowed_target(rel, &self.forbid) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(node)
    }

    pub(super) fn open(&self, path: &Path) -> io::Result<CachedFile> {
        let rapira_bundle::VfsNode::File { data, meta } = self.lookup_allowed(path)? else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let meta = CachedMeta::from_vfs(*meta);
        let last_modified = meta.last_modified_header();
        // A bundle identifies the immutable payload. Each file has a unique inode in it.
        let etag = last_modified.as_ref().map(|_| {
            let tag = format!(
                r#""{}-{:x}""#,
                self.vfs.bundle_id(),
                meta.identity.file_index
            );
            HeaderValue::from_str(&tag).expect("bundle digest and inode")
        });
        Ok(CachedFile {
            body: FileBody::Memory(data.clone()),
            meta,
            etag,
            last_modified,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn equivalent_paths_release_the_space_of_the_stored_name() {
        let short = Path::new("css/app.css");
        let long = Path::new("css//app.css");
        let now = Instant::now();
        let mut store = Store::default();
        // Fill each slot with the same number of bytes, including its name.
        let len = MAX_FILE - (ENTRY_OVERHEAD + short.as_os_str().len()) as u64;
        let meta = CachedMeta {
            changed: 0,
            modified: Some(UNIX_EPOCH),
            len,
            identity: FileIdentity {
                volume_serial: 0,
                file_index: 1,
            },
        };
        let body = Bytes::from(vec![b'x'; len as usize]);
        for i in 1..MAX_TOTAL / MAX_FILE as usize {
            let path = PathBuf::from(format!("css/f{i:02}.css"));
            store.put(path, body.clone(), meta, None, None, now);
        }
        store.put(short.into(), body.clone(), meta, None, None, now);
        assert!(!store.make_room(long, len, now));
        assert!(store.make_room(long, len - 1, now));
        let smaller = CachedMeta {
            len: len - 1,
            ..meta
        };
        store.put(long.into(), body.slice(1..), smaller, None, None, now);
        assert!(store.make_room(short, len, now));
        store.put(short.into(), body, meta, None, None, now);
        let changed = CachedMeta { changed: 1, ..meta };
        assert!(store.revalidate(long, &changed, now + TTL).is_none());
        let next = Path::new("css/new.css");
        assert!(store.fits(next, len));
        assert!(!store.fits(next, len + 1));
    }

    #[test]
    fn full_cache_uses_the_first_possible_expiry() {
        struct Case {
            name: &'static str,
            revalidate_ms: Option<i64>,
            replace: bool,
            attempt_ms: u64,
            fits: bool,
            first_present: bool,
            next_expiry_ms: u64,
        }
        let cases = [
            Case {
                name: "full cache before first expiry",
                revalidate_ms: None,
                replace: false,
                attempt_ms: 999,
                fits: false,
                first_present: true,
                next_expiry_ms: 1000,
            },
            Case {
                name: "first expiry permits admission and keeps later entries",
                revalidate_ms: None,
                replace: false,
                attempt_ms: 1000,
                fits: true,
                first_present: false,
                next_expiry_ms: 1500,
            },
            Case {
                name: "revalidation extends the first entry freshness",
                revalidate_ms: Some(900),
                replace: false,
                attempt_ms: 1000,
                fits: false,
                first_present: true,
                next_expiry_ms: 1500,
            },
            Case {
                name: "a delayed stat can lower the first expiry",
                revalidate_ms: Some(-200),
                replace: false,
                attempt_ms: 800,
                fits: true,
                first_present: false,
                next_expiry_ms: 1500,
            },
            Case {
                name: "same size replacement keeps the capacity accounting",
                revalidate_ms: None,
                replace: true,
                attempt_ms: 1000,
                fits: false,
                first_present: true,
                next_expiry_ms: 1500,
            },
        ];
        let anchor = Instant::now() + TTL;
        let body = Bytes::from(vec![b'a'; MAX_FILE as usize]);
        let replacement = Bytes::from(vec![b'b'; MAX_FILE as usize]);
        let meta = CachedMeta {
            changed: 0,
            modified: Some(UNIX_EPOCH),
            len: MAX_FILE,
            identity: FileIdentity {
                volume_serial: 0,
                file_index: 0,
            },
        };
        for case in cases {
            let mut store = Store::default();
            for index in 0..63 {
                let checked = if index == 0 {
                    anchor
                } else {
                    anchor + Duration::from_millis(500)
                };
                store.put(
                    PathBuf::from(format!("f{index:02}.bin")),
                    body.clone(),
                    meta,
                    None,
                    None,
                    checked,
                );
            }
            let first = Path::new("f00.bin");
            let other = Path::new("f01.bin");
            let incoming = Path::new("next.bin");
            assert!(
                !store.make_room(incoming, MAX_FILE, anchor + Duration::from_millis(700)),
                "{}",
                case.name
            );
            assert_eq!(store.next_expiry, Some(anchor + TTL), "{}", case.name);
            if let Some(offset) = case.revalidate_ms {
                let checked = if offset < 0 {
                    anchor - Duration::from_millis(offset.unsigned_abs())
                } else {
                    anchor + Duration::from_millis(offset as u64)
                };
                store.revalidate(first, &meta, checked);
            }
            if case.replace {
                store.put(
                    first.to_path_buf(),
                    replacement.clone(),
                    meta,
                    None,
                    None,
                    anchor + Duration::from_millis(800),
                );
            }
            let now = anchor + Duration::from_millis(case.attempt_ms);
            assert_eq!(
                store.make_room(incoming, MAX_FILE, now),
                case.fits,
                "{}",
                case.name
            );
            assert_eq!(
                store.map.contains_key(first),
                case.first_present,
                "{}",
                case.name
            );
            assert_eq!(store.map[other].body, body, "{}", case.name);
            assert_eq!(
                store.next_expiry,
                Some(anchor + Duration::from_millis(case.next_expiry_ms)),
                "{}",
                case.name
            );
            if case.first_present {
                assert_eq!(
                    &store.map[first].body,
                    if case.replace { &replacement } else { &body },
                    "{}",
                    case.name
                );
            }
            if case.fits {
                store.put(incoming.to_path_buf(), body.clone(), meta, None, None, now);
                assert_eq!(store.map[incoming].body, body, "{}", case.name);
            }
            assert!(store.bytes <= MAX_TOTAL, "{}", case.name);
            assert_eq!(
                store.bytes,
                store
                    .map
                    .iter()
                    .map(|(path, entry)| Store::footprint(path, entry.body.len()))
                    .sum::<usize>(),
                "{}",
                case.name
            );
        }
    }

    /// httpdate formats a time from the epoch up to the end of year 9999 and panics outside
    /// that range. https://docs.rs/httpdate/1.0.3/src/httpdate/date.rs.html#47-57
    #[test]
    fn modified_gives_only_a_time_that_an_http_date_holds() {
        struct Case {
            name: &'static str,
            modified: Option<SystemTime>,
            served: Option<SystemTime>,
        }
        let last_second_of_9999 = UNIX_EPOCH + Duration::from_secs(253_402_300_799);
        let cases = [
            Case {
                name: "epoch",
                modified: Some(UNIX_EPOCH),
                served: Some(UNIX_EPOCH),
            },
            Case {
                name: "last second of 9999",
                modified: Some(last_second_of_9999),
                served: Some(last_second_of_9999),
            },
            Case {
                name: "year 10000",
                modified: Some(UNIX_EPOCH + Duration::from_secs(253_402_300_800)),
                served: None,
            },
            Case {
                name: "one second before epoch",
                modified: Some(UNIX_EPOCH - Duration::from_secs(1)),
                served: None,
            },
            Case {
                name: "absent",
                modified: None,
                served: None,
            },
        ];
        for case in cases {
            let meta = CachedMeta {
                changed: 0,
                modified: case.modified,
                len: 1,
                identity: FileIdentity {
                    volume_serial: 0,
                    file_index: 0,
                },
            };
            assert_eq!(meta.modified(), case.served, "{}", case.name);
        }
    }

    #[test]
    fn from_vfs_handles_out_of_range_mtime() {
        struct Case {
            name: &'static str,
            mtime: u64,
            want: Option<SystemTime>,
        }
        let cases = [
            Case {
                name: "valid epoch timestamp",
                mtime: 1_700_000_000,
                want: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            },
            Case {
                name: "u64 max overflows SystemTime cleanly",
                mtime: u64::MAX,
                want: None,
            },
        ];
        for case in cases {
            let meta = CachedMeta::from_vfs(rapira_bundle::VfsMeta {
                is_dir: false,
                is_symlink: false,
                size: 10,
                mode: 0o644,
                mtime: case.mtime,
                ino: 2,
            });
            assert_eq!(meta.modified, case.want, "{}", case.name);
        }
    }

    #[test]
    fn lookup_distinguishes_fresh_stale_and_absent() {
        #[derive(Debug, PartialEq, Eq)]
        enum State {
            Fresh,
            Stale,
            Absent,
        }
        struct Case {
            name: &'static str,
            path: &'static str,
            elapsed_ms: u64,
            want: State,
        }
        let anchor = Instant::now();
        let mut store = Store::default();
        store.put(
            PathBuf::from("app.css"),
            Bytes::from_static(b"body{}"),
            CachedMeta {
                changed: 0,
                modified: Some(UNIX_EPOCH),
                len: 6,
                identity: FileIdentity {
                    volume_serial: 0,
                    file_index: 1,
                },
            },
            None,
            None,
            anchor,
        );
        let cases = [
            Case {
                name: "resident entry within ttl is fresh",
                path: "app.css",
                elapsed_ms: 999,
                want: State::Fresh,
            },
            Case {
                name: "resident entry at ttl boundary is stale",
                path: "app.css",
                elapsed_ms: 1000,
                want: State::Stale,
            },
            Case {
                name: "missing path is absent",
                path: "missing.css",
                elapsed_ms: 0,
                want: State::Absent,
            },
        ];
        for case in cases {
            let got = match store.lookup(
                Path::new(case.path),
                anchor + Duration::from_millis(case.elapsed_ms),
            ) {
                Lookup::Fresh(_) => State::Fresh,
                Lookup::Stale => State::Stale,
                Lookup::Absent => State::Absent,
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn is_allowed_target_checks_windows_and_dot_rules() {
        struct Case {
            name: &'static str,
            rel: PathBuf,
            allowed: bool,
        }
        let forbid = vec![".php".into()];
        let unpaired = PathBuf::from(OsString::from_wide(&[0xD800, b'.' as u16, b'c' as u16]));
        let cases = [
            Case {
                name: "empty root relative path",
                rel: PathBuf::new(),
                allowed: true,
            },
            Case {
                name: "normal nested asset",
                rel: PathBuf::from("assets/app.css"),
                allowed: true,
            },
            Case {
                name: "dotfile",
                rel: PathBuf::from(".env"),
                allowed: false,
            },
            Case {
                name: "file in dot directory",
                rel: PathBuf::from(".git/config"),
                allowed: false,
            },
            Case {
                name: "uppercase forbidden suffix",
                rel: PathBuf::from("admin/Index.PHP"),
                allowed: false,
            },
            Case {
                name: "forbidden suffix with trailing dot and space",
                rel: PathBuf::from("index.php. "),
                allowed: false,
            },
            Case {
                name: "alternate data stream colon",
                rel: PathBuf::from("index.php:data.css"),
                allowed: false,
            },
            Case {
                name: "non-utf8 wide segment",
                rel: unpaired,
                allowed: false,
            },
        ];
        for case in cases {
            assert_eq!(
                is_allowed_target(&case.rel, &forbid),
                case.allowed,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn fresh_root_requires_matching_identity_and_ttl() {
        struct Case {
            name: &'static str,
            cached: Option<&'static str>,
            volume_serial: u32,
            file_index: u64,
            elapsed_ms: u64,
            want: Option<&'static str>,
        }
        let anchor = Instant::now();
        let cases = [
            Case {
                name: "empty root cache returns none",
                cached: None,
                volume_serial: 1,
                file_index: 100,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "matching identity within ttl is fresh",
                cached: Some(r"C:\srv\releases\r1"),
                volume_serial: 1,
                file_index: 100,
                elapsed_ms: 999,
                want: Some(r"C:\srv\releases\r1"),
            },
            Case {
                name: "different volume serial invalidates cached root",
                cached: Some(r"C:\srv\releases\r1"),
                volume_serial: 2,
                file_index: 100,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "different file index invalidates cached root",
                cached: Some(r"C:\srv\releases\r1"),
                volume_serial: 1,
                file_index: 200,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "matching identity at ttl boundary is expired",
                cached: Some(r"C:\srv\releases\r1"),
                volume_serial: 1,
                file_index: 100,
                elapsed_ms: 1000,
                want: None,
            },
        ];
        for case in cases {
            let store = Store {
                canon_root: case.cached.map(|p| CachedRoot {
                    path: Arc::from(Path::new(p)),
                    identity: FileIdentity {
                        volume_serial: 1,
                        file_index: 100,
                    },
                    checked: anchor,
                }),
                ..Store::default()
            };
            let got = store.fresh_root(
                FileIdentity {
                    volume_serial: case.volume_serial,
                    file_index: case.file_index,
                },
                anchor + Duration::from_millis(case.elapsed_ms),
            );
            assert_eq!(got.as_deref(), case.want.map(Path::new), "{}", case.name);
        }
    }
}
