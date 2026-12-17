pub mod bindings;

pub mod callbacks;
mod cli;
mod context;
mod diagnostics;
mod engine;
mod env;
pub mod exchange;
pub mod exit;
pub mod future;
mod log;
mod module;
mod otel;
pub mod plugin;
pub mod pool;
pub mod queue;
mod start;
pub mod stream;
pub mod types;
#[cfg(not(php84))]
mod vfs;
mod watchdog;
pub mod work;
mod worker;
pub mod zend;

use std::ffi::c_int;

pub use bindings::*;
pub use cli::{CliIniConfig, run_cli};
pub use context::HttpIdentity;
pub use engine::{Engine, PhpIni, PluginHooks, linked_php_version};
pub use types::{Addr, CgiExchange, CgiResponder, Request};

// Hardcode Zend status codes because bindgen names differ across PHP versions.
pub const SUCCESS: c_int = 0;
pub const FAILURE: c_int = -1;

// Request shims return RAPIRA_OK, RAPIRA_BAILOUT, or RAPIRA_THROW (rapira_sapi.h).
unsafe extern "C" {
    pub(crate) fn rapira_clear_last_error();
    pub(crate) fn rapira_request_teardown() -> c_int;
    // Defer boot-registered shutdown functions until cycle teardown (module.c).
    pub(crate) fn rapira_stash_boot_shutdown_functions();
    pub(crate) fn rapira_request_activate() -> c_int;
    pub(crate) fn rapira_install_request_hooks();
    // Set the OPcache restart hook in PHP from C so MSVC links the import symbol directly.
    pub(crate) fn rapira_set_opcache_restart_hook(
        hook: Option<unsafe extern "C" fn(reason: c_int)>,
    );
    pub(crate) fn rapira_request_shutdown() -> c_int;
    // Disarm and re-arm the per-thread execution timer around parked receives (module.c).
    pub(crate) fn rapira_receive_untimed();
    pub(crate) fn rapira_receive_timed();
    pub(crate) fn rapira_extend_timeout();
    // Construct a unit object in rv and return the address of its held field (rapira_dispatcher.c).
    pub(crate) fn rapira_unit_object(
        rv: *mut zval,
        ce: *mut zend_class_entry,
    ) -> *mut std::ffi::c_void;
    pub(crate) fn rapira_clear_had_fatal();
    pub(crate) fn rapira_take_had_fatal() -> bool;
    // Keep PHP header callbacks and client aborts in C so bailouts cannot cross Rust frames.
    pub(crate) fn rapira_flush(server_context: *mut std::ffi::c_void);
    pub(crate) fn rapira_ub_write(str_: *const std::os::raw::c_char, len: usize) -> usize;

    pub(crate) fn rapira_run_handler(
        fci: *mut zend_fcall_info,
        fcc: *mut zend_fcall_info_cache,
    ) -> c_int;
    // Return -1 without OPcache or flags (1 enabled, 2 restart pending, 4 restarting) and last_restart.
    pub(crate) fn rapira_opcache_state(last_restart: *mut zend_long) -> c_int;
    // Create a permanent interned string (wrapper.c).
    pub(crate) fn rapira_permanent_string(
        s: *const std::os::raw::c_char,
        len: usize,
    ) -> *mut zend_string;

    pub(crate) static mut rapira_module_entry: zend_module_entry;
}
