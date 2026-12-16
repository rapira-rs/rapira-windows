use std::ffi::{CString, c_int};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::thread;

use anyhow::{Context, ensure};

use crate::{
    Engine, RAPIRA_MODE_CLASSIC, SUCCESS, env::PoolEnv, php_request_startup, rapira_eg,
    rapira_request_shutdown, rapira_sg, rapira_thread_end, rapira_thread_start,
};

unsafe extern "C" {
    fn rapira_cli_execute(path: *const std::ffi::c_char) -> bool;
}

const CLI_HARDCODED_INI: &str = "\
html_errors=0\n\
implicit_flush=1\n\
output_buffering=0\n\
max_execution_time=0\n\
max_input_time=-1\n";

/// CLI INI options passed from `rapira php`.
#[derive(Debug)]
pub struct CliIniConfig {
    pub path: Option<PathBuf>,
    pub ignore_ini: bool,
    pub entries: Vec<String>,
}

/// Formats PHP CLI hardcoded INI defaults and user `-d` directives following `php_ini_builder_define`.
pub(crate) fn build_cli_ini_entries(entries: &[String]) -> anyhow::Result<String> {
    let mut out = String::from(CLI_HARDCODED_INI);
    #[cfg(php84)]
    out.push_str("register_argc_argv=1\n");
    for raw in entries {
        ensure!(
            !raw.contains(['\0', '\n', '\r']),
            "INI entry contains forbidden NUL or newline characters: {raw:?}"
        );
        let (key, val) = raw.split_once('=').unwrap_or((raw, "1"));
        let key = key.trim();
        ensure!(!key.is_empty(), "empty INI directive key in {raw:?}");
        out.push_str(key);
        out.push('=');
        // Match php_ini_builder_define (main/php_ini_builder.c): quote values whose first byte
        // is interpreted as a comment, operator, or trimmable space in ZEND_INI_SCANNER_NORMAL.
        let quote = val
            .as_bytes()
            .first()
            .is_some_and(|&b| !b.is_ascii_alphanumeric() && b != b'"' && b != b'\'');
        if quote {
            out.push('"');
            out.push_str(val);
            out.push('"');
        } else {
            out.push_str(val);
        }
        out.push('\n');
    }
    Ok(out)
}

/// Runs a script on a single ZTS thread. The boot thread owns module shutdown.
pub fn run_cli(ini: CliIniConfig, script: &str, args: &[String]) -> anyhow::Result<u8> {
    let path = Path::new(script);
    if !path.is_file() {
        eprintln!("Could not open input file: {script}");
        return Ok(1);
    }
    let translated = rapira_bundle::strip_verbatim(&path.canonicalize()?);
    let translated = CString::new(translated.to_string_lossy().as_bytes())?;
    let argv = std::iter::once(script)
        .chain(args.iter().map(String::as_str))
        .map(CString::new)
        .collect::<Result<Vec<_>, _>>()?;
    let argc = c_int::try_from(argv.len()).context("too many script arguments")?;
    let _engine = Engine::start_cli(ini)?;
    let env = Arc::new(PoolEnv::new(&Default::default()));
    let code = thread::Builder::new()
        .name("rapira-main".into())
        .stack_size(8 << 20)
        .spawn(move || {
            let mut pointers: Vec<_> = argv.iter().map(|arg| arg.as_ptr().cast_mut()).collect();
            pointers.push(null_mut());
            // SAFETY: MINIT has finished. The thread owns its TSRM state. The argument
            // strings, pointer array and translated path outlive the PHP request.
            unsafe {
                rapira_thread_start(RAPIRA_MODE_CLASSIC as c_int, null(), c"cli".as_ptr(), 3);
                crate::env::enter_pool(env);
                crate::context::set_cli_script(argv[0].to_bytes());
                let sg = rapira_sg();
                (*sg).request_info.argc = argc;
                (*sg).request_info.argv = pointers.as_mut_ptr();
                (*sg).request_info.path_translated = translated.as_ptr().cast_mut();
                let opened =
                    php_request_startup() == SUCCESS && rapira_cli_execute(argv[0].as_ptr());
                rapira_request_shutdown();
                let status = (*rapira_eg()).exit_status;
                (*sg).request_info.argc = 0;
                (*sg).request_info.argv = null_mut();
                (*sg).request_info.path_translated = null_mut();
                rapira_thread_end();
                if !opened && status == 0 {
                    1
                } else {
                    status as u8
                }
            }
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("the CLI PHP thread panicked"))?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_ini_entries_apply_hardcoded_defaults_and_validate_d_flags() {
        struct Case {
            name: &'static str,
            entries: &'static [&'static str],
            want_suffix: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "empty entries emit hardcoded baseline",
                entries: &[],
                want_suffix: Some(""),
            },
            Case {
                name: "key=val, quoted special values, and bare flag entries append cleanly",
                entries: &[
                    "memory_limit=256M",
                    "opcache.jit",
                    "foo = bar",
                    "error_prepend_string=;bar",
                    "error_append_string=!0",
                    "arg_separator.output=&",
                    "allow_url_include=\"1\"",
                ],
                want_suffix: Some(
                    "memory_limit=256M\n\
                     opcache.jit=1\n\
                     foo=\" bar\"\n\
                     error_prepend_string=\";bar\"\n\
                     error_append_string=\"!0\"\n\
                     arg_separator.output=\"&\"\n\
                     allow_url_include=\"1\"\n",
                ),
            },
            Case {
                name: "empty value after equals stays empty",
                entries: &["auto_prepend_file="],
                want_suffix: Some("auto_prepend_file=\n"),
            },
            Case {
                name: "empty key rejects entry",
                entries: &["=value"],
                want_suffix: None,
            },
            Case {
                name: "blank bare directive rejects entry",
                entries: &["   "],
                want_suffix: None,
            },
            Case {
                name: "newline injection in value rejects entry",
                entries: &["memory_limit=128M\nextension=evil.so"],
                want_suffix: None,
            },
            Case {
                name: "carriage return rejects entry",
                entries: &["a=b\rc=d"],
                want_suffix: None,
            },
            Case {
                name: "NUL byte rejects entry",
                entries: &["a=b\0"],
                want_suffix: None,
            },
        ];

        for case in cases {
            let owned: Vec<String> = case.entries.iter().map(|s| (*s).to_string()).collect();
            let got = build_cli_ini_entries(&owned);
            match case.want_suffix {
                Some(suffix) => {
                    let text = got.expect(case.name);
                    let prefix = if cfg!(php84) {
                        format!("{CLI_HARDCODED_INI}register_argc_argv=1\n")
                    } else {
                        CLI_HARDCODED_INI.to_owned()
                    };
                    assert_eq!(text, format!("{prefix}{suffix}"), "case: {}", case.name);
                }
                None => assert!(got.is_err(), "expected error for case: {}", case.name),
            }
        }
    }
}
