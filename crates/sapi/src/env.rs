//! Pool environment table layered behind per-thread `putenv()` writes and exposed to `getenv()`, `$_ENV`, and `$_SERVER`.

use crate::context::Permanent;
use crate::{
    php_import_environment_variables, rapira_zval_stringl, zend_hash_index_del,
    zend_hash_index_update, zend_hash_str_del, zend_hash_str_update, zend_hash_update, zend_long,
    zend_string, zend_ulong, zval,
};
use std::cell::{OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, c_char};
use std::fmt::NumBuffer;
use std::ptr::null_mut;
use std::sync::Arc;

type Bytes = Box<[u8]>;

/// The key of a variable in an imported environment array.
enum Key {
    Name(Permanent),
    Index(zend_long),
}

/// Process environment combined with the configuration variables of one pool.
struct MergedEnv {
    /// Canonical deduplicated `(raw_name, value)` entries in insertion order.
    entries: Vec<(Bytes, Bytes)>,
    /// Exact-byte lookup index into `entries`.
    exact: HashMap<Bytes, usize>,
    /// Case-folded lookup index matching Windows `GetEnvironmentVariableW` semantics.
    folded: HashMap<Bytes, usize>,
}

impl MergedEnv {
    fn from_pairs(
        host_vars: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
        pool: &BTreeMap<String, String>,
    ) -> Self {
        let mut entries: Vec<(Bytes, Bytes)> = Vec::new();
        let mut exact: HashMap<Bytes, usize> = HashMap::new();
        let mut folded: HashMap<Bytes, usize> = HashMap::new();
        for (raw_name, raw_value) in host_vars {
            let name: Bytes = raw_name.into_boxed_slice();
            let fold: Bytes = fold_env_key(&name).into_boxed_slice();
            if let Entry::Vacant(slot) = folded.entry(fold) {
                let idx = entries.len();
                slot.insert(idx);
                exact.insert(name.clone(), idx);
                entries.push((name, raw_value.into_boxed_slice()));
            }
        }
        for (name, value) in pool {
            let name_bytes: Bytes = name.as_bytes().into();
            let val_bytes: Bytes = value.as_bytes().into();
            let fold: Bytes = fold_env_key(&name_bytes).into_boxed_slice();
            if let Some(&idx) = folded.get(&fold) {
                let old_name = std::mem::replace(&mut entries[idx].0, name_bytes.clone());
                entries[idx].1 = val_bytes;
                if old_name != name_bytes {
                    exact.remove(&old_name);
                    exact.insert(name_bytes, idx);
                }
            } else {
                let idx = entries.len();
                folded.insert(fold, idx);
                exact.insert(name_bytes.clone(), idx);
                entries.push((name_bytes, val_bytes));
            }
        }
        Self {
            entries,
            exact,
            folded,
        }
    }

    fn index(&self, name: &[u8]) -> Option<usize> {
        self.exact
            .get(name)
            .or_else(|| self.folded.get(fold_env_key(name).as_slice()))
            .copied()
    }
}

pub(crate) struct PoolEnv {
    pool: Vec<(Permanent, Permanent)>,
    imported: Vec<(Key, Permanent)>,
    merged: MergedEnv,
    interned_values: Vec<Permanent>,
}

impl PoolEnv {
    /// Captures the process environment and applies pool-level overrides on top.
    pub(crate) fn new(pool: &BTreeMap<String, String>) -> Self {
        let host_vars = std::env::vars_os().map(|(name, value)| {
            (
                name.to_string_lossy().into_owned().into_bytes(),
                value.to_string_lossy().into_owned().into_bytes(),
            )
        });
        Self::from_pairs(host_vars, pool)
    }

    fn from_pairs(
        host_vars: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
        pool: &BTreeMap<String, String>,
    ) -> Self {
        let merged = MergedEnv::from_pairs(host_vars, pool);
        let mut pool_pairs = Vec::with_capacity(pool.len());
        for (name, value) in pool {
            pool_pairs.push((
                Permanent::intern(name.as_bytes()),
                Permanent::intern(value.as_bytes()),
            ));
        }
        let mut interned_values = Vec::with_capacity(merged.entries.len());
        let mut imported = Vec::new();
        for (name, value) in &merged.entries {
            let perm_val = Permanent::intern(value);
            interned_values.push(perm_val);
            if skipped(name) {
                continue;
            }
            let key = match index_key(name) {
                Some(index) => Key::Index(index),
                None => Key::Name(Permanent::intern(name)),
            };
            imported.push((key, perm_val));
        }
        PoolEnv {
            pool: pool_pairs,
            imported,
            merged,
            interned_values,
        }
    }

    fn get(&self, name: &[u8]) -> Option<Permanent> {
        self.merged.index(name).map(|idx| self.interned_values[idx])
    }
}

fn fold_env_key(name: &[u8]) -> Vec<u8> {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else if let Ok(text) = std::str::from_utf8(name) {
        text.to_lowercase().into_bytes()
    } else {
        name.to_vec()
    }
}

fn same_env_name(a: &[u8], b: &[u8]) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else if let (Ok(sa), Ok(sb)) = (std::str::from_utf8(a), std::str::from_utf8(b)) {
        sa.to_lowercase() == sb.to_lowercase()
    } else {
        a == b
    }
}

/// Skips environment variable names that PHP never imports.
/// https://github.com/php/php-src/blob/php-8.6.0/main/php_variables.c#L616-L651
fn skipped(name: &[u8]) -> bool {
    name.first().is_none_or(|b| *b == b'=') || name.iter().any(|&b| matches!(b, b' ' | b'.' | b'['))
}

/// Converts canonical decimal integer strings to integer Zend array keys.
/// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_hash.c#L3477-L3514
fn index_key(name: &[u8]) -> Option<zend_long> {
    let text = std::str::from_utf8(name).ok()?;
    let index: zend_long = text.parse().ok()?;
    (index.format_into(&mut NumBuffer::new()) == text).then_some(index)
}

thread_local! {
    static POOL: OnceCell<Arc<PoolEnv>> = const { OnceCell::new() };
    /// Per-thread `putenv()` overrides in first-write order (`None` removes the variable).
    static WRITES: RefCell<Vec<(Bytes, Option<CString>)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" {
    fn rapira_env_install();
}

/// Installs the PHP environment import hook and C handlers before worker threads start.
pub(crate) fn install() {
    // SAFETY: MINIT has completed and no worker threads exist yet.
    unsafe {
        php_import_environment_variables = Some(import);
        rapira_env_install();
    }
}

/// Binds the immutable `PoolEnv` for all workers in the same pool.
pub(crate) fn enter_pool(env: Arc<PoolEnv>) {
    POOL.with(|slot| assert!(slot.set(env).is_ok()));
}

/// Passes the pool key-value pairs to `f` for `$_SERVER` population.
pub(crate) fn with_pool_pairs(f: impl FnOnce(&[(Permanent, Permanent)])) {
    POOL.with(|slot| {
        f(slot
            .get()
            .map(|env| env.pool.as_slice())
            .unwrap_or_default())
    });
}

#[derive(Debug, PartialEq, Eq)]
enum ImportKey<'a> {
    Str(&'a [u8]),
    Index(zend_long),
}

#[derive(Debug, PartialEq, Eq)]
enum ImportOp<'a> {
    Set(ImportKey<'a>, &'a CStr),
    Delete(ImportKey<'a>),
}

fn find_write<'a>(writes: &'a [(Bytes, Option<CString>)], name: &[u8]) -> Option<Option<&'a CStr>> {
    writes
        .iter()
        .find(|(n, _)| same_env_name(n, name))
        .map(|(_, value)| value.as_deref())
}

fn write_env(writes: &mut Vec<(Bytes, Option<CString>)>, name: &[u8], value: Option<CString>) {
    match writes.iter_mut().find(|(n, _)| same_env_name(n, name)) {
        Some((_, old)) => *old = value,
        None => writes.push((name.into(), value)),
    }
}

fn resolve_import_op<'a>(
    merged: Option<&'a MergedEnv>,
    name: &'a [u8],
    value: Option<&'a CStr>,
) -> Option<ImportOp<'a>> {
    if skipped(name) {
        return None;
    }
    let target = merged
        .and_then(|m| m.index(name).map(|idx| m.entries[idx].0.as_ref()))
        .unwrap_or(name);
    if skipped(target) {
        return None;
    }
    let key = match index_key(target) {
        Some(index) => ImportKey::Index(index),
        None => ImportKey::Str(target),
    };
    Some(match value {
        Some(val) => ImportOp::Set(key, val),
        None => ImportOp::Delete(key),
    })
}

/// Populates `$_ENV`, boot `$_SERVER`, and `getenv()` arrays without copying pool strings.
unsafe extern "C" fn import(array: *mut zval) {
    // SAFETY: PHP passes an initialized target array.
    let ht = unsafe { (*array).value.arr };
    // SAFETY: Only this thread mutates `WRITES`, and holding no RefCell borrow prevents leaks on bailout.
    let writes = unsafe { &*WRITES.with(RefCell::as_ptr) };
    POOL.with(|slot| {
        let env = slot.get();
        if let Some(env) = env {
            if !env.imported.is_empty() {
                // SAFETY: `ht` is a live array.
                unsafe { crate::zend_hash_extend(ht, env.imported.len() as u32, false) };
            }
            for (key, value) in &env.imported {
                let mut value = value.zval();
                // SAFETY: `ht` is live and permanent strings outlive it.
                unsafe {
                    match key {
                        Key::Name(name) => zend_hash_update(ht, name.as_ptr(), &mut value),
                        Key::Index(index) => {
                            zend_hash_index_update(ht, *index as zend_ulong, &mut value)
                        }
                    };
                }
            }
        }
        let merged = env.map(|e| &e.merged);
        for (name, value) in writes {
            let Some(op) = resolve_import_op(merged, name, value.as_deref()) else {
                continue;
            };
            // SAFETY: `ht` is a live array and `val` points to a NUL-terminated buffer of `count_bytes()` length.
            unsafe {
                match op {
                    ImportOp::Delete(ImportKey::Index(index)) => {
                        zend_hash_index_del(ht, index as zend_ulong);
                    }
                    ImportOp::Delete(ImportKey::Str(key)) => {
                        zend_hash_str_del(ht, key.as_ptr().cast(), key.len());
                    }
                    ImportOp::Set(ImportKey::Index(index), val) => {
                        let mut copy: zval = std::mem::zeroed();
                        rapira_zval_stringl(&mut copy, val.as_ptr(), val.count_bytes());
                        zend_hash_index_update(ht, index as zend_ulong, &mut copy);
                    }
                    ImportOp::Set(ImportKey::Str(key), val) => {
                        let mut copy: zval = std::mem::zeroed();
                        rapira_zval_stringl(&mut copy, val.as_ptr(), val.count_bytes());
                        zend_hash_str_update(ht, key.as_ptr().cast(), key.len(), &mut copy);
                    }
                }
            }
        }
    });
}

/// # Safety
/// `ptr` is non-null and points to `len` readable bytes.
unsafe fn bytes<'a>(ptr: *const c_char, len: usize) -> &'a [u8] {
    unsafe { std::slice::from_raw_parts(ptr.cast(), len) }
}

/// Resolves `name` from thread `putenv()` overrides first, then from the pool table.
/// # Safety
/// `name` points to `name_len` readable bytes; `value` and `value_len` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_env_get(
    name: *const c_char,
    name_len: usize,
    value: *mut *const c_char,
    value_len: *mut usize,
) -> *mut zend_string {
    let name = unsafe { bytes(name, name_len) };
    let written = WRITES.with_borrow(|writes| {
        let Some(write) = find_write(writes, name) else {
            return false;
        };
        if let Some(write) = write {
            unsafe {
                *value = write.as_ptr();
                *value_len = write.count_bytes();
            }
        }
        true
    });
    if written {
        return null_mut();
    }
    POOL.with(|slot| {
        slot.get()
            .and_then(|env| env.get(name))
            .map_or(null_mut(), |value| value.as_ptr())
    })
}

/// Writes or removes `name` in the per-thread `putenv()` layer.
/// # Safety
/// `name` points to `name_len` readable bytes and non-null `value` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_env_put(
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
) {
    let name = unsafe { bytes(name, name_len) };
    let value = (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) }.into());
    WRITES.with_borrow_mut(|writes| write_env(writes, name, value));
}

/// Clears per-thread `putenv()` writes at request end.
#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_env_clear() {
    WRITES.set(Vec::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_key_follows_the_numeric_string_rule_of_php() {
        struct Case {
            name: &'static str,
            input: &'static [u8],
            want: Option<zend_long>,
        }
        let cases = [
            Case {
                name: "a decimal integer",
                input: b"4242",
                want: Some(4242),
            },
            Case {
                name: "zero",
                input: b"0",
                want: Some(0),
            },
            Case {
                name: "a negative integer",
                input: b"-7",
                want: Some(-7),
            },
            Case {
                name: "the highest integer",
                input: b"9223372036854775807",
                want: Some(zend_long::MAX),
            },
            Case {
                name: "the lowest integer",
                input: b"-9223372036854775808",
                want: Some(zend_long::MIN),
            },
            Case {
                name: "one above the highest integer",
                input: b"9223372036854775808",
                want: None,
            },
            Case {
                name: "a leading zero",
                input: b"042",
                want: None,
            },
            Case {
                name: "minus zero",
                input: b"-0",
                want: None,
            },
            Case {
                name: "a plus sign",
                input: b"+5",
                want: None,
            },
            Case {
                name: "a minus sign alone",
                input: b"-",
                want: None,
            },
            Case {
                name: "a letter after the digits",
                input: b"42A",
                want: None,
            },
            Case {
                name: "a name with no digit",
                input: b"PATH",
                want: None,
            },
        ];
        for case in cases {
            assert_eq!(index_key(case.input), case.want, "{}", case.name);
        }
    }

    #[test]
    fn same_env_name_matches_windows_case_rules() {
        struct Case {
            name: &'static str,
            left: &'static [u8],
            right: &'static [u8],
            want: bool,
        }
        let cases = [
            Case {
                name: "exact ascii match",
                left: b"PATH",
                right: b"PATH",
                want: true,
            },
            Case {
                name: "mixed-case windows Path matches PATH",
                left: b"Path",
                right: b"PATH",
                want: true,
            },
            Case {
                name: "unicode case folds symmetrically",
                left: "ÜBER".as_bytes(),
                right: "über".as_bytes(),
                want: true,
            },
            Case {
                name: "different variable names do not match",
                left: b"PATH",
                right: b"PATHEXT",
                want: false,
            },
        ];
        for case in cases {
            assert_eq!(
                same_env_name(case.left, case.right),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn merged_env_deduplicates_case_insensitively_and_resolves_putenv_writes() {
        #[derive(Clone, Copy)]
        enum WriteAction {
            None,
            Set(&'static [u8], &'static CStr),
            Delete(&'static [u8]),
        }
        struct Case {
            name: &'static str,
            host: &'static [(&'static [u8], &'static [u8])],
            pool: &'static [(&'static str, &'static str)],
            write: WriteAction,
            query: &'static [u8],
            want_entries: &'static [(&'static [u8], &'static [u8])],
            want_getenv: Option<&'static [u8]>,
            want_import_op: Option<ImportOp<'static>>,
        }
        let cases = [
            Case {
                name: "pool PATH overrides host Path with single canonical entry and getenv sees both casings",
                host: &[(b"Path", b"C:\\Windows")],
                pool: &[("PATH", "D:\\bin")],
                write: WriteAction::None,
                query: b"Path",
                want_entries: &[(b"PATH", b"D:\\bin")],
                want_getenv: Some(b"D:\\bin"),
                want_import_op: None,
            },
            Case {
                name: "pool PATH overrides host Path and getenv PATH returns pool value",
                host: &[(b"Path", b"C:\\Windows")],
                pool: &[("PATH", "D:\\bin")],
                write: WriteAction::None,
                query: b"PATH",
                want_entries: &[(b"PATH", b"D:\\bin")],
                want_getenv: Some(b"D:\\bin"),
                want_import_op: None,
            },
            Case {
                name: "putenv PATH overrides host Path cleanly without duplicate $_ENV key",
                host: &[(b"Path", b"C:\\Windows")],
                pool: &[],
                write: WriteAction::Set(b"PATH", c"E:\\tools"),
                query: b"Path",
                want_entries: &[(b"Path", b"C:\\Windows")],
                want_getenv: Some(b"E:\\tools"),
                want_import_op: Some(ImportOp::Set(ImportKey::Str(b"Path"), c"E:\\tools")),
            },
            Case {
                name: "putenv PATH deletes host Path in getenv and $_ENV import",
                host: &[(b"Path", b"C:\\Windows")],
                pool: &[],
                write: WriteAction::Delete(b"PATH"),
                query: b"Path",
                want_entries: &[(b"Path", b"C:\\Windows")],
                want_getenv: None,
                want_import_op: Some(ImportOp::Delete(ImportKey::Str(b"Path"))),
            },
            Case {
                name: "putenv path updates pool-canonical PATH key in import",
                host: &[(b"Path", b"C:\\Windows")],
                pool: &[("PATH", "D:\\bin")],
                write: WriteAction::Set(b"path", c"F:\\app"),
                query: b"PATH",
                want_entries: &[(b"PATH", b"D:\\bin")],
                want_getenv: Some(b"F:\\app"),
                want_import_op: Some(ImportOp::Set(ImportKey::Str(b"PATH"), c"F:\\app")),
            },
            Case {
                name: "duplicate host case variants keep first host entry",
                host: &[(b"FOO", b"first"), (b"foo", b"second")],
                pool: &[],
                write: WriteAction::None,
                query: b"foo",
                want_entries: &[(b"FOO", b"first")],
                want_getenv: Some(b"first"),
                want_import_op: None,
            },
        ];
        for case in cases {
            let host = case.host.iter().map(|&(k, v)| (k.to_vec(), v.to_vec()));
            let pool: BTreeMap<String, String> = case
                .pool
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            let merged = MergedEnv::from_pairs(host, &pool);
            let got_entries: Vec<(&[u8], &[u8])> = merged
                .entries
                .iter()
                .map(|(k, v)| (k.as_ref(), v.as_ref()))
                .collect();
            assert_eq!(got_entries, case.want_entries, "{}", case.name);
            assert_eq!(merged.exact.len(), merged.entries.len(), "{}", case.name);

            let mut writes = Vec::new();
            match case.write {
                WriteAction::None => {}
                WriteAction::Set(k, v) => write_env(&mut writes, k, Some(v.to_owned())),
                WriteAction::Delete(k) => write_env(&mut writes, k, None),
            }
            let got_getenv = match find_write(&writes, case.query) {
                Some(Some(val)) => Some(val.to_bytes()),
                Some(None) => None,
                None => merged
                    .index(case.query)
                    .map(|idx| merged.entries[idx].1.as_ref()),
            };
            assert_eq!(got_getenv, case.want_getenv, "{}", case.name);

            if let Some((k, v)) = writes.first() {
                let got_op = resolve_import_op(Some(&merged), k, v.as_deref());
                assert_eq!(got_op, case.want_import_op, "{}", case.name);
            }
        }
    }
}
