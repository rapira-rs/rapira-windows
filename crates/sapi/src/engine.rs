use std::ffi::{CStr, CString, c_int};
use std::marker::PhantomData;
use std::path::PathBuf;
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

static INI_ENTRIES: OnceLock<CString> = OnceLock::new();
static INI_PATH_OVERRIDE: OnceLock<CString> = OnceLock::new();

unsafe extern "C" {
    fn rapira_process_init(expected_threads: c_int) -> bool;
    fn rapira_process_shutdown();
}

/// Formats `extension_dir`, PHP 8.4 OPcache, and shared DLL directives for a side-by-side `ext\` directory.
fn push_bundled_extensions_ini(buf: &mut String) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let clean_dir = crate::context::strip_verbatim(&exe.with_file_name("ext"));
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
    let dir_str = clean_dir.to_string_lossy().replace('\\', "/");
    buf.push_str("extension_dir=\"");
    buf.push_str(&dir_str);
    buf.push_str("\"\n");
    for name in &dlls {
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

/// Owns PHP SAPI startup, spawned worker threads, and module teardown on the boot thread.
pub struct Engine {
    pub(crate) workers: Arc<Workers>,
    pub(crate) pools: Vec<Arc<pool::Pool>>,
    pub(crate) opcache: Arc<crate::reload::OpcacheCoordinator>,
    pub(crate) watchdog: Option<crate::watchdog::Watchdog>,
    _main_thread: PhantomData<Rc<()>>,
}

impl Engine {
    /// Initializes TSRM and PHP for all pools and invokes plugin class registration during MINIT.
    pub fn start<'a>(
        register: &'static [unsafe extern "C" fn()],
        pools: impl IntoIterator<Item = &'a PoolSettings>,
        php_ini: PhpIni,
    ) -> anyhow::Result<Self> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        check_linked_php()?;
        #[cfg(php84)]
        ensure!(
            rapira_bundle::vfs().is_none(),
            "in-memory VFS requires PHP 8.5 or later; use --extract-dir or RAPIRA_EXTRACT_DIR"
        );
        let mut workers = 0usize;
        for pool in pools {
            workers = workers
                .checked_add(pool.workers)
                .context("too many PHP workers")?;
        }
        let expected_threads = c_int::try_from(workers.saturating_add(1))
            .context("too many PHP worker threads for TSRM")?;
        ensure!(
            !STARTED.swap(true, Ordering::Relaxed),
            "the PHP engine can start only once per process"
        );

        let has_phprc = std::env::var_os("PHPRC").is_some_and(|v| !v.is_empty());

        let mut module = module::build_sapi_module();
        #[cfg(not(php84))]
        if rapira_bundle::vfs().is_some() {
            module.get_stat = Some(rapira_vfs_get_stat);
        }

        let mut ini_entries_buf = String::new();
        match php_ini {
            PhpIni::Default => {}
            PhpIni::Isolated => {
                if !has_phprc {
                    module.php_ini_ignore = 1;
                    push_bundled_extensions_ini(&mut ini_entries_buf);
                }
            }
            PhpIni::Inline(text) => {
                if !has_phprc {
                    module.php_ini_ignore = 1;
                    push_bundled_extensions_ini(&mut ini_entries_buf);
                    ini_entries_buf.push_str(&text);
                    if !ini_entries_buf.ends_with('\n') {
                        ini_entries_buf.push('\n');
                    }
                }
            }
            PhpIni::File(path) => {
                if !has_phprc {
                    let clean_path = crate::context::strip_verbatim(&path);
                    let c_path = CString::new(clean_path.to_string_lossy().as_bytes())
                        .context("php.ini path contains NUL byte")?;
                    let stored = INI_PATH_OVERRIDE.get_or_init(|| c_path);
                    module.php_ini_ignore = 1;
                    module.php_ini_path_override = stored.as_ptr().cast_mut();
                }
            }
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
            rapira_plugin_registers = register.as_ptr().cast();
            rapira_plugin_register_count = register.len();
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
            opcache: Arc::default(),
            watchdog: None,
            _main_thread: PhantomData,
        };
        ensure!(started, "php_module_startup failed");
        // SAFETY: MINIT completed and no PHP worker threads are running yet.
        unsafe {
            rapira_register_post_reader();
            rapira_set_opcache_restart_hook(Some(crate::worker::opcache_restart_scheduled));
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

    pub fn reload(&self) {
        self.opcache.request_reset();
        self.workers.wake();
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
        // SAFETY: Runs on the boot thread after every PHP worker thread has joined.
        unsafe { rapira_process_shutdown() };
    }
}
