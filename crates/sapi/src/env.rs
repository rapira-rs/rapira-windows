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
pub(crate) struct PoolEnv {
    pool: Vec<(Permanent, Permanent)>,
    imported: Vec<(Key, Permanent)>,
    values: HashMap<Bytes, Permanent>,
    /// Case-folded keys matching Windows `GetEnvironmentVariableW` lookup semantics in `getenv()`.
    ci_values: HashMap<String, Permanent>,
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
        let mut names: Vec<Bytes> = Vec::new();
        let mut values: HashMap<Bytes, Permanent> = HashMap::new();
        let mut ci_values: HashMap<String, Permanent> = HashMap::new();
        for (raw_name, raw_value) in host_vars {
            let name: Bytes = raw_name.into_boxed_slice();
            if let Entry::Vacant(slot) = values.entry(name.clone()) {
                let perm = Permanent::intern(&raw_value);
                slot.insert(perm);
                if let Ok(text) = std::str::from_utf8(&name) {
                    ci_values.entry(text.to_lowercase()).or_insert(perm);
                }
                names.push(name);
            }
        }
        let mut pairs = Vec::with_capacity(pool.len());
        for (name, value) in pool {
            let value = Permanent::intern(value.as_bytes());
            pairs.push((Permanent::intern(name.as_bytes()), value));
            ci_values.insert(name.to_lowercase(), value);
            if values.insert(name.as_bytes().into(), value).is_none() {
                names.push(name.as_bytes().into());
            }
        }
        let mut imported = Vec::new();
        for name in &names {
            if skipped(name) {
                continue;
            }
            let key = match index_key(name) {
                Some(index) => Key::Index(index),
                None => Key::Name(Permanent::intern(name)),
            };
            imported.push((key, values[name]));
        }
        PoolEnv {
            pool: pairs,
            imported,
            values,
            ci_values,
        }
    }

    fn get(&self, name: &[u8]) -> Option<Permanent> {
        if let Some(&value) = self.values.get(name) {
            return Some(value);
        }
        let text = std::str::from_utf8(name).ok()?;
        self.ci_values.get(&text.to_lowercase()).copied()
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

/// Populates `$_ENV`, boot `$_SERVER`, and `getenv()` arrays without copying pool strings.
unsafe extern "C" fn import(array: *mut zval) {
    // SAFETY: PHP passes an initialized target array.
    let ht = unsafe { (*array).value.arr };
    POOL.with(|slot| {
        let Some(env) = slot.get() else {
            return;
        };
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
    });
    // SAFETY: Only this thread mutates `WRITES`, and holding no RefCell borrow prevents leaks on bailout.
    let writes = unsafe { &*WRITES.with(RefCell::as_ptr) };
    for (name, value) in writes {
        if skipped(name) {
            continue;
        }
        let index = index_key(name);
        // SAFETY: `ht` is a live array and `value` points to a NUL-terminated buffer of `count_bytes()` length.
        unsafe {
            let Some(value) = value else {
                match index {
                    Some(index) => zend_hash_index_del(ht, index as zend_ulong),
                    None => zend_hash_str_del(ht, name.as_ptr().cast(), name.len()),
                };
                continue;
            };
            let mut copy: zval = std::mem::zeroed();
            rapira_zval_stringl(&mut copy, value.as_ptr(), value.count_bytes());
            match index {
                Some(index) => zend_hash_index_update(ht, index as zend_ulong, &mut copy),
                None => zend_hash_str_update(ht, name.as_ptr().cast(), name.len(), &mut copy),
            };
        }
    }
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
        let Some((_, write)) = writes.iter().find(|(n, _)| same_env_name(n, name)) else {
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
    WRITES.with_borrow_mut(|writes| {
        match writes.iter_mut().find(|(n, _)| same_env_name(n, name)) {
            Some((_, old)) => *old = value,
            None => writes.push((name.into(), value)),
        }
    });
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
}
