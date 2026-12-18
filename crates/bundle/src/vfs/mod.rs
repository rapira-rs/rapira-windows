mod glob;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind};

pub use glob::{
    GLOB_BRACE, GLOB_MARK, GLOB_NOCHECK, GLOB_NOSORT, GLOB_ONLYDIR, GlobItem, GlobLimits,
    GlobLookup,
};

pub const MOUNT_ROOT: &str = "/app";
pub(super) const MOUNT_SEG: &str = "app";
const MAX_SYMLINK_DEPTH: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VfsMeta {
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mode: u32,
    pub mtime: u64,
    pub ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
}

#[derive(Debug, Clone)]
pub enum VfsNode {
    File { data: Bytes, meta: VfsMeta },
    Dir { meta: VfsMeta },
    Symlink { target: String, meta: VfsMeta },
}

impl VfsNode {
    pub fn meta(&self) -> VfsMeta {
        match self {
            Self::File { meta, .. } | Self::Dir { meta } | Self::Symlink { meta, .. } => *meta,
        }
    }
}

#[derive(Debug)]
pub enum VfsLookup<'a> {
    /// Path lies outside `/app`; the caller falls back to the host filesystem.
    Outside,
    /// Path lies inside `/app`, but no entry exists.
    NotFound,
    /// Path inside `/app` hit a symlink cycle (`ELOOP`).
    Loop,
    /// Path resolved to a virtual entry.
    Found {
        /// Canonical POSIX path starting with `/app`.
        canonical: &'a str,
        node: &'a VfsNode,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsDirError {
    NotFound,
    NotDir,
    Loop,
}

/// Read-only in-memory virtual filesystem for a verified `Bundle`.
#[derive(Debug)]
pub struct Vfs {
    bundle_id: String,
    config_path: String,
    php_ini_path: Option<String>,
    nodes: HashMap<String, VfsNode>,
    pub(super) children: HashMap<String, Vec<DirEntry>>,
    has_symlinks: bool,
}

fn dir_node(mode: u32, mtime: u64, ino: u64) -> VfsNode {
    VfsNode::Dir {
        meta: VfsMeta {
            is_dir: true,
            is_symlink: false,
            size: 0,
            mode,
            mtime,
            ino,
        },
    }
}

impl Vfs {
    /// Builds an indexed in-memory VFS from a decoded `Bundle`.
    pub fn from_bundle(bundle: Bundle) -> Self {
        let Bundle {
            manifest,
            manifest_sha256: bundle_id,
            payload,
        } = bundle;
        let config_path = format!("{MOUNT_ROOT}/{}", manifest.config);
        let php_ini_path = manifest
            .php_ini
            .as_ref()
            .map(|p| format!("{MOUNT_ROOT}/{p}"));

        #[derive(Clone, Copy)]
        struct ChildKind {
            is_dir: bool,
            is_symlink: bool,
        }

        let mut nodes = HashMap::with_capacity(manifest.entries.len() + 1);
        let mut child_maps: HashMap<String, BTreeMap<String, ChildKind>> = HashMap::new();
        let mut has_symlinks = false;

        let root_mtime = manifest.created_at.max(1);
        nodes.insert(MOUNT_ROOT.to_string(), dir_node(0o755, root_mtime, 1));
        child_maps.entry(MOUNT_ROOT.to_string()).or_default();

        let mut next_ino = 2u64;
        let mut alloc_ino = || {
            let ino = next_ino;
            next_ino += 1;
            ino
        };
        for entry in manifest.entries {
            let mtime = entry.mtime.max(1);
            let ino = alloc_ino();
            let is_dir = matches!(entry.kind, EntryKind::Dir);
            let is_symlink = matches!(entry.kind, EntryKind::Symlink { .. });
            has_symlinks |= is_symlink;
            let node = match entry.kind {
                EntryKind::Dir => dir_node(entry.mode, mtime, ino),
                EntryKind::File { offset, size } => {
                    let start = offset as usize;
                    let end = start + size as usize;
                    let data = if end <= payload.len() {
                        payload.slice(start..end)
                    } else {
                        Bytes::new()
                    };
                    VfsNode::File {
                        data,
                        meta: VfsMeta {
                            is_dir: false,
                            is_symlink: false,
                            size,
                            mode: entry.mode,
                            mtime,
                            ino,
                        },
                    }
                }
                EntryKind::Symlink { target } => {
                    let size = target.len() as u64;
                    VfsNode::Symlink {
                        target,
                        meta: VfsMeta {
                            is_dir: false,
                            is_symlink: true,
                            size,
                            mode: 0o777,
                            mtime,
                            ino,
                        },
                    }
                }
            };

            let full_path = format!("{MOUNT_ROOT}/{}", entry.path);
            // Register the entry and create any missing parent directories.
            let mut cur = full_path.as_str();
            let mut kind = ChildKind { is_dir, is_symlink };
            while let Some((parent, name)) = cur.rsplit_once('/') {
                child_maps
                    .entry(parent.to_string())
                    .or_default()
                    .insert(name.to_string(), kind);
                if parent == MOUNT_ROOT {
                    break;
                }
                nodes
                    .entry(parent.to_string())
                    .or_insert_with(|| dir_node(0o755, root_mtime, alloc_ino()));
                cur = parent;
                kind = ChildKind {
                    is_dir: true,
                    is_symlink: false,
                };
            }

            if is_dir {
                child_maps.entry(full_path.clone()).or_default();
            }
            nodes.insert(full_path, node);
        }

        let children = child_maps
            .into_iter()
            .map(|(dir, map)| {
                let list = map
                    .into_iter()
                    .map(|(name, kind)| DirEntry {
                        name,
                        is_dir: kind.is_dir,
                        is_symlink: kind.is_symlink,
                    })
                    .collect();
                (dir, list)
            })
            .collect();

        Self {
            bundle_id,
            config_path,
            php_ini_path,
            nodes,
            children,
            has_symlinks,
        }
    }

    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    pub fn config_path(&self) -> &str {
        &self.config_path
    }

    pub fn php_ini_path(&self) -> Option<&str> {
        self.php_ini_path.as_deref()
    }

    /// Returns `true` when `(raw, cwd)` resolves inside `/app`, even if no entry exists.
    pub fn is_under_mount(&self, raw: &str, cwd: Option<&str>) -> bool {
        !matches!(self.lookup(raw, cwd, false), VfsLookup::Outside)
    }

    /// Checks whether Windows PHP's `;`-separated `open_basedir` list allows `path`.
    pub fn check_open_basedir(&self, path: &str, open_basedir: &str, cwd: Option<&str>) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        let cwd_cow = cwd.map(normalize_slashes);
        let cwd_ref = cwd_cow.as_deref();
        let Some(target) = self.resolve_for_open_basedir(path, cwd_ref) else {
            return false;
        };
        for entry in open_basedir.split(';').filter(|s| !s.is_empty()) {
            let (base, allow_subpath): (Cow<'_, str>, bool) = match self
                .lookup(entry, cwd_ref, true)
            {
                VfsLookup::Found { canonical, node } => (
                    Cow::Borrowed(canonical),
                    matches!(node, VfsNode::Dir { .. })
                        || entry.ends_with('/')
                        || entry.ends_with('\\'),
                ),
                _ => {
                    let entry_norm = normalize_slashes(entry);
                    if entry_norm.ends_with('/') {
                        let trimmed = entry_norm.trim_end_matches('/');
                        if matches!(
                            self.lookup(trimmed, cwd_ref, true),
                            VfsLookup::Found { node, .. } if !matches!(node, VfsNode::Dir { .. })
                        ) {
                            continue;
                        }
                    }
                    let Some(stripped) = strip_file_scheme(entry) else {
                        continue;
                    };
                    let is_unc = is_unc_or_device_raw(stripped);
                    let norm = normalize_slashes(stripped);
                    let Some(lex) = normalize_lexical(norm.as_ref(), cwd_ref, is_unc) else {
                        continue;
                    };
                    (Cow::Owned(lex), true)
                }
            };
            if base_allows_target(base.as_ref(), target.as_ref(), allow_subpath) {
                return true;
            }
        }
        false
    }

    /// Resolves symlinks (including dangling targets) lexically before checking `open_basedir`.
    fn resolve_for_open_basedir(&self, path: &str, cwd: Option<&str>) -> Option<Cow<'_, str>> {
        match self.lookup(path, cwd, true) {
            VfsLookup::Found { canonical, .. } => return Some(Cow::Borrowed(canonical)),
            VfsLookup::Loop => return None,
            VfsLookup::NotFound | VfsLookup::Outside => {}
        }
        let stripped = strip_file_scheme(path)?;
        if stripped.is_empty() {
            return None;
        }
        let is_unc = is_unc_or_device_raw(stripped);
        let norm = normalize_slashes(stripped);
        if is_unc || has_windows_host_prefix(norm.as_ref()) {
            return normalize_lexical(norm.as_ref(), cwd, is_unc).map(Cow::Owned);
        }
        let full: Cow<'_, str> = if norm.starts_with('/') {
            Cow::Borrowed(norm.as_ref())
        } else {
            let base = cwd.filter(|c| !c.is_empty())?;
            if is_unc_or_device_raw(base) || has_windows_host_prefix(base) {
                return normalize_lexical(norm.as_ref(), Some(base), is_unc_or_device_raw(base))
                    .map(Cow::Owned);
            }
            if !base.starts_with('/') {
                return None;
            }
            Cow::Owned(format!("{}/{}", base.trim_end_matches('/'), norm))
        };

        let mut pending: VecDeque<&str> = full.split('/').filter(|s| !s.is_empty()).collect();
        let mut cur = String::with_capacity(full.len());
        let mut symlinks_followed = 0usize;

        while let Some(segment) = pending.pop_front() {
            match segment {
                "." => continue,
                ".." => {
                    if let Some(slash) = cur.rfind('/') {
                        cur.truncate(slash);
                    }
                    continue;
                }
                _ => {}
            }
            let prev_len = cur.len();
            cur.push('/');
            cur.push_str(segment);
            if cur.len() > MOUNT_ROOT.len()
                && is_mount_path(&cur)
                && let Some(node) = self.nodes.get(cur.as_str())
            {
                match node {
                    VfsNode::Symlink { target, .. } => {
                        symlinks_followed += 1;
                        if symlinks_followed > MAX_SYMLINK_DEPTH {
                            return None;
                        }
                        if target.starts_with('/') {
                            cur.clear();
                        } else {
                            cur.truncate(prev_len);
                        }
                        for part in target.rsplit('/').filter(|s| !s.is_empty()) {
                            pending.push_front(part);
                        }
                    }
                    VfsNode::File { .. } if !pending.is_empty() => return None,
                    _ => {}
                }
            }
        }
        if cur.is_empty() {
            cur.push('/');
        }
        Some(Cow::Owned(cur))
    }

    /// Resolves `raw` component-by-component and follows symlinks before applying `..`.
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        let mut hops = 0;
        self.lookup_with_hops(raw, cwd, follow_last, &mut hops)
    }

    /// Resolves `path` in the VFS and maps errors to `io::Error`, returning `None` outside `/app`.
    pub fn lookup_io(&self, path: &Path) -> Option<io::Result<(&str, &VfsNode)>> {
        let raw = path.to_str()?;
        match self.lookup(raw, None, true) {
            VfsLookup::Outside => None,
            VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
            VfsLookup::Loop => Some(Err(io::Error::other("symlink loop"))),
            VfsLookup::Found { canonical, node } => Some(Ok((canonical, node))),
        }
    }

    /// Opens a regular file from the VFS, returning `None` when `path` lies outside `/app`.
    pub fn open_file_io(&self, path: &Path) -> Option<io::Result<(Bytes, VfsMeta)>> {
        let res = self.lookup_io(path)?;
        Some(res.and_then(|(_, node)| match node {
            VfsNode::File { data, meta } => Ok((data.clone(), *meta)),
            VfsNode::Dir { .. } => Err(io::Error::from(io::ErrorKind::IsADirectory)),
            VfsNode::Symlink { .. } => Err(io::Error::other("symlink loop")),
        }))
    }

    /// The manifest requires directory parents. A matching key is canonical.
    fn lookup_absolute(
        &self,
        candidate: &str,
        must_be_dir: bool,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let mut walk = || self.walk_components(candidate, must_be_dir, follow_last, hops);
        let Some(rest) = strip_mount_prefix(candidate) else {
            // A dot component can lead to /app.
            if candidate.as_bytes().windows(2).any(|p| p == b"/.") {
                return walk();
            }
            return VfsLookup::Outside;
        };
        if let Some((canonical, node)) = self.nodes.get_key_value(candidate) {
            return match node {
                VfsNode::File { .. } if must_be_dir => VfsLookup::NotFound,
                VfsNode::Symlink { .. } if follow_last || must_be_dir => walk(),
                _ => VfsLookup::Found { canonical, node },
            };
        }
        // Only a dot, an empty component or a symlink can change a missing key.
        let needs_walk = candidate.as_bytes()[MOUNT_ROOT.len()..]
            .iter()
            .zip(rest.as_bytes())
            .fold(false, |found, (&byte, &next)| {
                found | ((byte == b'/') & matches!(next, b'/' | b'.'))
            });
        if needs_walk {
            return walk();
        }
        if self.has_symlinks {
            for (i, &byte) in rest.as_bytes().iter().enumerate() {
                if byte != b'/' {
                    continue;
                }
                match self.nodes.get(&candidate[..MOUNT_ROOT.len() + 1 + i]) {
                    Some(VfsNode::Dir { .. }) => {}
                    Some(VfsNode::Symlink { .. }) => return walk(),
                    Some(VfsNode::File { .. }) | None => return VfsLookup::NotFound,
                }
            }
        }
        VfsLookup::NotFound
    }

    fn lookup_with_hops(
        &self,
        raw: &str,
        cwd: Option<&str>,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let stripped = if raw.starts_with('/') {
            raw
        } else if let Some(path) = strip_file_scheme(raw) {
            path
        } else {
            return VfsLookup::Outside;
        };
        if stripped.is_empty() || has_windows_host_prefix(stripped) {
            return VfsLookup::Outside;
        }
        let normalized = normalize_slashes(stripped);
        let stripped = normalized.as_ref();
        let must_be_dir = stripped.ends_with('/');
        let candidate = if must_be_dir {
            stripped.trim_end_matches('/')
        } else {
            stripped
        };
        if stripped.starts_with('/') {
            return self.lookup_absolute(candidate, must_be_dir, follow_last, hops);
        }

        let cwd = cwd.map(normalize_slashes);
        let Some(base) = cwd.as_deref().filter(|base| is_mount_path(base)) else {
            return VfsLookup::Outside;
        };
        let base = base.trim_end_matches('/');
        let total = base.len() + 1 + candidate.len();
        if total <= 512 {
            let mut buf = [0u8; 512];
            buf[..base.len()].copy_from_slice(base.as_bytes());
            buf[base.len()] = b'/';
            buf[base.len() + 1..total].copy_from_slice(candidate.as_bytes());
            if let Ok(joined) = std::str::from_utf8(&buf[..total]) {
                return self.lookup_absolute(joined, must_be_dir, follow_last, hops);
            }
        }
        self.lookup_absolute(
            &format!("{base}/{candidate}"),
            must_be_dir,
            follow_last,
            hops,
        )
    }

    fn walk_components(
        &self,
        full: &str,
        mut must_be_dir: bool,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let mut path = full.split('/').filter(|s| !s.is_empty()).peekable();
        let mut target_parts = Vec::new();
        let mut cur = String::with_capacity(full.len());

        loop {
            let from_symlink = !target_parts.is_empty();
            let Some(segment) = target_parts.pop().or_else(|| path.next()) else {
                break;
            };
            match segment {
                "." => continue,
                ".." => {
                    if from_symlink && cur == MOUNT_ROOT {
                        return VfsLookup::NotFound;
                    }
                    if let Some(slash) = cur.rfind('/') {
                        cur.truncate(slash);
                    }
                    continue;
                }
                _ => {}
            }

            let prev_len = cur.len();
            cur.push('/');
            cur.push_str(segment);
            if cur.len() > MOUNT_ROOT.len() && is_mount_path(&cur) {
                let Some((canonical, node)) = self.nodes.get_key_value(cur.as_str()) else {
                    return VfsLookup::NotFound;
                };
                let is_last = target_parts.is_empty() && path.peek().is_none();
                match node {
                    VfsNode::Symlink { target, .. } if !is_last || follow_last || must_be_dir => {
                        *hops += 1;
                        if *hops > MAX_SYMLINK_DEPTH {
                            return VfsLookup::Loop;
                        }
                        if target.starts_with('/') {
                            return VfsLookup::NotFound;
                        }
                        if is_last && target.ends_with('/') {
                            must_be_dir = true;
                        }
                        cur.truncate(prev_len);
                        target_parts.extend(target.rsplit('/').filter(|s| !s.is_empty()));
                    }
                    VfsNode::File { .. } if !is_last || must_be_dir => {
                        return VfsLookup::NotFound;
                    }
                    _ if is_last => return VfsLookup::Found { canonical, node },
                    _ => {}
                }
            }
        }

        if !is_mount_path(&cur) {
            return VfsLookup::Outside;
        }
        match self.nodes.get_key_value(cur.as_str()) {
            Some((key, node)) => VfsLookup::Found {
                canonical: key.as_str(),
                node,
            },
            None => VfsLookup::NotFound,
        }
    }

    /// Lists directory children after following symlinks and returns the canonical path.
    pub fn list_dir_with_canonical(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<(&str, &[DirEntry])>, VfsDirError> {
        match self.lookup(raw, cwd, true) {
            VfsLookup::Outside => Ok(None),
            VfsLookup::NotFound => Err(VfsDirError::NotFound),
            VfsLookup::Loop => Err(VfsDirError::Loop),
            VfsLookup::Found {
                canonical,
                node: VfsNode::Dir { .. },
            } => {
                let entries = self
                    .children
                    .get(canonical)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Ok(Some((canonical, entries)))
            }
            VfsLookup::Found { .. } => Err(VfsDirError::NotDir),
        }
    }
}

/// Returns `true` when `path` targets the `/app` virtual mount.
pub fn is_vfs_path(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if has_windows_host_prefix(raw) {
        return false;
    }
    let norm = normalize_slashes(raw);
    if !norm.starts_with('/') {
        return false;
    }
    let Some(lex) = normalize_lexical(&norm, None, false) else {
        return false;
    };
    is_mount_path(&lex)
}

/// Resolves `value` against `dir` inside `/app` without letting `std::path::absolute` prepend a Windows drive letter.
pub fn resolve_under_vfs(dir: &Path, value: &str) -> PathBuf {
    if has_windows_host_prefix(value) {
        return PathBuf::from(value);
    }
    let val_norm = normalize_slashes(value);
    if val_norm.starts_with('/') {
        return PathBuf::from(clean_posix_dots(&val_norm));
    }
    let dir_str = dir.to_str().unwrap_or(MOUNT_ROOT);
    let dir_norm = normalize_slashes(dir_str);
    if val_norm.is_empty() {
        return PathBuf::from(clean_posix_dots(&dir_norm));
    }
    let joined = format!("{}/{}", dir_norm.trim_end_matches('/'), val_norm.as_ref());
    PathBuf::from(clean_posix_dots(&joined))
}

fn clean_posix_dots(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            s => parts.push(s),
        }
    }
    if raw.starts_with('/') {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

/// Returns `true` when `raw` starts with a PHP stream wrapper scheme other than `file://`.
pub fn has_non_file_scheme(raw: &str) -> bool {
    matches!(split_scheme(raw), Some((scheme, _)) if !scheme.eq_ignore_ascii_case("file"))
}

pub(super) fn normalize_slashes(raw: &str) -> Cow<'_, str> {
    if raw.contains('\\') {
        Cow::Owned(raw.replace('\\', "/"))
    } else {
        Cow::Borrowed(raw)
    }
}

/// Returns `true` for Windows drive prefixes (`C:...`, `/C:...`, `\C:...`) and UNC or device prefixes (`\\...`, `//...`).
pub(super) fn has_windows_host_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let has_drive = (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() >= 3
            && matches!(bytes[0], b'/' | b'\\')
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':');
    let is_unc =
        bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\');
    has_drive || is_unc
}

fn is_unc_or_device_raw(raw: &str) -> bool {
    raw.starts_with(r"\\") || raw.starts_with("//?/") || raw.starts_with("//./")
}

fn is_drive_or_unc(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.starts_with("//")
}

fn base_allows_target(base: &str, target: &str, allow_subpath: bool) -> bool {
    if base == "/" {
        return true;
    }
    let base_host = is_drive_or_unc(base);
    let target_host = is_drive_or_unc(target);
    if base_host != target_host {
        return false;
    }
    if base_host {
        if base.len() == 3 && base.ends_with(":/") {
            return target
                .as_bytes()
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(base.as_bytes()));
        }
        if target.eq_ignore_ascii_case(base) {
            return true;
        }
        return allow_subpath
            && target.len() > base.len()
            && target.as_bytes()[base.len()] == b'/'
            && target.as_bytes()[..base.len()].eq_ignore_ascii_case(base.as_bytes());
    }
    target == base
        || (allow_subpath
            && target
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/')))
}

pub(super) fn is_mount_path(path: &str) -> bool {
    path == MOUNT_ROOT
        || (path.len() > MOUNT_ROOT.len()
            && path.starts_with(MOUNT_ROOT)
            && path.as_bytes()[MOUNT_ROOT.len()] == b'/')
}

pub(super) fn strip_mount_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(MOUNT_ROOT).and_then(|rest| {
        if rest.is_empty() {
            Some("")
        } else {
            rest.strip_prefix('/')
        }
    })
}

fn strip_leading_slash_before_drive(raw: &str) -> &str {
    let b = raw.as_bytes();
    if b.len() >= 3
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && b[2] == b':'
        && (b.len() == 3 || b[3] == b'/')
    {
        &raw[1..]
    } else {
        raw
    }
}

fn normalize_lexical(raw: &str, cwd: Option<&str>, is_unc_raw: bool) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let trimmed = strip_leading_slash_before_drive(raw);
    let bytes = trimmed.as_bytes();
    let is_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';

    let (full, unc): (Cow<'_, str>, bool) = if is_drive || is_unc_raw || trimmed.starts_with('/') {
        (Cow::Borrowed(trimmed), is_unc_raw)
    } else {
        let base = cwd.filter(|c| !c.is_empty())?;
        let base_unc = is_unc_or_device_raw(base);
        let base_norm = normalize_slashes(base);
        (
            Cow::Owned(format!("{}/{trimmed}", base_norm.trim_end_matches('/'))),
            base_unc,
        )
    };

    let full_bytes = full.as_bytes();
    if full_bytes.len() >= 2 && full_bytes[0].is_ascii_alphabetic() && full_bytes[1] == b':' {
        if full_bytes.get(2) != Some(&b'/') {
            return None;
        }
        let drive = (full_bytes[0] as char).to_ascii_lowercase();
        let stack = collapse_dot_segments(&full[3..]);
        return Some(format!("{drive}:/{}", stack.join("/")));
    }

    if unc {
        let stack = collapse_dot_segments(full.trim_start_matches('/'));
        if stack.is_empty() {
            return None;
        }
        return Some(format!("//{}", stack.join("/")));
    }

    let stack = collapse_dot_segments(full.as_ref());
    Some(if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    })
}

fn collapse_dot_segments(path: &str) -> Vec<&str> {
    let mut stack = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    stack
}

fn strip_file_scheme(raw: &str) -> Option<&str> {
    let Some((scheme, rest)) = split_scheme(raw) else {
        return Some(raw);
    };
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    // PHP accepts an empty authority or localhost for a local file.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/streams/streams.c#L1982-L2010
    let slash = rest.find(['/', '\\'])?;
    (slash == 0 || rest[..slash].eq_ignore_ascii_case("localhost")).then_some(&rest[slash..])
}

/// Extracts a PHP stream wrapper scheme (`scheme://...`) matching `php_stream_locate_url_wrapper`.
/// Scheme must have at least 2 characters in `[A-Za-z0-9+.-]` and must not be `..`.
pub(super) fn split_scheme_bytes(raw: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i < raw.len() && (raw[i].is_ascii_alphanumeric() || matches!(raw[i], b'+' | b'-' | b'.'))
    {
        i += 1;
    }
    if i > 1 && raw[i..].starts_with(b"://") && &raw[..i] != b".." {
        Some(&raw[..i])
    } else {
        None
    }
}

pub(super) fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    let len = split_scheme_bytes(raw.as_bytes())?.len();
    Some((&raw[..len], &raw[len + 3..]))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::archive::{Entry, EntryKind, Manifest};

    pub(super) enum Spec {
        File(&'static str, &'static [u8]),
        Dir(&'static str),
        Link(&'static str, &'static str),
    }

    pub(super) fn mem_vfs(specs: &[Spec]) -> Vfs {
        let mut payload = Vec::new();
        let mut entries = Vec::with_capacity(specs.len());
        for spec in specs {
            match *spec {
                Spec::File(path, data) => {
                    let offset = payload.len() as u64;
                    payload.extend_from_slice(data);
                    entries.push(Entry {
                        path: path.to_string(),
                        kind: EntryKind::File {
                            offset,
                            size: data.len() as u64,
                        },
                        mode: 0o644,
                        mtime: 1_700_000_000,
                    });
                }
                Spec::Dir(path) => entries.push(Entry {
                    path: path.to_string(),
                    kind: EntryKind::Dir,
                    mode: 0o755,
                    mtime: 1_700_000_000,
                }),
                Spec::Link(path, target) => entries.push(Entry {
                    path: path.to_string(),
                    kind: EntryKind::Symlink {
                        target: target.to_string(),
                    },
                    mode: 0o777,
                    mtime: 1_700_000_000,
                }),
            }
        }
        let bundle = Bundle {
            manifest: Manifest {
                config: "rapira.toml".to_string(),
                php_ini: None,
                created_at: 1_700_000_000,
                payload_sha256: String::new(),
                payload_size: payload.len() as u64,
                entries,
            },
            manifest_sha256: String::new(),
            payload: Bytes::from(payload),
        };
        Vfs::from_bundle(bundle)
    }

    #[test]
    fn vfs_lookup_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::File("target/a/file.php", b"ok"),
            Spec::File("target/sibling.php", b"sib"),
            Spec::Dir("sub"),
            Spec::Link("sub/link", "../target/a"),
            Spec::Link("loop_a", "loop_b"),
            Spec::Link("loop_b", "loop_a"),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static str,
            cwd: Option<&'static str>,
            follow: bool,
            want: Result<&'static str, &'static str>,
        }

        let cases = [
            Case {
                name: "direct file lookup",
                raw: "/app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "mixed slash SPL iterator path resolves inside mount",
                raw: r"/app/target\a\file.php",
                cwd: None,
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "leading backslash path resolves inside mount",
                raw: r"\app\worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "windows drive path stays outside even with virtual cwd",
                raw: r"C:\app\worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "windows drive-relative path stays outside even with virtual cwd",
                raw: "C:worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "windows UNC path stays outside even with virtual cwd",
                raw: r"\\server\share\worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "forward-slash UNC path with parent traversal stays outside even with virtual cwd",
                raw: "//server/share/../../app/worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "file scheme strips prefix and resolves inside mount",
                raw: "file:///app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "file scheme with Windows drive stays outside",
                raw: r"file:///C:\app\worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "file scheme with slash-prefixed Windows drive and parent traversal stays outside",
                raw: "file:///C:/../app/worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "the local file authority does not depend on the working directory",
                raw: "file://LOCALHOST/app/worker.php",
                cwd: Some("/app/sub"),
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "non-file stream scheme stays outside even with virtual cwd",
                raw: "php://memory",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "phar scheme stays outside",
                raw: "phar:///app/test.phar",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "sibling mount prefix stays outside",
                raw: "/app2/worker.php",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "relative path resolves against virtual cwd",
                raw: "worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "relative backslash path resolves against backslash virtual cwd",
                raw: r"a\file.php",
                cwd: Some(r"\app\target"),
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "symlink resolves before parent traversal",
                raw: "/app/sub/link/../sibling.php",
                cwd: None,
                follow: true,
                want: Ok("/app/target/sibling.php"),
            },
            Case {
                name: "lstat returns symlink without following",
                raw: "/app/sub/link",
                cwd: None,
                follow: false,
                want: Ok("/app/sub/link"),
            },
            Case {
                name: "trailing slash on regular file returns not found",
                raw: "/app/worker.php/",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "symlink cycle returns loop",
                raw: "/app/loop_a",
                cwd: None,
                follow: true,
                want: Err("loop"),
            },
            Case {
                name: "mount root lookup succeeds",
                raw: "/app",
                cwd: None,
                follow: true,
                want: Ok("/app"),
            },
            Case {
                name: "mount root with trailing slash succeeds",
                raw: "/app/",
                cwd: None,
                follow: true,
                want: Ok("/app"),
            },
            Case {
                name: "clean absolute miss returns not found",
                raw: "/app/target/missing.php",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "clean relative miss returns not found",
                raw: "target/missing.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "clean outside path returns outside",
                raw: "/etc/passwd",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "parent traversal from outside into mount resolves file",
                raw: "/tmp/../app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "dot and double slash normalize into mount",
                raw: "/./app//worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "intermediate directory symlink resolves target file",
                raw: "/app/sub/link/file.php",
                cwd: None,
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "relative path under symlink cwd resolves through symlink",
                raw: "file.php",
                cwd: Some("/app/sub/link"),
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "lstat with trailing slash follows directory symlink",
                raw: "/app/sub/link/",
                cwd: None,
                follow: false,
                want: Ok("/app/target/a"),
            },
            Case {
                name: "file used as parent directory returns not found",
                raw: "/app/worker.php/child",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "symlink cycle as intermediate directory returns loop",
                raw: "/app/loop_a/child",
                cwd: None,
                follow: true,
                want: Err("loop"),
            },
            Case {
                name: "parent escape above mount root leaves mount",
                raw: "/app/..",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
        ];

        for case in cases {
            let got = match vfs.lookup(case.raw, case.cwd, case.follow) {
                VfsLookup::Found { canonical, .. } => Ok(canonical),
                VfsLookup::Outside => Err("outside"),
                VfsLookup::NotFound => Err("not_found"),
                VfsLookup::Loop => Err("loop"),
            };
            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(actual), Err(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn vfs_open_basedir_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::Dir("src"),
            Spec::File("src/a.php", b"<?php"),
            Spec::Link("alias", "src"),
            Spec::Dir("secret"),
            Spec::Link("src/escape", "../secret/key.txt"),
            Spec::Link("src/dangling_out", "../secret/missing.txt"),
            Spec::Link("src/dangling_in", "missing.txt"),
            Spec::Link("src/dangling_chain", "dangling_out"),
            Spec::Link("src/loop_a", "loop_b"),
            Spec::Link("src/loop_b", "loop_a"),
            Spec::File("secret/key.txt", b"secret"),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static str,
            open_basedir: &'static str,
            cwd: Option<&'static str>,
            want: bool,
        }

        let cases = [
            Case {
                name: "empty open_basedir allows all",
                raw: "/app/secret/key.txt",
                open_basedir: "",
                cwd: None,
                want: true,
            },
            Case {
                name: "exact mount allows nested file",
                raw: "/app/src/a.php",
                open_basedir: "/app",
                cwd: None,
                want: true,
            },
            Case {
                name: "subdir allows file inside subdir",
                raw: "/app/src/a.php",
                open_basedir: "/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "backslash path and prefix match inside mount",
                raw: r"\app\src\a.php",
                open_basedir: r"\app\src",
                cwd: None,
                want: true,
            },
            Case {
                name: "VFS matching stays case-sensitive",
                raw: "/app/src/a.php",
                open_basedir: "/app/SRC",
                cwd: None,
                want: false,
            },
            Case {
                name: "file scheme path inside subdir is allowed",
                raw: "file:///app/src/a.php",
                open_basedir: "/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "symlinked parent directory resolves inside subdir",
                raw: "/app/alias/a.php",
                open_basedir: "/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "subdir blocks sibling directory",
                raw: "/app/secret/key.txt",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "subdir blocks symlink target resolved outside subdir",
                raw: "/app/src/escape",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "trailing slash on regular file entry does not match file",
                raw: "/app/worker.php",
                open_basedir: "/app/worker.php/",
                cwd: None,
                want: false,
            },
            Case {
                name: "trailing backslash on regular file entry does not match file",
                raw: "/app/worker.php",
                open_basedir: r"/app/worker.php\",
                cwd: None,
                want: false,
            },
            Case {
                name: "partial directory prefix does not match",
                raw: "/app/src2/a.php",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "multiple semicolon-separated Windows prefixes match second entry",
                raw: "/app/secret/key.txt",
                open_basedir: r"C:\Temp;/app/secret",
                cwd: None,
                want: true,
            },
            Case {
                name: "dangling symlink targeting outside open_basedir is rejected",
                raw: "/app/src/dangling_out",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "chained dangling symlink targeting outside open_basedir is rejected",
                raw: "/app/src/dangling_chain",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "dangling symlink targeting inside open_basedir is allowed",
                raw: "/app/src/dangling_in",
                open_basedir: "/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "symlink cycle fails open_basedir",
                raw: "/app/src/loop_a",
                open_basedir: "/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "Windows host drive prefix matches case-insensitively with virtual cwd",
                raw: r"C:\Temp\a.php",
                open_basedir: r"c:/temp;/app/src",
                cwd: Some("/app"),
                want: true,
            },
            Case {
                name: "Windows host drive partial prefix does not match",
                raw: r"C:\Temp2\a.php",
                open_basedir: r"C:\Temp;/app",
                cwd: Some("/app"),
                want: false,
            },
            Case {
                name: "VFS prefix does not allow matching Windows host drive path",
                raw: r"C:\app\src\a.php",
                open_basedir: "/app/src",
                cwd: Some("/app"),
                want: false,
            },
            Case {
                name: "root slash allows both VFS and Windows host paths",
                raw: r"C:\Temp\a.php",
                open_basedir: "/",
                cwd: Some("/app"),
                want: true,
            },
        ];

        for case in cases {
            let got = vfs.check_open_basedir(case.raw, case.open_basedir, case.cwd);
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn vfs_path_helper_cases() {
        struct IsVfsCase {
            name: &'static str,
            path: &'static str,
            want: bool,
        }
        let is_vfs_cases = [
            IsVfsCase {
                name: "mount root is VFS path",
                path: "/app",
                want: true,
            },
            IsVfsCase {
                name: "file under mount is VFS path",
                path: "/app/rapira.toml",
                want: true,
            },
            IsVfsCase {
                name: "backslash mount path is VFS path",
                path: r"\app\sub\rapira.toml",
                want: true,
            },
            IsVfsCase {
                name: "sibling mount prefix is not VFS path",
                path: "/app2/rapira.toml",
                want: false,
            },
            IsVfsCase {
                name: "parent escape above mount is not VFS path",
                path: "/app/..",
                want: false,
            },
            IsVfsCase {
                name: "Windows drive path is not VFS path",
                path: r"C:\app\rapira.toml",
                want: false,
            },
            IsVfsCase {
                name: "forward-slash UNC path is not VFS path",
                path: "//server/share/../../app/rapira.toml",
                want: false,
            },
            IsVfsCase {
                name: "slash-prefixed drive path is not VFS path",
                path: "/C:/../app/rapira.toml",
                want: false,
            },
            IsVfsCase {
                name: "relative path is not VFS path",
                path: "rapira.toml",
                want: false,
            },
        ];
        for case in is_vfs_cases {
            assert_eq!(
                is_vfs_path(Path::new(case.path)),
                case.want,
                "{}",
                case.name
            );
        }

        struct ResolveCase {
            name: &'static str,
            dir: &'static str,
            value: &'static str,
            want: &'static str,
        }
        let resolve_cases = [
            ResolveCase {
                name: "relative POSIX path resolves under VFS dir",
                dir: "/app",
                value: "public/index.php",
                want: "/app/public/index.php",
            },
            ResolveCase {
                name: "relative backslash path normalizes under VFS dir",
                dir: r"\app\sub",
                value: r".\public\index.php",
                want: "/app/sub/public/index.php",
            },
            ResolveCase {
                name: "parent traversal stays intact for symlink resolution",
                dir: "/app/current",
                value: "../shared/index.php",
                want: "/app/current/../shared/index.php",
            },
            ResolveCase {
                name: "absolute VFS path replaces dir",
                dir: "/app/sub",
                value: r"\app\worker.php",
                want: "/app/worker.php",
            },
            ResolveCase {
                name: "Windows host path stays untouched",
                dir: "/app",
                value: r"C:\var\data.db",
                want: r"C:\var\data.db",
            },
        ];
        for case in resolve_cases {
            assert_eq!(
                resolve_under_vfs(Path::new(case.dir), case.value),
                PathBuf::from(case.want),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn has_non_file_scheme_cases() {
        struct Case {
            name: &'static str,
            raw: &'static str,
            want: bool,
        }
        let cases = [
            Case {
                name: "file scheme is not non-file",
                raw: "file:///app/worker.php",
                want: false,
            },
            Case {
                name: "uppercase file scheme is not non-file",
                raw: "FILE:///app/worker.php",
                want: false,
            },
            Case {
                name: "php stream scheme is non-file",
                raw: "php://memory",
                want: true,
            },
            Case {
                name: "phar scheme is non-file",
                raw: "phar:///app/a.phar",
                want: true,
            },
            Case {
                name: "double dot prefix is not a scheme",
                raw: "..://foo",
                want: false,
            },
            Case {
                name: "plain absolute path is not a scheme",
                raw: "/app/worker.php",
                want: false,
            },
        ];
        for case in cases {
            assert_eq!(has_non_file_scheme(case.raw), case.want, "{}", case.name);
        }
    }

    #[test]
    fn long_relative_path_and_file_as_dir_walk_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
        ]);
        let long_rel = format!("{}worker.php", "./".repeat(300));
        struct Case<'a> {
            name: &'static str,
            raw: &'a str,
            cwd: Option<&'static str>,
            want: Result<&'static str, &'static str>,
        }
        let cases = [
            Case {
                name: "long relative path resolves through heap fallback",
                raw: &long_rel,
                cwd: Some("/app"),
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "trailing slash on normalized file path returns not found",
                raw: "/./app/worker.php/",
                cwd: None,
                want: Err("not_found"),
            },
            Case {
                name: "relative path without virtual cwd stays outside",
                raw: "worker.php",
                cwd: None,
                want: Err("outside"),
            },
        ];
        for case in cases {
            let got = match vfs.lookup(case.raw, case.cwd, true) {
                VfsLookup::Found { canonical, .. } => Ok(canonical),
                VfsLookup::NotFound => Err("not_found"),
                VfsLookup::Loop => Err("loop"),
                VfsLookup::Outside => Err("outside"),
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
    }
}
