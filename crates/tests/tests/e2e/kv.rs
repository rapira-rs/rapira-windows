use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rapira_config::Mode;
use serde_json::{Value, json};
use tests::wire::{submit, submit_async};
use tests::{StatusBody, drain, drain_async, fixture, poll, req, server_log};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::harness::{
    Server, Spawn, assert_exit_code, send_ctrl_break, toml_string, wait_log_contains,
};

#[test]
fn rapira_php_does_not_expose_kv_symbols() -> anyhow::Result<()> {
    let out = Spawn::php().arg(fixture("kv/cli.php")).output()?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let symbols: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        symbols,
        json!({"fn": false, "client": false, "storage": false, "err": false})
    );
    Ok(())
}

#[test]
fn get_client_without_kv_config_throws_no_client_error() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("kv/no_client.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "error:rapira");
    Ok(())
}

#[test]
fn memory_kv_contract_and_shared_state_in_dispatcher_mode() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("kv/memory_dispatcher.php"))
        .workers(2)
        .toml(
            "[kv.zeta]\ndriver = \"memory\"\nmemory_limit_mb = 1\nsweep_interval_sec = 0\n\
             [kv.alpha]\ndriver = \"memory\"\nmemory_limit_mb = 4\nsweep_interval_sec = 0\n",
        )
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/contract"))?);
    assert_eq!(status, 200, "body: {body:?}");
    let json: Value = serde_json::from_str(&body)?;
    assert_eq!(json["same_client"], true);
    assert_eq!(json["same_storage"], true);
    assert_eq!(json["names"], json!(["zeta", "alpha"]));
    assert_eq!(json["zeta_name"], "zeta");
    assert_eq!(json["alpha_name"], "alpha");
    assert_eq!(json["no_storage"], "ok");
    assert_eq!(json["absent_get"], Value::Null);
    assert_eq!(json["absent_has"], false);
    assert_eq!(json["inline_complete"], true);
    assert_eq!(json["set_ret"], Value::Null);
    assert_eq!(json["set_repeat"], Value::Null);
    assert_eq!(json["empty_get"], "");
    assert_eq!(json["empty_has"], true);
    assert_eq!(json["bin_roundtrip"], true);
    assert_eq!(json["many_keys"], json!(["-", "second", 42, "first"]));
    assert_eq!(json["many_key_42_is_int"], true);
    assert_eq!(json["many_vals"], json!(["dash", "2", "answer", "1"]));
    assert_eq!(json["empty_get_many"], json!([]));
    assert_eq!(json["empty_set_many"], Value::Null);
    assert_eq!(json["empty_del_many"], Value::Null);
    assert_eq!(json["after_del"], json!([false, false, true]));
    assert_eq!(json["set_ttl_missing"], false);
    assert_eq!(json["set_ttl_clear"], true);
    assert_eq!(json["set_ttl_short"], true);
    assert_eq!(json["expired_get"], Value::Null);
    assert_eq!(json["expired_has"], false);
    assert_eq!(json["expired_set_ttl"], false);
    assert_eq!(json["expired_set_ttl_absent"], Value::Null);
    assert_eq!(json["after_clear_zeta"], Value::Null);
    assert_eq!(json["after_clear_alpha"], "alive");
    assert_eq!(json["clone_blocked"], 3);

    for (label, val) in json["value_errors"].as_object().unwrap() {
        assert_eq!(val, "ValueError", "expected ValueError for {label}");
    }
    for (label, val) in json["type_errors"].as_object().unwrap() {
        assert_eq!(val, "TypeError", "expected TypeError for {label}");
    }

    assert_shared_storage(&srv)
}

#[test]
fn memory_kv_shares_state_between_workers() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("kv/memory_worker.php"))
        .workers(2)
        .toml("[kv.cache]\ndriver = \"memory\"\nmemory_limit_mb = 4\nsweep_interval_sec = 0\n")
        .spawn();
    assert_shared_storage(&srv)
}

fn assert_shared_storage(srv: &Server) -> anyhow::Result<()> {
    // Keep the writer busy so a different interpreter must read the key.
    let writer = submit(srv.addr, req("/write-hold"))?;
    assert!(wait_log_contains(
        srv,
        "kv-write-ready",
        Duration::from_secs(5)
    ));
    let read = drain(submit(srv.addr, req("/read"))?);
    std::fs::write(srv.dir.join("http/release"), [])?;
    let written = drain(writer);
    assert_eq!(written.status, 200, "body: {:?}", written.body);
    assert_eq!(read.status, 200, "body: {:?}", read.body);
    let response: Value = serde_json::from_str(&read.body)?;
    assert_ne!(response["worker"].as_str().unwrap(), written.body);
    assert_eq!(response["val"], format!("from:{}", written.body));
    Ok(())
}

// The Redis peer controls reply timing and failures. The tests use the real Redis driver.
async fn redis_peer() -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(reply_to_redis_commands(stream));
        }
    });
    Ok(addr)
}

async fn read_command(reader: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
    let mut line = String::new();
    reader.read_line(&mut line).await.ok()?;
    let count: usize = line.trim().strip_prefix('*')?.parse().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await.ok()?;
        let len: usize = line.trim().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0u8; len + 2];
        reader.read_exact(&mut buf).await.ok()?;
        buf.truncate(len);
        args.push(String::from_utf8(buf).ok()?);
    }
    Some(args)
}

async fn reply_to_redis_commands(stream: TcpStream) {
    let mut reader = BufReader::new(stream);
    while let Some(args) = read_command(&mut reader).await {
        let reply: &[u8] = match args.first().map(String::as_str) {
            Some("PING") => b"+PONG\r\n",
            Some("GET") => match args.get(1).map(String::as_str) {
                Some("delayed") => {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    b"$80\r\n01234567890123456789012345678901234567890123456789012345678901234567890123456789\r\n"
                }
                Some("slow-err") => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    b"-ERR simulated backend failure\r\n"
                }
                Some("hang" | "drain-hang") => continue,
                Some("unawaited-fail") => b"-ERR unawaited boom\r\n",
                _ => b"$-1\r\n",
            },
            _ => b"+OK\r\n",
        };
        if reader.get_mut().write_all(reply).await.is_err() {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn pending_future_timeout_error_identity_and_unawaited_logging() -> anyhow::Result<()> {
    let addr = redis_peer().await?;
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\ntimeout_ms = 500\n"
        ))
        .spawn();

    let slow = drain_async(submit_async(srv.addr, req("/slow-error")).await?).await;
    assert_eq!(slow.status, 200, "body: {:?}", slow.body);
    let json: Value = serde_json::from_str(&slow.body)?;
    assert_eq!(json["not_complete_initially"], true);
    assert_eq!(json["await_zero_timed_out"], true);
    assert_eq!(json["fiber_completed"], true);
    assert_eq!(json["complete_after_await"], true);
    assert_eq!(json["backend_failure"], true);
    assert_eq!(json["same_exception_instance"], true);

    let unawaited = drain_async(submit_async(srv.addr, req("/unawaited-error")).await?).await;
    assert_eq!(unawaited.status, 200);
    assert_eq!(unawaited.body, "dropped");

    let found = poll(Duration::from_secs(3), || {
        server_log::records(&srv.log_file())
            .into_iter()
            .any(|r| {
                r.message.contains("unawaited future failed")
                    && r.message.contains("unawaited boom")
            })
            .then_some(())
    });
    assert!(found.is_some(), "expected unawaited failure in host log");

    let timeout = drain_async(submit_async(srv.addr, req("/backend-timeout")).await?).await;
    assert_eq!(timeout.status, 200, "body: {:?}", timeout.body);
    assert_eq!(timeout.body, "wait-timeout,storage-timeout:yes");

    srv.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn pending_future_keeps_the_result_after_a_wait_timeout() -> anyhow::Result<()> {
    let addr = redis_peer().await?;
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\n"
        ))
        .spawn();
    let reply = drain_async(submit_async(srv.addr, req("/success")).await?).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, "0123456789".repeat(16));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn pending_future_preserves_php_execution_deadlines() -> anyhow::Result<()> {
    let addr = redis_peer().await?;
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .php_ini(&std::fs::read_to_string(fixture(
            "ini/timeout_tests/timeout.php.ini",
        ))?)
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\n"
        ))
        .spawn();
    let renewed = drain_async(submit_async(srv.addr, req("/renew")).await?).await;
    assert_eq!(renewed.body, "0123456789".repeat(8));
    let expired = drain_async(submit_async(srv.addr, req("/expire")).await?).await;
    assert!(
        expired.body.contains("Maximum execution time"),
        "{expired:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn watchdog_interrupts_a_pending_future_and_the_next_request_succeeds() -> anyhow::Result<()>
{
    let addr = redis_peer().await?;
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .http_pool("request_terminate_timeout_secs = 1")
        .php_ini("display_errors = Off\nmax_execution_time = 0\nmax_input_time = -1")
        .toml(&format!(
            "[server]\nstop_timeout_secs = 2\n\
             [kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\ntimeout_ms = 10000\n"
        ))
        .spawn();
    let response = submit_async(srv.addr, req("/watchdog")).await?;
    let interrupted = tokio::time::timeout(Duration::from_secs(6), drain_async(response)).await?;
    assert_eq!(interrupted.status, 500, "{interrupted:?}");
    let next = drain_async(submit_async(srv.addr, req("/")).await?).await;
    assert_eq!(next.status, 200);
    assert_eq!(next.body, "ok");
    Ok(())
}

#[test]
fn redis_startup_fails_within_connect_timeout_ms() -> anyhow::Result<()> {
    // TCP connects, but the peer never answers the Redis handshake.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let start = Instant::now();
    let exited = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\nconnect_timeout_ms = 300\ntimeout_ms = 10000\n"
        ))
        .boot_failure();
    let elapsed = start.elapsed();
    assert_eq!(exited.status.code(), Some(1), "{}", exited.log);
    assert!(
        elapsed < Duration::from_secs(5),
        "startup took {elapsed:?} despite connect_timeout_ms = 300\n{}",
        exited.log
    );
    assert!(
        exited.log.contains("connecting Redis KV storage \"mock\"")
            && exited.log.contains("timed out"),
        "unexpected startup log:\n{}",
        exited.log
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn redis_startup_rejects_an_unauthenticated_connection() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut reader = BufReader::new(stream);
            while read_command(&mut reader).await.is_some() {
                if reader
                    .get_mut()
                    .write_all(b"-NOAUTH Authentication required.\r\n")
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\n"
        ))
        .start_server();
    let status = srv.wait_exit(Duration::from_secs(5));
    assert_exit_code(status, 1, &srv);
    let log = std::fs::read_to_string(srv.log_file())?;
    assert!(log.contains("NOAUTH"), "{log}");
    Ok(())
}

#[tokio::test]
async fn ctrl_break_cancels_a_stalled_redis_startup() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[server]\nstop_timeout_secs = 2\n\
             [kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\nconnect_timeout_ms = 30000\n"
        ))
        .start_server();
    let (_stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await??;
    send_ctrl_break(srv.pid());
    let status = srv.wait_exit(Duration::from_secs(5));
    assert_exit_code(status, 0, &srv);
    Ok(())
}

async fn stop_with_pending_future(budget: u64) -> anyhow::Result<Server> {
    let addr = redis_peer().await?;
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[server]\nstop_timeout_secs = {budget}\n\
             [kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\ntimeout_ms = 10000\n"
        ))
        .spawn();
    let res = drain_async(submit_async(srv.addr, req("/unawaited-hang")).await?).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body, "spawned");
    send_ctrl_break(srv.pid());
    Ok(srv)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn shutdown_warns_if_a_future_is_pending_at_the_deadline() -> anyhow::Result<()> {
    let mut srv = stop_with_pending_future(2).await?;
    let status = srv.wait_exit(Duration::from_secs(6));
    assert_exit_code(status, 0, &srv);
    assert!(server_log::records(&srv.log_file()).iter().any(|r| {
        r.level == tracing::Level::WARN
            && r.message
                .contains("stop deadline reached with unfinished background futures")
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn second_ctrl_break_forces_exit_while_a_future_is_pending() -> anyhow::Result<()> {
    let mut srv = stop_with_pending_future(30).await?;
    assert!(wait_log_contains(
        &srv,
        "drained cleanly; accept loop stopped",
        Duration::from_secs(5)
    ));
    send_ctrl_break(srv.pid());
    let status = srv.wait_exit(Duration::from_secs(5));
    assert_exit_code(status, 130, &srv);
    Ok(())
}

#[test]
fn redis_kv_end_to_end_when_configured() -> anyhow::Result<()> {
    let Ok(base_url) = std::env::var("RAPIRA_TEST_REDIS_URL") else {
        return Ok(());
    };
    let base_url = toml_string(&base_url);
    // The raw storage clears all of DB 2. Require a separate opt-in.
    let allow_flushdb = std::env::var("RAPIRA_TEST_REDIS_ALLOW_FLUSHDB").as_deref() == Ok("1");
    let pid = std::process::id();
    let mut toml = format!(
        "[kv.s1]\ndriver = \"redis\"\nurl = {base_url}\ndb = 1\nprefix = \"rapira_test_{pid}_s1:\"\ntimeout_ms = 2000\n\
         [kv.s2]\ndriver = \"redis\"\nurl = {base_url}\ndb = 1\nprefix = \"rapira_test_{pid}_s2:\"\ntimeout_ms = 2000\n"
    );
    if allow_flushdb {
        toml.push_str(&format!(
            "[kv.raw]\ndriver = \"redis\"\nurl = {base_url}\ndb = 2\ntimeout_ms = 2000\n"
        ));
    }

    let srv = Spawn::http(Mode::Worker, fixture("kv/redis_full.php"))
        .toml(&toml)
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "body: {body:?}");
    let json: Value = serde_json::from_str(&body)?;
    let want_names = if allow_flushdb {
        json!(["s1", "s2", "raw"])
    } else {
        json!(["s1", "s2"])
    };
    assert_eq!(json["names"], want_names);
    assert_eq!(json["overlap"], json!(["v1", "v2", "", Value::Null]));
    assert_eq!(json["has"], json!([true, false]));
    assert_eq!(json["many_keys"], json!(["-", "b", 42, "a"]));
    assert_eq!(json["many_42_int"], true);
    assert_eq!(json["many_vals"], json!(["dash", "B", "forty-two", "A"]));
    assert_eq!(json["ttl_set_many"], "x");
    assert_eq!(json["ttl_expired"], Value::Null);
    assert_eq!(json["set_ttl_null_on_persistent"], true);
    assert_eq!(json["set_ttl_absent"], false);
    assert_eq!(json["set_ttl_null_on_volatile"], true);
    assert_eq!(json["volatile_survived"], "v");
    assert_eq!(json["after_del"], json!([false, false, true]));
    assert_eq!(json["s1_cleared"], Value::Null);
    assert_eq!(json["s2_preserved"], "v2");
    if allow_flushdb {
        assert_eq!(json["raw_cleared"], Value::Null);
    }
    Ok(())
}
