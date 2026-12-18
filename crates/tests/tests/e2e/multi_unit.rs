use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use http::Method;
use rapira_config::Mode;
use serde_json::Value;
use tests::grpc::{
    Conn as GrpcConn, ECHO_PATH, Fields, WATCH_PATH, Wire, echo, envelope, envelopes,
};
use tests::wire::submit;
use tests::{StatusBody, drain, drain_resp_deadline, fixture, req, server_log};

use crate::harness::{
    Conn, EXIT_OK, Head, Spawn, assert_exit_code, diagnostics, fixture_path, http_get, listen,
    send_ctrl_break, spooled_files, stop, wait_handled, wait_log_contains, wait_metrics,
    wait_queued, wait_restarts, wait_serving,
};

const WAIT: Duration = Duration::from_secs(15);
const GRPC: Fields = &[("content-type", "application/grpc"), ("te", "trailers")];

fn timeout_ini() -> String {
    std::fs::read_to_string(fixture("ini/timeout_tests/timeout.php.ini"))
        .expect("read timeout.php.ini")
}

/// Concurrent HTTP units interleave inside PHP Fibers, report peak `activeCount()`, and stop cleanly.
#[test]
fn concurrent_http_fibers_interleave_and_drain_on_shutdown() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture_path("multi_unit/http-fibers.php"))
        .json_log()
        .spawn();

    let ids = ["a", "b", "c", "d"];
    let rxs: Vec<_> = ids
        .iter()
        .map(|id| submit(srv.addr, req(&format!("/?id={id}&batch=4"))))
        .collect::<Result<_, _>>()?;
    for (id, rx) in ids.iter().zip(rxs) {
        let StatusBody { status, body } = drain(rx);
        assert_eq!(status, 200);
        assert_eq!(body, format!("id={id}:p1:peak=4:p2"));
    }

    let after = drain(submit(srv.addr, req("/?id=z&batch=1"))?);
    assert_eq!(
        after,
        StatusBody {
            status: 200,
            body: "id=z:p1:peak=1:p2".to_owned()
        }
    );
    srv.stop();
    Ok(())
}

/// Concurrent gRPC unary calls interleave in PHP Fibers, and passing an already-running Fiber generator to a second streaming call throws `\Error` without sending stale messages.
#[tokio::test]
async fn concurrent_grpc_fibers_and_running_generator_guard() -> anyhow::Result<()> {
    let srv = Spawn::grpc(fixture_path("multi_unit/grpc-fibers.php"))
        .json_log()
        .spawn();
    let addr = listen(&srv);

    // 3 concurrent unary calls interleaved in Fibers.
    let unary_ids = ["u1", "u2", "u3"];
    let tasks: Vec<_> = unary_ids
        .iter()
        .map(|&id| {
            let payload = format!("batch:3:{id}").into_bytes();
            tokio::spawn(async move {
                let mut conn = GrpcConn::open(&addr, Wire::H2).await?;
                let resp = conn.grpc(ECHO_PATH, &[], &envelope(&payload)).await?;
                Ok::<_, anyhow::Error>((id, resp))
            })
        })
        .collect();
    for task in tasks {
        let (id, resp) = tokio::time::timeout(WAIT, task).await???;
        assert_eq!(resp.grpc_status(), Some("0"));
        assert_eq!(
            resp.headers.get("x-id").and_then(|v| v.to_str().ok()),
            Some(id)
        );
        assert_eq!(&resp.body[5..], format!("{id}:active=3").as_bytes());
    }

    // Running generator guard for both a direct generator and a `yield from` chain.
    struct Case {
        name: &'static str,
        cmd: &'static str,
        want_msgs: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "direct generator suspended inside Fiber",
            cmd: "stream-guard",
            want_msgs: &["first", "second"],
        },
        Case {
            name: "yield from chain suspended inside Fiber",
            cmd: "yf-guard",
            want_msgs: &["inner", "tail"],
        },
    ];
    for case in cases {
        let cmd = case.cmd;
        let first = tokio::spawn(async move {
            let mut conn = GrpcConn::open(&addr, Wire::H2).await?;
            conn.send(Method::POST, WATCH_PATH, GRPC, &envelope(&echo(cmd)))
                .await
        });
        // Wait until the first streaming Fiber suspended inside its generator before sending the second call.
        let log_file = srv.log_file();
        let ready_tag = format!("guard-ready-{cmd}");
        tokio::task::spawn_blocking(move || server_log::wait_app_record(&log_file, &ready_tag))
            .await?;
        let second = tokio::spawn(async move {
            let mut conn = GrpcConn::open(&addr, Wire::H2).await?;
            conn.send(Method::POST, WATCH_PATH, GRPC, &envelope(&echo("second")))
                .await
        });

        let (r1, r2) = tokio::time::timeout(WAIT, async {
            let r1 = first.await??;
            let r2 = second.await??;
            Ok::<_, anyhow::Error>((r1, r2))
        })
        .await??;

        assert_eq!(r1.grpc_status(), Some("0"), "{}", case.name);
        let msgs1: Vec<Vec<u8>> = envelopes(&r1.body)
            .into_iter()
            .map(|e| e.message.to_vec())
            .collect();
        let want1: Vec<Vec<u8>> = case.want_msgs.iter().map(|s| echo(s)).collect();
        assert_eq!(msgs1, want1, "{}", case.name);

        // Client 2 must fail with FailedPrecondition (code 9) and zero body messages (no stale message leak).
        assert_eq!(r2.grpc_status(), Some("9"), "{}", case.name);
        assert!(
            r2.grpc_message()
                .is_some_and(|m| m.contains("Cannot resume an already running generator")),
            "{}: got {:?}",
            case.name,
            r2.grpc_message()
        );
        assert!(
            r2.body.is_empty(),
            "{}: second stream must receive zero messages, got {} bytes",
            case.name,
            r2.body.len()
        );
    }

    let _srv = stop(srv).await;
    Ok(())
}

/// A cancelled exchange holds a slot until PHP releases it. A completed exchange frees its slot at once.
#[test]
fn capacity_cap_128_enforces_backpressure_and_control_plane() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Dispatcher, fixture_path("multi_unit/cap128.php"))
        .json_log()
        .spawn();

    // Keep the first exchange in PHP after the client leaves.
    let mut first = Conn::open(srv.addr, WAIT)?;
    first.send(b"GET /?phase=fill HTTP/1.1\r\nHost: e2e\r\n\r\n")?;
    assert_eq!(first.read_head(WAIT)?.status, 200);
    first.read_body_until(b"started", WAIT)?;
    let rxs: Vec<_> = (1..130)
        .map(|i| submit(srv.addr, req(&format!("/?phase=fill&i={i}"))))
        .collect::<Result<_, _>>()?;
    server_log::wait_app_record(&srv.log_file(), "cancel-first");
    wait_queued(&srv, "http", 2);
    first.leave();

    let mut probe: Option<Value> = None;
    let mut ok_count = 0usize;
    for rx in rxs {
        let StatusBody { status, body } = drain(rx);
        assert_eq!(status, 200, "unexpected body: {body:?}");
        if body.starts_with('{') {
            probe = Some(serde_json::from_str(&body)?);
        } else if body == "ok" {
            ok_count += 1;
        } else {
            panic!("unexpected response body: {body:?}");
        }
    }
    let probe = probe.expect("probe response");
    assert_eq!(probe["activeAtCap"], 128);
    assert_eq!(probe["activeAfterCancel"], 127);
    assert_eq!(probe["tryAtCap"], "null");
    assert_eq!(probe["zeroAtCap"], "timeout");
    assert!(
        probe["waitAtCap"]
            .as_str()
            .is_some_and(|s| s.starts_with("error:") && s.contains("128")),
        "waitAtCap={probe:?}"
    );
    assert!(
        probe["foreverAtCap"]
            .as_str()
            .is_some_and(|s| s.starts_with("error:") && s.contains("128")),
        "foreverAtCap={probe:?}"
    );
    assert_eq!(probe["activeWithExtra"], 128);
    assert_eq!(probe["activeAfterFinish"], 127);
    assert_eq!(probe["activeWithLast"], 128);
    assert_eq!(ok_count, 128);

    // A stop must deliver ClosedException even when the worker holds all 128 slots.
    let close_rxs: Vec<_> = (0..128)
        .map(|i| submit(srv.addr, req(&format!("/?phase=close-at-128&i={i}"))))
        .collect::<Result<_, _>>()?;
    server_log::wait_app_record(&srv.log_file(), "at-128");
    // The intake closes after every HTTP connection ends. PHP still holds all 128 exchanges.
    drop(close_rxs);
    srv.stop();
    let closed = server_log::app_contexts(&srv.log_file(), "closed-at-128");
    assert_eq!(closed.len(), 1);
    assert_eq!(serde_json::from_str::<Value>(&closed[0])?["held"], 128);
    Ok(())
}

/// `max_requests` counts units on dispatch so a multi-unit worker never pulls past its effective quota and recycles cleanly after draining held units.
#[test]
fn max_requests_with_concurrent_units_respects_quota_and_recycles() -> anyhow::Result<()> {
    // effective_quota(2) is 3 (2 + 1 + hash % 1).
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/max-requests.php"),
    )
    .http_pool("max_requests = 2")
    .json_log()
    .spawn();

    let r1 = submit(srv.addr, req("/?i=1"))?;
    let r2 = submit(srv.addr, req("/?i=2"))?;
    let r3 = submit(srv.addr, req("/?i=3"))?;
    // Wait until all 3 quota units are held before queuing request #4 so #4 cannot race #1..#3.
    server_log::wait_app_record(&srv.log_file(), "held-3");
    let r4 = submit(srv.addr, req("/?single=1"))?;

    let b1 = drain(r1);
    let b2 = drain(r2);
    let b3 = drain(r3);
    let b4 = drain(r4);
    assert_eq!(b1.status, 200);
    assert_eq!(b2.status, 200);
    assert_eq!(b3.status, 200);
    assert_eq!(b4.status, 200);

    let boot1 = b1
        .body
        .strip_prefix("boot=")
        .and_then(|s| s.strip_suffix(":count=3"))
        .unwrap_or_else(|| panic!("unexpected b1: {:?}", b1.body));
    assert_eq!(b2.body, b1.body);
    assert_eq!(b3.body, b1.body);

    let boot2 = b4
        .body
        .strip_prefix("boot=")
        .and_then(|s| s.strip_suffix(":single"))
        .unwrap_or_else(|| panic!("unexpected b4: {:?}", b4.body));
    assert_ne!(boot1, boot2, "request #4 must run in a recycled cycle");

    wait_serving(&srv, "http", 1);
    wait_handled(&srv, "http", 4, 0);
    wait_restarts(&srv, "http", 1);
    Ok(())
}

/// A cancelled upload stays readable until PHP drops the exchange, even when the next pull ends the loop.
#[test]
fn cancelled_multipart_unit_keeps_spool_until_drop_and_counts_once() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/cancelled-multipart.php"),
    )
    .http_extra("[http.uploads]\ndir = \"uploads\"")
    .toml("[log]\nlevel = \"debug\"\nformat = \"json\"")
    .no_rust_log()
    .spawn();
    wait_serving(&srv, "http", 1);

    let body = "--B\r\ncontent-disposition: form-data; name=\"f\"; filename=\"a.bin\"\r\n\r\nPAYLOAD_ONE\r\n--B--\r\n";
    let raw_req = format!(
        "POST /upload HTTP/1.1\r\nHost: e2e\r\nContent-Type: multipart/form-data; boundary=B\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let cancel_upload = || -> anyhow::Result<()> {
        let mut client = Conn::open(srv.addr, WAIT)?;
        client.send(raw_req.as_bytes())?;
        let Head { status, .. } = client.read_head(WAIT)?;
        assert_eq!(status, 200);
        client.read_body_until(b"started\n", WAIT)?;
        client.leave();
        Ok(())
    };

    cancel_upload()?;
    let second = http_get(srv.addr, "/second", WAIT)
        .unwrap_or_else(|e| panic!("GET /second: {e}\n{}", diagnostics(&srv)));
    assert_eq!(second.status, 200);
    assert_eq!(
        String::from_utf8_lossy(&second.body),
        "active0=0;before=PAYLOAD_ONE;after=PAYLOAD_ONE;active1=1;exists=no"
    );
    assert!(
        wait_log_contains(&srv, "discarded an unfinalized unit", WAIT),
        "discard log missing\n{}",
        diagnostics(&srv)
    );
    assert_eq!(spooled_files(&srv), Vec::<PathBuf>::new());
    wait_serving(&srv, "http", 1);
    wait_handled(&srv, "http", 2, 1);
    wait_metrics(&srv, "restarts=0", |s| {
        (s.get(r#"rapira_script_restarts_total{pool="http"}"#)
            .copied()
            == Some(0))
        .then_some(())
    });
    cancel_upload()?;
    send_ctrl_break(srv.pid());
    assert!(
        wait_log_contains(&srv, "drained cleanly; accept loop stopped", WAIT),
        "http drain log missing\n{}",
        diagnostics(&srv)
    );
    std::fs::write(srv.dir.join("http/read"), "")?;
    assert_exit_code(srv.wait_exit(WAIT), EXIT_OK, &srv);
    assert_eq!(std::fs::read_dir(srv.dir.join("uploads"))?.count(), 0);
    let after = server_log::app_contexts(&srv.log_file(), "after drain");
    assert_eq!(after.len(), 1, "{}", diagnostics(&srv));
    assert_eq!(
        serde_json::from_str::<Value>(&after[0])?,
        serde_json::json!({"bytes":"PAYLOAD_ONE", "removed":true})
    );
    Ok(())
}

/// Timeout and fatal errors with suspended Fibers fail every unsettled unit with 502 and recycle cleanly.
#[test]
fn timeout_and_fatal_with_suspended_fibers_fail_all_units_and_reclaim_stacks() -> anyhow::Result<()>
{
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/fiber-timeout.php"),
    )
    .php_ini(&timeout_ini())
    .json_log()
    .spawn();

    // Round 1: max_execution_time timeout with 2 suspended Fibers + 1 spinning Fiber.
    let timeout_rxs: Vec<_> = (0..3)
        .map(|i| submit(srv.addr, req(&format!("/?mode=timeout&n=3&i={i}"))))
        .collect::<Result<_, _>>()?;
    let deadline = Instant::now() + WAIT;
    for mut rx in timeout_rxs {
        let resp = drain_resp_deadline(&mut rx, deadline).expect("unit did not fail on timeout");
        assert!(
            resp.status() == 502 && resp.ended,
            "expected 502, got status {}",
            resp.status()
        );
    }
    assert_eq!(
        drain(submit(srv.addr, req("/?mode=ok"))?),
        StatusBody {
            status: 200,
            body: "ok".to_owned()
        }
    );
    assert!(
        server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"))
    );

    // Round 2: 12 consecutive unclean fatal shutdowns each leaving 7 suspended Fibers.
    for round in 0..12 {
        let fatal_rxs: Vec<_> = (0..8)
            .map(|i| submit(srv.addr, req(&format!("/?mode=fatal&n=8&r={round}&i={i}"))))
            .collect::<Result<_, _>>()?;
        let deadline = Instant::now() + WAIT;
        for mut rx in fatal_rxs {
            let resp = drain_resp_deadline(&mut rx, deadline)
                .unwrap_or_else(|| panic!("round {round}: unit did not fail on fatal"));
            assert!(
                resp.status() == 502 && resp.ended,
                "round {round}: expected 502, got {}",
                resp.status()
            );
        }
        assert_eq!(
            drain(submit(srv.addr, req("/?mode=ok"))?),
            StatusBody {
                status: 200,
                body: "ok".to_owned()
            }
        );
    }
    Ok(())
}

/// Polling `tryReceive()` while a unit is active must not reset `max_execution_time`.
#[test]
fn try_receive_polling_does_not_reset_execution_timer() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .php_ini(&timeout_ini())
    .json_log()
    .spawn();

    let mut rx = submit(srv.addr, req("/?mode=poll-spin"))?;
    let resp = drain_resp_deadline(&mut rx, Instant::now() + WAIT)
        .expect("polling worker never timed out");
    assert!(resp.status() == 502 && resp.ended);
    assert_eq!(
        drain(submit(srv.addr, req("/?mode=ok"))?),
        StatusBody {
            status: 200,
            body: "ok".to_owned()
        }
    );
    assert!(
        server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"))
    );
    Ok(())
}

/// Continuously settling concurrent units extend both `max_execution_time` and watchdog progress without recycling.
#[test]
fn continuously_settling_concurrent_units_outlive_timeouts() -> anyhow::Result<()> {
    let ini = format!("{}\nmax_execution_time = 2\n", timeout_ini());
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .http_pool("request_terminate_timeout_secs = 2")
    .php_ini(&ini)
    .json_log()
    .spawn();

    let long_rx = submit(srv.addr, req("/?mode=keepalive&ticks=8"))?;
    for i in 0..8 {
        std::thread::sleep(Duration::from_millis(350));
        let tick = drain(submit(srv.addr, req(&format!("/?mode=tick&i={i}")))?);
        assert_eq!(
            (tick.status, tick.body.as_str()),
            (200, format!("tick-{i}").as_str())
        );
    }
    let long = drain(long_rx);
    assert_eq!((long.status, long.body.as_str()), (200, "long-ok"));
    wait_serving(&srv, "http", 1);
    wait_handled(&srv, "http", 9, 0);
    wait_metrics(&srv, "restarts=0", |s| {
        (s.get(r#"rapira_script_restarts_total{pool="http"}"#)
            .copied()
            == Some(0))
        .then_some(())
    });
    Ok(())
}

/// A larger `set_time_limit()` set by one unit is not shortened back to the pool default when another concurrent unit settles.
#[test]
fn set_time_limit_is_preserved_when_another_unit_settles() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .php_ini(&timeout_ini())
    .json_log()
    .spawn();

    let slow = submit(srv.addr, req("/?mode=set-time-limit"))?;
    server_log::wait_app_record(&srv.log_file(), "limit-set");
    let quick = drain(submit(srv.addr, req("/?mode=quick"))?);
    assert_eq!((quick.status, quick.body.as_str()), (200, "quick-ok"));

    let slow_resp = drain(slow);
    assert_eq!(
        (slow_resp.status, slow_resp.body.as_str()),
        (200, "limit-ok")
    );
    assert!(
        !server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"))
    );
    Ok(())
}

/// Blocking `receive()` while another unit is unsettled is interrupted cleanly by both `max_execution_time` and `request_terminate_timeout_secs`.
#[test]
fn blocking_receive_while_busy_is_interrupted_by_timeout_and_watchdog() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        pool: &'static str,
        ini: String,
    }
    let cases = [
        Case {
            name: "max_execution_time interrupts busy receive()",
            pool: "",
            ini: timeout_ini(),
        },
        Case {
            name: "watchdog interrupts busy receive() without exiting 124",
            pool: "request_terminate_timeout_secs = 1",
            ini: "display_errors = Off\nmax_execution_time = 0\nmax_input_time = -1".to_owned(),
        },
    ];

    for case in cases {
        let srv = Spawn::http(
            Mode::Dispatcher,
            fixture_path("multi_unit/concurrency-timers.php"),
        )
        .http_pool(case.pool)
        .php_ini(&case.ini)
        .json_log()
        .spawn();

        let mut rx = submit(srv.addr, req("/?mode=busy-wait"))?;
        let resp = drain_resp_deadline(&mut rx, Instant::now() + WAIT)
            .unwrap_or_else(|| panic!("{}: busy receive() never interrupted", case.name));
        assert!(
            resp.status() == 502 && resp.ended,
            "{}: expected 502, got {}",
            case.name,
            resp.status()
        );

        let next = drain(submit(srv.addr, req("/?mode=ok"))?);
        assert_eq!(
            (next.status, next.body.as_str()),
            (200, "ok"),
            "{}: worker must recover",
            case.name
        );
        wait_restarts(&srv, "http", 1);
    }
    Ok(())
}

/// Watchdog firing during a parked stream write while another unit is open still recycles the worker even if PHP catches `WorkDiscardedException` and settles the second unit.
#[test]
fn watchdog_during_parked_stream_write_is_not_swallowed_by_sibling_settle() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .http_pool("request_terminate_timeout_secs = 1")
    .php_ini("display_errors = Off\nmax_execution_time = 0\nmax_input_time = -1")
    .json_log()
    .spawn();

    let mut slow_client = TcpStream::connect(srv.addr)?;
    slow_client.set_read_timeout(Some(WAIT))?;
    write!(
        slow_client,
        "GET /?mode=watchdog-stream HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n"
    )?;
    server_log::wait_app_record(&srv.log_file(), "stream-waiting-second");

    // Second unit stays open while the first unit blocks in stream::send().
    let mut second_rx = submit(srv.addr, req("/?mode=sibling"))?;
    let mut first_byte = [0u8; 1];
    slow_client.read_exact(&mut first_byte)?;

    // Do not read further from slow_client so stream::send() stays parked until the 1 s watchdog fires.
    let second_resp = drain_resp_deadline(&mut second_rx, Instant::now() + WAIT)
        .expect("sibling unit never completed or failed");
    assert!(
        second_resp.ended,
        "sibling unit did not end cleanly (status={})",
        second_resp.status()
    );
    drop(slow_client);

    // Worker must have recycled and kept serving (not hung in the catch block's loop or exited 124).
    let next = drain(submit(srv.addr, req("/?mode=ok"))?);
    assert_eq!((next.status, next.body.as_str()), (200, "ok"));
    wait_restarts(&srv, "http", 1);
    Ok(())
}

#[test]
fn busy_receive_stops_with_idle_workers() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .workers(4)
    .toml("[server]\nstop_timeout_secs = 2")
    .php_ini("max_execution_time = 0")
    .json_log()
    .spawn();

    wait_serving(&srv, "http", 4);
    let pending = submit(srv.addr, req("/?mode=busy-drain"))?;
    server_log::wait_app_record(&srv.log_file(), "busy-receive");
    drop(pending);
    srv.stop();

    let log = srv.log_file();
    assert_eq!(server_log::app_contexts(&log, "busy-closed").len(), 1);
    assert!(!std::fs::read_to_string(log)?.contains("stop deadline reached"));
    Ok(())
}

/// Pulls inside `register_shutdown_function()` throw `ClosedException` instead of taking queued work during `php_request_shutdown()`.
#[test]
fn shutdown_function_pull_throws_closed_exception() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .json_log()
    .spawn();

    let r1 = submit(srv.addr, req("/?mode=shutdown-pull"))?;
    let r2 = submit(srv.addr, req("/?mode=ok"))?;

    assert_eq!(
        drain(r1),
        StatusBody {
            status: 200,
            body: "first".to_owned()
        }
    );
    assert_eq!(
        drain(r2),
        StatusBody {
            status: 200,
            body: "ok".to_owned()
        }
    );

    server_log::wait_app_record(&srv.log_file(), "shutdown-pull");
    let contexts = server_log::app_contexts(&srv.log_file(), "shutdown-pull");
    assert_eq!(contexts.len(), 1, "got {contexts:?}");
    assert!(
        contexts[0].contains(r#""try":"closed""#) && contexts[0].contains(r#""zero":"closed""#),
        "expected ClosedException in shutdown function, got {:?}",
        contexts[0]
    );
    Ok(())
}

/// Timed blocking `receive(timeout > 0)` while another unit is unsettled: throws `TimeoutException`, restores the remaining execution budget, and returns an arriving unit.
#[test]
fn busy_blocking_receive_handles_timeout_and_arrival() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("multi_unit/concurrency-timers.php"),
    )
    .php_ini(&timeout_ini())
    .json_log()
    .spawn();

    // Arrival before timeout returns the second unit.
    let first = submit(srv.addr, req("/?mode=busy-timed-hit"))?;
    server_log::wait_app_record(&srv.log_file(), "waiting-second");
    let second = submit(srv.addr, req("/?mode=ok"))?;
    assert_eq!(
        drain(second),
        StatusBody {
            status: 200,
            body: "hit-second".to_owned()
        }
    );
    assert_eq!(
        drain(first),
        StatusBody {
            status: 200,
            body: "hit-first".to_owned()
        }
    );

    // Timeout expiry restores the remaining wall-clock budget so a subsequent spin still times out.
    let mut spin_rx = submit(srv.addr, req("/?mode=busy-timed-timeout&spin=1"))?;
    server_log::wait_app_record(&srv.log_file(), "timed-out");
    let timed_contexts = server_log::app_contexts(&srv.log_file(), "timed-out");
    assert_eq!(timed_contexts.len(), 1, "got {timed_contexts:?}");
    assert!(
        timed_contexts[0].contains(r#""timedOut":true"#),
        "expected TimeoutException before spin, got {:?}",
        timed_contexts[0]
    );
    let spin_resp =
        drain_resp_deadline(&mut spin_rx, Instant::now() + WAIT).expect("spin after timed receive");
    assert!(spin_resp.status() == 502 && spin_resp.ended);
    assert!(
        server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"))
    );
    Ok(())
}
