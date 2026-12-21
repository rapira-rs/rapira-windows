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

const INI: &str = "default_mimetype = \"text/plain\"\nprecision = 9\n";
const CONFIGURED: &str = "default_mimetype='text/plain' precision=9";
const CHANGED: &str = "default_mimetype='' precision=5";

struct IniStep {
    name: &'static str,
    path: &'static str,
    body: &'static str,
    worker_content_type: Option<&'static str>,
}

// max_requests = 2 gives the first app instance exactly three requests.
const STEPS: [IniStep; 4] = [
    IniStep {
        name: "configured values",
        path: "/",
        body: CONFIGURED,
        worker_content_type: Some("text/plain; charset=UTF-8"),
    },
    IniStep {
        name: "request that calls ini_set",
        path: "/change",
        body: CHANGED,
        worker_content_type: None,
    },
    IniStep {
        name: "next request in the same app instance",
        path: "/",
        body: CHANGED,
        worker_content_type: None,
    },
    IniStep {
        name: "first request after recycle",
        path: "/",
        body: CONFIGURED,
        worker_content_type: Some("text/plain; charset=UTF-8"),
    },
];

#[test]
fn worker_keeps_ini_changes_until_cycle_end() {
    check_ini_lifetime(Mode::Worker);
}

#[test]
fn dispatcher_keeps_ini_changes_until_cycle_end() {
    check_ini_lifetime(Mode::Dispatcher);
}

fn check_ini_lifetime(mode: Mode) {
    let srv = Spawn::http(mode, fixture_path("ini/lifetime.php"))
        .php_ini(INI)
        .http_pool("max_requests = 2")
        .spawn();
    for step in STEPS {
        let resp = harness::get(srv.addr, step.path);
        assert_eq!(
            resp.status(),
            200,
            "{}\n{}",
            step.name,
            harness::diagnostics(&srv)
        );
        assert_eq!(resp.body_string(), step.body, "{}", step.name);
        assert_eq!(
            resp.header("content-type").as_deref(),
            if mode == Mode::Worker {
                step.worker_content_type
            } else {
                None
            },
            "{}",
            step.name
        );
    }
}
