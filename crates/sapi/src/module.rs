use crate::*;
use std::{
    os::raw::c_char,
    ptr::{null, null_mut},
};

/// Sets built-in INI defaults before `php.ini` parsing so explicit user settings still take precedence.
unsafe extern "C" fn ini_defaults(configuration_hash: *mut HashTable) {
    // Give each process a distinct OPcache ID because Windows ASLR can load PHP at different addresses.
    // https://www.php.net/manual/en/opcache.configuration.php#ini.opcache.cache-id
    let cache_id = std::ffi::CString::new(format!("rapira-{}", std::process::id())).unwrap();
    for (name, value) in [
        (c"display_errors", c"0"),
        (c"log_errors", c"1"),
        (c"hard_timeout", c"0"),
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
pub(crate) fn build_sapi_module() -> sapi_module_struct {
    sapi_module_struct {
        #[cfg(php84)]
        name: c"fastcgi".as_ptr() as *mut c_char,
        #[cfg(not(php84))]
        name: c"rapira".as_ptr() as *mut c_char,
        pretty_name: c"Rapira".as_ptr() as *mut c_char,
        startup: None,
        shutdown: None,
        // `rapira_register_post_reader` installs activate and request hooks after module startup.
        activate: None,
        deactivate: None,
        ub_write: Some(rapira_ub_write),
        flush: None,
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
        #[cfg(not(php87))]
        terminate_process: None,
        php_ini_path_override: null_mut(),
        #[cfg(not(php87))]
        default_post_reader: Some(php_default_post_reader),
        treat_data: Some(php_default_treat_data),
        executable_location: null_mut(),
        php_ini_ignore: 0,
        php_ini_ignore_cwd: 1,
        #[cfg(not(php87))]
        get_fd: None,
        #[cfg(not(php87))]
        force_http_10: None,
        #[cfg(not(php87))]
        get_target_gid: None,
        #[cfg(not(php87))]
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
    }
}
