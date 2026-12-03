//! Listener addresses, port assignment, and queued connections during boot.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rapira_config::Mode;
use tests::StatusBody;

use crate::harness::{
    Exited, Server, Spawn, diagnostics, fixture_path, free_port, http_get, wait_serving,
};

const REQ: Duration = Duration::from_secs(10);
const ECHO: &str = "shared/echo-worker.php";
const GRPC_ECHO: &str = "grpc/echo-worker.php";

/// PHP receives the bound TCP port. The server logs the bound address once.
#[test]
fn the_default_server_port_is_the_bound_port() {
    struct Case {
        name: &'static str,
        mode: Mode,
        fixture: &'static str,
        path: &'static str,
        /// The text before the port in the body line that names it.
        before_port: &'static str,
    }
    let port_zero = SocketAddr::from(([127, 0, 0, 1], 0));
    let cases = [
        Case {
            name: "port 0 dispatcher serverPort()",
            mode: Mode::Dispatcher,
            fixture: "dispatcher/verbs-worker.php",
            path: "/?probe=server",
            before_port: "name=localhost port=",
        },
        Case {
            name: "port 0 worker SERVER_PORT",
            mode: Mode::Worker,
            fixture: "shared/server-variables.php",
            path: "/",
            before_port: "[SERVER_PORT] => ",
        },
    ];
    for case in cases {
        const WORKERS: usize = 2;
        let mut srv = Spawn::http(case.mode, tests::fixture(case.fixture))
            .http_listen(port_zero)
            .workers(WORKERS)
            .json_log()
            .spawn();
        wait_serving(&srv, "http", WORKERS);
        let StatusBody { status, body } = http_get(srv.addr, case.path, REQ).unwrap_or_else(|e| {
            panic!(
                "{}: GET {}: {e}\n{}",
                case.name,
                case.path,
                diagnostics(&srv)
            )
        });
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, 200, "{}: {body}\n{}", case.name, diagnostics(&srv));
        assert_ne!(srv.addr.port(), 0);
        let want = format!("{}{}", case.before_port, srv.addr.port());
        assert!(
            body.lines().any(|line| line.trim() == want),
            "{}: no line {want:?} in\n{body}",
            case.name
        );

        let bound = srv.addr;
        srv.stop();
        assert_one_listener(&srv, "http", bound);
    }
}

#[test]
fn grpc_logs_its_bound_port_once() {
    const WORKERS: usize = 2;
    let mut srv = Spawn::grpc(fixture_path(GRPC_ECHO))
        .grpc_listen(SocketAddr::from(([127, 0, 0, 1], 0)))
        .workers(WORKERS)
        .json_log()
        .spawn();
    wait_serving(&srv, "grpc", WORKERS);
    let bound = srv.addr;
    srv.stop();
    assert_one_listener(&srv, "grpc", bound);
}

fn assert_one_listener(srv: &Server, pool: &str, bound: SocketAddr) {
    let records: Vec<_> = tests::server_log::records(&srv.log_file())
        .into_iter()
        .filter(|record| record.target == pool && record.message.contains("listen"))
        .map(|record| record.message)
        .collect();
    let [record] = records.as_slice() else {
        panic!(
            "expected one {pool} listener record, got {records:?}\n{}",
            diagnostics(srv)
        );
    };
    assert_eq!(record, &format!("listening on {bound}"));
}

/// Boot binds every pool, so two pools on one TCP address fail boot at the second pool.
#[test]
fn two_pools_on_one_address_fail_the_boot() {
    let tcp = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let Exited { status, log } = Spawn::http(Mode::Dispatcher, fixture_path(ECHO))
        .http_listen(tcp)
        .with_grpc(fixture_path(GRPC_ECHO))
        .grpc_listen(tcp)
        .boot_failure();
    assert!(!status.success(), "{status:?}\n{log}");
    assert!(
        log.contains("plugin grpc: prepare failed") && log.contains(&format!("bind {tcp}")),
        "{log}"
    );
    assert!(!log.contains("worker thread"), "{log}");
}

#[test]
fn another_process_cannot_take_a_live_listener() {
    let first = Spawn::http(Mode::Dispatcher, fixture_path(ECHO)).spawn();
    wait_serving(&first, "http", 1);
    let Exited { status, log } = Spawn::http(Mode::Dispatcher, fixture_path(ECHO))
        .http_listen(first.addr)
        .boot_failure();
    assert!(!status.success(), "{log}");
    assert_eq!(http_get(first.addr, "/", REQ).unwrap().status, 200);
}

/// Each queued TCP connection gets a response without another connection to wake the accept loop.
#[test]
fn queued_connections_survive_each_accept() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path(ECHO)).spawn();
    wait_serving(&srv, "http", 1);

    let mut clients: Vec<TcpStream> = (0..16)
        .map(|_| TcpStream::connect_timeout(&srv.addr, REQ).expect("connect"))
        .collect();
    for (i, client) in clients.iter_mut().enumerate() {
        client.set_read_timeout(Some(REQ)).expect("read timeout");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n")
            .unwrap_or_else(|e| panic!("request {i}: {e}"));
    }
    for (i, client) in clients.iter_mut().enumerate() {
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap_or_else(|e| {
            panic!("connection {i} got no response: {e}\n{}", diagnostics(&srv))
        });
        assert!(raw.starts_with("HTTP/1.1 200 "), "connection {i}: {raw:?}");
    }
}
