use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use rapira_config::Mode;
use tests::StatusBody;

use crate::harness::{
    Server, Spawn, diagnostics, fan_out, fixture_path, http_get, http_get_with_headers,
    wait_serving,
};

const REQ: Duration = Duration::from_secs(10);

fn rng_draw(body: &str) -> (String, String) {
    let (pid, first) = body
        .strip_prefix("pid=")
        .and_then(|r| r.split_once(" first="))
        .unwrap_or_else(|| panic!("unexpected body {body:?}"));
    (pid.to_owned(), first.to_owned())
}

/// Each interpreter keeps its first RNG draw and produces a distinct value.
fn assert_distinct_first_draws(fixture: &str) {
    const WORKERS: usize = 4;
    let srv = Spawn::http(Mode::Dispatcher, fixture_path(fixture))
        .workers(WORKERS)
        .spawn();
    wait_serving(&srv, "http", WORKERS);
    if http_get(srv.addr, "/", REQ).expect("GET /").body == b"skip" {
        tests::assert_skip_allowed(fixture);
        return;
    }

    let mut per_pid: HashMap<String, String> = HashMap::new();
    for _ in 0..5 {
        for (pid, first) in fan_out(srv.addr, "/", 4, 10, rng_draw) {
            assert!(
                first.len() == 32
                    && first
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "bin2hex of 16 bytes must be 32 lowercase hex chars (got {first:?})"
            );
            match per_pid.get(&pid) {
                Some(prev) => assert_eq!(
                    prev, &first,
                    "a worker cached first draw must not change (pid {pid})"
                ),
                None => {
                    per_pid.insert(pid, first);
                }
            }
        }
        if per_pid.len() == WORKERS {
            break;
        }
    }
    // Accept scheduling can starve a worker, so two distinct pids prove distinct draws.
    assert!(
        per_pid.len() >= 2,
        "at least two workers must answer\n{}",
        diagnostics(&srv)
    );
    let mut firsts: Vec<&String> = per_pid.values().collect();
    firsts.sort_unstable();
    firsts.dedup();
    assert_eq!(
        firsts.len(),
        per_pid.len(),
        "distinct workers must draw distinct first bytes (per pid: {per_pid:?})"
    );
}

#[test]
fn interpreter_threads_have_distinct_openssl_draws() {
    assert_distinct_first_draws("extensions/openssl-rng-worker.php");
}

#[test]
fn interpreter_threads_have_distinct_sodium_draws() {
    assert_distinct_first_draws("extensions/sodium-rng-worker.php");
}

fn browscap_ini() -> String {
    let browscap = fixture_path("browscap/rapira-browscap.ini")
        .to_string_lossy()
        .replace('\\', "/");
    format!(
        "browscap = \"{browscap}\"\ndisplay_errors = On\nerror_reporting = E_ALL\nmax_execution_time = 0\nsession.gc_probability = 0\n",
    )
}

fn browscap_probe(srv: &Server, ua: &str) -> String {
    let StatusBody { status: code, body } =
        http_get_with_headers(srv.addr, "/", &[("User-Agent", ua)], REQ).expect("GET /");
    assert_eq!(code, 200, "UA {ua:?}\n{}", diagnostics(srv));
    String::from_utf8_lossy(&body).into_owned()
}

/// MINIT reads the `browscap` file once. Each request uses its own user agent.
#[test]
fn get_browser_uses_browscap_and_isolates_user_agent_requests() {
    let srv = Spawn::http(Mode::Worker, fixture_path("browscap/browscap-worker.php"))
        .php_ini(&browscap_ini())
        .spawn();
    wait_serving(&srv, "http", 1);

    struct Case {
        ua: &'static str,
        expected: &'static str,
    }
    let cases = [
        Case {
            ua: "Rapira/1.0 (Linux x86_64) Bot/9",
            expected: "browser=RapiraBot\n\
             platform=unknown\n\
             crawler=1\n\
             version=1.0\n\
             parent=RapiraBase\n\
             browser_name_pattern=Rapira/1.0 (Linux*) Bot*\n\
             browser_name_regex=~^rapira/1\\.0 \\(linux.*\\) bot.*$~",
        },
        Case {
            ua: "Rapira/1.0 (Darwin)",
            expected: "browser=RapiraProbe\n\
             platform=unknown\n\
             crawler=\n\
             version=1.0\n\
             parent=RapiraBase\n\
             browser_name_pattern=Rapira/1.0*\n\
             browser_name_regex=~^rapira/1\\.0.*$~",
        },
        Case {
            ua: "curl/8.5.0",
            expected: "browser=RapiraDefault\n\
             platform=unknown\n\
             crawler=\n\
             version=0\n\
             parent=<unset>\n\
             browser_name_pattern=Default Browser Capability Settings\n\
             browser_name_regex=~^default browser capability settings$~",
        },
    ];
    for Case { ua, expected } in cases {
        assert_eq!(browscap_probe(&srv, ua), expected, "UA {ua:?}");
    }

    let StatusBody { status: code, body } = http_get(srv.addr, "/", REQ).expect("GET /");
    let body = String::from_utf8_lossy(&body);
    assert_eq!(code, 200, "{}", diagnostics(&srv));
    assert!(
        body.contains("HTTP_USER_AGENT") && body.contains("browscap:false"),
        "expected the warning and a false return (got {body:?})"
    );
}

/// Each worker reads the same browser table across requests.
#[test]
fn browscap_table_is_shared_and_stable_across_workers() {
    const WORKERS: usize = 3;
    let srv = Spawn::http(Mode::Worker, fixture_path("browscap/browscap-worker.php"))
        .workers(WORKERS)
        .php_ini(&browscap_ini())
        .spawn();
    wait_serving(&srv, "http", WORKERS);
    let expected = browscap_probe(&srv, "Rapira/1.0 (Darwin)");
    let mut apps = BTreeSet::new();
    for _ in 0..5 {
        for body in fan_out(srv.addr, "/?probe=app", 4, 10, str::to_owned) {
            let (table, app) = body.rsplit_once("\napp=").expect("table and boot token");
            assert_eq!(table, expected, "browser table of app {app}");
            apps.insert(app.to_owned());
        }
        if apps.len() == WORKERS {
            break;
        }
    }
    assert_eq!(apps.len(), WORKERS, "serving apps: {apps:?}");
}
