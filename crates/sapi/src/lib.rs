pub mod bindings;

pub mod callbacks;
mod context;
mod diagnostics;
mod engine;
mod env;
pub mod exchange;
pub mod exit;
mod log;
mod module;
pub mod plugin;
pub mod pool;
pub mod queue;
mod reload;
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
pub use context::HttpIdentity;
pub use engine::{Engine, PhpIni, linked_php_version};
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
    // Install the post reader and activate hook after MINIT (module.c).
    pub(crate) fn rapira_register_post_reader();
    // Set the OPcache restart hook in PHP from C so MSVC links the import symbol directly.
    pub(crate) fn rapira_set_opcache_restart_hook(
        hook: Option<unsafe extern "C" fn(reason: c_int)>,
    );
    pub(crate) fn rapira_request_shutdown() -> c_int;
    // Disarm and re-arm the per-thread execution timer around parked receives (module.c).
    pub(crate) fn rapira_receive_untimed();
    pub(crate) fn rapira_receive_timed();
    // Construct a unit object in rv and return the address of its held field (rapira_dispatcher.c).
    pub(crate) fn rapira_unit_object(
        rv: *mut zval,
        ce: *mut zend_class_entry,
    ) -> *mut std::ffi::c_void;
    // C shim over rapira_rs_ub_write so client-abort bailouts do not unwind across Rust.
    pub(crate) fn rapira_ub_write(str_: *const std::os::raw::c_char, len: usize) -> usize;

    pub(crate) fn rapira_run_handler(
        fci: *mut zend_fcall_info,
        fcc: *mut zend_fcall_info_cache,
    ) -> c_int;
    // Return -1 without OPcache or flags (1 enabled, 2 restart pending, 4 restarting) and last_restart.
    pub(crate) fn rapira_opcache_state(last_restart: *mut zend_long) -> c_int;
    // Invoke opcache_reset() from C under a bailout guard (module.c).
    pub(crate) fn rapira_opcache_reset();
    // Create a permanent interned string (wrapper.c).
    pub(crate) fn rapira_permanent_string(
        s: *const std::os::raw::c_char,
        len: usize,
    ) -> *mut zend_string;

    pub(crate) static mut rapira_module_entry: zend_module_entry;
}
