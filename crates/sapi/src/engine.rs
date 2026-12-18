use std::collections::HashSet;
use std::ffi::{CStr, CString, c_int};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{Builder, JoinHandle};

use anyhow::{Context, ensure};
use rapira_config::PoolSettings;

use crate::queue::PoolQueue;
use crate::*;

/// Selects how [`Engine::start`] loads PHP INI settings.
#[derive(Debug, Clone)]
pub enum PhpIni {
    /// Uses default PHP INI discovery (`PHPRC` and executable-adjacent `php.ini`).
    Default,
    /// Ignores host `php.ini` files when `PHPRC` is unset while loading bundled extensions.
    Isolated,
    /// Loads inline `php.ini` directives from a bundle after bundled extensions.
    Inline(String),
    /// Loads the explicit `php.ini` path for extracted bundles.
    File(PathBuf),
}

enum Ini {
    Server(PhpIni),
    Cli(CliIniConfig),
}

static INI_ENTRIES: OnceLock<CString> = OnceLock::new();
static INI_PATH_OVERRIDE: OnceLock<CString> = OnceLock::new();

unsafe extern "C" {
    fn rapira_process_init(expected_threads: c_int) -> bool;
    fn rapira_process_shutdown(module_started: bool);
}

fn ini_referenced_extensions(existing_ini: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for line in existing_ini.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with(';')
            || trimmed.starts_with('#')
            || trimmed.starts_with('[')
        {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.eq_ignore_ascii_case("extension") && !key.eq_ignore_ascii_case("zend_extension") {
            continue;
        }
        let raw_val = raw_val.trim_start();
        let val = if let Some(rest) = raw_val.strip_prefix('"') {
            rest.split_once('"').map_or(rest, |(inner, _)| inner)
        } else if let Some(rest) = raw_val.strip_prefix('\'') {
            rest.split_once('\'').map_or(rest, |(inner, _)| inner)
        } else {
            raw_val.split(';').next().unwrap_or(raw_val).trim()
        };
        let file = val.rsplit(['/', '\\']).next().unwrap_or(val).trim();
        if !file.is_empty() {
            out.insert(file.to_ascii_lowercase());
        }
    }
    out
}

fn is_dll_referenced(referenced: &HashSet<String>, dll_name: &str) -> bool {
    let lower = dll_name.to_ascii_lowercase();
    if referenced.contains(&lower) {
        return true;
    }
    let stem = lower.strip_suffix(".dll").unwrap_or(&lower);
    if referenced.contains(stem) {
        return true;
    }
    stem.strip_prefix("php_")
        .is_some_and(|short| referenced.contains(short))
}

fn append_bundled_extension_directives(
    buf: &mut String,
    ext_dir: &Path,
    dlls: &mut [String],
    existing_ini: &str,
) {
    if dlls.is_empty() {
        return;
    }
    // Load php_mbstring and php_pdo before modules that depend on them.
    dlls.sort_by_key(|name| {
        let lower = name.to_ascii_lowercase();
        let rank = match lower.as_str() {
            "php_mbstring.dll" => 0,
            "php_pdo.dll" => 1,
            _ => 2,
        };
        (rank, lower)
    });
    let referenced = ini_referenced_extensions(existing_ini);
    let dir_str = ext_dir.to_string_lossy().replace('\\', "/");
    buf.push_str("extension_dir=\"");
    buf.push_str(&dir_str);
    buf.push_str("\"\n");
    for name in dlls.iter() {
        if is_dll_referenced(&referenced, name) {
            continue;
        }
        if name.eq_ignore_ascii_case("php_opcache.dll") {
            #[cfg(php84)]
            buf.push_str("zend_extension=php_opcache.dll\n");
            continue;
        }
        buf.push_str("extension=");
        buf.push_str(name);
        buf.push('\n');
    }
}

/// Formats `extension_dir`, PHP 8.4 OPcache, and shared DLL directives for a side-by-side `ext\` directory.
fn push_bundled_extensions_ini(buf: &mut String, existing_ini: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let clean_dir = rapira_bundle::strip_verbatim(&exe.with_file_name("ext"));
    if !clean_dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&clean_dir) else {
        return;
    };
    let mut dlls: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let lower = name.to_ascii_lowercase();
            (lower.starts_with("php_") && lower.ends_with(".dll")).then_some(name)
        })
        .collect();
    append_bundled_extension_directives(buf, &clean_dir, &mut dlls, existing_ini);
}

/// Returns the version string of the linked PHP runtime DLL.
pub fn linked_php_version() -> String {
    // SAFETY: `php_version` returns a static C string valid before and after startup.
    unsafe { CStr::from_ptr(php_version()) }
        .to_string_lossy()
        .into_owned()
}

/// Ensures the runtime PHP DLL matches the minor version used when generating bindings.
fn check_linked_php() -> anyhow::Result<()> {
    // SAFETY: `php_version_id` returns a build constant without requiring an active interpreter.
    let linked = unsafe { php_version_id() };
    ensure!(
        linked / 100 == PHP_VERSION_ID / 100,
        "linked PHP is {} (PHP_VERSION_ID {linked}), but this rapira was built against PHP_VERSION_ID {PHP_VERSION_ID}. \
         Use a PHP runtime from the same PHP minor as the build.",
        linked_php_version()
    );
    Ok(())
}

#[derive(Default)]
struct WorkersInner {
    threads: Vec<JoinHandle<()>>,
    queues: Vec<Arc<PoolQueue>>,
    active: usize,
    on_all_done: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
pub(crate) struct Workers(Mutex<WorkersInner>);

struct ActiveGuard(Arc<Workers>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let notify = {
            let mut inner = self.0.0.lock().unwrap();
            inner.active -= 1;
            if inner.active == 0 {
                inner.on_all_done.clone()
            } else {
                None
            }
        };
        if let Some(notify) = notify {
            notify();
        }
    }
}

impl Workers {
    pub(crate) fn register_queue(&self, queue: Arc<PoolQueue>) {
        self.0.lock().unwrap().queues.push(queue);
    }

    pub(crate) fn spawn(
        self: &Arc<Self>,
        builder: Builder,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let mut inner = self.0.lock().unwrap();
        inner.active += 1;
        let workers = Arc::clone(self);
        match builder.spawn(move || {
            let _active = ActiveGuard(workers);
            run();
        }) {
            Ok(thread) => {
                inner.threads.push(thread);
                Ok(())
            }
            Err(e) => {
                inner.active -= 1;
                Err(e)
            }
        }
    }

    pub(crate) fn wake(&self) {
        let queues = self.0.lock().unwrap().queues.clone();
        for queue in queues {
            queue.reload();
        }
    }
}

/// Plugin MINIT/RSHUTDOWN/forget hooks passed to `Engine::start`.
pub type PluginHooks = crate::rapira_plugin_hooks;

impl PluginHooks {
    pub const fn classes(register_classes: unsafe extern "C" fn()) -> Self {
        Self {
            register_classes: Some(register_classes),
            rshutdown: None,
            forget: None,
        }
    }
}

/// Owns PHP SAPI startup, spawned worker threads, and module teardown on the boot thread.
pub struct Engine {
    pub(crate) workers: Arc<Workers>,
    pub(crate) pools: Vec<Arc<pool::Pool>>,
    pub(crate) watchdog: Option<crate::watchdog::Watchdog>,
    module_started: bool,
    _main_thread: PhantomData<Rc<()>>,
}

impl Engine {
    /// Initializes TSRM and PHP for all pools and invokes plugin class registration during MINIT.
    pub fn start<'a>(
        plugins: &'static [PluginHooks],
        pools: impl IntoIterator<Item = &'a PoolSettings>,
        php_ini: PhpIni,
    ) -> anyhow::Result<Self> {
        let mut workers = 0usize;
        for pool in pools {
            workers = workers
                .checked_add(pool.workers)
                .context("too many PHP workers")?;
        }
        let expected_threads = c_int::try_from(workers.saturating_add(1))
            .context("too many PHP worker threads for TSRM")?;
        Self::start_inner(plugins, expected_threads, Ini::Server(php_ini))
    }

    pub(crate) fn start_cli(ini: CliIniConfig) -> anyhow::Result<Self> {
        Self::start_inner(&[], 2, Ini::Cli(ini))
    }

    fn start_inner(
        plugins: &'static [PluginHooks],
        expected_threads: c_int,
        ini: Ini,
    ) -> anyhow::Result<Self> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        check_linked_php()?;
        #[cfg(php84)]
        ensure!(
            rapira_bundle::vfs().is_none(),
            "in-memory VFS requires PHP 8.5 or later; use --extract-dir or RAPIRA_EXTRACT_DIR"
        );
        ensure!(
            !STARTED.swap(true, Ordering::Relaxed),
            "the PHP engine can start only once per process"
        );

        let has_phprc = std::env::var_os("PHPRC").is_some_and(|v| !v.is_empty());

        let cli = matches!(ini, Ini::Cli(_));
        let mut module = module::build_sapi_module(cli)?;
        #[cfg(not(php84))]
        if rapira_bundle::vfs().is_some() {
            module.get_stat = Some(rapira_vfs_get_stat);
        }

        let mut ini_entries_buf = String::new();
        let ini_path = match ini {
            Ini::Cli(ini) => {
                module.php_ini_ignore = c_int::from(ini.ignore_ini);
                ini_entries_buf = crate::cli::build_cli_ini_entries(&ini.entries)?;
                ini.path
            }
            Ini::Server(PhpIni::Default) => None,
            Ini::Server(_) if has_phprc => None,
            Ini::Server(PhpIni::Isolated) => {
                module.php_ini_ignore = 1;
                push_bundled_extensions_ini(&mut ini_entries_buf, "");
                None
            }
            Ini::Server(PhpIni::Inline(text)) => {
                module.php_ini_ignore = 1;
                push_bundled_extensions_ini(&mut ini_entries_buf, &text);
                ini_entries_buf.push_str(&text);
                if !ini_entries_buf.ends_with('\n') {
                    ini_entries_buf.push('\n');
                }
                None
            }
            Ini::Server(PhpIni::File(path)) => {
                module.php_ini_ignore = 1;
                let existing_ini = std::fs::read_to_string(&path).unwrap_or_default();
                push_bundled_extensions_ini(&mut ini_entries_buf, &existing_ini);
                Some(path)
            }
        };
        if let Some(path) = ini_path {
            let path = rapira_bundle::strip_verbatim(&path);
            let path = CString::new(path.to_string_lossy().as_bytes())
                .context("php.ini path contains NUL byte")?;
            module.php_ini_path_override =
                INI_PATH_OVERRIDE.get_or_init(|| path).as_ptr().cast_mut();
        }

        let ini_entries_ptr = if ini_entries_buf.is_empty() {
            std::ptr::null()
        } else {
            let c_entries =
                CString::new(ini_entries_buf).context("PHP INI directives contain NUL byte")?;
            INI_ENTRIES.get_or_init(|| c_entries).as_ptr()
        };

        // SAFETY: Runs on the boot thread once; plugin callbacks remain valid for process life.
        let started = unsafe {
            rapira_plugins = plugins.as_ptr();
            rapira_plugin_count = plugins.len();
            ensure!(
                rapira_process_init(expected_threads),
                "PHP thread startup failed"
            );
            sapi_startup(&mut module);
            if !ini_entries_ptr.is_null() {
                // `sapi_startup` clears `ini_entries`; PHP parses these entries after `php.ini`.
                // https://github.com/php/php-src/blob/php-8.6.0/main/php_ini.c#L716-L727
                module.ini_entries = ini_entries_ptr;
            }
            php_module_startup(&mut module, &raw mut rapira_module_entry) == SUCCESS
        };
        let engine = Self {
            workers: Arc::default(),
            pools: Vec::new(),
            watchdog: None,
            module_started: started,
            _main_thread: PhantomData,
        };
        ensure!(started, "php_module_startup failed");
        // SAFETY: MINIT completed and no PHP worker threads are running yet.
        if !cli {
            unsafe {
                rapira_install_request_hooks();
                rapira_set_opcache_restart_hook(Some(crate::worker::opcache_restart_scheduled));
            }
        }
        crate::env::install();
        crate::context::intern_server_strings();
        Ok(engine)
    }

    /// Registers a callback invoked once all worker threads exit (or immediately when zero are active).
    pub fn set_workers_done_notify(&self, notify: Arc<dyn Fn() + Send + Sync>) {
        let already_done = {
            let mut inner = self.workers.0.lock().unwrap();
            inner.on_all_done = Some(Arc::clone(&notify));
            inner.active == 0
        };
        if already_done {
            notify();
        }
    }

    /// Connects PHP `Rapira\OpenTelemetry\export_span()` to the host span sink before workers start.
    pub fn set_otel_sink(&self, sink: Arc<rapira_otel::SpanSink>) {
        crate::otel::set_sink(sink);
    }

    pub fn pools(&self) -> &[Arc<pool::Pool>] {
        &self.pools
    }

    /// Begins draining all pools and stops the watchdog thread.
    pub fn begin_drain(&mut self) {
        for pool in &self.pools {
            pool.begin_drain();
        }
        self.watchdog = None;
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let (queues, threads) = {
            let mut inner = self.workers.0.lock().unwrap();
            (
                std::mem::take(&mut inner.queues),
                std::mem::take(&mut inner.threads),
            )
        };
        for queue in queues {
            queue.close();
        }
        for worker in threads {
            worker.join().expect("the worker catches its panics");
        }
        let _ = self.watchdog.take();
        // SAFETY: Runs on the boot thread after every PHP worker thread has joined.
        unsafe { rapira_process_shutdown(self.module_started) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_bundled_extension_directives_skips_referenced_extensions() {
        struct Case {
            name: &'static str,
            dlls: &'static [&'static str],
            existing_ini: &'static str,
            want_contains: &'static [&'static str],
            want_absent: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "skips extension referenced by short stem, dll name, or path case-insensitively",
                dlls: &[
                    "php_curl.dll",
                    "php_mbstring.dll",
                    "php_pdo.dll",
                    "php_sqlite3.dll",
                ],
                existing_ini: "EXTENSION = CURL ; comment\nextension = \"C:/ext/PHP_SQLITE3.DLL\"\n; extension = mbstring\n",
                want_contains: &[
                    "extension_dir=\"C:/app/ext\"\n",
                    "extension=php_mbstring.dll\n",
                    "extension=php_pdo.dll\n",
                ],
                want_absent: &["php_curl.dll", "php_sqlite3.dll"],
            },
            Case {
                name: "commented extension line does not suppress bundled dll",
                dlls: &["php_curl.dll"],
                existing_ini: "; extension=curl\n# extension=php_curl.dll\n",
                want_contains: &["extension=php_curl.dll\n"],
                want_absent: &[],
            },
            Case {
                name: "zend_extension reference skips opcache",
                dlls: &["php_opcache.dll", "php_mbstring.dll"],
                existing_ini: "zend_extension='opcache'\n",
                want_contains: &["extension=php_mbstring.dll\n"],
                want_absent: &["php_opcache.dll"],
            },
            Case {
                name: "empty dll list emits nothing",
                dlls: &[],
                existing_ini: "",
                want_contains: &[],
                want_absent: &["extension_dir"],
            },
        ];
        for case in cases {
            let mut buf = String::new();
            let mut dlls: Vec<String> = case.dlls.iter().map(|s| (*s).to_owned()).collect();
            append_bundled_extension_directives(
                &mut buf,
                Path::new("C:/app/ext"),
                &mut dlls,
                case.existing_ini,
            );
            for expected in case.want_contains {
                assert!(
                    buf.contains(expected),
                    "{}: missing {expected:?} in {buf:?}",
                    case.name
                );
            }
            for absent in case.want_absent {
                assert!(
                    !buf.contains(absent),
                    "{}: unexpected {absent:?} in {buf:?}",
                    case.name
                );
            }
        }
    }
}
