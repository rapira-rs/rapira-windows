use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rapira_config::Mode;
use serde_json::{Value, json};
use tests::wire::{submit, submit_async};
use tests::{StatusBody, drain, drain_async, fixture, poll, req, server_log};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};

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
    assert_eq!(
        json["many_keys"],
        json!(["-", "second", 42, i64::MIN, "first"])
    );
    assert_eq!(
        json["many_vals"],
        json!(["dash", "2", "answer", "min", "1"])
    );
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
    let signature = json!({
        "count": 1, "name": "timeout", "type": "?int", "optional": false, "return": "static"
    });
    assert_eq!(json["signature"]["interface"], signature);
    assert_eq!(json["signature"]["implementation"], signature);
    assert_eq!(
        json["wt_immutability"],
        json!({
            "timed_differs": true,
            "base_unchanged": true,
            "timed_name": "alpha",
            "chained_name": "alpha",
            "min_name": "alpha",
            "reset_differs_timed": true,
            "reset_differs_base": true,
            "reset_name": "alpha",
            "max_differs": true,
        })
    );
    assert_eq!(
        json["wt_crud"],
        json!({
            "timed_get": "yes",
            "alpha_get": "yes",
            "reset_get": "yes",
            "max_get": "yes",
            "zeta_isolated": Value::Null,
            "timed_has": true,
            "timed_get_many": {"m1": "v1", "m2": "v2"},
            "timed_set_ttl": true,
        })
    );
    assert_eq!(
        json["wt_after_del"],
        json!({
            "alpha_has_deleted": false,
            "alpha_get_many_deleted": [],
        })
    );
    assert_eq!(
        json["wt_after_clear"],
        json!({
            "alpha_cleared": Value::Null,
            "zeta_preserved": "alive",
        })
    );
    assert_eq!(json["wt_missing_arg"], "ArgumentCountError");
    assert_eq!(json["clone_blocked"], 4);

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
        if let Ok((stream, _)) = listener.accept().await {
            reply_to_redis_commands(stream).await;
            // Keep the listener open. A reconnect can start but the handshake cannot finish.
            std::future::pending::<()>().await;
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
        let cmd = args[0].as_str();
        let key = args.get(1).map(String::as_str);
        let body;
        let reply: &[u8] = match cmd {
            "PING" => b"+PONG\r\n",
            "GET" => match key {
                Some("delayed") => {
                    sleep(Duration::from_millis(450)).await;
                    b"$80\r\n01234567890123456789012345678901234567890123456789012345678901234567890123456789\r\n"
                }
                Some("slow-err") => {
                    sleep(Duration::from_millis(100)).await;
                    b"-ERR simulated backend failure\r\n"
                }
                Some(key) if key.starts_with("slow-") => {
                    sleep(Duration::from_millis(180)).await;
                    body = format!("${}\r\nreply:{key}\r\n", key.len() + 6);
                    body.as_bytes()
                }
                Some("sync") => b"$4\r\nsync\r\n",
                Some("drop-and-stall") => break,
                Some("hang" | "drain-hang") => continue,
                Some("unawaited-fail") => b"-ERR unawaited boom\r\n",
                _ => b"$-1\r\n",
            },
            "SET"
                if matches!(key, Some("slow-set" | "slow-mset")) && args[3..] != ["PX", "500"] =>
            {
                b"-ERR unexpected TTL\r\n"
            }
            "SET" if key == Some("slow-set-no-ttl") && args.len() != 3 => {
                b"-ERR unexpected TTL\r\n"
            }
            "PEXPIRE" if args[2] != "500" => b"-ERR unexpected TTL\r\n",
            // setTtl(key, null) sends EXISTS and PERSIST in a transaction.
            "EXISTS" | "PERSIST" if key == Some("slow-persist") => b"+QUEUED\r\n",
            "MGET" | "EXISTS" | "MSET" | "SET" | "UNLINK" | "PEXPIRE" | "EXEC" | "FLUSHDB" => {
                sleep(Duration::from_millis(180)).await;
                match cmd {
                    "MGET" => b"*1\r\n$-1\r\n",
                    "EXISTS" | "UNLINK" | "PEXPIRE" => b":1\r\n",
                    "EXEC" => b"*2\r\n:1\r\n:1\r\n",
                    _ => b"+OK\r\n",
                }
            }
            _ => b"+OK\r\n",
        };
        if reader.get_mut().write_all(reply).await.is_err() {
            break;
        }
    }
}

async fn request(srv: &Server, path: &str) -> anyhow::Result<String> {
    let response = drain_async(submit_async(srv.addr, req(path)).await?).await;
    assert_eq!(response.status, 200, "{path}: {}", response.body);
    Ok(response.body)
}

async fn timeout_case(timeout_ms: u64, path: &str) -> anyhow::Result<Value> {
    let addr = redis_peer().await?;
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\ntimeout_ms = {timeout_ms}\nconnect_timeout_ms = 2000\n"
        ))
        .spawn();
    Ok(serde_json::from_str(&request(&srv, path).await?)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn longer_timeout_keeps_the_base_handle_and_wait_deadlines_independent() -> anyhow::Result<()>
{
    let result = timeout_case(80, "/timeout-longer").await?;
    assert_eq!(
        result,
        json!({
            "base_msg": "Redis operation timed out after 80ms",
            "long_val": "reply:slow-2",
            "base_after_long": "Redis operation timed out after 80ms",
            "reset_msg": "Redis operation timed out after 80ms",
            "max_val": "reply:slow-5",
            "await_short_timed_out": true,
            "await_after_short": "reply:slow-6",
            "chained_differs": true,
            "chained_short_msg": "Redis operation timed out after 60ms",
            "long_after_chained": "reply:slow-8",
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn shorter_timeout_bounds_every_operation_from_the_call() -> anyhow::Result<()> {
    let result = timeout_case(5000, "/timeout-shorter").await?;
    let expected = "Redis operation timed out after 60ms";
    assert_eq!(result["read_msg"], expected);
    assert!(result["read_ms"].as_f64().unwrap() < 1000.0, "{result}");
    let verbs = result["verbs"].as_object().unwrap();
    assert_eq!(verbs.len(), 11);
    for (verb, msg) in verbs {
        assert_eq!(msg, expected, "{verb}");
    }
    assert_eq!(
        result["sub_ms_msg"],
        "Redis operation timed out after 500us"
    );
    assert_eq!(result["call_time_complete"], true);
    assert_eq!(result["call_time_await_zero"], expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn shorter_timeout_includes_the_reconnect() -> anyhow::Result<()> {
    let result = timeout_case(5000, "/timeout-reconnect").await?;
    let disconnect = result["disconnect_msg"].as_str().unwrap();
    assert!(!disconnect.contains("timed out"), "{disconnect}");
    assert_eq!(
        result["reconnect_msg"],
        "Redis operation timed out after 80ms"
    );
    assert!(
        result["reconnect_ms"].as_f64().unwrap() < 1000.0,
        "{result}"
    );
    Ok(())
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

    let json: Value = serde_json::from_str(&request(&srv, "/slow-error").await?)?;
    assert_eq!(json["not_complete_initially"], true);
    assert_eq!(json["await_zero_timed_out"], true);
    assert_eq!(json["fiber_completed"], true);
    assert_eq!(json["complete_after_await"], true);
    assert_eq!(json["backend_failure"], true);
    assert_eq!(json["same_exception_instance"], true);

    assert_eq!(request(&srv, "/unawaited-error").await?, "dropped");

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

    assert_eq!(
        request(&srv, "/backend-timeout").await?,
        "wait-timeout,storage-timeout:yes"
    );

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
    assert_eq!(request(&srv, "/success").await?, "0123456789".repeat(16));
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
    let interrupted = timeout(Duration::from_secs(6), drain_async(response)).await?;
    assert_eq!(interrupted.status, 500, "{interrupted:?}");
    assert_eq!(request(&srv, "/").await?, "ok");
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeMode {
    Ready,
    DenyPing,
    PauseDiscovery,
    Stall,
    Disconnect,
}

struct RedisNode {
    addr: SocketAddr,
    mode: watch::Sender<NodeMode>,
    slots: watch::Sender<String>,
    role: Arc<Notify>,
}

impl RedisNode {
    async fn start(marker: &'static str) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (mode, state) = watch::channel(NodeMode::Ready);
        let (slots, topology) = watch::channel(single_shard(addr));
        let role = Arc::new(Notify::new());
        let requested = Arc::clone(&role);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_node(
                    stream,
                    marker,
                    state.clone(),
                    topology.clone(),
                    Arc::clone(&requested),
                ));
            }
        });
        Ok(Self {
            addr,
            mode,
            slots,
            role,
        })
    }
}

fn single_shard(addr: SocketAddr) -> String {
    format!(
        "*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
        addr.port()
    )
}

async fn serve_node(
    stream: TcpStream,
    marker: &'static str,
    mut state: watch::Receiver<NodeMode>,
    topology: watch::Receiver<String>,
    role: Arc<Notify>,
) -> std::io::Result<()> {
    // The client port tells PHP if a lookup kept the same data socket.
    let port = stream.peer_addr()?.port().to_string();
    let mut db = String::from("0");
    let mut reader = BufReader::new(stream);
    while let Some(args) = read_command(&mut reader).await {
        let cmd = args[0].as_str();
        let mode = *state.borrow();
        match mode {
            NodeMode::Disconnect => break,
            // A stalled connection never resumes. Only new connections can recover.
            NodeMode::Stall if matches!(cmd, "GET" | "PING" | "CLUSTER") => {
                std::future::pending().await
            }
            _ => {}
        }
        if cmd == "ROLE" {
            role.notify_one();
        }
        if matches!(cmd, "ROLE" | "CLUSTER")
            && state
                .wait_for(|mode| *mode != NodeMode::PauseDiscovery)
                .await
                .is_err()
        {
            break;
        }
        let body;
        let reply = match cmd {
            "PING" if mode == NodeMode::DenyPing => "-NOPERM no permission for 'ping'\r\n",
            "PING" => "+PONG\r\n",
            "GET" if args[1] == "denied" => "-NOPERM no permission for this key\r\n",
            "ROLE" => "*3\r\n$6\r\nmaster\r\n:0\r\n*0\r\n",
            "CLUSTER" => {
                body = topology.borrow().clone();
                &body
            }
            "SELECT" => {
                db.clone_from(&args[1]);
                "+OK\r\n"
            }
            "GET" => {
                let value = match args[1].as_str() {
                    "disconnect" => break,
                    "peer" => &port,
                    "db" => &db,
                    "slow" => {
                        sleep(Duration::from_millis(300)).await;
                        marker
                    }
                    _ => marker,
                };
                body = format!("${}\r\n{value}\r\n", value.len());
                &body
            }
            _ => "+OK\r\n",
        };
        reader.get_mut().write_all(reply.as_bytes()).await?;
    }
    Ok(())
}

struct Sentinel {
    srv: Server,
    active: watch::Sender<SocketAddr>,
}

async fn sentinel_server(primary: &RedisNode, timeout_ms: u64) -> anyhow::Result<Sentinel> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (active, target) = watch::channel(primary.addr);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let target = target.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                while let Some(args) = read_command(&mut reader).await {
                    let body;
                    let reply = match args[0].as_str() {
                        "PING" => "+PONG\r\n",
                        "ROLE" => "*2\r\n$8\r\nsentinel\r\n*1\r\n$8\r\nmymaster\r\n",
                        "SENTINEL" => {
                            let port = target.borrow().port().to_string();
                            body = format!(
                                "*1\r\n*8\r\n$4\r\nname\r\n$8\r\nmymaster\r\n\
                                 $2\r\nip\r\n$9\r\n127.0.0.1\r\n\
                                 $4\r\nport\r\n${}\r\n{port}\r\n\
                                 $5\r\nflags\r\n$6\r\nmaster\r\n",
                                port.len()
                            );
                            &body
                        }
                        _ => "+OK\r\n",
                    };
                    if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{addr}\"]\nservice_name = \"mymaster\"\ntimeout_ms = {timeout_ms}\nconnect_timeout_ms = 1000\n"
        ))
        .spawn();
    timeout(Duration::from_secs(2), primary.role.notified()).await?;
    Ok(Sentinel { srv, active })
}

async fn wait_for_reply(srv: &Server, path: &str, expected: &str) -> anyhow::Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let body = request(srv, path).await?;
        if body == expected {
            return Ok(());
        }
        assert!(
            Instant::now() < until,
            "{path}: expected {expected}, got {body}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

const SHORT_GET: &str = "/kv-get?key=slow&timeout=60000";
const SHORT_ERROR: &str = "err:Redis operation timed out after 60ms";

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn sentinel_reuses_a_healthy_connection_and_switches_to_a_new_primary() -> anyhow::Result<()>
{
    let first = RedisNode::start("first").await?;
    let second = RedisNode::start("second").await?;
    let Sentinel { srv, active } = sentinel_server(&first, 5000).await?;
    let original = request(&srv, "/kv-get?key=peer").await?;
    assert!(original.starts_with("ok:"), "{original}");

    assert_eq!(request(&srv, SHORT_GET).await?, SHORT_ERROR);
    timeout(Duration::from_secs(2), first.role.notified()).await?;
    assert_eq!(request(&srv, "/kv-get").await?, "ok:first");
    assert_eq!(request(&srv, "/kv-get?key=peer").await?, original);

    active.send_replace(second.addr);
    // A short timeout during the lookup cooldown does not start another lookup.
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        assert_eq!(request(&srv, SHORT_GET).await?, SHORT_ERROR);
        if timeout(Duration::from_millis(200), second.role.notified())
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "Sentinel did not check the new primary"
        );
    }
    wait_for_reply(&srv, "/kv-get", "ok:second").await?;

    active.send_replace(first.addr);
    let disconnected = request(&srv, "/kv-get?key=disconnect").await?;
    assert!(disconnected.starts_with("err:"), "{disconnected}");
    wait_for_reply(&srv, "/kv-get", "ok:first").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn sentinel_reconnects_after_a_pending_lookup_and_a_stalled_data_socket() -> anyhow::Result<()>
{
    let primary = RedisNode::start("first").await?;
    let sentinel = sentinel_server(&primary, 200).await?;
    let srv = &sentinel.srv;
    let original = request(srv, "/kv-get?key=peer").await?;
    assert!(original.starts_with("ok:"), "{original}");

    primary.mode.send_replace(NodeMode::PauseDiscovery);
    assert_eq!(request(srv, SHORT_GET).await?, SHORT_ERROR);
    timeout(Duration::from_secs(2), primary.role.notified()).await?;
    assert_eq!(
        request(srv, "/kv-get?key=slow").await?,
        "err:Redis operation timed out after 200ms"
    );
    primary.mode.send_replace(NodeMode::Ready);
    timeout(Duration::from_secs(2), primary.role.notified()).await?;

    // Use a long deadline so the probe cannot trigger a new lookup.
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let peer = request(srv, "/kv-get?key=peer&timeout=2000000").await?;
        if peer.starts_with("ok:") && peer != original {
            break;
        }
        assert!(
            Instant::now() < until,
            "the forced reconnect failed: {peer}"
        );
        sleep(Duration::from_millis(50)).await;
    }
    primary.mode.send_replace(NodeMode::Stall);
    assert_eq!(request(srv, SHORT_GET).await?, SHORT_ERROR);
    primary.mode.send_replace(NodeMode::Ready);
    wait_for_reply(srv, "/kv-get?timeout=60000", "ok:first").await
}

fn cluster_server(seeds: &str, connect_timeout_ms: u64, timeout_ms: u64) -> Server {
    Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [{seeds}]\nconnect_timeout_ms = {connect_timeout_ms}\ntimeout_ms = {timeout_ms}\n"
        ))
        .spawn()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_accepts_subsecond_and_maximum_connect_timeouts() -> anyhow::Result<()> {
    let node = RedisNode::start("node").await?;
    let seeds = format!("\"redis://{}\"", node.addr);
    for connect_timeout_ms in [300, 86_400_000] {
        let srv = cluster_server(&seeds, connect_timeout_ms, 2000);
        assert_eq!(
            request(&srv, "/kv-get").await?,
            "ok:node",
            "connect_timeout_ms={connect_timeout_ms}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_keeps_the_database_from_a_silent_seed() -> anyhow::Result<()> {
    let silent = TcpListener::bind("127.0.0.1:0").await?;
    let healthy = RedisNode::start("healthy").await?;
    let seeds = format!(
        "\"redis://{}/4\", \"redis://{}\"",
        silent.local_addr()?,
        healthy.addr
    );
    let srv = cluster_server(&seeds, 500, 2000);
    assert_eq!(request(&srv, "/kv-get?key=db").await?, "ok:4");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_keeps_the_healthy_shard_during_recovery() -> anyhow::Result<()> {
    check_shard_recovery(NodeMode::Ready).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_keeps_the_healthy_shard_without_ping_permission() -> anyhow::Result<()> {
    check_shard_recovery(NodeMode::DenyPing).await
}

async fn check_shard_recovery(mode: NodeMode) -> anyhow::Result<()> {
    let first = RedisNode::start("first").await?;
    let second = RedisNode::start("second").await?;
    first.mode.send_replace(mode);
    second.mode.send_replace(mode);
    let slots = format!(
        "*2\r\n\
         *3\r\n:0\r\n:8191\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n\
         *3\r\n:8192\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
        first.addr.port(),
        second.addr.port()
    );
    first.slots.send_replace(slots.clone());
    second.slots.send_replace(slots);
    let seeds = format!("\"redis://{}\", \"redis://{}\"", first.addr, second.addr);
    let srv = cluster_server(&seeds, 300, 250);
    assert_eq!(
        request(&srv, "/kv-get?key=denied").await?,
        "err:NoPerm: no permission for this key"
    );
    // Redis assigns b to slot 3300 and a to slot 15495.
    assert_eq!(request(&srv, "/kv-get?key=b").await?, "ok:first");
    assert_eq!(request(&srv, "/kv-get?key=a").await?, "ok:second");

    first.mode.send_replace(NodeMode::Stall);
    assert_eq!(
        request(&srv, "/kv-get?key=b").await?,
        "err:Redis operation timed out after 250ms"
    );
    assert!(wait_log_contains(
        &srv,
        "redis cluster connection refresh",
        Duration::from_secs(5),
    ));
    assert_eq!(request(&srv, "/kv-get?key=a").await?, "ok:second");

    first.mode.send_replace(mode);
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        assert_eq!(request(&srv, "/kv-get?key=a").await?, "ok:second");
        let body = request(&srv, "/kv-get?key=b&timeout=60000").await?;
        if body == "ok:first" {
            return Ok(());
        }
        assert!(
            Instant::now() < until,
            "first shard failed to recover: {body}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_waiters_keep_their_own_deadlines_during_a_rebuild() -> anyhow::Result<()> {
    let node = RedisNode::start("node").await?;
    let seeds = format!("\"redis://{}\"", node.addr);
    let srv = cluster_server(&seeds, 1000, 2000);
    assert_eq!(request(&srv, "/kv-get").await?, "ok:node");

    node.mode.send_replace(NodeMode::Stall);
    let short = "/kv-get?timeout=60000";
    assert_eq!(request(&srv, short).await?, SHORT_ERROR);
    wait_for_reply(
        &srv,
        short,
        "err:Redis cluster connection recovery in progress",
    )
    .await?;

    // Keep discovery pending after the retry delay. The first caller times out.
    node.mode.send_replace(NodeMode::PauseDiscovery);
    wait_for_reply(&srv, short, SHORT_ERROR).await?;
    let long = request(&srv, "/kv-get");
    tokio::pin!(long);
    assert!(
        timeout(Duration::from_millis(100), &mut long)
            .await
            .is_err()
    );
    node.mode.send_replace(NodeMode::Ready);
    assert_eq!(long.await?, "ok:node");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_recovers_through_the_second_seed_after_the_first_disconnects() -> anyhow::Result<()>
{
    let first = RedisNode::start("first").await?;
    let second = RedisNode::start("second").await?;
    second.mode.send_replace(NodeMode::PauseDiscovery);
    let seeds = format!("\"redis://{}\", \"redis://{}\"", first.addr, second.addr);
    let srv = cluster_server(&seeds, 500, 1000);
    assert_eq!(request(&srv, "/kv-get").await?, "ok:first");
    first.mode.send_replace(NodeMode::Disconnect);
    second.mode.send_replace(NodeMode::Ready);
    wait_for_reply(&srv, "/kv-get", "ok:second").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cluster_starts_through_a_second_seed_when_the_first_reports_a_stalled_shard()
-> anyhow::Result<()> {
    let stalled = TcpListener::bind("127.0.0.1:0").await?;
    let first = RedisNode::start("first").await?;
    let second = RedisNode::start("second").await?;
    first
        .slots
        .send_replace(single_shard(stalled.local_addr()?));
    second.mode.send_replace(NodeMode::PauseDiscovery);
    let mode = second.mode.clone();
    tokio::spawn(async move {
        if let Ok((_stream, _)) = stalled.accept().await {
            mode.send_replace(NodeMode::Ready);
            std::future::pending::<()>().await;
        }
    });
    let seeds = format!("\"redis://{}\", \"redis://{}\"", first.addr, second.addr);
    let srv = cluster_server(&seeds, 1000, 2000);
    assert_eq!(request(&srv, "/kv-get").await?, "ok:second");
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
    let (_stream, _) = timeout(Duration::from_secs(10), listener.accept()).await??;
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
    assert_eq!(request(&srv, "/unawaited-hang").await?, "spawned");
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
    assert_eq!(json["many_vals"], json!(["dash", "B", "forty-two", "A"]));
    assert_eq!(json["ttl_set_many"], "x");
    assert_eq!(json["ttl_expired"], Value::Null);
    assert_eq!(json["set_ttl_null_on_persistent"], true);
    assert_eq!(json["set_ttl_absent"], false);
    assert_eq!(json["set_ttl_null_on_volatile"], true);
    assert_eq!(json["volatile_survived"], "v");
    assert_eq!(json["after_del"], json!([false, false, true]));
    assert_eq!(json["wt_get"], "ok");
    assert_eq!(json["wt_reset_get"], "ok");
    assert_eq!(json["s1_cleared"], Value::Null);
    assert_eq!(json["s2_preserved"], "v2");
    if allow_flushdb {
        assert_eq!(json["raw_cleared"], Value::Null);
    }
    Ok(())
}
