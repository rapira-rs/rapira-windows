//! Configuration resolution for `driver = "redis"`.

use std::fmt;
use std::num::NonZero;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rapira_kv_driver::StorageLimits;
use redis::{ConnectionAddr, ConnectionInfo, IntoConnectionInfo, ProtocolVersion, TlsMode};
use serde::Deserialize;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 2_000;
const MAX_TIMEOUT_MS: u64 = 86_400_000;
const DEFAULT_KEY_LIMIT_BYTES: usize = 512 * 1024;
const REDIS_VALUE_LIMIT_MB: usize = 512;
const MIB: usize = 1024 * 1024;

/// Driver-specific keys of a `[kv.<name>]` table with `driver = "redis"`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub url: Option<String>,
    pub cluster: Option<Vec<String>>,
    pub sentinel: Option<Vec<String>>,
    pub service_name: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub db: Option<i64>,
    pub prefix: Option<String>,
    pub timeout_ms: Option<NonZero<u64>>,
    pub connect_timeout_ms: Option<NonZero<u64>>,
    pub resp3: Option<bool>,
    pub key_limit_bytes: Option<NonZero<usize>>,
    pub value_limit_mb: Option<NonZero<usize>>,
}

#[derive(Clone)]
pub enum Topology {
    Standalone(ConnectionInfo),
    Cluster(Vec<ConnectionInfo>),
    Sentinel {
        sentinels: Vec<ConnectionInfo>,
        service_name: String,
        username: Option<String>,
        password: Option<String>,
        db: i64,
        resp3: bool,
        tls_mode: Option<TlsMode>,
    },
}

impl fmt::Debug for Topology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Standalone(info) => f.debug_tuple("Standalone").field(info).finish(),
            Self::Cluster(nodes) => f.debug_tuple("Cluster").field(nodes).finish(),
            Self::Sentinel {
                sentinels,
                service_name,
                username,
                password,
                db,
                resp3,
                tls_mode,
            } => f
                .debug_struct("Sentinel")
                .field("sentinels", sentinels)
                .field("service_name", service_name)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "<redacted>"))
                .field("db", db)
                .field("resp3", resp3)
                .field("tls_mode", tls_mode)
                .finish(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub topology: Topology,
    pub prefix: Vec<u8>,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub limits: StorageLimits,
}

fn parse_ms(table: &str, key: &str, value: Option<NonZero<u64>>, default: u64) -> Result<Duration> {
    let ms = value.map_or(default, NonZero::get);
    ensure!(
        ms <= MAX_TIMEOUT_MS,
        "{table}.{key} {ms} is too large (max {MAX_TIMEOUT_MS})"
    );
    Ok(Duration::from_millis(ms))
}

fn parse_url(table: &str, key: &str, raw: &str) -> Result<ConnectionInfo> {
    ensure!(!raw.is_empty(), "{table}.{key} must not be empty");
    raw.into_connection_info()
        .with_context(|| format!("invalid {table}.{key}"))
}

fn addr_tls_mode(addr: &ConnectionAddr) -> Option<TlsMode> {
    match addr {
        ConnectionAddr::TcpTls { insecure: true, .. } => Some(TlsMode::Insecure),
        ConnectionAddr::TcpTls {
            insecure: false, ..
        } => Some(TlsMode::Secure),
        _ => None,
    }
}

fn sentinel_tls_mode(table: &str, sentinels: &[ConnectionInfo]) -> Result<Option<TlsMode>> {
    let first = sentinels
        .first()
        .and_then(|info| addr_tls_mode(info.addr()));
    for info in sentinels.iter().skip(1) {
        ensure!(
            addr_tls_mode(info.addr()) == first,
            "{table}.sentinel URLs must use the same TLS mode"
        );
    }
    Ok(first)
}

fn apply_redis_overrides(info: ConnectionInfo, section: &Section) -> ConnectionInfo {
    let mut redis = info.redis_settings().clone();
    if let Some(u) = &section.username {
        redis = redis.set_username(u);
    }
    if let Some(p) = &section.password {
        redis = redis.set_password(p);
    }
    if let Some(db) = section.db {
        redis = redis.set_db(db);
    }
    match section.resp3 {
        Some(true) => redis = redis.set_protocol(ProtocolVersion::RESP3),
        Some(false) => redis = redis.set_protocol(ProtocolVersion::RESP2),
        None => {}
    }
    info.set_redis_settings(redis)
}

pub fn resolve(storage_name: &str, section: Section) -> Result<Settings> {
    let table = format!("kv.{storage_name}");

    let mode_count = usize::from(section.url.is_some())
        + usize::from(section.cluster.is_some())
        + usize::from(section.sentinel.is_some());
    if mode_count == 0 {
        bail!("{table} requires one of `url`, `cluster`, or `sentinel`");
    }
    if mode_count > 1 {
        bail!("{table} must configure only one of `url`, `cluster`, or `sentinel`");
    }

    if let Some(db) = section.db {
        ensure!(db >= 0, "{table}.db must be greater than or equal to 0");
    }

    let timeout = parse_ms(&table, "timeout_ms", section.timeout_ms, DEFAULT_TIMEOUT_MS)?;
    let connect_timeout = parse_ms(
        &table,
        "connect_timeout_ms",
        section.connect_timeout_ms,
        DEFAULT_CONNECT_TIMEOUT_MS,
    )?;

    let max_key_len = section
        .key_limit_bytes
        .map_or(DEFAULT_KEY_LIMIT_BYTES, NonZero::get);
    let value_limit_mb = section
        .value_limit_mb
        .map_or(REDIS_VALUE_LIMIT_MB, NonZero::get);
    ensure!(
        value_limit_mb <= REDIS_VALUE_LIMIT_MB,
        "{table}.value_limit_mb {value_limit_mb} exceeds Redis string limit ({REDIS_VALUE_LIMIT_MB})"
    );
    let max_value_len = value_limit_mb * MIB;

    let topology = if let Some(url) = &section.url {
        ensure!(
            section.service_name.is_none(),
            "{table}.service_name applies to sentinel mode only"
        );
        let info = parse_url(&table, "url", url)?;
        Topology::Standalone(apply_redis_overrides(info, &section))
    } else if let Some(cluster) = &section.cluster {
        ensure!(
            section.service_name.is_none(),
            "{table}.service_name applies to sentinel mode only"
        );
        ensure!(
            section.db.is_none(),
            "{table}.db is not supported in cluster mode"
        );
        ensure!(!cluster.is_empty(), "{table}.cluster must not be empty");
        let mut nodes = Vec::with_capacity(cluster.len());
        for (idx, raw) in cluster.iter().enumerate() {
            let info = parse_url(&table, &format!("cluster[{idx}]"), raw)?;
            nodes.push(apply_redis_overrides(info, &section));
        }
        // redis-rs skips a credential check when the first seed omits that field.
        // https://docs.rs/redis/1.8.5/src/redis/cluster_handling/client.rs.html#458-539
        let first = nodes[0].redis_settings();
        for node in &nodes[1..] {
            ensure!(
                node.redis_settings().username() == first.username(),
                "invalid {table}.cluster: Cannot use different username among initial nodes"
            );
            ensure!(
                node.redis_settings().password() == first.password(),
                "invalid {table}.cluster: Cannot use different password among initial nodes"
            );
        }
        redis::cluster::ClusterClientBuilder::new(nodes.clone())
            .build()
            .with_context(|| format!("invalid {table}.cluster"))?;
        Topology::Cluster(nodes)
    } else {
        let sentinel = section.sentinel.expect("checked mode_count == 1");
        ensure!(!sentinel.is_empty(), "{table}.sentinel must not be empty");
        let service_name = match section.service_name {
            Some(s) if !s.is_empty() => s,
            _ => bail!("{table}.service_name is required in sentinel mode"),
        };
        let mut sentinels = Vec::with_capacity(sentinel.len());
        for (idx, raw) in sentinel.iter().enumerate() {
            sentinels.push(parse_url(&table, &format!("sentinel[{idx}]"), raw)?);
        }
        let tls_mode = sentinel_tls_mode(&table, &sentinels)?;
        Topology::Sentinel {
            sentinels,
            service_name,
            username: section.username,
            password: section.password,
            db: section.db.unwrap_or(0),
            resp3: section.resp3.unwrap_or(false),
            tls_mode,
        }
    };

    Ok(Settings {
        topology,
        prefix: section.prefix.unwrap_or_default().into_bytes(),
        timeout,
        connect_timeout,
        limits: StorageLimits {
            max_key_len,
            max_value_len,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_applies_overrides_and_accepts_matching_seeds() {
        struct Case {
            toml: &'static str,
            want: ProtocolVersion,
        }
        let cases = [
            Case {
                toml: "cluster = [\"redis://a/?protocol=resp3\", \"redis://b\"]\nresp3 = false",
                want: ProtocolVersion::RESP2,
            },
            Case {
                toml: "cluster = [\"redis://a\", \"redis://b/?protocol=resp3\"]\nresp3 = true",
                want: ProtocolVersion::RESP3,
            },
            Case {
                toml: "cluster = [\"redis://a/?protocol=resp3\"]",
                want: ProtocolVersion::RESP3,
            },
            Case {
                toml: "cluster = [\"rediss://a/4\", \"rediss://b\"]",
                want: ProtocolVersion::RESP2,
            },
            Case {
                toml: "cluster = [\"redis://a/?protocol=resp3\", \"redis://b/?protocol=resp3\"]",
                want: ProtocolVersion::RESP3,
            },
            Case {
                toml: "cluster = [\"redis://u1:p1@a\", \"redis://u2:p2@b\"]\nusername = \"app\"\npassword = \"pw\"",
                want: ProtocolVersion::RESP2,
            },
        ];
        for case in cases {
            let settings = resolve("sessions", toml::from_str(case.toml).unwrap()).unwrap();
            let Topology::Cluster(nodes) = settings.topology else {
                panic!("expected cluster topology");
            };
            assert!(
                nodes
                    .iter()
                    .all(|n| n.redis_settings().protocol() == case.want),
                "{}",
                case.toml
            );
        }
    }

    #[test]
    fn standalone_resolves_defaults_and_overrides() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            prefix: &'static [u8],
            timeout_ms: u64,
            connect_timeout_ms: u64,
            limits: StorageLimits,
            db: i64,
            protocol: ProtocolVersion,
            tls: bool,
        }
        let cases = [
            Case {
                name: "keep the database and protocol from the URL",
                toml: "url = \"valkey://cache/1?protocol=resp3\"\nprefix = \"sess:\"",
                prefix: b"sess:",
                timeout_ms: 5000,
                connect_timeout_ms: 2000,
                limits: StorageLimits {
                    max_key_len: 512 * 1024,
                    max_value_len: 512 * MIB,
                },
                db: 1,
                protocol: ProtocolVersion::RESP3,
                tls: false,
            },
            Case {
                name: "override the URL and accept the timeout bounds",
                toml: "url = \"valkeys://cache/1?protocol=resp3\"\ndb = 2\nresp3 = false\n\
                       timeout_ms = 86400000\nconnect_timeout_ms = 1\nkey_limit_bytes = 256\nvalue_limit_mb = 4",
                prefix: b"",
                timeout_ms: 86_400_000,
                connect_timeout_ms: 1,
                limits: StorageLimits {
                    max_key_len: 256,
                    max_value_len: 4 * MIB,
                },
                db: 2,
                protocol: ProtocolVersion::RESP2,
                tls: true,
            },
            Case {
                name: "enable RESP3 on a TLS connection",
                toml: "url = \"rediss://cache\"\nresp3 = true\ntimeout_ms = 1\nconnect_timeout_ms = 86400000",
                prefix: b"",
                timeout_ms: 1,
                connect_timeout_ms: 86_400_000,
                limits: StorageLimits {
                    max_key_len: 512 * 1024,
                    max_value_len: 512 * MIB,
                },
                db: 0,
                protocol: ProtocolVersion::RESP3,
                tls: true,
            },
        ];

        for case in cases {
            let got = resolve("sessions", toml::from_str(case.toml).unwrap()).expect(case.name);
            let Topology::Standalone(info) = got.topology else {
                panic!("{}: expected standalone topology", case.name);
            };
            assert_eq!(got.prefix, case.prefix, "{}", case.name);
            assert_eq!(
                got.timeout,
                Duration::from_millis(case.timeout_ms),
                "{}",
                case.name
            );
            assert_eq!(
                got.connect_timeout,
                Duration::from_millis(case.connect_timeout_ms),
                "{}",
                case.name
            );
            assert_eq!(got.limits, case.limits, "{}", case.name);
            assert_eq!(info.redis_settings().db(), case.db, "{}", case.name);
            assert_eq!(
                info.redis_settings().protocol(),
                case.protocol,
                "{}",
                case.name
            );
            assert_eq!(
                matches!(info.addr(), ConnectionAddr::TcpTls { .. }),
                case.tls,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn redis_config_rejects_invalid_topologies_and_limits() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            want_err: &'static str,
        }
        let cases = [
            Case {
                name: "zero operation timeout",
                toml: "url = \"redis://cache\"\ntimeout_ms = 0",
                want_err: "expected a nonzero u64",
            },
            Case {
                name: "zero connection timeout",
                toml: "url = \"redis://cache\"\nconnect_timeout_ms = 0",
                want_err: "expected a nonzero u64",
            },
            Case {
                name: "operation timeout over one day",
                toml: "url = \"redis://cache\"\ntimeout_ms = 86400001",
                want_err: "kv.sessions.timeout_ms 86400001 is too large",
            },
            Case {
                name: "connection timeout over one day",
                toml: "url = \"redis://cache\"\nconnect_timeout_ms = 86400001",
                want_err: "kv.sessions.connect_timeout_ms 86400001 is too large",
            },
            Case {
                name: "empty cluster",
                toml: "cluster = []",
                want_err: "kv.sessions.cluster must not be empty",
            },
            Case {
                name: "cluster rejects mixed plain and tls seeds",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"rediss://127.0.0.1:7002\"]\n",
                want_err: "Cannot use different TLS modes among initial nodes",
            },
            Case {
                name: "cluster rejects mixed secure and insecure tls seeds",
                toml: "cluster = [\"rediss://127.0.0.1:7001\", \"rediss://127.0.0.1:7002/#insecure\"]\n",
                want_err: "Cannot use different TLS modes among initial nodes",
            },
            Case {
                name: "cluster rejects mixed url protocols when resp3 is unset",
                toml: "cluster = [\"redis://127.0.0.1:7001/?protocol=resp3\", \"redis://127.0.0.1:7002\"]\n",
                want_err: "Cannot use different protocol among initial nodes",
            },
            Case {
                name: "cluster rejects unix socket seed",
                toml: "cluster = [\"redis+unix:///run/redis.sock\"]\n",
                want_err: "invalid kv.sessions.cluster[0]",
            },
            Case {
                name: "cluster rejects mixed usernames when unset",
                toml: "cluster = [\"redis://u1@127.0.0.1:7001\", \"redis://u2@127.0.0.1:7002\"]\n",
                want_err: "Cannot use different username among initial nodes",
            },
            Case {
                name: "cluster rejects username only on first seed when unset",
                toml: "cluster = [\"redis://u1@127.0.0.1:7001\", \"redis://127.0.0.1:7002\"]\n",
                want_err: "Cannot use different username among initial nodes",
            },
            Case {
                name: "cluster rejects username only on later seed when unset",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"redis://u2@127.0.0.1:7002\"]\n",
                want_err: "Cannot use different username among initial nodes",
            },
            Case {
                name: "cluster rejects mixed passwords when unset",
                toml: "cluster = [\"redis://app:p1@127.0.0.1:7001\", \"redis://app:p2@127.0.0.1:7002\"]\n",
                want_err: "Cannot use different password among initial nodes",
            },
            Case {
                name: "cluster rejects password only on first seed when unset",
                toml: "cluster = [\"redis://app:p1@127.0.0.1:7001\", \"redis://app@127.0.0.1:7002\"]\n",
                want_err: "Cannot use different password among initial nodes",
            },
            Case {
                name: "cluster rejects password only on later seed when unset",
                toml: "cluster = [\"redis://app@127.0.0.1:7001\", \"redis://app:p2@127.0.0.1:7002\"]\n",
                want_err: "Cannot use different password among initial nodes",
            },
            Case {
                name: "cluster rejects db only on later seed",
                toml: "cluster = [\"redis://a:7001\", \"redis://b:7002/4\"]\n",
                want_err: "Cannot use different database among initial nodes",
            },
            Case {
                name: "cluster rejects different seed databases",
                toml: "cluster = [\"redis://a:7001/4\", \"redis://b:7002/5\"]\n",
                want_err: "Cannot use different database among initial nodes",
            },
            Case {
                name: "empty sentinel",
                toml: "sentinel = []",
                want_err: "kv.sessions.sentinel must not be empty",
            },
            Case {
                name: "Windows rejects Unix sockets",
                toml: "url = \"redis+unix:///run/redis.sock\"\n",
                want_err: "invalid kv.sessions.url",
            },
            Case {
                name: "sentinel rejects mixed tls and plain urls",
                toml: "sentinel = [\"rediss://s1:26379\", \"redis://s2:26379\"]\nservice_name = \"mymaster\"\n",
                want_err: "kv.sessions.sentinel URLs must use the same TLS mode",
            },
            Case {
                name: "sentinel rejects mixed secure and insecure tls urls",
                toml: "sentinel = [\"rediss://s1:26379\", \"rediss://s2:26379/#insecure\"]\nservice_name = \"mymaster\"\n",
                want_err: "kv.sessions.sentinel URLs must use the same TLS mode",
            },
            Case {
                name: "missing topology",
                toml: "prefix = \"a:\"\n",
                want_err: "kv.sessions requires one of `url`, `cluster`, or `sentinel`",
            },
            Case {
                name: "conflicting topologies",
                toml: "url = \"redis://127.0.0.1:6379\"\ncluster = [\"redis://127.0.0.1:7001\"]\n",
                want_err: "kv.sessions must configure only one of `url`, `cluster`, or `sentinel`",
            },
            Case {
                name: "cluster rejects db",
                toml: "cluster = [\"redis://127.0.0.1:7001\"]\ndb = 1\n",
                want_err: "kv.sessions.db is not supported in cluster mode",
            },
            Case {
                name: "sentinel requires service_name",
                toml: "sentinel = [\"redis://127.0.0.1:26379\"]\n",
                want_err: "kv.sessions.service_name is required in sentinel mode",
            },
            Case {
                name: "standalone rejects service_name",
                toml: "url = \"redis://127.0.0.1:6379\"\nservice_name = \"mymaster\"\n",
                want_err: "kv.sessions.service_name applies to sentinel mode only",
            },
            Case {
                name: "negative db rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\ndb = -1\n",
                want_err: "kv.sessions.db must be greater than or equal to 0",
            },
            Case {
                name: "value_limit_mb above 512 rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nvalue_limit_mb = 513\n",
                want_err: "kv.sessions.value_limit_mb 513 exceeds Redis string limit (512)",
            },
            Case {
                name: "unknown key rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nbogus = 1\n",
                want_err: "unknown field `bogus`",
            },
        ];

        for case in cases {
            let err = toml::from_str::<Section>(case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|s| resolve("sessions", s))
                .expect_err(case.name);
            let text = format!("{err:#}");
            assert!(text.contains(case.want_err), "{}: {text}", case.name);
        }
    }

    #[test]
    fn sentinel_derives_tls_mode_from_urls() {
        let secure: Section = toml::from_str(
            "sentinel = [\"rediss://s1:26379\", \"rediss://s2:26379\"]\nservice_name = \"m\"\n",
        )
        .unwrap();
        let secure_settings = resolve("sessions", secure).unwrap();
        assert!(matches!(
            secure_settings.topology,
            Topology::Sentinel {
                tls_mode: Some(TlsMode::Secure),
                ..
            }
        ));

        let insecure: Section =
            toml::from_str("sentinel = [\"rediss://s1:26379/#insecure\"]\nservice_name = \"m\"\n")
                .unwrap();
        let insecure_settings = resolve("sessions", insecure).unwrap();
        assert!(matches!(
            insecure_settings.topology,
            Topology::Sentinel {
                tls_mode: Some(TlsMode::Insecure),
                ..
            }
        ));

        let plain: Section =
            toml::from_str("sentinel = [\"redis://s1:26379\"]\nservice_name = \"m\"\n").unwrap();
        let plain_settings = resolve("sessions", plain).unwrap();
        assert!(matches!(
            plain_settings.topology,
            Topology::Sentinel { tls_mode: None, .. }
        ));
    }

    #[test]
    fn redis_errors_and_debug_never_expose_passwords() {
        let secret = "super-secret-kv-pass";
        struct Case {
            toml: String,
            want_err: &'static str,
        }
        let bad_cases = [
            Case {
                toml: format!("url = \"redis://app:{secret}@127.0.0.1:6379/notadb\"\n"),
                want_err: "invalid kv.sessions.url",
            },
            Case {
                toml: format!(
                    "cluster = [\"redis://127.0.0.1:7001\", \"redis://app:{secret}@127.0.0.1:7002/bad\"]\n"
                ),
                want_err: "invalid kv.sessions.cluster[1]",
            },
            Case {
                toml: format!(
                    "sentinel = [\"redis://127.0.0.1:26379\", \"redis://app:{secret}@127.0.0.1:26380/bad\"]\nservice_name = \"m\"\n"
                ),
                want_err: "invalid kv.sessions.sentinel[1]",
            },
        ];
        for case in bad_cases {
            let section: Section = toml::from_str(&case.toml).unwrap();
            let err = resolve("sessions", section).unwrap_err();
            let display = format!("{err:#}");
            let debug = format!("{err:?}");
            assert!(display.contains(case.want_err), "display: {display}");
            assert!(
                !display.contains(secret),
                "leaked secret in display: {display}"
            );
            assert!(!debug.contains(secret), "leaked secret in debug: {debug}");
        }

        let topologies = [
            format!("url = \"redis://app:{secret}@127.0.0.1:6379\"\n"),
            format!("cluster = [\"redis://127.0.0.1:7001\"]\npassword = \"{secret}\"\n"),
            format!(
                "sentinel = [\"redis://127.0.0.1:26379\"]\nservice_name = \"m\"\npassword = \"{secret}\"\n"
            ),
        ];
        for raw in topologies {
            let section: Section = toml::from_str(&raw).unwrap();
            let settings = resolve("sessions", section).unwrap();
            let debug = format!("{settings:?}");
            assert!(!debug.contains(secret), "leaked secret in Debug: {debug}");
        }
    }
}
