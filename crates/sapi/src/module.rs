use crate::*;
use std::{
    os::raw::c_char,
    ptr::{null, null_mut},
};

unsafe extern "C" {
    fn rapira_cli_setup(module: *mut sapi_module_struct);
}

/// Sets built-in INI defaults before `php.ini` parsing so explicit user settings still take precedence.
unsafe extern "C" fn ini_defaults(configuration_hash: *mut HashTable) {
    set_defaults(configuration_hash, false);
}

unsafe extern "C" fn cli_ini_defaults(configuration_hash: *mut HashTable) {
    set_defaults(configuration_hash, true);
}

fn set_defaults(configuration_hash: *mut HashTable, cli: bool) {
    // Give each process a distinct OPcache ID because Windows ASLR can load PHP at different addresses.
    // https://www.php.net/manual/en/opcache.configuration.php#ini.opcache.cache-id
    let cache_id = std::ffi::CString::new(format!("rapira-{}", std::process::id())).unwrap();
    for (name, value) in [
        (c"display_errors", if cli { c"1" } else { c"0" }),
        (
            if cli {
                c"opcache.enable_cli"
            } else {
                c"log_errors"
            },
            c"1",
        ),
        // Disable OPcache restart kill timeouts because resident app instances hold the shared memory lock.
        (c"opcache.force_restart_timeout", c"0"),
        (c"opcache.cache_id", cache_id.as_c_str()),
    ] {
        unsafe {
            let intern = zend_string_init_interned.expect("set by zend_startup");
            let mut v: zval = std::mem::zeroed();
            v.value.str_ = intern(value.as_ptr(), value.count_bytes(), true);
            v.u1.type_info = IS_STRING;
            zend_hash_str_update(
                configuration_hash,
                name.as_ptr(),
                name.count_bytes(),
                &mut v,
            );
        }
    }
}

/// Builds the SAPI module descriptor. PHP 8.4 uses "fastcgi" so OPcache enables in `accel_find_sapi()`.
/// https://github.com/php/php-src/commit/3088d6406847dd425dd43122f5de57cc97aa4408
pub(crate) fn build_sapi_module(cli: bool) -> anyhow::Result<sapi_module_struct> {
    let mut module = sapi_module_struct {
        #[cfg(php84)]
        name: c"fastcgi".as_ptr() as *mut c_char,
        #[cfg(not(php84))]
        name: c"rapira".as_ptr() as *mut c_char,
        pretty_name: c"Rapira".as_ptr() as *mut c_char,
        startup: None,
        shutdown: None,
        // `rapira_install_request_hooks` installs activate and request hooks after module startup.
        activate: None,
        deactivate: None,
        ub_write: Some(rapira_ub_write),
        flush: Some(rapira_flush),
        get_stat: None,
        getenv: Some(rapira_sapi_getenv),
        header_handler: None,
        send_headers: Some(callbacks::send_headers),
        send_header: None,
        read_post: Some(callbacks::read_post),
        read_cookies: Some(callbacks::read_cookies),
        register_server_variables: Some(callbacks::register_server_variables),
        log_message: Some(callbacks::log_message),
        get_request_time: None,
        terminate_process: None,
        php_ini_path_override: null_mut(),
        default_post_reader: Some(php_default_post_reader),
        treat_data: Some(php_default_treat_data),
        executable_location: null_mut(),
        php_ini_ignore: 0,
        php_ini_ignore_cwd: 1,
        get_fd: None,
        force_http_10: None,
        get_target_gid: None,
        get_target_uid: None,
        input_filter: Some(php_default_input_filter),
        ini_defaults: Some(ini_defaults),
        phpinfo_as_text: 0,
        ini_entries: null_mut(),
        additional_functions: null(),
        input_filter_init: None,
        sapi_error: Some(zend_error),
        #[cfg(not(php84))]
        pre_request_init: None,
    };
    if cli {
        static EXECUTABLE: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
        let exe = rapira_bundle::strip_verbatim(&std::env::current_exe()?);
        let exe = std::ffi::CString::new(exe.to_string_lossy().as_bytes())?;
        module.name = c"cli".as_ptr().cast_mut();
        module.pretty_name = c"Rapira CLI".as_ptr().cast_mut();
        module.executable_location = EXECUTABLE.get_or_init(|| exe).as_ptr().cast_mut();
        module.default_post_reader = None;
        module.ini_defaults = Some(cli_ini_defaults);
        module.phpinfo_as_text = 1;
        // SAFETY: PHP has not started yet. Only the boot thread can set these callbacks.
        unsafe { rapira_cli_setup(&mut module) };
    }
    Ok(module)
}
