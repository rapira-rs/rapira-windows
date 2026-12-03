use anyhow::{Context, bail};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod listen;
mod log;
mod pool;
mod server;

pub use log::{LogFormat, LogLevel, LogSettings, resolve_log};
pub use pool::{ExecutionClock, Mode, PoolSection, PoolSettings, check_entrypoint, resolve_pool};
pub use server::{ServerSection, ServerSettings, resolve_server};

/// Resolves `value` against `dir`. An empty string counts as absent.
/// Paths under `/app` preserve `..` segments for symlink resolution and avoid `std::path::absolute` drive prefixes on Windows.
pub fn opt_path(dir: &Path, value: Option<&str>) -> std::io::Result<Option<PathBuf>> {
    let Some(v) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if rapira_bundle::is_vfs_path(Path::new(v)) || rapira_bundle::is_vfs_path(dir) {
        return Ok(Some(rapira_bundle::resolve_under_vfs(dir, v)));
    }
    let clean_dir = rapira_bundle::strip_verbatim(dir);
    std::path::absolute(clean_dir.join(v)).map(Some)
}

/// `{table}.listen`, or `default` when the key is absent.
pub fn parse_listen(
    table: &str,
    raw: Option<&str>,
    default: SocketAddr,
) -> anyhow::Result<SocketAddr> {
    match raw {
        Some(s) => parse_required_listen(table, s),
        None => Ok(default),
    }
}

/// Parses a required `{table}.listen` value.
pub fn parse_required_listen(table: &str, raw: &str) -> anyhow::Result<SocketAddr> {
    listen::parse(raw).with_context(|| format!("invalid {table}.listen `{raw}`"))
}

/// A `_secs` key that must be at least 1 and at most `MAX_TIMEOUT_SECS`.
pub fn nonzero_timeout(table: &str, key: &str, secs: u64) -> anyhow::Result<Duration> {
    if secs == 0 {
        bail!("{table}.{key} must be at least 1");
    }
    capped_timeout(table, key, secs)
}

/// Caps each timeout before the server computes its deadline.
const MAX_TIMEOUT_SECS: u64 = 86_400;

pub fn capped_timeout(table: &str, key: &str, secs: u64) -> anyhow::Result<Duration> {
    if secs > MAX_TIMEOUT_SECS {
        bail!("{table}.{key} {secs} is too large (max {MAX_TIMEOUT_SECS})");
    }
    Ok(Duration::from_secs(secs))
}

/// One built-in pipeline stage (HTTP middleware or gRPC interceptor) validated against its config list.
pub struct Stage {
    pub name: &'static str,
    pub configured: bool,
    pub requires_table: bool,
}

/// Validates a stage list against its configured subtables: rejects duplicates, missing required tables, unknown names, and unreferenced tables.
pub fn check_stages(
    table: &str,
    key: &str,
    kind: &str,
    list: &[String],
    stages: &[Stage],
) -> anyhow::Result<()> {
    for (i, name) in list.iter().enumerate() {
        if list[..i].contains(name) {
            bail!("{table}.{key} lists \"{name}\" twice");
        }
    }

    for name in list {
        match stages.iter().find(|s| s.name == name.as_str()) {
            Some(stage) if stage.requires_table && !stage.configured => {
                bail!("{table}.{key} lists \"{name}\" but [{table}.{name}] is missing");
            }
            Some(_) => {}
            None => {
                let known: Vec<String> = stages.iter().map(|s| format!("\"{}\"", s.name)).collect();
                bail!(
                    "{table}.{key} entry \"{name}\" is unknown; known {kind}: {}",
                    known.join(", ")
                );
            }
        }
    }

    for stage in stages {
        if stage.configured && !list.iter().any(|n| n == stage.name) {
            bail!(
                "[{table}.{}] is configured but {table}.{key} does not list \"{}\"",
                stage.name,
                stage.name
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn opt_path_resolves_host_and_vfs_paths() {
        struct Case {
            name: &'static str,
            dir: &'static str,
            value: Option<&'static str>,
            want: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "absent value",
                dir: "C:/w",
                value: None,
                want: None,
            },
            Case {
                name: "empty value counts as absent",
                dir: "C:/w",
                value: Some(""),
                want: None,
            },
            Case {
                name: "relative host path",
                dir: "C:/w",
                value: Some("public/index.php"),
                want: Some("C:/w/public/index.php"),
            },
            Case {
                name: "verbatim host dir strips prefix before joining relative path",
                dir: r"\\?\C:\app",
                value: Some("public/index.php"),
                want: Some(r"C:\app\public\index.php"),
            },
            Case {
                name: "verbatim UNC host dir strips prefix before joining relative path",
                dir: r"\\?\UNC\server\share\app",
                value: Some("public/index.php"),
                want: Some(r"\\server\share\app\public\index.php"),
            },
            Case {
                name: "direct vfs path under host dir",
                dir: "C:/w",
                value: Some("/app/public/index.php"),
                want: Some("/app/public/index.php"),
            },
            Case {
                name: "direct vfs path with backslashes",
                dir: "C:/w",
                value: Some(r"\app\public\index.php"),
                want: Some("/app/public/index.php"),
            },
            Case {
                name: "vfs mount root",
                dir: "C:/w",
                value: Some("/app/"),
                want: Some("/app"),
            },
            Case {
                name: "vfs preserves parent segments for symlink resolution",
                dir: "C:/w",
                value: Some("/app/./sub/../a.php"),
                want: Some("/app/sub/../a.php"),
            },
            Case {
                name: "vfs escape under host dir resolves on host",
                dir: "C:/w",
                value: Some("/app/../../a.php"),
                want: Some("C:/a.php"),
            },
            Case {
                name: "relative path under vfs dir",
                dir: "/app",
                value: Some("public/index.php"),
                want: Some("/app/public/index.php"),
            },
            Case {
                name: "relative parent traversal inside vfs subdir preserves dots",
                dir: r"\app\config",
                value: Some(r"..\public\index.php"),
                want: Some("/app/config/../public/index.php"),
            },
            Case {
                name: "relative parent traversal past vfs root is not clamped",
                dir: "/app",
                value: Some("../../host.php"),
                want: Some("/app/../../host.php"),
            },
            Case {
                name: "explicit drive path under vfs dir stays on host",
                dir: "/app",
                value: Some("C:/temp/uploads"),
                want: Some("C:/temp/uploads"),
            },
            Case {
                name: "sibling /app2 prefix is not vfs",
                dir: "C:/w",
                value: Some("/app2/index.php"),
                want: Some("C:/app2/index.php"),
            },
        ];
        for case in cases {
            let got = opt_path(Path::new(case.dir), case.value).unwrap();
            assert_eq!(got, case.want.map(PathBuf::from), "{}", case.name);
        }
    }

    #[test]
    fn parse_listen_resolves_optional_and_required_addresses() {
        struct Case {
            name: &'static str,
            raw: Option<&'static str>,
            want: SocketAddr,
        }
        let default = SocketAddr::from((Ipv4Addr::LOCALHOST, 8000));
        let cases = [
            Case {
                name: "explicit tcp address",
                raw: Some("0.0.0.0:9000"),
                want: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 9000)),
            },
            Case {
                name: "port-only tcp address",
                raw: Some(":8080"),
                want: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
            },
            Case {
                name: "absent key uses default",
                raw: None,
                want: default,
            },
        ];
        for case in cases {
            let got = parse_listen("http", case.raw, default).unwrap();
            assert_eq!(got, case.want, "{}", case.name);
        }
        let err = parse_required_listen("observability", "unix:/run/obs.sock")
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid observability.listen"), "{err}");
    }

    #[test]
    fn check_stages_enforces_list_and_table_rules() {
        struct StageCase {
            name: &'static str,
            list: &'static [&'static str],
            static_cfg: bool,
            compress_cfg: bool,
            error: Option<&'static str>,
        }
        let cases = [
            StageCase {
                name: "empty list with no tables",
                list: &[],
                static_cfg: false,
                compress_cfg: false,
                error: None,
            },
            StageCase {
                name: "optional table stage allowed without table",
                list: &["compress"],
                static_cfg: false,
                compress_cfg: false,
                error: None,
            },
            StageCase {
                name: "duplicate precedes unknown and missing table",
                list: &["unknown", "static", "static"],
                static_cfg: false,
                compress_cfg: false,
                error: Some("http.middleware lists \"static\" twice"),
            },
            StageCase {
                name: "missing required table",
                list: &["static"],
                static_cfg: false,
                compress_cfg: false,
                error: Some("http.middleware lists \"static\" but [http.static] is missing"),
            },
            StageCase {
                name: "unknown stage lists known names",
                list: &["bogus"],
                static_cfg: false,
                compress_cfg: false,
                error: Some(
                    "http.middleware entry \"bogus\" is unknown; known middleware: \"static\", \"compress\"",
                ),
            },
            StageCase {
                name: "configured table absent from list",
                list: &[],
                static_cfg: false,
                compress_cfg: true,
                error: Some(
                    "[http.compress] is configured but http.middleware does not list \"compress\"",
                ),
            },
        ];
        for case in cases {
            let list: Vec<String> = case.list.iter().map(|s| (*s).to_owned()).collect();
            let stages = [
                Stage {
                    name: "static",
                    configured: case.static_cfg,
                    requires_table: true,
                },
                Stage {
                    name: "compress",
                    configured: case.compress_cfg,
                    requires_table: false,
                },
            ];
            let res = check_stages("http", "middleware", "middleware", &list, &stages);
            match case.error {
                None => assert!(res.is_ok(), "{}: {res:?}", case.name),
                Some(want) => {
                    let err = res.expect_err(case.name).to_string();
                    assert_eq!(err, want, "{}", case.name);
                }
            }
        }
    }
}
