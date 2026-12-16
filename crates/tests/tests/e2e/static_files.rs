use crate::harness::{
    Conn, Exited, Head, ScratchDir, Server, Spawn, diagnostics, fixture_path, http_get,
    http_get_raw, http_post, http_raw_bytes, parse_status_and_body, scratch_dir, toml_string,
};
use rapira_config::Mode;
use std::path::Path;
use std::time::{Duration, SystemTime};
use tests::{StatusBody, fixture};

const T: Duration = Duration::from_secs(10);

fn static_root(files: &[(&str, &str)]) -> ScratchDir {
    let dir = scratch_dir();
    for (name, contents) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create static dir");
        std::fs::write(path, contents).expect("write static file");
    }
    dir
}

/// Creates a file symlink on Windows when symlink privilege is present, returning `false` on `ERROR_PRIVILEGE_NOT_HELD` (1314).
fn try_symlink_file(target: &str, link: &Path) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => false,
        Err(e) => panic!("symlink {}: {e}", link.display()),
    }
}

/// Creates a directory symlink on Windows when symlink privilege is present, returning `false` on `ERROR_PRIVILEGE_NOT_HELD` (1314).
fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    match std::os::windows::fs::symlink_dir(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => false,
        Err(e) => panic!("symlink_dir {}: {e}", link.display()),
    }
}

/// Reads one field from the response head. Field names are case-insensitive (RFC 9110 section 5.1, https://www.rfc-editor.org/rfc/rfc9110#section-5.1). An absent field returns an empty string, so verify presence before comparing fields.
fn head_field(raw: &[u8], name: &str) -> String {
    let text = String::from_utf8_lossy(raw);
    let head = text.split("\r\n\r\n").next().unwrap_or_default();
    head.lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default()
}

/// One boot covers the wire behavior: a hit with its headers, a miss into PHP, the source and dotfile guards, and GET/HEAD range handling.
#[test]
fn static_files_serve_over_the_wire() {
    let root = static_root(&[
        ("app.css", "body{color:red}"),
        ("big.bin", "0123456789"),
        ("index.php", "<?php leak();"),
        (".env", "SECRET=1"),
    ]);
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php"))
        .http_extra(&format!(
            "middleware = [\"static\"]\n[http.static]\nroot = {}",
            toml_string(&root.display().to_string())
        ))
        .spawn();

    let raw = http_get_raw(srv.addr, "/app.css", &[], T).expect("GET /app.css");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "{text}\n{}",
        diagnostics(&srv)
    );
    let head = text.split("\r\n\r\n").next().expect("head").to_lowercase();
    assert!(head.contains("\r\ncontent-type: text/css\r\n"), "{head}");
    assert!(head.contains("\r\ncontent-length: 15\r\n"), "{head}");
    assert!(head.contains("\r\naccept-ranges: bytes\r\n"), "{head}");
    assert!(text.ends_with("body{color:red}"), "{text}");

    // A hit must return the file before the client sends the request body.
    let mut client = Conn::open(srv.addr, T).unwrap();
    client
        .send(b"GET /app.css HTTP/1.1\r\nHost: e2e\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n")
        .unwrap();
    assert_eq!(client.read_head(T).unwrap().status, 200);
    assert_eq!(client.read_n(15, T).unwrap(), b"body{color:red}");

    let StatusBody { status: code, body } = http_get(srv.addr, "/nope", T).expect("GET /nope");
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    assert!(body.starts_with(b"ok:"), "a miss must reach php");

    let StatusBody { status: code, body } =
        http_post(srv.addr, "/nope", b"text/plain", b"payload", T).expect("POST /nope");
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    assert!(body.starts_with(b"ok:"), "a post must reach php");

    for path in ["/index.php", "/.env"] {
        let body = http_get(srv.addr, path, T).expect(path).body;
        assert!(
            body.starts_with(b"ok:"),
            "{path} must reach php, got {}",
            String::from_utf8_lossy(&body)
        );
    }

    // Range applies only to GET: https://www.rfc-editor.org/rfc/rfc9110#section-14.2.
    struct RangeCase {
        name: &'static str,
        method: &'static str,
        range: &'static str,
        status: u16,
        length: Option<&'static str>,
        content_range: &'static str,
        body: Option<&'static [u8]>,
    }
    let ranges = [
        RangeCase {
            name: "GET serves a satisfiable range",
            method: "GET",
            range: "bytes=0-3",
            status: 206,
            length: Some("4"),
            content_range: "bytes 0-3/10",
            body: Some(b"0123"),
        },
        RangeCase {
            name: "GET rejects an unsatisfiable range",
            method: "GET",
            range: "bytes=100-200",
            status: 416,
            length: None,
            content_range: "bytes */10",
            body: None,
        },
        RangeCase {
            name: "HEAD ignores a satisfiable range",
            method: "HEAD",
            range: "bytes=0-3",
            status: 200,
            length: Some("10"),
            content_range: "",
            body: Some(b""),
        },
        RangeCase {
            name: "HEAD ignores an unsatisfiable range",
            method: "HEAD",
            range: "bytes=100-200",
            status: 200,
            length: Some("10"),
            content_range: "",
            body: Some(b""),
        },
    ];
    for case in ranges {
        let req = format!(
            "{} /big.bin HTTP/1.1\r\nHost: e2e\r\nRange: {}\r\nConnection: close\r\n\r\n",
            case.method, case.range
        );
        let raw = http_raw_bytes(srv.addr, req.as_bytes(), T).expect(case.name);
        let StatusBody { status, body } = split_response(&raw);
        assert_eq!(status, case.status, "{}", case.name);
        assert_eq!(
            head_field(&raw, "content-range"),
            case.content_range,
            "{}",
            case.name
        );
        if let Some(length) = case.length {
            assert_eq!(head_field(&raw, "content-length"), length, "{}", case.name);
        }
        if let Some(expected) = case.body {
            assert_eq!(body, expected, "{}", case.name);
        }
    }
}

#[test]
fn static_files_reject_symlinks_outside_root_or_to_forbidden_targets() {
    let work = scratch_dir();
    let root = work.join("public");
    std::fs::create_dir_all(&root).expect("create public");
    std::fs::write(work.join("secret.txt"), "outside-secret").expect("write secret");
    std::fs::write(root.join("ok.css"), "body{color:green}").expect("write ok.css");
    std::fs::write(root.join(".env"), "DB_PASS=secret").expect("write .env");
    std::fs::write(root.join("index.php"), "<?php secret();").expect("write index.php");

    if !try_symlink_file("ok.css", &root.join("in-root.css")) {
        return;
    }
    assert!(try_symlink_file("../secret.txt", &root.join("escape.txt")));
    assert!(try_symlink_file(".env", &root.join("dot-target.txt")));
    assert!(try_symlink_file("index.php", &root.join("php-target.txt")));
    assert!(try_symlink_file("ok.css", &root.join("retarget.txt")));

    let srv = spawn_echo_loop(&root, None);

    // Symlink to an allowed file inside root serves directly.
    let raw = http_get_raw(srv.addr, "/in-root.css", &[], T).expect("GET /in-root.css");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(head_field(&raw, "x-rapira-target"), "");
    assert_eq!(body, b"body{color:green}");

    // Symlinks escaping root or targeting dotfiles or forbidden extensions must miss to PHP.
    struct Case {
        name: &'static str,
        path: &'static str,
    }
    let blocked = [
        Case {
            name: "symlink escaping static root",
            path: "/escape.txt",
        },
        Case {
            name: "symlink targeting dotfile inside root",
            path: "/dot-target.txt",
        },
        Case {
            name: "symlink targeting forbidden extension inside root",
            path: "/php-target.txt",
        },
    ];
    for case in blocked {
        let raw = http_get_raw(srv.addr, case.path, &[], T).expect(case.name);
        let StatusBody { status, body } = split_response(&raw);
        assert_eq!(status, 200, "{}\n{}", case.name, diagnostics(&srv));
        assert_eq!(
            head_field(&raw, "x-rapira-target"),
            case.path,
            "{} must miss to php",
            case.name
        );
        assert_eq!(body, b"method=GET body=", "{}", case.name);
    }

    // A cached valid symlink stops serving after TTL when retargeted outside root.
    let raw = http_get_raw(srv.addr, "/retarget.txt", &[], T).expect("GET /retarget.txt before");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"body{color:green}");

    std::fs::remove_file(root.join("retarget.txt")).expect("remove retarget");
    assert!(try_symlink_file(
        "../secret.txt",
        &root.join("retarget.txt")
    ));
    std::thread::sleep(Duration::from_millis(1100));

    let raw = http_get_raw(srv.addr, "/retarget.txt", &[], T).expect("GET /retarget.txt after");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(
        head_field(&raw, "x-rapira-target"),
        "/retarget.txt",
        "retargeted symlink must miss to php after TTL"
    );
    assert_eq!(body, b"method=GET body=");
}

#[test]
fn static_files_follow_atomic_root_symlink_deploy_and_block_old_release() {
    let work = scratch_dir();
    let r1 = work.join("r1");
    let r2 = work.join("r2");
    let r3 = work.join("r3");
    for dir in [&r1, &r2, &r3] {
        std::fs::create_dir_all(dir).expect("create release dir");
    }
    std::fs::write(r1.join("a.css"), "v1").expect("write r1 a.css");
    std::fs::write(r1.join("old.txt"), "old-secret").expect("write r1 old.txt");
    std::fs::write(r2.join("new.css"), "v2").expect("write r2 new.css");
    std::fs::create_dir_all(r2.join("a.css")).expect("create r2 a.css dir");

    let current = work.join("current");
    if !try_symlink_dir(&r1, &current) {
        return;
    }
    assert!(try_symlink_file(
        "../r1/old.txt",
        &r2.join("escape-old.txt")
    ));
    assert!(try_symlink_file("../r2/new.css", &r3.join("escape-r2.txt")));

    let swap_root = |target: &Path| {
        let tmp = work.join("current.tmp");
        let _ = std::fs::remove_dir(&tmp);
        assert!(try_symlink_dir(target, &tmp));
        std::fs::remove_dir(&current).expect("remove old root symlink");
        std::fs::rename(&tmp, &current).expect("swap current symlink");
    };

    let srv = spawn_echo_loop(&current, None);

    // Warm cached entry and cached canonical root on r1.
    let raw = http_get_raw(srv.addr, "/a.css", &[], T).expect("GET /a.css on r1");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"v1");

    // Deploy swap to r2 serves a new file immediately without waiting for TTL.
    swap_root(&r2);
    let raw = http_get_raw(srv.addr, "/new.css", &[], T).expect("GET /new.css on r2");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(head_field(&raw, "x-rapira-target"), "");
    assert_eq!(body, b"v2");

    // Symlink in r2 pointing back to r1 must miss to PHP.
    let raw = http_get_raw(srv.addr, "/escape-old.txt", &[], T).expect("GET /escape-old.txt");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(head_field(&raw, "x-rapira-target"), "/escape-old.txt");
    assert_eq!(body, b"method=GET body=");

    // After TTL, a cached file replaced by a directory must evict and miss to PHP.
    std::thread::sleep(Duration::from_millis(1100));
    let raw = http_get_raw(srv.addr, "/a.css", &[], T).expect("GET /a.css dir on r2");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(head_field(&raw, "x-rapira-target"), "/a.css");
    assert_eq!(body, b"method=GET body=");

    // Swap to r3 without requesting any file in r3 first; a symlink back to r2 misses immediately.
    swap_root(&r3);
    let raw = http_get_raw(srv.addr, "/escape-r2.txt", &[], T).expect("GET /escape-r2.txt");
    let StatusBody { status, body } = split_response(&raw);
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(head_field(&raw, "x-rapira-target"), "/escape-r2.txt");
    assert_eq!(body, b"method=GET body=");
}

/// The client gets valid cached responses. A second request returns the same validators. A conditional request returns 304 from cache. Updated content appears after the freshness window ends.
#[test]
fn cached_static_files_revalidate_over_the_wire() {
    let root = static_root(&[("app.css", "body{color:red}")]);
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php"))
        .http_extra(&format!(
            "middleware = [\"static\"]\n[http.static]\nroot = {}",
            toml_string(&root.display().to_string())
        ))
        .spawn();

    let first = http_get_raw(srv.addr, "/app.css", &[], T).expect("GET /app.css");
    let etag = head_field(&first, "etag");
    let modified = head_field(&first, "last-modified");
    assert!(!etag.is_empty(), "no etag\n{}", diagnostics(&srv));
    assert!(
        !modified.is_empty(),
        "no last-modified\n{}",
        diagnostics(&srv)
    );

    let second = http_get_raw(srv.addr, "/app.css", &[], T).expect("second GET");
    assert_eq!(head_field(&second, "etag"), etag);
    assert_eq!(head_field(&second, "last-modified"), modified);
    assert_eq!(head_field(&second, "content-type"), "text/css");
    assert_eq!(head_field(&second, "content-length"), "15");
    let text = String::from_utf8_lossy(&second);
    assert!(text.ends_with("body{color:red}"), "{text}");

    for (name, value) in [
        ("If-None-Match", etag.as_str()),
        ("If-Modified-Since", modified.as_str()),
    ] {
        let raw = http_get_raw(srv.addr, "/app.css", &[(name, value)], T).expect("conditional GET");
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 304"), "{name}: {text}");
        assert!(
            text.ends_with("\r\n\r\n"),
            "a 304 has no body: {name}: {text}"
        );
    }

    let head = http_raw_bytes(
        srv.addr,
        b"HEAD /app.css HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        T,
    )
    .expect("HEAD /app.css");
    let text = String::from_utf8_lossy(&head);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert_eq!(head_field(&head, "content-length"), "15");
    assert!(
        text.ends_with("\r\n\r\n"),
        "a HEAD response has no body: {text}"
    );
    struct HeadRange {
        name: &'static str,
        range: &'static str,
    }
    for case in [
        HeadRange {
            name: "partial",
            range: "bytes=0-3",
        },
        HeadRange {
            name: "past the end",
            range: "bytes=15-",
        },
    ] {
        let req = format!(
            "HEAD /app.css HTTP/1.1\r\nHost: localhost\r\nRange: {}\r\nConnection: close\r\n\r\n",
            case.range
        );
        let raw = http_raw_bytes(srv.addr, req.as_bytes(), T).expect(case.name);
        assert_eq!(split_response(&raw).status, 200, "{}", case.name);
        assert_eq!(head_field(&raw, "content-range"), "", "{}", case.name);
        assert_eq!(head_field(&raw, "content-length"), "15", "{}", case.name);
        assert_eq!(head_field(&raw, "etag"), etag, "{}", case.name);
        assert!(split_response(&raw).body.is_empty(), "{}", case.name);
    }

    // The new file changes both the length and the mtime, triggering cache revalidation.
    let path = root.join("app.css");
    std::fs::write(&path, "body{color:lime}").expect("rewrite");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open for mtime")
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .expect("set mtime");
    std::thread::sleep(Duration::from_millis(1100));

    let raw = http_get_raw(srv.addr, "/app.css", &[], T).expect("GET after the rewrite");
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert_eq!(head_field(&raw, "content-length"), "16");
    let reloaded = head_field(&raw, "etag");
    assert!(!reloaded.is_empty(), "no etag after the reload: {text}");
    assert_ne!(reloaded, etag);
    assert!(text.ends_with("body{color:lime}"), "{text}");
}

/// One connection serves sequential requests through the middleware chain:
/// miss to PHP, static hit, the same file from the cache, miss to PHP again.
#[test]
fn the_chain_serves_sequential_requests_on_one_connection() {
    let root = static_root(&[("app.css", "body{}")]);
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php"))
        .http_extra(&format!(
            "middleware = [\"static\"]\n[http.static]\nroot = {}",
            toml_string(&root.display().to_string())
        ))
        .spawn();
    let mut c = Conn::open(srv.addr, T).expect("connect");

    fn content_length(fields: &[(String, String)]) -> usize {
        fields
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .expect("content-length header")
    }

    c.send(b"GET /nope HTTP/1.1\r\nHost: e2e\r\n\r\n")
        .expect("first request");
    let Head { status, fields } = c.read_head(T).expect("first head");
    assert_eq!(status, 200, "\n{}", diagnostics(&srv));
    let body = c.read_n(content_length(&fields), T).expect("first body");
    assert!(body.starts_with(b"ok:"), "first body must come from php");

    c.send(b"GET /app.css HTTP/1.1\r\nHost: e2e\r\n\r\n")
        .expect("second request");
    let Head { status, fields } = c.read_head(T).expect("second head");
    assert_eq!(status, 200, "\n{}", diagnostics(&srv));
    let body = c.read_n(content_length(&fields), T).expect("second body");
    assert_eq!(body.as_slice(), b"body{}", "the hit must serve the file");

    // Only the cache answers this request; a wrong Content-Length breaks the connection.
    std::fs::remove_file(root.join("app.css")).expect("remove the served file");
    c.send(b"GET /app.css HTTP/1.1\r\nHost: e2e\r\n\r\n")
        .expect("cached request");
    let Head { status, fields } = c.read_head(T).expect("cached head");
    assert_eq!(status, 200, "\n{}", diagnostics(&srv));
    let body = c.read_n(content_length(&fields), T).expect("cached body");
    assert_eq!(body.as_slice(), b"body{}", "the cache must serve the file");

    c.send(b"GET /nope HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n")
        .expect("third request on the same connection");
    let Head { status, fields } = c.read_head(T).expect("reused connection must serve");
    assert_eq!(status, 200, "\n{}", diagnostics(&srv));
    let body = c.read_n(content_length(&fields), T).expect("third body");
    assert!(body.starts_with(b"ok:"), "third body must come from php");
}

/// Covers static routing: which paths and methods the middleware serves, which reach PHP, and which fail before PHP.
#[test]
fn static_files_route_each_request_over_the_wire() {
    let root = static_root(&[
        ("styles.css", "body{}"),
        ("data.bin", "abcdefghij"),
        ("index.html", "<h1>hi</h1>"),
        ("index.php", "<?php secret();"),
        ("Upper.PHP", "<?php upper();"),
        ("sub/index.php", "<?php sub();"),
        ("sub/index.html", "<h1>s</h1>"),
        ("assets/a.css", "a{}"),
        ("secret~1.css", "blocked file"),
        ("assets~1/a.css", "blocked directory"),
        ("secret~x.css", "allowed file"),
        ("assets~x/a.css", "allowed directory"),
        (".env", "SECRET=1"),
        (".git/config", "[core]"),
    ]);
    let has_loop = try_symlink_file("loop.css", &root.join("loop.css"));
    let srv = spawn_echo_loop(&root, None);

    struct ToPhp {
        name: &'static str,
        path: String,
    }
    let long = format!("/{}", "a".repeat(300));
    let to_php = [
        ToPhp {
            name: "forbidden extension",
            path: "/index.php".into(),
        },
        ToPhp {
            name: "forbidden extension with an encoded dot",
            path: "/index%2Ephp".into(),
        },
        ToPhp {
            name: "forbidden extension in uppercase",
            path: "/Upper.PHP".into(),
        },
        ToPhp {
            name: "forbidden extension with an encoded trailing slash",
            path: "/index.php%2F".into(),
        },
        ToPhp {
            name: "forbidden extension with two encoded trailing slashes",
            path: "/index.php%2F%2F".into(),
        },
        ToPhp {
            name: "forbidden extension in a directory with an encoded trailing slash",
            path: "/sub/index.php%2F".into(),
        },
        ToPhp {
            name: "existing file with a short-name pattern",
            path: "/secret~1.css".into(),
        },
        ToPhp {
            name: "existing file with an encoded short-name pattern",
            path: "/secret%7E1.css".into(),
        },
        ToPhp {
            name: "existing file below a short-name directory",
            path: "/assets~1/a.css".into(),
        },
        ToPhp {
            name: "existing file below an encoded short-name directory",
            path: "/assets%7E1/a.css".into(),
        },
        ToPhp {
            name: "root directory",
            path: "/".into(),
        },
        ToPhp {
            name: "directory without a trailing slash",
            path: "/assets".into(),
        },
        ToPhp {
            name: "directory with a trailing slash",
            path: "/assets/".into(),
        },
        ToPhp {
            name: "directory with index.html without a trailing slash",
            path: "/sub".into(),
        },
        ToPhp {
            name: "directory with index.html with a trailing slash",
            path: "/sub/".into(),
        },
        ToPhp {
            name: "dotfile",
            path: "/.env".into(),
        },
        ToPhp {
            name: "file in a dot directory",
            path: "/.git/config".into(),
        },
        ToPhp {
            name: "dotfile with an encoded dot",
            path: "/%2Eenv".into(),
        },
        ToPhp {
            name: "parent directory",
            path: "/../outside.txt".into(),
        },
        ToPhp {
            name: "encoded parent directory",
            path: "/%2e%2e/outside.txt".into(),
        },
        ToPhp {
            name: "segment over MAX_COMPONENT",
            path: long,
        },
        ToPhp {
            name: "NUL byte",
            path: "/a%00.css".into(),
        },
        ToPhp {
            name: "reserved DOS device NUL",
            path: "/NUL".into(),
        },
        ToPhp {
            name: "reserved DOS device NUL with extension",
            path: "/NUL.css".into(),
        },
    ];
    for case in &to_php {
        let raw = http_get_raw(srv.addr, &case.path, &[], T).expect(case.name);
        let StatusBody { status, body } = split_response(&raw);
        assert_eq!(status, 200, "{}\n{}", case.name, diagnostics(&srv));
        assert_eq!(
            head_field(&raw, "x-rapira-target"),
            case.path,
            "{} must reach php",
            case.name
        );
        assert_eq!(body, b"method=GET body=", "{}", case.name);
    }

    struct Served {
        name: &'static str,
        path: &'static str,
        body: &'static [u8],
    }
    let served = [
        Served {
            name: "index.html by its own path",
            path: "/index.html",
            body: b"<h1>hi</h1>",
        },
        Served {
            name: "file in a directory",
            path: "/assets/a.css",
            body: b"a{}",
        },
        Served {
            name: "tilde followed by a letter in a file name",
            path: "/secret~x.css",
            body: b"allowed file",
        },
        Served {
            name: "tilde followed by a letter in a directory name",
            path: "/assets~x/a.css",
            body: b"allowed directory",
        },
        Served {
            name: "query string",
            path: "/styles.css?v=2",
            body: b"body{}",
        },
    ];
    for case in &served {
        let raw = http_get_raw(srv.addr, case.path, &[], T).expect(case.name);
        let StatusBody { status, body } = split_response(&raw);
        assert_eq!(status, 200, "{}\n{}", case.name, diagnostics(&srv));
        assert_eq!(head_field(&raw, "x-rapira-target"), "", "{}", case.name);
        assert_eq!(body, case.body, "{}", case.name);
    }

    // A NUL byte in the file name sends HEAD to PHP too.
    let raw = http_raw_bytes(
        srv.addr,
        b"HEAD /a%00.css HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n",
        T,
    )
    .expect("HEAD /a%00.css");
    assert_eq!(
        split_response(&raw).status,
        200,
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "x-rapira-target"), "/a%00.css");
    assert_eq!(head_field(&raw, "content-type"), "text/plain");

    // The probe carries only the head. A lost request extension answers 500 in the http plugin.
    let raw = http_raw_bytes(
        srv.addr,
        b"GET /nope.txt HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\nContent-Length: 4\r\n\r\nping",
        T,
    )
    .expect("GET /nope.txt with a body");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"method=GET body=ping"[..]
        }
    );

    let StatusBody { status: code, body } =
        http_post(srv.addr, "/styles.css", b"text/plain", b"p", T).expect("POST /styles.css");
    assert_eq!(code, 200, "\n{}", diagnostics(&srv));
    assert_eq!(body, b"method=POST body=p");

    // RFC 9110 section 15.5.17 (https://www.rfc-editor.org/rfc/rfc9110#section-15.5.17). Content-Range formats unsatisfied ranges as "*/" plus complete length (section 14.4, https://www.rfc-editor.org/rfc/rfc9110#section-14.4).
    let raw = http_get_raw(srv.addr, "/data.bin", &[("Range", "bytes=100-200")], T)
        .expect("unsatisfiable range");
    assert_eq!(
        split_response(&raw).status,
        416,
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "content-range"), "bytes */10");
    assert_eq!(head_field(&raw, "x-rapira-target"), "");

    // The server sends the whole file for a request with more than one range.
    // https://www.rfc-editor.org/rfc/rfc9110#section-14.2
    let raw =
        http_get_raw(srv.addr, "/data.bin", &[("Range", "bytes=0-1,3-4")], T).expect("multi-range");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"abcdefghij"[..]
        },
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "content-range"), "");

    // RFC 9110 section 14.2: ignore an unknown range unit and send the full representation.
    let raw = http_get_raw(srv.addr, "/data.bin", &[("Range", "items=0-5")], T)
        .expect("unknown range unit");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"abcdefghij"[..]
        },
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "content-range"), "");

    // RFC 9110 section 14.1: range units are case-insensitive.
    let raw = http_get_raw(srv.addr, "/data.bin", &[("Range", "BYTES=0-3")], T)
        .expect("uppercase range unit");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 206,
            body: &b"abcd"[..]
        },
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "content-range"), "bytes 0-3/10");

    // RFC 9110 section 14.1.2: a suffix longer than the representation selects the whole file.
    let raw = http_get_raw(srv.addr, "/data.bin", &[("Range", "bytes=-20")], T)
        .expect("oversized suffix range");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 206,
            body: &b"abcdefghij"[..]
        },
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(head_field(&raw, "content-range"), "bytes 0-9/10");

    if has_loop {
        let raw = http_get_raw(srv.addr, "/loop.css", &[], T).expect("GET /loop.css");
        assert_eq!(
            split_response(&raw),
            StatusBody {
                status: 500,
                body: &b""[..]
            },
            "{}",
            String::from_utf8_lossy(&raw)
        );
        assert_eq!(head_field(&raw, "x-rapira-target"), "");
    }
}

/// "A recipient of an If-Range header field MUST ignore the Range header field if the If-Range condition evaluates to false" (RFC 9110 section 13.1.5, https://www.rfc-editor.org/rfc/rfc9110#section-13.1.5). Entity tags match only under strong comparison (section 8.8.3.2, https://www.rfc-editor.org/rfc/rfc9110#section-8.8.3.2).
#[test]
fn static_files_check_if_range() {
    let root = static_root(&[("data.bin", "abcdefghij")]);
    let srv = spawn_echo_loop(&root, None);
    let raw = http_get_raw(srv.addr, "/data.bin", &[], T).expect("GET /data.bin");
    let etag = head_field(&raw, "etag");
    assert!(etag.starts_with('"'), "no strong etag: {etag:?}");
    let weak = format!("W/{etag}");

    struct Case<'a> {
        name: &'static str,
        range: &'static str,
        if_range: &'a str,
        status: u16,
        content_range: &'static str,
        body: &'static [u8],
    }
    let cases = [
        Case {
            name: "current etag",
            range: "bytes=5-",
            if_range: &etag,
            status: 206,
            content_range: "bytes 5-9/10",
            body: b"fghij",
        },
        Case {
            name: "stale etag",
            range: "bytes=5-",
            if_range: "\"stale\"",
            status: 200,
            content_range: "",
            body: b"abcdefghij",
        },
        Case {
            name: "weak form of the current etag",
            range: "bytes=5-",
            if_range: &weak,
            status: 200,
            content_range: "",
            body: b"abcdefghij",
        },
        Case {
            name: "stale date",
            range: "bytes=5-",
            if_range: "Thu, 01 Jan 1970 00:00:00 GMT",
            status: 200,
            content_range: "",
            body: b"abcdefghij",
        },
        Case {
            name: "stale etag with an unsatisfiable range",
            range: "bytes=100-200",
            if_range: "\"stale\"",
            status: 200,
            content_range: "",
            body: b"abcdefghij",
        },
    ];
    for case in &cases {
        let fields = [("Range", case.range), ("If-Range", case.if_range)];
        let raw = http_get_raw(srv.addr, "/data.bin", &fields, T).expect(case.name);
        assert_eq!(
            split_response(&raw),
            StatusBody {
                status: case.status,
                body: case.body
            },
            "{}",
            case.name
        );
        assert_eq!(
            head_field(&raw, "content-range"),
            case.content_range,
            "{}",
            case.name
        );
    }
    drop(srv);
}

/// `http.static.forbid` decides which sources stay with PHP. Each case starts its own server.
#[test]
fn the_forbid_list_decides_which_sources_reach_php() {
    struct Case {
        name: &'static str,
        forbid: &'static str,
        target: &'static str,
        body: &'static [u8],
    }
    let cases = [
        Case {
            name: "an uppercase entry blocks a lowercase file",
            forbid: "[\".PHP\"]",
            target: "/index.php",
            body: b"method=GET body=",
        },
        Case {
            name: "an empty list serves the source",
            forbid: "[]",
            target: "",
            body: b"<?php secret();",
        },
    ];
    for case in &cases {
        let root = static_root(&[("index.php", "<?php secret();")]);
        let srv = spawn_echo_loop(&root, Some(case.forbid));
        let raw = http_get_raw(srv.addr, "/index.php", &[], T).expect(case.name);
        assert_eq!(
            split_response(&raw),
            StatusBody {
                status: 200,
                body: case.body
            },
            "{}\n{}",
            case.name,
            diagnostics(&srv)
        );
        assert_eq!(
            head_field(&raw, "x-rapira-target"),
            case.target,
            "{}",
            case.name
        );
        drop(srv);
    }
}

/// Each check deletes or rewrites the file after the first request, so only the HTTP cache can give the old answer. The entries expire after one second.
#[test]
fn cached_entries_answer_until_they_go_stale() {
    let big = format!(
        "{}MARKER01{}",
        "x".repeat(131_072),
        "x".repeat(262_145 - 131_072 - 8)
    );
    let root = static_root(&[
        ("memory.css", "body{}"),
        ("data.bin", "abcdefghij"),
        ("empty.css", ""),
        ("big.bin", &big),
        ("race.bin", "abcdefghij"),
        ("kept.bin", "abcdefghij"),
        ("gone.css", "body{}"),
    ]);
    let srv = spawn_echo_loop(&root, None);
    let get = |path: &str, fields: &[(&str, &str)]| {
        http_get_raw(srv.addr, path, fields, T).unwrap_or_else(|e| panic!("GET {path}: {e}"))
    };
    let head = |path: &str| {
        let req = format!("HEAD {path} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n");
        http_raw_bytes(srv.addr, req.as_bytes(), T).unwrap_or_else(|e| panic!("HEAD {path}: {e}"))
    };

    let first = get("/memory.css", &[]);
    let etag = head_field(&first, "etag");
    let modified = head_field(&first, "last-modified");
    assert!(!etag.is_empty(), "no etag\n{}", diagnostics(&srv));
    assert!(!modified.is_empty(), "no last-modified");
    std::fs::remove_file(root.join("memory.css")).expect("remove memory.css");
    let raw = get("/memory.css", &[]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"body{}"[..]
        }
    );
    assert_eq!(head_field(&raw, "x-rapira-target"), "");
    assert_eq!(head_field(&raw, "etag"), etag);
    assert_eq!(head_field(&raw, "last-modified"), modified);
    assert_eq!(head_field(&raw, "content-type"), "text/css");
    assert_eq!(head_field(&raw, "content-length"), "6");

    let first = get("/data.bin", &[]);
    let etag = head_field(&first, "etag");
    assert!(!etag.is_empty(), "no etag");
    std::fs::remove_file(root.join("data.bin")).expect("remove data.bin");
    // The range starts past the first byte, requiring a seek inside the cached body. Content-Range formats byte ranges as first-pos "-" last-pos "/" complete-length (RFC 9110 section 14.4, https://www.rfc-editor.org/rfc/rfc9110#section-14.4).
    let raw = get("/data.bin", &[("Range", "bytes=6-9")]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 206,
            body: &b"ghij"[..]
        }
    );
    assert_eq!(head_field(&raw, "content-range"), "bytes 6-9/10");
    let raw = get("/data.bin", &[("If-None-Match", &etag)]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 304,
            body: &b""[..]
        }
    );
    let raw = head("/data.bin");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b""[..]
        }
    );
    assert_eq!(head_field(&raw, "content-length"), "10");
    assert_eq!(head_field(&raw, "x-rapira-target"), "");

    // The echo loop also answers 200, so only the content-length shows the cache hit.
    assert_eq!(split_response(&get("/empty.css", &[])).status, 200);
    std::fs::remove_file(root.join("empty.css")).expect("remove empty.css");
    let raw = get("/empty.css", &[]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b""[..]
        }
    );
    assert_eq!(head_field(&raw, "content-length"), "0");
    assert_eq!(head_field(&raw, "x-rapira-target"), "");

    // A file over the 256 KiB cap gets no entry.
    let raw = get("/big.bin", &[]);
    assert_eq!(head_field(&raw, "content-length"), "262145");
    assert_eq!(head_field(&raw, "etag"), "");
    let resumed = get(
        "/big.bin",
        &[("If-Range", "\"old\""), ("Range", "bytes=10-")],
    );
    assert_eq!(split_response(&resumed).status, 200);
    assert_eq!(split_response(&resumed).body, big.as_bytes());
    let range = get("/big.bin", &[("Range", "bytes=131072-131079")]);
    assert_eq!(split_response(&range).status, 206);
    assert_eq!(
        head_field(&range, "content-range"),
        "bytes 131072-131079/262145"
    );
    assert_eq!(split_response(&range).body, b"MARKER01");
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: big.as_bytes()
        }
    );
    std::fs::remove_file(root.join("big.bin")).expect("remove big.bin");
    assert_eq!(head_field(&head("/big.bin"), "x-rapira-target"), "/big.bin");
    assert_eq!(
        head_field(&get("/big.bin", &[]), "x-rapira-target"),
        "/big.bin"
    );

    // Eight requests arrive for one cold path at the same time. Every answer matches.
    struct Answer {
        etag: String,
        body: Vec<u8>,
    }
    let gate = std::sync::Barrier::new(8);
    let answers: Vec<Answer> = std::thread::scope(|s| {
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    gate.wait();
                    let raw = get("/race.bin", &[]);
                    Answer {
                        etag: head_field(&raw, "etag"),
                        body: split_response(&raw).body.to_vec(),
                    }
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|t| t.join().expect("race thread"))
            .collect()
    });
    let first_etag = &answers[0].etag;
    for Answer { etag, body } in &answers {
        assert!(!etag.is_empty(), "no etag");
        assert_eq!(etag, first_etag);
        assert_eq!(body, b"abcdefghij");
    }

    // Both bodies have six bytes. The second write changes the mtime.
    let rewrite = root.join("rewrite.css");
    write_at(&rewrite, "aaaaaa", 1_000_000);
    let first = get("/rewrite.css", &[]);
    let rewrite_etag = head_field(&first, "etag");
    assert!(!rewrite_etag.is_empty(), "no etag");
    assert_eq!(split_response(&first).body, b"aaaaaa");
    write_at(&rewrite, "bbbbbb", 1_000_002);
    let inside = get("/rewrite.css", &[]);
    assert_eq!(head_field(&inside, "etag"), rewrite_etag);
    assert_eq!(split_response(&inside).body, b"aaaaaa");

    // Both writes keep the mtime and change the length.
    let resize = root.join("resize.css");
    write_at(&resize, "aaaaaa", 1_000_000);
    assert_eq!(split_response(&get("/resize.css", &[])).body, b"aaaaaa");
    write_at(&resize, "aaaaaaaaa", 1_000_000);

    // An in-place write can keep the file index, size, and mtime. NTFS updates the change time.
    let in_place = root.join("in-place.css");
    write_at(&in_place, "aaaaaa", 1_000_000);
    let before = get("/in-place.css", &[]);
    let etag = head_field(&before, "etag");
    assert!(!etag.is_empty());
    assert_eq!(split_response(&before).body, b"aaaaaa");

    // A rename puts a new file in place with the same mtime and the same length. The NTFS file index shows the difference.
    let swap = root.join("swap.css");
    write_at(&swap, "aaaaaa", 1_000_000);
    let first = get("/swap.css", &[]);
    let old = head_field(&first, "etag");
    assert!(!old.is_empty());
    assert_eq!(split_response(&first).body, b"aaaaaa");
    let staged = root.join("swap.css.new");
    write_at(&staged, "bbbbbb", 1_000_000);
    std::fs::rename(&staged, &swap).expect("rename over swap.css");

    assert_eq!(split_response(&get("/kept.bin", &[])).body, b"abcdefghij");

    assert_eq!(split_response(&get("/gone.css", &[])).body, b"body{}");
    std::fs::remove_file(root.join("gone.css")).expect("remove gone.css");
    let raw = get("/gone.css", &[]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"body{}"[..]
        }
    );
    assert_eq!(head_field(&raw, "x-rapira-target"), "");

    // An entry is fresh for one second (TTL in crates/middleware/static_files/src/cache.rs).
    std::thread::sleep(Duration::from_millis(1100));

    let after = get("/rewrite.css", &[]);
    assert_ne!(head_field(&after, "etag"), rewrite_etag);
    assert_eq!(split_response(&after).body, b"bbbbbb");

    let after = get("/resize.css", &[]);
    assert_eq!(head_field(&after, "content-length"), "9");
    assert_eq!(split_response(&after).body, b"aaaaaaaaa");

    write_at(&in_place, "bbbbbb", 1_000_000);
    let after = get("/in-place.css", &[("If-None-Match", &etag)]);
    assert_eq!(split_response(&after).status, 200);
    assert_eq!(split_response(&after).body, b"bbbbbb");
    assert_ne!(head_field(&after, "etag"), etag);

    let after = get("/swap.css", &[]);
    assert_eq!(split_response(&after).body, b"bbbbbb");
    let current = head_field(&after, "etag");
    assert_ne!(current, old);
    assert_eq!(head_field(&head("/swap.css"), "etag"), current);
    let stale = get(
        "/swap.css",
        &[
            ("If-None-Match", &old),
            ("If-Modified-Since", &head_field(&first, "last-modified")),
        ],
    );
    assert_eq!(
        split_response(&stale),
        StatusBody {
            status: 200,
            body: &b"bbbbbb"[..]
        }
    );
    let resumed = get("/swap.css", &[("If-Range", &old), ("Range", "bytes=3-")]);
    assert_eq!(
        split_response(&resumed),
        StatusBody {
            status: 200,
            body: &b"bbbbbb"[..]
        }
    );
    assert_eq!(
        split_response(&get("/swap.css", &[("If-Match", &old)])).status,
        412
    );

    // A HEAD revalidation reads only metadata, so the cached body stays in memory for the subsequent GET after deletion.
    assert_eq!(split_response(&head("/kept.bin")).status, 200);
    std::fs::remove_file(root.join("kept.bin")).expect("remove kept.bin");
    let raw = get("/kept.bin", &[]);
    assert_eq!(
        split_response(&raw),
        StatusBody {
            status: 200,
            body: &b"abcdefghij"[..]
        }
    );
    assert_eq!(head_field(&raw, "x-rapira-target"), "");

    let raw = get("/gone.css", &[]);
    assert_eq!(head_field(&raw, "x-rapira-target"), "/gone.css");
}

/// httpdate formats years 1970 to 9999, so the middleware serves files with out-of-range mtimes without validators.
#[test]
fn a_static_file_with_a_pre_epoch_mtime_is_served_without_validators() {
    let big = "x".repeat(300_000);
    let root = static_root(&[("old.txt", "old"), ("big.bin", &big)]);
    for name in ["old.txt", "big.bin"] {
        std::fs::File::options()
            .write(true)
            .open(root.join(name))
            .expect("open for mtime")
            .set_modified(SystemTime::UNIX_EPOCH - Duration::from_secs(3600))
            .expect("set mtime");
    }
    let srv = spawn_echo_loop(&root, None);

    struct Case<'a> {
        name: &'static str,
        method: &'static str,
        path: &'static str,
        body: &'a [u8],
        length: &'static str,
    }
    let cases = [
        Case {
            name: "GET of a file under the cache cap",
            method: "GET",
            path: "/old.txt",
            body: b"old",
            length: "3",
        },
        Case {
            name: "HEAD of a file under the cache cap",
            method: "HEAD",
            path: "/old.txt",
            body: b"",
            length: "3",
        },
        Case {
            name: "GET of a file streamed from disk",
            method: "GET",
            path: "/big.bin",
            body: big.as_bytes(),
            length: "300000",
        },
        Case {
            name: "HEAD of a file above the cache cap",
            method: "HEAD",
            path: "/big.bin",
            body: b"",
            length: "300000",
        },
    ];
    for case in &cases {
        let req = format!(
            "{} {} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n",
            case.method, case.path
        );
        let raw = http_raw_bytes(srv.addr, req.as_bytes(), T).expect(case.name);
        assert!(
            !raw.is_empty(),
            "{}: empty reply\n{}",
            case.name,
            diagnostics(&srv)
        );
        assert_eq!(
            split_response(&raw),
            StatusBody {
                status: 200,
                body: case.body
            },
            "{}",
            case.name
        );
        assert_eq!(
            head_field(&raw, "content-length"),
            case.length,
            "{}",
            case.name
        );
        assert_eq!(head_field(&raw, "last-modified"), "", "{}", case.name);
        assert_eq!(head_field(&raw, "etag"), "", "{}", case.name);
        assert_eq!(head_field(&raw, "x-rapira-target"), "", "{}", case.name);
    }
}

#[test]
fn a_bad_static_root_refuses_to_boot() {
    enum Root {
        Missing,
        File,
    }
    struct Case {
        name: &'static str,
        root: Root,
        log: &'static str,
    }
    let cases = [
        Case {
            name: "missing",
            root: Root::Missing,
            log: "is not accessible",
        },
        Case {
            name: "not a directory",
            root: Root::File,
            log: "is not a directory",
        },
    ];
    for case in cases {
        let dir = scratch_dir();
        let root = dir.join("root");
        match case.root {
            Root::Missing => {}
            Root::File => std::fs::write(&root, "x").expect("write file root"),
        }
        let Exited { status, log } =
            Spawn::http(Mode::Dispatcher, fixture_path("shared/echo-worker.php"))
                .http_extra(&format!(
                    "middleware = [\"static\"]\n[http.static]\nroot = {}",
                    toml_string(&root.display().to_string())
                ))
                .boot_failure();
        assert_eq!(status.code(), Some(1), "{}: {log}", case.name);
        assert!(
            log.contains("http.static.root") && log.contains(case.log),
            "{}: {log}",
            case.name
        );
    }
}

#[test]
fn large_static_file_modified_mid_stream_aborts_cleanly() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    struct Case {
        name: &'static str,
        size: u64,
        new_len: u64,
    }
    const SIZE: u64 = 8 * 1024 * 1024;
    let cases = [
        Case {
            name: "trunc.bin",
            size: SIZE - 17,
            new_len: 64 * 1024,
        },
        Case {
            name: "grow.bin",
            size: SIZE - 17,
            new_len: SIZE,
        },
        Case {
            name: "grow-aligned.bin",
            size: SIZE,
            new_len: SIZE + 1,
        },
    ];
    let root = scratch_dir();
    let clean_path = root.join("clean.bin");
    let clean_bytes = vec![b'z'; 400 * 1024];
    std::fs::write(&clean_path, &clean_bytes).expect("write clean.bin");

    let srv = spawn_echo_loop(&root, None);

    for Case {
        name,
        size,
        new_len,
    } in cases
    {
        let target = format!("/{name}");
        let file_path = root.join(name);
        let file = std::fs::File::create(&file_path).expect(name);
        file.set_len(size).expect(name);
        let mut client = TcpStream::connect_timeout(&srv.addr, T).expect("connect");
        client.set_read_timeout(Some(T)).expect("read timeout");
        client.set_write_timeout(Some(T)).expect("write timeout");
        // Cap the receive window above one loopback segment (64 KiB) to avoid delayed-ACK stalls while holding the stream open before file mutation.
        socket2::SockRef::from(&client)
            .set_recv_buffer_size(256 * 1024)
            .expect("set SO_RCVBUF");
        write!(
            client,
            "GET {target} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n"
        )
        .expect("send request");
        client.flush().expect("flush request");

        let mut prefix = [0u8; 4096];
        client
            .read_exact(&mut prefix)
            .expect("read head and prefix");
        assert!(prefix.starts_with(b"HTTP/1.1 200 "));
        let head_end = prefix
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("response head");
        assert!(head_end + 4 < prefix.len());
        let expected_cl = format!("content-length: {size}");
        assert!(
            String::from_utf8_lossy(&prefix[..head_end])
                .to_ascii_lowercase()
                .contains(&expected_cl),
            "{target}: missing {expected_cl}"
        );

        file.set_len(new_len).expect("resize file");

        let mut rest = Vec::new();
        match client.read_to_end(&mut rest) {
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                ) => {}
            Err(e) => panic!("{target}: expected clean abort, got {e:?}"),
        }
        let total = (prefix.len() - head_end - 4) + rest.len();
        assert!(
            total < size as usize,
            "{target}: expected aborted transfer < {size}, got {total}"
        );
    }

    let ok = http_get(srv.addr, "/clean.bin", T).expect("GET /clean.bin after aborts");
    assert_eq!(ok.status, 200, "{}", diagnostics(&srv));
    assert_eq!(ok.body.len(), clean_bytes.len());
}

/// A dispatcher pool over the echo loop behind the static middleware on `root`. The echo loop sets `x-rapira-target` and echoes the method and body, making PHP answers visible. `forbid` holds the TOML value of `http.static.forbid`, or None to omit the key.
fn spawn_echo_loop(root: &Path, forbid: Option<&str>) -> Server {
    let mut keys = format!(
        "middleware = [\"static\"]\n[http.static]\nroot = {}",
        toml_string(&root.display().to_string())
    );
    if let Some(forbid) = forbid {
        keys += &format!("\nforbid = {forbid}");
    }
    Spawn::http(Mode::Dispatcher, fixture("dispatcher/echo-loop-worker.php"))
        .http_extra(&keys)
        .spawn()
}

fn split_response(raw: &[u8]) -> StatusBody<&[u8]> {
    parse_status_and_body(raw).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(raw)))
}

/// Use whole seconds so timestamps match FAT/NTFS 1-second or truncated mtimes cleanly.
fn write_at(path: &Path, contents: &str, mtime_secs: u64) {
    std::fs::write(path, contents).expect("write static file");
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open for mtime")
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime_secs))
        .expect("set mtime");
}
