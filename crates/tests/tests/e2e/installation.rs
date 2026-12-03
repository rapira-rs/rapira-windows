use std::path::PathBuf;
use std::time::Duration;

use rapira_config::Mode;
use serde_json::Value;
use tests::{StatusBody, fixture};

use crate::harness::{Spawn, diagnostics, http_get};

#[test]
#[ignore = "requires an installed release bundle"]
fn installed_bundle_uses_its_php_and_extensions() {
    let binary = PathBuf::from(std::env::var_os("RAPIRA_BIN").expect("installed RAPIRA_BIN"));
    let version = std::fs::read_to_string(binary.with_file_name("PHP_VERSION.txt"))
        .expect("installed PHP version");
    let version = version.trim();
    let srv = Spawn::http(Mode::Worker, fixture("installation/runtime-worker.php"))
        .no_phprc()
        .env("PHP_INI_SCAN_DIR", "")
        .spawn();
    let StatusBody { status, body } =
        http_get(srv.addr, "/", Duration::from_secs(10)).expect("GET /");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    let runtime: Value = serde_json::from_slice(&body).expect("PHP runtime response");
    assert_eq!(runtime["version"], version);
    assert_eq!(runtime["zts"], 1);
    let extensions = runtime["extensions"].as_array().expect("loaded extensions");
    let check_ext = |extension: &str| {
        assert!(
            extensions.iter().any(|loaded| loaded == extension),
            "missing extension: {extension}\n{}",
            diagnostics(&srv)
        );
    };
    for extension in include_str!("../../../../ci/windows-extensions.txt")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        check_ext(extension);
    }
    if version.starts_with("8.4.") || version.starts_with("8.5.") {
        check_ext("igbinary");
    }
}
