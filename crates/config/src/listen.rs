use std::net::{Ipv4Addr, SocketAddr};

/// The `:port` check runs first because an IPv6 literal contains `:` and never starts with one.
pub(crate) fn parse(s: &str) -> anyhow::Result<SocketAddr> {
    let s = s.trim();
    if s.starts_with("unix:") {
        anyhow::bail!("Unix listeners are not supported on Windows: use host:port or :port");
    }
    if !s.contains(':') {
        anyhow::bail!("`{s}` is not a listen address: use host:port or :port");
    }
    if let Some(port) = s.strip_prefix(':') {
        let port: u16 = port
            .parse()
            .map_err(|_| anyhow::anyhow!("`{s}` has an invalid port"))?;
        return Ok(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
    }
    s.parse().map_err(|_| {
        anyhow::anyhow!("`{s}` is not host:port (expected an IP literal, e.g. 127.0.0.1:8000)")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_parses_all_forms() {
        struct Case {
            name: &'static str,
            input: &'static str,
            want: SocketAddr,
        }
        let cases = [
            Case {
                name: "ipv4 host and port",
                input: "127.0.0.1:8000",
                want: SocketAddr::from(([127, 0, 0, 1], 8000)),
            },
            Case {
                name: "port only binds unspecified ipv4",
                input: ":8080",
                want: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
            },
            Case {
                name: "ipv6 loopback",
                input: "[::1]:8000",
                want: SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 8000)),
            },
            Case {
                name: "trimmed whitespace",
                input: " 127.0.0.1:9000 ",
                want: SocketAddr::from(([127, 0, 0, 1], 9000)),
            },
        ];
        for case in cases {
            assert_eq!(parse(case.input).unwrap(), case.want, "{}", case.name);
        }
    }

    #[test]
    fn listen_rejects_invalid() {
        struct Case {
            name: &'static str,
            input: &'static str,
            error: &'static str,
        }
        let cases = [
            Case {
                name: "bare port without colon",
                input: "8080",
                error: "is not a listen address",
            },
            Case {
                name: "empty string",
                input: "",
                error: "is not a listen address",
            },
            Case {
                name: "bare colon without port",
                input: ":",
                error: "has an invalid port",
            },
            Case {
                name: "unix prefix without path",
                input: "unix:",
                error: "Unix listeners are not supported on Windows",
            },
            Case {
                name: "unix socket path",
                input: "unix:/run/r.sock",
                error: "Unix listeners are not supported on Windows",
            },
            Case {
                name: "hostname instead of ip address",
                input: "localhost:8000",
                error: "is not host:port",
            },
        ];
        for case in cases {
            let err = parse(case.input).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }
    }
}
