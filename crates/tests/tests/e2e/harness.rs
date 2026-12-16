use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use super::console::send_ctrl_break;
use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{Resp, StatusBody, drain_resp_deadline, poll, req, server_log};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

/// Startup budget for the server and its interpreter pools.
pub const BOOT: Duration = Duration::from_secs(30);

/// A worker reached the boot failure limit before its pool served.
pub const EXIT_FAILBOOT: i32 = 70;
pub const EXIT_OK: i32 = 0;

/// Exceeds the default 30-second budget for plugin drain and PHP teardown.
pub const STOP_BUDGET: Duration = Duration::from_secs(45);

/// A running server and the scratch directory for its config and log.
pub struct Server {
    pub child: Child,
    /// The TCP listener of the first pool.
    pub addr: SocketAddr,
    pub dir: PathBuf,
    /// The listener of the `[grpc]` pool, when the config has one.
    pub grpc: Option<SocketAddr>,
    /// The `[observability]` listener, when metrics are enabled.
    pub observability: Option<SocketAddr>,
}

impl Server {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The stdout and stderr of the server.
    pub fn log_file(&self) -> PathBuf {
        self.dir.join("server.log")
    }

    /// Sends Ctrl+Break and waits for clean shutdown. The log stays available until drop.
    pub fn stop(&mut self) {
        send_ctrl_break(self.pid());
        let status = self.wait_exit(STOP_BUDGET);
        assert_exit_code(status, EXIT_OK, self);
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        poll(timeout, || self.child.try_wait().transpose()).and_then(Result::ok)
    }

    pub fn try_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}

impl Drop for Server {
    /// Sends a control event only while the server is alive. A reaped PID can be reused.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            send_ctrl_break(self.child.id());
            if self.wait_exit(Duration::from_secs(5)).is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        if std::thread::panicking() {
            eprintln!("{}", log_tail(&self.dir));
            return;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Strips the Windows verbatim prefix (`\\?\` or `\\?\UNC\`) so paths match PHP `getcwd()` and `realpath()`.
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Canonicalizes `path` and removes any Windows verbatim prefix.
pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|p| strip_verbatim(&p))
}

/// Quotes a string for TOML double-quoted literals, escaping backslashes and quotes.
pub fn toml_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// The bin belongs to the root package, so locate `rapira.exe` near the test executable or via `RAPIRA_BIN`.
pub fn rapira_bin() -> PathBuf {
    if let Ok(p) = std::env::var("RAPIRA_BIN") {
        let path = PathBuf::from(&p);
        if path.components().count() == 1 {
            return path;
        }
        return std::path::absolute(path).expect("absolute RAPIRA_BIN");
    }
    let exe = std::env::current_exe().expect("current_exe");
    for dir in exe.ancestors() {
        let bin = dir.join("rapira.exe");
        if bin.is_file() {
            return bin;
        }
    }
    panic!(
        "rapira binary not found above {}; build it first (dev.ps1 -Task build) or set RAPIRA_BIN",
        exe.display()
    );
}

/// Prepends `PHP_RUNTIME` and `rapira.exe`'s directory to `PATH` so Windows PE loads `php8ts.dll`.
pub fn apply_runtime_env(cmd: &mut Command) {
    let mut dirs = Vec::new();
    if let Some(runtime) = std::env::var_os("PHP_RUNTIME") {
        dirs.push(PathBuf::from(runtime));
    }
    let bin = rapira_bin();
    if let Some(parent) = bin.parent()
        && !parent.as_os_str().is_empty()
    {
        dirs.push(parent.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("PATH", joined);
    }
}

fn clear_otel_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if k.to_str()
            .is_some_and(|s| s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("OTEL_")))
        {
            cmd.env_remove(k);
        }
    }
}

/// The version that `rapira --version` prints.
pub fn rapira_version() -> String {
    let mut cmd = Command::new(rapira_bin());
    cmd.arg("--version");
    apply_runtime_env(&mut cmd);
    let out = cmd.output().expect("run rapira --version");
    assert!(
        out.status.success(),
        "rapira --version failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .strip_prefix("rapira ")
        .unwrap_or_else(|| panic!("unexpected --version output {text:?}"))
        .to_owned()
}

/// `PHP_VERSION` reported by `php.exe` under `PHP_RUNTIME` (or `PATH`).
pub fn php_version() -> String {
    let php = std::env::var_os("PHP_RUNTIME")
        .map(|runtime| PathBuf::from(runtime).join("php.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("php.exe"));
    let mut cmd = Command::new(&php);
    cmd.args(["-n", "-r", "echo PHP_VERSION;"]);
    apply_runtime_env(&mut cmd);
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", php.display()));
    assert!(
        out.status.success(),
        "{} failed: {}",
        php.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The extension DLL for `name` under `PHP_RUNTIME\ext`, or `None` when absent.
pub fn php_extension(name: &str) -> Option<PathBuf> {
    let runtime = std::env::var_os("PHP_RUNTIME")?;
    let dll = PathBuf::from(runtime).join("ext").join(name);
    dll.is_file().then_some(dll)
}

fn configure_extensions_scan_dir(cmd: &mut Command, dir: &Path) {
    cmd.env("PHP_INI_SCAN_DIR", "");
    let mut extensions = String::new();
    if let Some(runtime) = std::env::var_os("PHP_RUNTIME") {
        let ext = PathBuf::from(runtime).join("ext");
        for name in [
            "opcache",
            "curl",
            "fileinfo",
            "mbstring",
            "exif",
            "ffi",
            "gettext",
            "openssl",
            "sodium",
            "pdo_sqlite",
            "sqlite3",
            "intl",
            "pdo_pgsql",
            "pgsql",
            "igbinary",
            "imap",
        ] {
            let dll = ext.join(format!("php_{name}.dll"));
            if dll.is_file() {
                let key = if name == "opcache" {
                    "zend_extension"
                } else {
                    "extension"
                };
                let escaped = dll.to_string_lossy().replace('\\', "/");
                extensions += &format!("{key} = \"{escaped}\"\n");
            }
        }
    }
    if !extensions.is_empty() {
        let scan = dir.join("scan");
        std::fs::create_dir_all(&scan).expect("create scan dir");
        std::fs::write(scan.join("extensions.ini"), extensions).expect("write extensions.ini");
        cmd.env("PHP_INI_SCAN_DIR", scan);
    }
}

/// One attempt to start the server in `dir` with a config rendered for fresh ports.
struct Attempt {
    child: Child,
    addr: SocketAddr,
    grpc_addr: Option<SocketAddr>,
    obs_addr: Option<SocketAddr>,
}

fn spawn_attempt(
    spawn: &Spawn,
    dir: &Path,
    render: &dyn Fn(u16, u16, u16) -> RenderedPorts,
) -> Attempt {
    super::console::prepare();
    let http_port = free_port();
    let grpc_port = free_port();
    let obs_port = free_port();
    let ports = render(http_port, grpc_port, obs_port);
    std::fs::write(dir.join("rapira.toml"), &ports.config).expect("write config");
    let log = File::create(dir.join("server.log")).expect("create server.log");
    let mut cmd = Command::new(rapira_bin());
    cmd.arg("serve").arg(dir.join("rapira.toml"));
    cmd.current_dir(dir);
    apply_runtime_env(&mut cmd);
    clear_otel_env(&mut cmd);
    configure_extensions_scan_dir(&mut cmd, dir);
    if spawn.phprc {
        cmd.env("PHPRC", dir);
    } else {
        cmd.env_remove("PHPRC");
    }
    match &spawn.rust_log {
        Some(v) => cmd.env("RUST_LOG", v),
        None => cmd.env_remove("RUST_LOG"),
    };
    for (k, v) in &spawn.env {
        cmd.env(k, v);
    }
    let child = cmd
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .stdout(Stdio::from(log.try_clone().expect("clone log fd")))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn rapira");
    Attempt {
        child,
        addr: ports.first_addr,
        grpc_addr: ports.grpc_addr,
        obs_addr: ports.obs_addr,
    }
}

/// Tries up to three ports. Another process can bind a port between allocation and server boot.
fn spawn_ready(
    spawn: &Spawn,
    dir: PathBuf,
    render: &dyn Fn(u16, u16, u16) -> RenderedPorts,
) -> Server {
    let mut last_log = String::new();
    let first_pool = spawn.first_pool();
    for _ in 0..3 {
        let Attempt {
            mut child,
            addr,
            grpc_addr,
            obs_addr,
        } = spawn_attempt(spawn, &dir, render);
        if let Some(bound) = wait_for_listener(addr, first_pool, &dir, &mut child) {
            let grpc = grpc_addr.map(|g| {
                if g.port() == 0 && first_pool == "grpc" {
                    bound
                } else {
                    g
                }
            });
            return Server {
                child,
                addr: bound,
                dir,
                grpc,
                observability: obs_addr,
            };
        }
        let _ = child.kill();
        let _ = child.wait();
        last_log = log_tail(&dir);
    }
    let _ = std::fs::remove_dir_all(&dir);
    panic!("rapira never accepted a connection after 3 attempts\n{last_log}");
}

/// A server that exited.
pub struct Exited {
    pub status: ExitStatus,
    /// The whole `server.log`.
    pub log: String,
}

fn exit_of(spawn: &Spawn, dir: PathBuf, render: &dyn Fn(u16, u16, u16) -> RenderedPorts) -> Exited {
    let Attempt {
        child,
        addr,
        grpc_addr,
        obs_addr,
    } = spawn_attempt(spawn, &dir, render);
    let mut srv = Server {
        child,
        addr,
        dir,
        grpc: grpc_addr,
        observability: obs_addr,
    };
    let Some(status) = srv.wait_exit(BOOT) else {
        panic!("rapira did not exit");
    };
    let log = std::fs::read_to_string(srv.dir.join("server.log")).unwrap_or_default();
    Exited { status, log }
}

/// Renders `[http.pool]` before `[http]`.
/// TOML accepts an explicit super-table header after its sub-table.
/// `http_extra` renders last, so a header it opens ends the section.
fn render_config(
    listen: &str,
    workers: usize,
    fixture: &str,
    http_extra: &str,
    extra: &str,
) -> String {
    let entrypoint = toml_string(fixture);
    let listen = toml_string(listen);
    format!(
        "[http.pool]\nworkers = {workers}\nentrypoint = {entrypoint}\n{extra}\n[http]\nlisten = {listen}\n{http_extra}"
    )
}

/// Renders a `[grpc]` pool with `workers` threads. `None` leaves `services` out.
fn render_grpc(
    listen: &str,
    workers: usize,
    entrypoint: &str,
    descriptor_set: &str,
    services: Option<&[String]>,
    extra: &str,
    pool: &str,
) -> String {
    let services = services.map_or(String::new(), |names| {
        let quoted: Vec<String> = names.iter().map(|n| toml_string(n)).collect();
        format!("services = [{}]\n", quoted.join(", "))
    });
    let listen = toml_string(listen);
    let descriptor_set = toml_string(descriptor_set);
    let entrypoint = toml_string(entrypoint);
    format!(
        "[grpc]\nlisten = {listen}\ndescriptor_set = {descriptor_set}\n{services}{extra}\n\
         [grpc.pool]\nworkers = {workers}\nentrypoint = {entrypoint}\n{pool}"
    )
}

struct RenderedPorts {
    config: String,
    first_addr: SocketAddr,
    grpc_addr: Option<SocketAddr>,
    obs_addr: Option<SocketAddr>,
}

/// Extracts `listen = "..."` inside `[observability]` when `[observability.metrics]` is enabled.
fn configured_metrics_addr(toml: &str) -> Option<SocketAddr> {
    if !toml.contains("[observability.metrics]") {
        return None;
    }
    let mut in_obs = false;
    for line in toml.lines().map(str::trim) {
        if line.starts_with('[') {
            in_obs = line == "[observability]";
            continue;
        }
        if in_obs && let Some(rest) = line.strip_prefix("listen") {
            let value = rest.trim_start().strip_prefix('=')?.trim();
            let raw = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
            return raw.parse().ok();
        }
    }
    None
}

/// [`Spawn::http`] or [`Spawn::grpc`] starts the config. Each pool has one worker unless [`Spawn::workers`] sets its count.
/// Spawn copies each fixture directory to `http/` or `grpc/`, so the fixture can include its siblings. The server starts in the scratch directory.
/// PHPRC names a `php.ini` in the scratch dir with the contents of `crates/tests/fixtures/ini/shared/php.ini`, unless [`Spawn::php_ini`] replaces them or [`Spawn::no_phprc`] leaves PHPRC unset.
pub struct Spawn {
    http: Option<HttpPool>,
    /// The listener of the `[http]` pool; `None` listens on a free TCP port.
    http_listen: Option<SocketAddr>,
    grpc: Option<PathBuf>,
    /// The listener of the `[grpc]` pool; `None` listens on a free TCP port.
    grpc_listen: Option<SocketAddr>,
    /// The `[grpc] services` list; `None` leaves the key out.
    services: Option<Vec<String>>,
    /// The `[grpc] descriptor_set`; `None` stages `echo.binpb`.
    descriptor_set: Option<PathBuf>,
    /// Number of worker threads in each pool.
    workers: usize,
    http_extra: String,
    /// Keys inside `[http.pool]`, after `mode`.
    http_pool: String,
    grpc_extra: String,
    /// Keys inside `[grpc.pool]`.
    grpc_pool: String,
    toml: String,
    php_ini: String,
    /// `false` leaves PHPRC unset, so PHP skips the staged `php.ini`.
    phprc: bool,
    env: Vec<(OsString, OsString)>,
    /// The `RUST_LOG` filter; `None` removes `RUST_LOG` so `[log]` sets the filter.
    rust_log: Option<String>,
    /// Runs a packed `rapira` executable directly with its embedded configuration.
    packed: Option<PackedRun>,
}

struct PackedRun {
    bin: PathBuf,
    pool: &'static str,
    args: Vec<String>,
    work_dir: Option<PathBuf>,
}

struct HttpPool {
    mode: Mode,
    entrypoint: Entrypoint,
}

enum Entrypoint {
    Fixture(PathBuf),
    Verbatim(String),
}

impl Spawn {
    /// Run a CLI script in its own console process group with the test PHP runtime.
    pub fn php() -> Command {
        super::console::prepare();
        let mut cmd = Command::new(rapira_bin());
        apply_runtime_env(&mut cmd);
        clear_otel_env(&mut cmd);
        cmd.arg("php")
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .env_remove("PHPRC")
            .env_remove("PHP_INI_SCAN_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// An `[http]` pool in `mode` over `fixture`. `Server::addr` is its listener.
    pub fn http(mode: Mode, fixture: impl Into<PathBuf>) -> Spawn {
        Spawn {
            http: Some(HttpPool {
                mode,
                entrypoint: Entrypoint::Fixture(fixture.into()),
            }),
            ..Spawn::empty()
        }
    }

    /// An `[http]` pool in `mode` whose `entrypoint` is `path` as given, with nothing staged.
    pub fn http_entrypoint(mode: Mode, path: &str) -> Spawn {
        Spawn {
            http: Some(HttpPool {
                mode,
                entrypoint: Entrypoint::Verbatim(path.to_owned()),
            }),
            ..Spawn::empty()
        }
    }

    /// A `[grpc]` pool over `fixture` that serves `rapira.test.v1.EchoService` out of `echo.binpb`.
    pub fn grpc(fixture: impl Into<PathBuf>) -> Spawn {
        Spawn {
            grpc: Some(fixture.into()),
            ..Spawn::empty()
        }
    }

    /// A packed `rapira` executable whose embedded config starts `pool`.
    pub fn packed(bin: impl Into<PathBuf>, pool: &'static str) -> Spawn {
        Spawn {
            packed: Some(PackedRun {
                bin: bin.into(),
                pool,
                args: Vec::new(),
                work_dir: None,
            }),
            phprc: false,
            ..Spawn::empty()
        }
    }

    fn empty() -> Spawn {
        let ini = tests::fixture("ini/shared/php.ini");
        Spawn {
            http: None,
            http_listen: None,
            grpc: None,
            grpc_listen: None,
            services: Some(vec![tests::grpc::ECHO_SERVICE.to_owned()]),
            descriptor_set: None,
            workers: 1,
            http_extra: String::new(),
            http_pool: String::new(),
            grpc_extra: String::new(),
            grpc_pool: String::new(),
            toml: String::new(),
            php_ini: std::fs::read_to_string(&ini)
                .unwrap_or_else(|e| panic!("read {}: {e}", ini.display())),
            phprc: true,
            env: Vec::new(),
            rust_log: Some("info".to_owned()),
            packed: None,
        }
    }

    /// Adds the `[grpc]` pool of [`Spawn::grpc`] next to the `[http]` pool.
    pub fn with_grpc(mut self, fixture: impl Into<PathBuf>) -> Spawn {
        self.grpc = Some(fixture.into());
        self
    }

    /// The `[http]` pool listens on `listen`.
    pub fn http_listen(mut self, listen: SocketAddr) -> Spawn {
        self.http_listen = Some(listen);
        self
    }

    /// The `[grpc]` pool listens on `listen`.
    pub fn grpc_listen(mut self, listen: SocketAddr) -> Spawn {
        self.grpc_listen = Some(listen);
        self
    }

    /// The `[grpc] services` list in place of `EchoService`. `None` leaves the key out.
    pub fn services(mut self, services: Option<&[&str]>) -> Spawn {
        self.services = services.map(|names| names.iter().map(|&n| n.to_owned()).collect());
        self
    }

    /// The `[grpc] descriptor_set` in place of `echo.binpb`.
    pub fn descriptor_set(mut self, path: &Path) -> Spawn {
        self.descriptor_set = Some(path.to_owned());
        self
    }

    /// Sets the number of worker threads in each pool.
    pub fn workers(mut self, count: usize) -> Spawn {
        self.workers = count;
        self
    }

    /// Keys inside `[http]`, for example `server_port = 8080`. The text may open `[http.*]` tables after its keys.
    pub fn http_extra(mut self, keys: &str) -> Spawn {
        self.http_extra += keys;
        self.http_extra.push('\n');
        self
    }

    /// Keys inside `[http.pool]`, for example `max_requests = 2`.
    pub fn http_pool(mut self, keys: &str) -> Spawn {
        self.http_pool += keys;
        self.http_pool.push('\n');
        self
    }

    /// Keys inside `[grpc]`, for example `reflection = true`. The text may open `[grpc.*]` tables after its keys.
    pub fn grpc_extra(mut self, keys: &str) -> Spawn {
        self.grpc_extra += keys;
        self.grpc_extra.push('\n');
        self
    }

    /// Keys inside `[grpc.pool]`, for example `max_boot_failures = 0`.
    pub fn grpc_pool(mut self, keys: &str) -> Spawn {
        self.grpc_pool += keys;
        self.grpc_pool.push('\n');
        self
    }

    /// Top-level tables at the end of the config, for example `[server]`.
    pub fn toml(mut self, tables: &str) -> Spawn {
        self.toml += tables;
        self.toml.push('\n');
        self
    }

    /// `[log] format = "json"`, for the readers in `tests::server_log`. `RUST_LOG` still selects the records.
    pub fn json_log(self) -> Spawn {
        self.toml("[log]\nformat = \"json\"")
    }

    /// The contents of the `php.ini` in the scratch dir.
    pub fn php_ini(mut self, contents: &str) -> Spawn {
        contents.clone_into(&mut self.php_ini);
        self
    }

    /// Leaves PHPRC unset. PHP then reads only scan-dir extensions and defaults.
    pub fn no_phprc(mut self) -> Spawn {
        self.phprc = false;
        self
    }

    /// An environment variable of the server.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Spawn {
        self.env.push((key.into(), value.into()));
        self
    }

    /// The `RUST_LOG` filter of the server. The default is `info`.
    pub fn rust_log(mut self, filter: &str) -> Spawn {
        self.rust_log = Some(filter.to_owned());
        self
    }

    /// Removes `RUST_LOG` from the environment, so the `[log]` section sets the filter.
    pub fn no_rust_log(mut self) -> Spawn {
        self.rust_log = None;
        self
    }

    /// CLI arguments passed to a [`Spawn::packed`] executable.
    pub fn args<I, S>(mut self, args: I) -> Spawn
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if let Some(packed) = &mut self.packed {
            packed.args.extend(args.into_iter().map(Into::into));
        }
        self
    }

    /// Working directory for a [`Spawn::packed`] executable.
    pub fn work_dir(mut self, dir: impl Into<PathBuf>) -> Spawn {
        if let Some(packed) = &mut self.packed {
            packed.work_dir = Some(dir.into());
        }
        self
    }

    /// Starts the server and waits for its first listener. Use [`wait_serving`] to wait for PHP.
    pub fn spawn(mut self) -> Server {
        if let Some(packed) = self.packed.take() {
            return self.spawn_packed(packed);
        }
        let dir = scratch_dir().into_path();
        let render = self.stage(&dir, true);
        spawn_ready(&self, dir, &render)
    }

    fn spawn_packed(&self, packed: PackedRun) -> Server {
        super::console::prepare();
        let dir = packed.work_dir.unwrap_or_else(|| scratch_dir().into_path());
        std::fs::create_dir_all(&dir).expect("create packed work_dir");
        let log = File::create(dir.join("server.log")).expect("create server.log");
        let mut cmd = Command::new(&packed.bin);
        cmd.args(&packed.args)
            .current_dir(&dir)
            .env_remove("PHPRC")
            .env_remove("PHP_INI_SCAN_DIR")
            .env_remove("RAPIRA_EXTRACT_DIR")
            .stdin(Stdio::null());
        apply_runtime_env(&mut cmd);
        clear_otel_env(&mut cmd);
        match &self.rust_log {
            Some(v) => cmd.env("RUST_LOG", v),
            None => cmd.env_remove("RUST_LOG"),
        };
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::from(log.try_clone().expect("clone log fd")))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap_or_else(|e| panic!("spawn packed binary {}: {e}", packed.bin.display()));
        let zero = SocketAddr::from(([127, 0, 0, 1], 0));
        let Some(addr) = wait_for_listener(zero, packed.pool, &dir, &mut child) else {
            let _ = child.kill();
            let _ = child.wait();
            let tail = log_tail(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            panic!(
                "packed binary did not bind {} within {BOOT:?}\n{tail}",
                packed.pool
            );
        };
        Server {
            child,
            addr,
            dir,
            grpc: (packed.pool == "grpc").then_some(addr),
            observability: None,
        }
    }

    fn first_pool(&self) -> &'static str {
        if self.http.is_some() { "http" } else { "grpc" }
    }

    /// Starts a server that must fail its boot and waits for its exit.
    pub fn boot_failure(self) -> Exited {
        let dir = scratch_dir().into_path();
        let render = self.stage(&dir, false);
        exit_of(&self, dir, &render)
    }

    /// Fills `dir` and returns the config renderer for allocated ports.
    fn stage<'a>(
        &'a self,
        dir: &Path,
        inject_obs: bool,
    ) -> impl Fn(u16, u16, u16) -> RenderedPorts + use<'a> {
        struct StagedHttp {
            mode: Mode,
            entrypoint: String,
        }
        struct StagedGrpc {
            entrypoint: String,
            descriptor_set: String,
        }
        std::fs::write(dir.join("php.ini"), &self.php_ini).expect("write php.ini");
        let http = self.http.as_ref().map(|pool| StagedHttp {
            mode: pool.mode,
            entrypoint: match &pool.entrypoint {
                Entrypoint::Fixture(fixture) => stage_dir(dir, "http", fixture),
                Entrypoint::Verbatim(path) => path.clone(),
            },
        });
        let grpc = self.grpc.as_ref().map(|fixture| {
            let descriptor_set = match &self.descriptor_set {
                Some(path) => path.display().to_string(),
                None => {
                    std::fs::copy(tests::echo_descriptor_set(), dir.join("echo.binpb"))
                        .expect("copy echo.binpb");
                    "echo.binpb".to_owned()
                }
            };
            StagedGrpc {
                entrypoint: stage_dir(dir, "grpc", fixture),
                descriptor_set,
            }
        });
        let auto_obs = inject_obs && !self.toml.contains("[observability");
        let explicit_obs = configured_metrics_addr(&self.toml);

        move |http_port, grpc_port, obs_port| {
            let mut config = String::new();
            let mut first_addr = None;
            if let Some(StagedHttp { mode, entrypoint }) = &http {
                let addr = self
                    .http_listen
                    .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], http_port)));
                first_addr = Some(addr);
                let pool = format!("mode = \"{mode}\"\n{}", self.http_pool);
                config += &render_config(
                    &addr.to_string(),
                    self.workers,
                    entrypoint,
                    &self.http_extra,
                    &pool,
                );
                config.push('\n');
            }
            let grpc_addr = if let Some(StagedGrpc {
                entrypoint,
                descriptor_set,
            }) = &grpc
            {
                let addr = self
                    .grpc_listen
                    .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], grpc_port)));
                if first_addr.is_none() {
                    first_addr = Some(addr);
                }
                config += &render_grpc(
                    &addr.to_string(),
                    self.workers,
                    entrypoint,
                    descriptor_set,
                    self.services.as_deref(),
                    &self.grpc_extra,
                    &self.grpc_pool,
                );
                config.push('\n');
                Some(addr)
            } else {
                None
            };
            config += &self.toml;
            let obs_addr = if auto_obs {
                let addr = SocketAddr::from(([127, 0, 0, 1], obs_port));
                config +=
                    &format!("\n[observability]\nlisten = \"{addr}\"\n[observability.metrics]\n");
                Some(addr)
            } else {
                explicit_obs
            };
            RenderedPorts {
                config,
                first_addr: first_addr.expect("Spawn must configure http or grpc"),
                grpc_addr,
                obs_addr,
            }
        }
    }
}

/// Copies the files of the directory of `fixture` into `dir/sub`; returns the entrypoint relative to `dir`.
fn stage_dir(dir: &Path, sub: &str, fixture: &Path) -> String {
    let name = fixture
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| panic!("fixture {} has no utf-8 file name", fixture.display()));
    let from = fixture.parent().expect("fixture has a directory");
    let to = dir.join(sub);
    std::fs::create_dir_all(&to).expect("create the fixture dir");
    for entry in std::fs::read_dir(from).unwrap_or_else(|e| panic!("read {}: {e}", from.display()))
    {
        let path = entry.expect("fixture dir entry").path();
        if path.is_file() {
            std::fs::copy(&path, to.join(path.file_name().expect("file name")))
                .unwrap_or_else(|e| panic!("copy {}: {e}", path.display()));
        }
    }
    format!("{sub}/{name}")
}

/// Port zero takes its bound address from the listener log.
fn logged_tcp_addr(dir: &Path, pool: &str) -> Option<SocketAddr> {
    let log = std::fs::read_to_string(dir.join("server.log")).ok()?;
    let prefix = format!("{pool}: listening on ");
    log.lines().find_map(|line| {
        if let Some((_, addr)) = line.split_once(&prefix) {
            return addr.trim().parse().ok();
        }
        let record: Value = serde_json::from_str(line).ok()?;
        if record["target"] != pool {
            return None;
        }
        record["fields"]["message"]
            .as_str()?
            .strip_prefix("listening on ")?
            .trim()
            .parse()
            .ok()
    })
}

fn wait_for_listener(
    mut listen: SocketAddr,
    pool: &str,
    dir: &Path,
    child: &mut Child,
) -> Option<SocketAddr> {
    poll(BOOT, || {
        if child.try_wait().expect("check server exit").is_some() {
            return Some(None);
        }
        if listen.port() == 0 {
            listen = logged_tcp_addr(dir, pool)?;
        }
        TcpStream::connect_timeout(&listen, Duration::from_millis(200))
            .is_ok()
            .then_some(Some(listen))
    })
    .flatten()
}

/// An HTTP/1.1 GET with `Connection: close`. The body is close-delimited, so the client needs no chunked or keep-alive parsing.
pub fn http_get(
    addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    http_get_with_headers(addr, path, &[], timeout)
}

/// [`http_get`] plus extra request fields, written in the order given so a repeated name stays repeated on the wire.
pub fn http_get_with_headers(
    addr: SocketAddr,
    path: &str,
    fields: &[(&str, &str)],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let raw = http_get_raw(addr, path, fields, timeout)?;
    parse_status_and_body(&raw).map(|StatusBody { status, body }| StatusBody {
        status,
        body: body.to_vec(),
    })
}

/// The whole response with its head, for assertions about which fields reached the client.
pub fn http_get_raw(
    addr: SocketAddr,
    path: &str,
    fields: &[(&str, &str)],
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n"
    )?;
    for (name, value) in fields {
        write!(s, "{name}: {value}\r\n")?;
    }
    write!(s, "\r\n")?;
    s.flush()?;
    let mut raw = Vec::new();
    if let Err(e) = s.read_to_end(&mut raw)
        && !(raw.is_empty() && e.kind() == io::ErrorKind::ConnectionReset)
    {
        return Err(e);
    }
    Ok(raw)
}

/// Like [`http_raw`], returning the unparsed response bytes for assertions on the header block itself.
pub fn http_raw_bytes(addr: SocketAddr, request: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(request)?;
    s.flush()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    Ok(raw)
}

/// Sends a request that the caller writes in full. The client adds no Host or Connection line.
pub fn http_raw(
    addr: SocketAddr,
    request: &[u8],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let raw = http_raw_bytes(addr, request, timeout)?;
    parse_status_and_body(&raw).map(|StatusBody { status, body }| StatusBody {
        status,
        body: body.to_vec(),
    })
}

/// Sibling of [`http_get`] with a body; `content_type` is bytes because a multipart boundary is opaque octets and obs-text is legal in a field value.
pub fn http_post(
    addr: SocketAddr,
    path: &str,
    content_type: &[u8],
    body: &[u8],
    timeout: Duration,
) -> io::Result<StatusBody<Vec<u8>>> {
    let mut req = Vec::new();
    write!(
        req,
        "POST {path} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n"
    )?;
    req.extend_from_slice(b"Content-Type: ");
    req.extend_from_slice(content_type);
    write!(req, "\r\nContent-Length: {}\r\n\r\n", body.len())?;
    req.extend_from_slice(body);
    http_raw(addr, &req, timeout)
}

/// The status code and the body of a close-delimited response.
pub fn parse_status_and_body(raw: &[u8]) -> io::Result<StatusBody<&[u8]>> {
    if raw.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "closed before any response byte",
        ));
    }
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no header terminator"))?;
    let status_end = raw
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head_end);
    let status_line = std::str::from_utf8(&raw[..status_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 status line"))?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no status code"))?;
    Ok(StatusBody {
        status: code,
        body: &raw[head_end + 4..],
    })
}

/// A request body of `len` bytes where byte i is i % 251.
pub fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

pub fn assert_exit_code(status: Option<ExitStatus>, expected: i32, srv: &Server) {
    match status.and_then(|s| s.code()) {
        Some(code) if code == expected => {}
        Some(code) => panic!("expected exit {expected}, got {code}\n{}", diagnostics(srv)),
        None => panic!(
            "expected exit {expected}, but the process has no exit code or still runs\n{}",
            diagnostics(srv)
        ),
    }
}

/// The server PID and recent log records for failure messages.
pub fn diagnostics(srv: &Server) -> String {
    format!("server pid {}\n{}", srv.pid(), log_tail(&srv.dir))
}

fn log_tail(dir: &Path) -> String {
    let path = dir.join("server.log");
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    let tail: Vec<&str> = content.lines().rev().take(40).collect();
    let body: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    format!(
        "--- server.log tail ({}) ---\n{body}\n--- end ---",
        path.display()
    )
}

/// Scratch directory that removes its tree on drop unless consumed by [`ScratchDir::into_path`].
pub struct ScratchDir(Option<PathBuf>);

impl ScratchDir {
    pub fn path(&self) -> &Path {
        self.0.as_deref().expect("scratch dir present")
    }

    /// Consumes the guard and keeps the directory on disk for another owner.
    pub fn into_path(mut self) -> PathBuf {
        self.0.take().expect("scratch dir present")
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        self.path()
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub fn scratch_dir() -> ScratchDir {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rapira-e2e-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    ScratchDir(Some(dir))
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/fixtures")
        .join(name)
}

/// `threads` clients each issue `each` sequential `GET {path}`; returns `pick(body)` for every response.
pub fn fan_out<T: Send + 'static>(
    addr: SocketAddr,
    path: &'static str,
    threads: usize,
    each: usize,
    pick: fn(&str) -> T,
) -> Vec<T> {
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            std::thread::spawn(move || {
                let mut out = Vec::with_capacity(each);
                for _ in 0..each {
                    let StatusBody { status: code, body } =
                        http_get(addr, path, Duration::from_secs(10)).expect("fan_out GET");
                    let body = String::from_utf8_lossy(&body);
                    assert_eq!(code, 200, "got {body:?}");
                    out.push(pick(&body));
                }
                out
            })
        })
        .collect();
    let mut all = Vec::new();
    for h in handles {
        match h.join() {
            Ok(v) => all.extend(v),
            Err(e) => std::panic::resume_unwind(e),
        }
    }
    all
}

/// A port that no listener holds when this returns.
pub fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    l.local_addr().expect("local_addr").port()
}

/// One response head that [`Conn::read_head`] read.
pub struct Head {
    pub status: u16,
    /// The fields in wire order: lowercase names, trimmed values.
    pub fields: Vec<(String, String)>,
}

/// An open connection for incremental reads. The read-to-EOF helpers block until the stream ends.
pub struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
    consumed: usize,
}

impl Conn {
    pub fn open(addr: SocketAddr, timeout: Duration) -> io::Result<Self> {
        let s = TcpStream::connect_timeout(&addr, timeout)?;
        s.set_read_timeout(Some(Duration::from_millis(50)))?;
        s.set_write_timeout(Some(timeout))?;
        Ok(Self {
            s,
            buf: Vec::new(),
            consumed: 0,
        })
    }

    pub fn send(&mut self, request: &[u8]) -> io::Result<()> {
        self.s.write_all(request)?;
        self.s.flush()
    }

    /// Closes both directions of the connection, as a client that leaves mid-response.
    pub fn leave(self) {
        let _ = self.s.shutdown(std::net::Shutdown::Both);
    }

    fn unread(&self) -> &[u8] {
        &self.buf[self.consumed..]
    }

    /// Reads bytes until `pat` appears after the consumed mark, or until `deadline` passes.
    fn fill_until(&mut self, pat: &[u8], deadline: Duration) -> io::Result<usize> {
        let end = Instant::now() + deadline;
        loop {
            if let Some(pos) = self.unread().windows(pat.len()).position(|w| w == pat) {
                return Ok(self.consumed + pos);
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no {pat:?} within {deadline:?}; buffered: {:?}",
                        self.unread()
                    ),
                ));
            }
            let mut chunk = [0u8; 4096];
            match self.s.read(&mut chunk) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("eof before {pat:?}; buffered: {:?}", self.unread()),
                    ));
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads one head block. Interim heads are separate blocks, so call again for the next one.
    pub fn read_head(&mut self, deadline: Duration) -> io::Result<Head> {
        let head_end = self.fill_until(b"\r\n\r\n", deadline)?;
        let head = &self.buf[self.consumed..head_end];
        let text = String::from_utf8_lossy(head).into_owned();
        self.consumed = head_end + 4;
        let mut lines = text.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad status line in {text:?}"),
                )
            })?;
        let fields = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        Ok(Head { status, fields })
    }

    /// Blocks until `pat` is on the wire while the response is still open. Consumes through `pat`.
    pub fn read_body_until(&mut self, pat: &[u8], deadline: Duration) -> io::Result<()> {
        let pos = self.fill_until(pat, deadline)?;
        self.consumed = pos + pat.len();
        Ok(())
    }

    /// Reads exactly `n` bytes, for content-length framing on a connection that stays open.
    pub fn read_n(&mut self, n: usize, deadline: Duration) -> io::Result<Vec<u8>> {
        let end = Instant::now() + deadline;
        while self.unread().len() < n {
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{n} bytes not on the wire; buffered: {:?}", self.unread()),
                ));
            }
            let mut chunk = [0u8; 4096];
            match self.s.read(&mut chunk) {
                Ok(0) => {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof mid body"));
                }
                Ok(m) => self.buf.extend_from_slice(&chunk[..m]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e),
            }
        }
        let out = self.unread()[..n].to_vec();
        self.consumed += n;
        Ok(out)
    }

    /// Reads to EOF and returns everything unread.
    pub fn read_remaining(&mut self, deadline: Duration) -> io::Result<Vec<u8>> {
        let end = Instant::now() + deadline;
        loop {
            if Instant::now() >= end {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no eof in time"));
            }
            let mut chunk = [0u8; 4096];
            match self.s.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e),
            }
        }
        let rest = self.unread().to_vec();
        self.consumed = self.buf.len();
        Ok(rest)
    }
}

/// Polls `server.log` for `needle` until `deadline`.
pub fn wait_log_contains(srv: &Server, needle: &str, deadline: Duration) -> bool {
    let path = srv.dir.join("server.log");
    poll(deadline, || {
        std::fs::read_to_string(&path)
            .is_ok_and(|s| s.contains(needle))
            .then_some(())
    })
    .is_some()
}

/// Polls `/metrics` until `pred` returns `Some`.
pub fn wait_metrics<T>(
    srv: &Server,
    what: &str,
    mut pred: impl FnMut(&BTreeMap<String, u64>) -> Option<T>,
) -> T {
    let addr = srv
        .observability
        .expect("server started without [observability.metrics]");
    poll(BOOT, || {
        let resp = http_get(addr, "/metrics", Duration::from_secs(2)).ok()?;
        if resp.status != 200 {
            return None;
        }
        let samples = tests::metrics::samples(&String::from_utf8_lossy(&resp.body));
        pred(&samples)
    })
    .unwrap_or_else(|| panic!("no {what} within {BOOT:?}\n{}", diagnostics(srv)))
}

/// Waits until at least `count` workers in `pool` are idle or active.
pub fn wait_serving(srv: &Server, pool: &str, count: usize) {
    let idle_key = format!(r#"rapira_workers{{pool="{pool}",state="idle"}}"#);
    let active_key = format!(r#"rapira_workers{{pool="{pool}",state="active"}}"#);
    wait_metrics(srv, &format!("{count} serving workers in {pool}"), |s| {
        let idle = s.get(&idle_key).copied().unwrap_or(0);
        let active = s.get(&active_key).copied().unwrap_or(0);
        (idle + active >= count as u64).then_some(())
    });
}

/// Waits until `rapira_script_restarts_total` for `pool` reaches at least `count`.
pub fn wait_restarts(srv: &Server, pool: &str, count: u64) {
    let key = format!(r#"rapira_script_restarts_total{{pool="{pool}"}}"#);
    wait_metrics(srv, &format!("{count} script restarts in {pool}"), |s| {
        s.get(&key).copied().filter(|&v| v >= count)
    });
}

/// Waits until `pool` has recycled its app at least once.
pub fn wait_recycled(srv: &Server, pool: &str) {
    wait_restarts(srv, pool, 1);
}

/// Waits until `rapira_requests_queued` for `pool` equals `count`.
pub fn wait_queued(srv: &Server, pool: &str, count: u64) {
    let key = format!(r#"rapira_requests_queued{{pool="{pool}"}}"#);
    wait_metrics(srv, &format!("{count} queued requests in {pool}"), |s| {
        (s.get(&key).copied() == Some(count)).then_some(())
    });
}

/// Waits until `pool` reports exact handled and failed totals.
pub fn wait_handled(srv: &Server, pool: &str, total: u64, failed: u64) {
    let total_key = format!(r#"rapira_requests_total{{pool="{pool}"}}"#);
    let failed_key = format!(r#"rapira_requests_failed_total{{pool="{pool}"}}"#);
    wait_metrics(
        srv,
        &format!("handled={total} failed={failed} in {pool}"),
        |s| {
            (s.get(&total_key).copied() == Some(total)
                && s.get(&failed_key).copied() == Some(failed))
            .then_some(())
        },
    );
}

/// The listener of the `[grpc]` pool of `srv`.
pub fn listen(srv: &Server) -> SocketAddr {
    srv.grpc.expect("the config has a [grpc] pool")
}

/// The context of each `call` record that `grpc/wire-worker.php` logged, in log order.
pub fn calls(srv: &Server) -> Vec<Value> {
    server_log::app_contexts(&srv.log_file(), "call")
        .iter()
        .map(|c| serde_json::from_str(c).expect("a call record holds JSON"))
        .collect()
}

/// The server error record when the gRPC plugin returns an error.
pub fn plugin_error(srv: &Server) -> Option<String> {
    server_log::records(&srv.log_file())
        .into_iter()
        .find(|c| c.target == "rapira" && c.message.starts_with("plugin grpc"))
        .map(|c| c.message)
}

/// The `remote` that PHP reports for a client at `peer`.
pub fn logged_remote(peer: SocketAddr) -> String {
    peer.to_string()
}

/// Waits for exit 0 on a blocking thread. Clients on the test runtime can continue during the drain.
pub async fn exited(mut srv: Server) -> Server {
    tokio::task::spawn_blocking(move || {
        let status = srv.wait_exit(STOP_BUDGET);
        assert_exit_code(status, EXIT_OK, &srv);
        srv
    })
    .await
    .expect("the wait task")
}

/// Sends Ctrl+Break, then waits in [`exited`].
pub async fn stop(srv: Server) -> Server {
    send_ctrl_break(srv.pid());
    exited(srv).await
}

const METRICS_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
const OBSERVABILITY_TIMEOUT: Duration = Duration::from_secs(10);

/// Files remaining under the server spool directory, polled until empty or 5 s pass.
/// Clients can receive the final response bytes before `seal()` unlinks the spool files.
pub fn spooled_files(srv: &Server) -> Vec<PathBuf> {
    let spool = srv
        .dir
        .join("uploads")
        .join(format!("rapira-spool-{}", srv.pid()));
    let entries = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .map(|e| e.expect("spool dir entry").path())
            .collect()
    };
    let read = || -> Vec<PathBuf> {
        let mut files = Vec::new();
        for subdir in entries(&spool) {
            files.extend(entries(&subdir));
        }
        files
    };
    poll(Duration::from_secs(5), || {
        Some(read()).filter(Vec::is_empty)
    })
    .unwrap_or_else(read)
}

/// Sends one HTTP request on `addr` and panics on transport errors or timeout.
pub fn send_req(addr: SocketAddr, request: http::Request<Vec<u8>>) -> Resp {
    let uri = request.uri().to_string();
    let mut rx = submit(addr, request).unwrap_or_else(|e| panic!("HTTP {uri}: {e}"));
    drain_resp_deadline(&mut rx, Instant::now() + OBSERVABILITY_TIMEOUT)
        .unwrap_or_else(|| panic!("HTTP {uri}: no response within {OBSERVABILITY_TIMEOUT:?}"))
}

/// Sends one `GET` request for `path` on `addr` and panics on errors or timeout.
pub fn get(addr: SocketAddr, path: &str) -> Resp {
    send_req(addr, req(path))
}

/// Scrapes `/metrics` on `addr`, checks status and content type, and parses integer samples.
pub fn scrape(addr: SocketAddr) -> BTreeMap<String, u64> {
    let resp = get(addr, "/metrics");
    assert_eq!(resp.status(), 200, "{}", resp.body_string());
    assert_eq!(
        resp.header("content-type").as_deref(),
        Some(METRICS_TYPE),
        "{}",
        resp.body_string()
    );
    tests::metrics::samples(&resp.body_string())
}

/// Waits until the observability TCP listener accepts a connection.
pub fn wait_observability(srv: &Server, addr: SocketAddr) {
    poll(OBSERVABILITY_TIMEOUT, || {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()
    })
    .unwrap_or_else(|| panic!("observability did not open\n{}", diagnostics(srv)));
}
