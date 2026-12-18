use std::time::{Duration, Instant};

use rapira_config::Mode;
use tests::{StatusBody, fixture};

use super::harness::{
    Conn, Spawn, assert_exit_code, diagnostics, http_get, send_ctrl_break, toml_string,
    wait_log_contains, wait_serving,
};

const T: Duration = Duration::from_secs(10);
const DRAINING: &str = "stopping server";

#[test]
fn servers_have_separate_opcode_caches() {
    let target = fixture("opcache_isolation/target.php");
    let spawn = || {
        Spawn::http(Mode::Worker, fixture("opcache_isolation/worker.php"))
            .php_ini("opcache.file_update_protection=0")
            .env("RAPIRA_CACHE_FILE", target.to_str().unwrap())
            .spawn()
    };
    let first = spawn();
    let response = http_get(first.addr, "/compile", T).unwrap();
    if response.body == b"skip" {
        tests::assert_skip_allowed("opcache");
        return;
    }
    assert_eq!(
        response,
        StatusBody {
            status: 200,
            body: b"cached".to_vec()
        }
    );
    let second = spawn();
    assert_eq!(
        http_get(second.addr, "/", T).unwrap(),
        StatusBody {
            status: 200,
            body: b"missing".to_vec()
        }
    );
    assert_eq!(
        http_get(first.addr, "/", T).unwrap(),
        StatusBody {
            status: 200,
            body: b"cached".to_vec()
        }
    );
}

fn server(budget: u64) -> super::harness::Server {
    Spawn::http(Mode::Worker, fixture("windows_lifecycle/http.php"))
        .toml(&format!(
            "[server]\nstop_timeout_secs = {budget}\npidfile = 'server.pid'"
        ))
        .spawn()
}

#[test]
fn a_blocked_native_call_exits_within_the_shutdown_budget() {
    let mut srv = server(2);
    let mut conn = Conn::open(srv.addr, T).unwrap();
    conn.send(b"GET /?hold=1 HTTP/1.1\r\nHost: e2e\r\n\r\n")
        .unwrap();
    assert!(
        wait_log_contains(&srv, "lifecycle-hold-entered", T),
        "{}",
        diagnostics(&srv)
    );
    let start = Instant::now();
    send_ctrl_break(srv.pid());
    let status = srv.wait_exit(Duration::from_secs(5));
    assert_exit_code(status, 0, &srv);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        !srv.dir.join("server.pid").exists(),
        "forced termination removes the pidfile"
    );
}

#[test]
fn a_second_ctrl_break_forces_exit_during_drain_and_php_join() {
    struct Case {
        name: &'static str,
        join: bool,
    }
    let cases = [
        Case {
            name: "second event during plugin drain",
            join: false,
        },
        Case {
            name: "second event during PHP join",
            join: true,
        },
    ];
    for case in cases {
        let mut srv = server(30);
        let _conn = if case.join {
            assert_eq!(
                http_get(srv.addr, "/?join=1", T).unwrap(),
                StatusBody {
                    status: 200,
                    body: b"done".to_vec()
                }
            );
            assert!(wait_log_contains(&srv, "lifecycle-join-blocked", T));
            None
        } else {
            let mut conn = Conn::open(srv.addr, T).unwrap();
            conn.send(b"GET /?hold=1 HTTP/1.1\r\nHost: e2e\r\n\r\n")
                .unwrap();
            assert!(wait_log_contains(&srv, "lifecycle-hold-entered", T));
            Some(conn)
        };
        send_ctrl_break(srv.pid());
        assert!(wait_log_contains(&srv, DRAINING, T), "{}", case.name);
        if case.join {
            assert!(wait_log_contains(
                &srv,
                "drained cleanly; accept loop stopped",
                T
            ));
        }
        assert!(srv.try_status().is_none());
        send_ctrl_break(srv.pid());
        let status = srv.wait_exit(Duration::from_secs(3));
        assert_exit_code(status, 130, &srv);
        assert!(!srv.dir.join("server.pid").exists());
    }
}

#[test]
fn clean_shutdown_finishes_the_response_and_removes_the_locked_pidfile() {
    let mut srv = server(6);
    wait_serving(&srv, "http", 1);
    let pidfile = srv.dir.join("server.pid");
    assert_eq!(
        std::fs::read_to_string(&pidfile).unwrap().trim(),
        srv.pid().to_string()
    );
    let exited = Spawn::http(Mode::Worker, fixture("windows_lifecycle/http.php"))
        .toml(&format!(
            "[server]\npidfile = {}",
            toml_string(&pidfile.display().to_string())
        ))
        .boot_failure();
    assert_eq!(exited.status.code(), Some(1), "{}", exited.log);
    assert!(pidfile.is_file());
    assert_eq!(
        http_get(srv.addr, "/", T).unwrap(),
        StatusBody {
            status: 200,
            body: b"ready".to_vec()
        }
    );
    let mut conn = Conn::open(srv.addr, T).unwrap();
    conn.send(b"GET /?drain=1 HTTP/1.1\r\nHost: e2e\r\n\r\n")
        .unwrap();
    assert!(wait_log_contains(&srv, "lifecycle-drain-entered", T));
    send_ctrl_break(srv.pid());
    assert!(wait_log_contains(&srv, DRAINING, T));
    std::fs::write(srv.dir.join("http/release-drain"), b"go").unwrap();
    assert_eq!(conn.read_head(T).unwrap().status, 200);
    assert_eq!(conn.read_n(8, T).unwrap(), b"finished");
    let status = srv.wait_exit(T);
    assert_exit_code(status, 0, &srv);
    assert!(!pidfile.exists());
}
