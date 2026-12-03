use std::env;
use std::path::PathBuf;

use rapira_php_build::PhpVersion;

const ALLOWED_BINDINGS: &[&str] = include!("allowed_bindings.rs");

const C_FILES: &[&str] = &[
    "wrapper.c",
    "module.c",
    "rapira_classes.c",
    "rapira_dispatcher.c",
    "rapira_env.c",
    "rapira_opcache.c",
    "rapira_watchdog.c",
];

#[derive(Debug)]
struct WindowsLinks;

impl bindgen::callbacks::ParseCallbacks for WindowsLinks {
    fn generated_link_name_override(
        &self,
        item: bindgen::callbacks::ItemInfo<'_>,
    ) -> Option<String> {
        match item.name {
            "sapi_startup"
            | "zend_hash_internal_pointer_reset_ex"
            | "zend_hash_get_current_data_ex"
            | "zend_hash_get_current_key_ex"
            | "zend_hash_move_forward_ex"
            | "zend_hash_index_update"
            | "zend_hash_str_update"
            | "zend_hash_update"
            | "zend_hash_str_find"
            | "zend_hash_str_del"
            | "zend_hash_index_del"
            | "zend_hash_extend"
            | "instanceof_function_slow"
            | "zval_ptr_dtor"
            | "zval_add_ref"
            | "zend_is_auto_global_str" => Some(format!("rapira_{}", item.name)),
            _ => None,
        }
    }
}

// bindgen fails on preserve_none opcode handlers in php-src master, so _zend_op stays opaque.
// https://clang.llvm.org/docs/AttributeReference.html#preserve-none
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(php84)");
    println!("cargo:rustc-check-cfg=cfg(php87)");

    let php = rapira_php_build::discover()?;
    let php84 = php.version < (PhpVersion { major: 8, minor: 5 });
    if php84 {
        println!("cargo:rustc-cfg=php84");
    }
    if php.version >= (PhpVersion { major: 8, minor: 7 }) {
        println!("cargo:rustc-cfg=php87");
    }

    let mut c_files = C_FILES.to_vec();
    if !php84 {
        c_files.push("rapira_vfs.c");
    }
    rapira_php_build::compile("rapira_sapi", &c_files, &php);
    println!("cargo:rustc-link-search=native={}", php.lib_dir.display());
    println!("cargo:rustc-link-lib=dylib={}", php.lib_name);

    let mut bindings = bindgen::Builder::default()
        .header("rapira_sapi.h")
        .parse_callbacks(Box::new(WindowsLinks))
        .blocklist_var("zend_string_init_interned")
        .raw_line("pub use self::rapira_zend_string_init_interned as zend_string_init_interned;")
        .blocklist_var("zend_ce_throwable")
        .raw_line(format!(
            "#[link(name = {:?}, kind = \"dylib\")] unsafe extern \"C\" {{ pub static mut zend_ce_throwable: *mut zend_class_entry; }}",
            php.lib_name
        ))
        .blocklist_var("php_import_environment_variables")
        .raw_line(format!(
            "#[link(name = {:?}, kind = \"dylib\")] unsafe extern \"C\" {{ pub static mut php_import_environment_variables: Option<unsafe extern \"C\" fn(*mut zval)>; }}",
            php.lib_name
        ))
        .clang_args(php.includes.iter().map(|d| format!("-I{d}")))
        .clang_args(php.defines().iter().map(|(k, v)| format!("-D{k}={v}")))
        .clang_arg("-DRAPIRA_BINDGEN=1")
        .opaque_type("_zend_op");

    for binding in ALLOWED_BINDINGS {
        bindings = bindings.allowlist_item(binding);
    }

    bindings
        .generate()?
        .write_to_file(PathBuf::from(env::var("OUT_DIR")?).join("bindings.rs"))?;

    rapira_php_build::rerun_if_changed(&[
        "rapira_sapi.h",
        "allowed_bindings.rs",
        "rapira_arginfo.h",
        "rapira_exception_arginfo.h",
    ]);
    Ok(())
}
