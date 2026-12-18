use std::path::PathBuf;

use anyhow::Context;
use clap::Args;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::core::BOOL;

use crate::logging;

#[derive(Args)]
pub struct PhpArgs {
    /// Path to php.ini file or directory.
    #[arg(short = 'c', value_name = "PATH")]
    php_ini: Option<PathBuf>,
    /// Ignore php.ini and additional .ini scan directories.
    #[arg(short = 'n')]
    no_php_ini: bool,
    /// Define INI entry (`key=val` or `flag`).
    #[arg(short = 'd', value_name = "KEY[=VAL]")]
    ini_entries: Vec<String>,
    /// Script path followed by optional arguments passed to `$argv`.
    #[arg(
        value_name = "SCRIPT [ARGS]...",
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    command: Vec<String>,
}

unsafe extern "system" fn interrupt(event: u32) -> BOOL {
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => rapira_sapi::exit::exit(130),
        _ => 0,
    }
}

pub fn run(args: PhpArgs) -> anyhow::Result<u8> {
    logging::init_cli();

    // SAFETY: The handler has no borrowed state and stays valid until the process exits.
    if unsafe { SetConsoleCtrlHandler(Some(interrupt), 1) } == 0 {
        return Err(std::io::Error::last_os_error()).context("installing console control handler");
    }

    let ini = rapira_sapi::CliIniConfig {
        path: args.php_ini,
        ignore_ini: args.no_php_ini,
        entries: args.ini_entries,
    };
    rapira_sapi::run_cli(ini, &args.command[0], &args.command[1..])
}
