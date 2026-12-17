use std::path::Path;

use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use http::{Method, Version};
use rapira_config::Mode;
use tests::wire::submit;
use tests::{StatusBody, drain, drain_resp, fixture, req, server_log};

use crate::harness::{
    Server, Spawn, canonical_path, diagnostics, scratch_dir, wait_handled, wait_restarts,
    wait_serving,
};

fn try_symlink_file(target: &str, link: &Path) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => false,
        Err(e) => panic!("symlink {}: {e}", link.display()),
    }
}

#[test]
fn fibers_stress_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("basic_tests/fibers.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(
        status, 200,
        "fiber script must run without a stack-guard fatal (got {status}, body {body:?})"
    );
    assert!(
        body.contains("fibers ok sum=226644"),
        "fibers must compute the expected total (got: {body:?})"
    );
    Ok(())
}

#[test]
fn worker_request_isolation() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/leak-worker.php")).spawn();
    let body1 = drain(submit(srv.addr, req("/?x=1"))?).body;
    let body2 = drain(submit(srv.addr, req("/?x=2"))?).body;
    assert!(
        body1.contains("counter=1") && body1.contains("session=clean"),
        "req1 baseline (got: {body1:?})"
    );
    assert!(
        body2.contains("session=clean"),
        "$_SESSION must reset between requests (got: {body2:?})"
    );
    assert!(
        body2.contains("counter=2"),
        "static class props persist across requests (got: {body2:?})"
    );
    Ok(())
}

#[test]
fn fibers_stress_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/fibers-worker.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(
        status, 200,
        "fiber script must run without a stack-guard fatal (got {status}, body {body:?})"
    );
    assert!(
        body.contains("fibers ok sum=226644"),
        "fibers must compute the expected total (got: {body:?})"
    );
    Ok(())
}

/// The destructor of a pending exception raises a fatal error. The worker must recycle and serve the next request.
#[test]
fn worker_survives_a_fatal_in_a_released_exception() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        query: &'static str,
        status: u16,
        /// The start of the body. display_errors appends fatal text when output stays open.
        body: &'static str,
    }
    let cases = [
        Case {
            name: "a shutdown function of the unit throws it",
            query: "/?boom=shutdown",
            status: 200,
            body: "ok counter=2",
        },
        Case {
            name: "an output callback throws it at teardown",
            query: "/?boom=teardown",
            status: 500,
            body: "",
        },
    ];
    let srv = Spawn::http(Mode::Worker, fixture("shared/release-fatal-worker.php")).spawn();
    let baseline = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (baseline.status, baseline.body.as_str()),
        (200, "ok counter=1")
    );

    for (i, case) in cases.iter().enumerate() {
        let StatusBody { status, body } = drain(submit(srv.addr, req(case.query))?);
        assert_eq!(status, case.status, "{}: status (body {body:?})", case.name);
        assert!(
            body.starts_with(case.body),
            "{}: want {:?} first, got {body:?}",
            case.name,
            case.body
        );

        let next = drain(submit(srv.addr, req("/"))?);
        assert_eq!(
            (next.status, next.body.as_str()),
            (200, baseline.body.as_str()),
            "{}: the same worker serves a new app instance",
            case.name
        );
        wait_restarts(&srv, "http", (i + 1) as u64);
    }
    Ok(())
}

struct TeardownBailout {
    name: &'static str,
    query: &'static str,
    status: u16,
    body: &'static str,
    truncated: bool,
}

/// The seal runs inside rapira_request_teardown, so a bailout during the preceding flush still reaches the client.
#[test]
fn worker_survives_teardown_bailout() -> anyhow::Result<()> {
    let cases = [
        TeardownBailout {
            name: "buffered output: the seal commits a 500 head",
            query: "/?boom=1",
            status: 500,
            body: "",
            truncated: false,
        },
        TeardownBailout {
            name: "streamed output: the seal marks the cut",
            query: "/?boom=2",
            status: 200,
            body: "part",
            truncated: true,
        },
    ];
    let srv = Spawn::http(Mode::Worker, fixture("shared/teardown-bailout-worker.php")).spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/?boom=0"))?);
    assert_eq!(s1, 200);
    assert!(b1.contains("ok counter=1"), "baseline (got: {b1:?})");

    for case in cases {
        let resp = drain_resp(submit(srv.addr, req(case.query))?);
        assert_eq!(
            resp.status(),
            case.status,
            "{}: status (body {:?})",
            case.name,
            resp.body_string()
        );
        assert_eq!(resp.body_string(), case.body, "{}: body", case.name);
        assert_eq!(resp.truncated, case.truncated, "{}: truncated", case.name);

        let StatusBody { status, body } = drain(submit(srv.addr, req("/?boom=0"))?);
        assert_eq!(
            status, 200,
            "{}: worker must recover after a teardown bailout",
            case.name
        );
        assert!(
            body.contains("ok counter=1"),
            "{}: recycle reruns bootstrap; statics reset (got: {body:?})",
            case.name
        );
    }
    Ok(())
}

/// A memory_limit fatal error ends the app with no heap space left. OPcache state reads stay inside the C helper, so the same worker reboots the app and serves the next request.
#[test]
fn worker_survives_a_memory_limit_fatal_error() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/memory-limit-worker.php")).spawn();
    let before = drain(submit(srv.addr, req("/"))?);
    assert_eq!(before.status, 200, "before: {before:?}");
    drain(submit(srv.addr, req("/?leak=1"))?);
    let after = drain(submit(srv.addr, req("/"))?);
    assert_eq!(after.status, 200, "after the fatal error: {after:?}");
    assert_eq!(before.body.len(), 16, "boot token: {before:?}");
    assert_eq!(after.body.len(), 16, "boot token: {after:?}");
    assert_ne!(
        after.body,
        before.body,
        "the app booted again with a new boot id\n{}",
        diagnostics(&srv)
    );
    wait_restarts(&srv, "http", 1);
    Ok(())
}

#[test]
fn worker_basic_auth() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/auth-worker.php")).spawn();

    let mut with_auth = req("/");
    with_auth.headers_mut().append(
        AUTHORIZATION,
        HeaderValue::from_static("Basic dXNlcjpwYXNz"),
    );
    let StatusBody {
        status: s_auth,
        body: b_auth,
    } = drain(submit(srv.addr, with_auth)?);

    let StatusBody {
        status: s_none,
        body: b_none,
    } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(s_auth, 200);
    assert!(
        b_auth.contains("user=user") && b_auth.contains("pass=pass"),
        "Basic auth must set PHP_AUTH_USER/PW (got: {b_auth:?})",
    );

    assert_eq!(s_none, 200);
    assert!(
        b_none.contains("user=- pass=-"),
        "absent auth header leaves PHP_AUTH unset (got: {b_none:?})",
    );

    Ok(())
}

#[test]
fn server_variables() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/server-variables.php"))
        .http_extra("server_port = 8080")
        .spawn();

    let mut request = req("/server-variables.php?foo=a&bar=b");
    *request.method_mut() = Method::POST;
    request
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    *request.body_mut() = b"foo".to_vec();
    request.headers_mut().append(
        AUTHORIZATION,
        HeaderValue::from_static("Basic dmFsZXJ5OnBhc3N3b3Jk"),
    );

    let StatusBody { status, body } = drain(submit(srv.addr, request)?);

    assert_eq!(status, 200);
    for expected in [
        "[REQUEST_METHOD] => POST",
        "[QUERY_STRING] => foo=a&bar=b",
        "[REQUEST_URI] => /server-variables.php?foo=a&bar=b",
        "[CONTENT_TYPE] => text/plain",
        "[CONTENT_LENGTH] => 3",
        "[REMOTE_ADDR] => 127.0.0.1",
        "[SERVER_NAME] => localhost",
        "[SERVER_PORT] => 8080",
        "[SERVER_PROTOCOL] => HTTP/1.1",
        "[SERVER_SOFTWARE] => Rapira",
        "[HTTP_AUTHORIZATION] => Basic dmFsZXJ5OnBhc3N3b3Jk",
        "[PHP_AUTH_USER] => valery",
        "[PHP_AUTH_PW] => password",
    ] {
        assert!(
            body.contains(expected),
            "$_SERVER missing {expected:?} (got: {body:?})"
        );
    }
    // Spawn copies the fixture to http/server-variables.php in the scratch directory. DOCUMENT_ROOT is the real path without the verbatim prefix.
    let root = canonical_path(&srv.dir.join("http"))?;
    for expected in [
        format!(
            "[SCRIPT_FILENAME] => {}\n",
            root.join("server-variables.php").display()
        ),
        format!("[DOCUMENT_ROOT] => {}\n", root.display()),
        "[SCRIPT_NAME] => /server-variables.php\n".into(),
        "[PHP_SELF] => /server-variables.php\n".into(),
        // https://www.rfc-editor.org/rfc/rfc3875#section-4.1.4
        "[GATEWAY_INTERFACE] => CGI/1.1\n".into(),
        // The listener has no TLS, and rapira runs no ident lookup.
        "[REQUEST_SCHEME] => http\n".into(),
        "[HTTPS] => \n".into(),
        "[REMOTE_IDENT] => \n".into(),
    ] {
        assert!(
            body.contains(&expected),
            "$_SERVER missing {expected:?} (got: {body:?})"
        );
    }
    Ok(())
}

/// SERVER_PROTOCOL follows the version of each request. One worker serves the cases in order.
#[test]
fn server_protocol_follows_the_request_version() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        version: Version,
        want: &'static str,
    }
    let cases = [
        Case {
            name: "an HTTP/1.1 request",
            version: Version::HTTP_11,
            want: "[SERVER_PROTOCOL] => HTTP/1.1\n",
        },
        Case {
            name: "an HTTP/1.0 request on the same worker",
            version: Version::HTTP_10,
            want: "[SERVER_PROTOCOL] => HTTP/1.0\n",
        },
        Case {
            name: "an HTTP/1.1 request after the HTTP/1.0 request",
            version: Version::HTTP_11,
            want: "[SERVER_PROTOCOL] => HTTP/1.1\n",
        },
    ];
    let srv = Spawn::http(Mode::Worker, fixture("shared/server-variables.php")).spawn();
    for case in &cases {
        let mut request = req("/");
        *request.version_mut() = case.version;
        let StatusBody { status, body } = drain(submit(srv.addr, request)?);
        assert_eq!(status, 200, "{}", case.name);
        assert!(
            body.contains(case.want),
            "{}: $_SERVER missing {:?} (got: {body:?})",
            case.name,
            case.want
        );
    }
    Ok(())
}

/// SCRIPT_NAME and PHP_SELF are URI paths, so a symlink entrypoint keeps its configured name while SCRIPT_FILENAME holds the real path.
#[test]
fn script_name_keeps_the_name_of_a_symlinked_entrypoint() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        mode: Mode,
        script: &'static str,
    }
    let cases = [
        Case {
            name: "classic mode",
            mode: Mode::Classic,
            script: "<?php\necho require __DIR__ . '/values.php';\n",
        },
        Case {
            name: "worker mode",
            mode: Mode::Worker,
            script: "<?php\n$handler = static function (): void {\n    echo require __DIR__ . '/values.php';\n};\nwhile (\\Rapira\\handle_request($handler)) {\n}\n",
        },
    ];
    for case in &cases {
        let dir = scratch_dir();
        std::fs::copy(fixture("boot_server/values.php"), dir.join("values.php"))?;
        std::fs::write(dir.join("front.php"), case.script)?;
        if !try_symlink_file("front.php", &dir.join("index.php")) {
            return Ok(());
        }
        let srv =
            Spawn::http_entrypoint(case.mode, &dir.join("index.php").display().to_string()).spawn();

        let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
        assert_eq!(status, 200, "{}: {body}", case.name);
        let got: serde_json::Value = serde_json::from_str(&body)?;
        let filename = canonical_path(&dir)?.join("front.php");
        assert_eq!(got["SCRIPT_NAME"], "/index.php", "{}", case.name);
        assert_eq!(got["PHP_SELF"], "/index.php", "{}", case.name);
        assert_eq!(
            got["SCRIPT_FILENAME"],
            filename.display().to_string(),
            "{}",
            case.name
        );
        drop(srv);
    }
    Ok(())
}

#[test]
fn worker_finish_request() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/finish-request-worker.php")).spawn();

    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/"))?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(s1, 200);
    assert!(
        b1.contains("count=0") && b1.contains("BEFORE"),
        "pre-finish output must reach the client (got: {b1:?})"
    );
    assert!(
        !b1.contains("AFTER"),
        "post-finish output must not reach the client (got: {b1:?})"
    );

    assert_eq!(s2, 200);
    assert!(
        b2.contains("count=1"),
        "work after rapira_finish_request() must execute (got: {b2:?})"
    );
    assert!(
        !b2.contains("AFTER"),
        "post-finish output stays dropped on the next request (got: {b2:?})"
    );

    Ok(())
}

#[test]
fn failboot_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("basic_tests/failboot.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200);
    assert!(
        body.contains("syntax error, unexpected end of file, expecting variable or"),
        "expected error trace (got: {body:?})"
    );
    Ok(())
}

#[test]
fn status_counts_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/throw-worker.php")).spawn();
    let _ = drain(submit(srv.addr, req("/?boom=0"))?);
    let _ = drain(submit(srv.addr, req("/?boom=0"))?);
    let _ = drain(submit(srv.addr, req("/?boom=1"))?);
    wait_handled(&srv, "http", 3, 1);
    Ok(())
}

#[test]
fn status_counts_classic() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        script: &'static str,
        requests: u64,
        errors: u64,
    }
    let cases = [
        Case {
            name: "two clean requests",
            script: "shared/hello.php",
            requests: 2,
            errors: 0,
        },
        Case {
            name: "one compile error",
            script: "basic_tests/failboot.php",
            requests: 1,
            errors: 1,
        },
    ];
    for case in cases {
        let srv = Spawn::http(Mode::Classic, fixture(case.script)).spawn();
        for _ in 0..case.requests {
            let _ = drain(submit(srv.addr, req("/"))?);
        }
        wait_handled(&srv, "http", case.requests, case.errors);
        let _ = case.name;
    }
    Ok(())
}

#[test]
fn worker_session_isolation() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/session-worker.php")).spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/"))?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(s1, 200);
    assert_eq!(s2, 200);
    assert!(b1.contains("n=0"), "req1 fresh session (got: {b1:?})");
    assert!(
        b2.contains("n=0"),
        "session must reset between worker requests (got: {b2:?})"
    );
    let sid = |b: &str| {
        b.split_whitespace()
            .find_map(|t| t.strip_prefix("sid=").map(str::to_owned))
    };
    assert_ne!(
        sid(&b1),
        sid(&b2),
        "each request must get a fresh session id (b1={b1:?}, b2={b2:?})"
    );
    Ok(())
}

#[test]
fn worker_bootstrap_output_is_logged() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("basic_tests/boot-output-worker.php"))
        .json_log()
        .spawn();
    let status = drain(submit(srv.addr, req("/"))?).status;
    srv.stop();

    assert_eq!(status, 200, "worker keeps serving after no-context output");
    let logged = server_log::records(&srv.log_file());
    assert!(
        logged
            .iter()
            .any(|c| c.message.contains("WORKER-BOOT-OUTPUT")),
        "worker bootstrap output must reach the log (captured: {logged:?})"
    );
    Ok(())
}

/// The php target logs a masked diagnostic at trace and a deprecation at debug, so the filter passes all php records.
fn error_levels_worker() -> Server {
    Spawn::http(Mode::Worker, fixture("basic_tests/error-levels-worker.php"))
        .json_log()
        .rust_log("info,php=trace")
        .spawn()
}

fn php_levels(logged: &[server_log::Captured], mark: &str) -> Vec<tracing::Level> {
    logged
        .iter()
        .filter(|c| c.target == "php" && c.message.contains(mark))
        .map(|c| c.level)
        .collect()
}

#[test]
fn php_diagnostics_log_at_their_error_type_level() -> anyhow::Result<()> {
    let mut srv = error_levels_worker();
    for step in ["deprecated", "warn", "boom"] {
        let uri = format!("/?step={step}");
        let _ = drain(submit(srv.addr, req(&uri))?);
    }
    srv.stop();

    let logged = server_log::records(&srv.log_file());
    assert_eq!(
        php_levels(&logged, "MASKED-DEPRECATION"),
        vec![tracing::Level::TRACE],
        "a masked diagnostic must stay below error (captured: {logged:?})"
    );
    assert_eq!(
        php_levels(&logged, "REPORTED-WARNING"),
        vec![tracing::Level::WARN],
        "an unmasked E_USER_WARNING logs at warn (captured: {logged:?})"
    );
    assert_eq!(
        php_levels(&logged, "REPORTED-FATAL"),
        vec![tracing::Level::ERROR],
        "an uncaught throw stays an error diagnostic (captured: {logged:?})"
    );
    Ok(())
}

/// Fatal errors bypass the error_reporting(0) mask so the recycle cause stays visible.
#[test]
fn masked_fatal_still_logs_at_error() -> anyhow::Result<()> {
    let mut srv = error_levels_worker();
    let _ = drain(submit(srv.addr, req("/?step=silent-fatal"))?);
    srv.stop();

    let logged = server_log::records(&srv.log_file());
    assert_eq!(
        php_levels(&logged, "SILENCED-FATAL"),
        vec![tracing::Level::ERROR],
        "a fatal error stays visible even when masked (captured: {logged:?})"
    );
    Ok(())
}

/// A throw that a shutdown function of the unit leaves stays uncaught, as in CLI. The exception handler receives it or the unit fails.
#[test]
fn a_throw_from_a_shutdown_function_is_uncaught() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        step: &'static str,
        mark: &'static str,
        /// The start of the body. display_errors appends fatal text.
        body: &'static str,
        truncated: bool,
        levels: Vec<tracing::Level>,
    }
    let cases = [
        Case {
            name: "no exception handler: an error record",
            step: "shutdown",
            mark: "Uncaught RuntimeException: SHUTDOWN-UNCAUGHT",
            body: "ok",
            truncated: true,
            levels: vec![tracing::Level::ERROR],
        },
        // Run last because the exception handler stays active for subsequent units in the app instance.
        Case {
            name: "the exception handler takes it: no record",
            step: "shutdown-handled",
            mark: "SHUTDOWN-HANDLED",
            body: "ok handled SHUTDOWN-HANDLED",
            truncated: false,
            levels: vec![],
        },
    ];
    let mut srv = error_levels_worker();
    let mut bodies = Vec::new();
    for case in &cases {
        let resp = drain_resp(submit(srv.addr, req(&format!("/?step={}", case.step)))?);
        let body = resp.body_string();
        assert_eq!(resp.status(), 200, "{}: status (body {body:?})", case.name);
        assert_eq!(resp.truncated, case.truncated, "{}: truncated", case.name);
        bodies.push(body);
    }
    srv.stop();

    let logged = server_log::records(&srv.log_file());
    for (case, body) in cases.iter().zip(bodies) {
        assert!(
            body.starts_with(case.body),
            "{}: want {:?} first, got {body:?}",
            case.name,
            case.body
        );
        assert_eq!(
            php_levels(&logged, case.mark),
            case.levels,
            "{} (captured: {logged:?})",
            case.name
        );
    }
    Ok(())
}

/// Teardown writes the session after the handler returns. A throw there logs a fatal record and fails the unit while the client gets the committed response.
#[test]
fn a_throw_from_the_session_write_is_uncaught() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        /// php.ini lines after the shared file.
        ini: &'static str,
        /// App exception handler configured before the loop: "none" or "log".
        exception_handler: &'static str,
        uncaught: Vec<tracing::Level>,
        /// App record contexts emitted by the exception handler.
        handled: Vec<&'static str>,
        failed: u64,
    }
    let cases = [
        Case {
            name: "a streamed body and no exception handler: a fatal record and a failed unit",
            ini: "output_buffering = 0",
            exception_handler: "none",
            uncaught: vec![tracing::Level::ERROR],
            handled: vec![],
            failed: 1,
        },
        Case {
            name: "a buffered body and no exception handler: a fatal record and a failed unit",
            ini: "output_buffering = 4096",
            exception_handler: "none",
            uncaught: vec![tracing::Level::ERROR],
            handled: vec![],
            failed: 1,
        },
        Case {
            name: "an exception handler set before the loop does not run",
            ini: "output_buffering = 4096",
            exception_handler: "log",
            uncaught: vec![tracing::Level::ERROR],
            handled: vec![],
            failed: 1,
        },
    ];
    let shared = std::fs::read_to_string(fixture("ini/shared/php.ini"))?;
    for case in &cases {
        let mut srv = Spawn::http(
            Mode::Worker,
            fixture("basic_tests/session-write-throw-worker.php"),
        )
        .php_ini(&format!("{shared}\ndisplay_errors = Off\n{}\n", case.ini))
        .env("APP_EXCEPTION_HANDLER", case.exception_handler)
        .json_log()
        .spawn();
        let resp = drain_resp(submit(srv.addr, req("/"))?);
        wait_handled(&srv, "http", 1, case.failed);
        srv.stop();

        let body = resp.body_string();
        assert_eq!(resp.status(), 200, "{}: status (body {body:?})", case.name);
        assert_eq!(body, "session_status=1", "{}: body", case.name);
        assert!(resp.ended && !resp.truncated, "{}: truncated", case.name);
        let logged = server_log::records(&srv.log_file());
        assert_eq!(
            php_levels(&logged, "Uncaught RuntimeException: session write failed"),
            case.uncaught,
            "{} (captured: {logged:?})",
            case.name
        );
        assert_eq!(
            server_log::app_contexts(&srv.log_file(), "handled"),
            case.handled,
            "{}",
            case.name
        );
    }
    Ok(())
}

/// log_errors sends an unmasked deprecation through the SAPI log callback, which reports debug.
#[test]
fn logged_deprecation_stays_at_debug() -> anyhow::Result<()> {
    let mut srv = error_levels_worker();
    let status = drain(submit(srv.addr, req("/?step=logged"))?).status;
    srv.stop();

    assert_eq!(status, 200);
    let logged = server_log::records(&srv.log_file());
    assert_eq!(
        php_levels(&logged, "LOGGED-DEPRECATION"),
        vec![tracing::Level::DEBUG],
        "the log callback reports a deprecation at debug (captured: {logged:?})"
    );
    Ok(())
}

#[test]
fn sapi_ini_entries_applied() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("basic_tests/ini.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(status, 200);
    assert!(
        body.contains("met=0"),
        "ini_entries must apply: max_execution_time=0 (got: {body:?})"
    );
    Ok(())
}

#[test]
fn status_code_does_not_leak_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("basic_tests/status-worker.php")).spawn();
    let s1 = drain(submit(srv.addr, req("/?code=404"))?).status;
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(s1, 404, "explicit http_response_code(404)");
    assert_eq!(
        s2, 200,
        "default status must be 200, not the leaked 404 (body: {b2:?})"
    );
    Ok(())
}

#[test]
fn status_code_does_not_leak_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("basic_tests/status.php")).spawn();
    let s1 = drain(submit(srv.addr, req("/?code=404"))?).status;
    let s2 = drain(submit(srv.addr, req("/"))?).status;

    assert_eq!(s1, 404);
    assert_eq!(
        s2, 200,
        "classic mode reuses SG on the thread; 404 must not leak"
    );
    Ok(())
}

#[test]
fn worker_finish_request_header_only() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("basic_tests/finish-request-headers-worker.php"),
    )
    .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 302);
    assert!(body.is_empty());
    Ok(())
}

#[test]
fn teardown_bailout_does_not_leave_gc_protected() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("basic_tests/gc-protect-worker.php")).spawn();
    let b1 = drain(submit(srv.addr, req("/?seed=1"))?).body;
    assert!(
        b1.contains("seeded"),
        "req1 seeds and bails in teardown (got {b1:?})"
    );
    let b2 = drain(submit(srv.addr, req("/?probe=1"))?).body;
    assert!(
        b2.contains("unprotected"),
        "worker recovers from a teardown bailout with GC unprotected (got {b2:?})"
    );
    Ok(())
}

#[test]
fn error_get_last_cleared_between_worker_requests() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("basic_tests/last-error-worker.php")).spawn();
    let b1 = drain(submit(srv.addr, req("/?step=warn"))?).body;
    assert!(b1.contains("warned"), "req1 warns (got {b1:?})");
    let b2 = drain(submit(srv.addr, req("/"))?).body;
    assert_eq!(
        b2, "clean",
        "error_get_last() must reset between units (got {b2:?})"
    );
    Ok(())
}

#[test]
fn first_call_teardown_bailout_recycles_instead_of_serving_on_corrupt_state() -> anyhow::Result<()>
{
    // The fixture keeps its cycle counter and sentinel in sys_get_temp_dir().
    let tmp = scratch_dir();
    let tmp_str = tmp.to_str().expect("utf-8 scratch dir");
    let srv = Spawn::http(Mode::Worker, fixture("basic_tests/h2-boot-bail-worker.php"))
        .env("TMP", tmp_str)
        .env("TEMP", tmp_str)
        .env("TMPDIR", tmp_str)
        .spawn();
    let body = drain(submit(srv.addr, req("/"))?).body;
    assert_eq!(
        body, "2",
        "first-call teardown bailout must recycle and re-bootstrap (got {body:?})"
    );
    wait_serving(&srv, "http", 1);
    wait_handled(&srv, "http", 1, 0);
    wait_restarts(&srv, "http", 1);
    Ok(())
}

#[test]
fn filter_raw_input_does_not_accumulate() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("basic_tests/filter-leak-worker.php")).spawn();
    let mem = |b: String| -> i64 {
        b.trim()
            .strip_prefix("mem=")
            .and_then(|s| s.parse().ok())
            .expect("mem= output")
    };
    let first = drain(submit(srv.addr, req("/?x=warmup"))?).body;
    if first.trim() == "skip" {
        return Ok(());
    }
    for i in 0..5 {
        let _ = drain(submit(srv.addr, req(&format!("/?x=w{i}")))?);
    }
    let m1 = mem(drain(submit(srv.addr, req("/?x=base"))?).body);
    for i in 0..200 {
        let _ = drain(submit(srv.addr, req(&format!("/?x=v{i}")))?);
    }
    let m2 = mem(drain(submit(srv.addr, req("/?x=end"))?).body);
    let leaked = m2 - m1;
    assert!(
        leaked < 32 * 1024,
        "raw input copies must not accumulate across units; {leaked} bytes grown"
    );
    Ok(())
}

#[test]
fn finish_request_rejects_output_from_failed_handlers() -> anyhow::Result<()> {
    struct Case {
        failure: &'static str,
        status: u16,
        body: &'static str,
        truncated: bool,
        next: &'static str,
    }
    let cases = [
        Case {
            failure: "fatal",
            status: 500,
            body: "",
            truncated: false,
            next: "ok counter=1",
        },
        Case {
            failure: "throw",
            status: 500,
            body: "",
            truncated: false,
            next: "ok counter=1",
        },
        Case {
            failure: "exit",
            status: 500,
            body: "",
            truncated: false,
            next: "ok counter=1",
        },
        Case {
            failure: "implicit",
            status: 500,
            body: "",
            truncated: false,
            next: "ok counter=3",
        },
        Case {
            failure: "stream",
            status: 200,
            body: "part",
            truncated: true,
            next: "ok counter=1",
        },
        Case {
            failure: "flushed",
            status: 200,
            body: "part",
            truncated: true,
            next: "ok counter=1",
        },
        Case {
            failure: "flushed-implicit",
            status: 200,
            body: "part",
            truncated: true,
            next: "ok counter=3",
        },
    ];
    for case in cases {
        let mut srv = Spawn::http(
            Mode::Worker,
            fixture("basic_tests/finish-request-bailout-worker.php"),
        )
        .json_log()
        .spawn();
        let baseline = drain(submit(srv.addr, req("/"))?);
        assert_eq!(baseline.status, 200, "{}", case.failure);
        assert_eq!(baseline.body, "ok counter=1", "{}", case.failure);
        let response = drain_resp(submit(srv.addr, req(&format!("/?boom={}", case.failure)))?);
        assert_eq!(response.status(), case.status, "{}", case.failure);
        assert_eq!(response.body_string(), case.body, "{}", case.failure);
        assert_eq!(response.truncated, case.truncated, "{}", case.failure);
        let next = drain(submit(srv.addr, req("/"))?);
        assert_eq!(next.status, 200, "{}", case.failure);
        assert_eq!(next.body, case.next, "{}", case.failure);
        wait_handled(&srv, "http", 3, 1);
        srv.stop();
        assert!(
            server_log::app_contexts(&srv.log_file(), "resumed-after-fatal").is_empty(),
            "{}",
            case.failure
        );
    }
    Ok(())
}

/// Classic mode keeps the early flush. Output before the finish ships, output after drops, and the entrypoint runs on.
#[test]
fn classic_finish_request() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Classic, fixture("shared/finish-request-classic.php"))
        .json_log()
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    // The Ctrl+Break stop waits for the entrypoint to finish after the early flush.
    srv.stop();

    assert_eq!(status, 200);
    assert!(
        body.contains("BEFORE") && !body.contains("AFTER"),
        "post-finish output must not reach the client (got: {body:?})"
    );
    let ran = server_log::app_contexts(&srv.log_file(), "post-finish-ran").len();
    assert_eq!(ran, 1, "the script must keep running after the early flush");
    Ok(())
}
