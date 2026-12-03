use std::time::Duration;

use rapira_config::Mode;
use tests::StatusBody;

use crate::harness::{self, Spawn, fixture_path, http_get};

const REQ: Duration = Duration::from_secs(10);

#[test]
fn php_ini_in_the_working_directory_is_ignored() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("ini/precision.php"))
        .php_ini("precision = 5\n")
        .no_phprc()
        .spawn();
    let StatusBody { status: code, body } = http_get(srv.addr, "/", REQ).expect("request");
    assert_eq!(code, 200, "{}", harness::diagnostics(&srv));
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("precision=14"),
        "a php.ini in the cwd must not apply (got {body:?})\n{}",
        harness::diagnostics(&srv)
    );
}

/// Control for the test above. Proves that the fixture reads the ini, so a passing cwd test is not vacuous.
#[test]
fn the_same_file_applies_through_phprc() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("ini/precision.php"))
        .php_ini("precision = 5\n")
        .spawn();
    let StatusBody { status: code, body } = http_get(srv.addr, "/", REQ).expect("request");
    assert_eq!(code, 200, "{}", harness::diagnostics(&srv));
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("precision=5"),
        "PHPRC must apply (got {body:?})\n{}",
        harness::diagnostics(&srv)
    );
}

#[test]
fn a_process_timer_can_only_run_with_one_worker() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        workers: usize,
    }
    let cases = [
        Case {
            name: "one worker uses the configured limits",
            workers: 1,
        },
        Case {
            name: "two workers use separate Win32 timers",
            workers: 2,
        },
    ];
    for case in cases {
        let srv = Spawn::http(Mode::Worker, fixture_path("ini/timeouts.php"))
            .workers(case.workers)
            .php_ini("max_execution_time=9\nmax_input_time=8\nopcache.enable=0\n")
            .spawn();
        let response = http_get(srv.addr, "/", REQ)?;
        assert_eq!(response.status, 200, "{}", case.name);
        let expected = serde_json::json!(["9", "8", "9", true, "6"]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body)?,
            expected,
            "{}",
            case.name
        );
        assert!(
            !std::fs::read_to_string(srv.log_file())?.contains("no per-thread execution timers"),
            "{}: unexpected timer warning",
            case.name
        );
    }
    Ok(())
}
