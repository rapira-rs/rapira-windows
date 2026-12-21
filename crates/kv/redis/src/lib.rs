//! Redis and Valkey KV storage driver backed by `redis` (`redis-rs`).

mod config;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::future::{select_ok, try_join_all};
use rapira_kv_driver::{
    KV_KEY_INLINE_CAP, KvBytes, KvDriver, KvDriverFactory, KvEntry, KvError, KvKey, KvStep,
    KvTimeout, PreparedStorage, StorageLimits,
};
use redis::aio::{
    ConnectionLike, ConnectionManager, ConnectionManagerConfig, MultiplexedConnection,
};
use redis::cluster::{ClusterClient, ClusterClientBuilder};
use redis::cluster_async::Connect;
use redis::cluster_routing::{
    MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo, SingleNodeRoutingInfo, Slot,
};
use redis::io::tcp::{TcpSettings, socket2::TcpKeepalive};
use redis::sentinel::{SentinelClient, SentinelNodeConnectionInfo, SentinelServerType};
use redis::{
    AsyncConnectionConfig, Client, Cmd, ConnectionAddr, ErrorKind, ProtocolVersion,
    RedisConnectionInfo, RedisError, RedisFuture, RedisResult, ServerErrorKind, Value,
};
use tokio::runtime::Handle;
use tokio::sync::watch;

pub use config::{Section, Settings, Topology};

const SCAN_COUNT: usize = 500;
const CLUSTER_SLOTS: usize = 16_384;
const SENTINEL_REFRESH_COOLDOWN: Duration = Duration::from_millis(500);
const CLUSTER_REFRESH_COOLDOWN: Duration = Duration::from_secs(1);
const STACK_KEY_CAP: usize = 256;

/// Factory for `driver = "redis"`.
pub struct RedisDriverFactory;

impl KvDriverFactory for RedisDriverFactory {
    fn driver_name(&self) -> &'static str {
        "redis"
    }

    fn needs_io_runtime(&self) -> bool {
        true
    }

    fn resolve(
        &self,
        storage_name: &str,
        table: toml::Table,
        _config_dir: &Path,
    ) -> Result<Box<dyn PreparedStorage>> {
        let section: Section = table
            .try_into()
            .map_err(|e| anyhow!("kv.{storage_name}: {e}"))?;
        let settings = config::resolve(storage_name, section)?;
        Ok(Box::new(PreparedRedis {
            storage_name: storage_name.to_owned(),
            settings,
        }))
    }
}

struct PreparedRedis {
    storage_name: String,
    settings: Settings,
}

impl PreparedStorage for PreparedRedis {
    fn start(
        self: Box<Self>,
        io: &Handle,
        mut stop: watch::Receiver<bool>,
    ) -> Result<Arc<dyn KvDriver>> {
        let storage_name = self.storage_name;
        let settings = self.settings;
        let connect_timeout = settings.connect_timeout;
        let backend = io
            .block_on(async {
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|&v| v) => Err(anyhow!("server stopped")),
                    _ = tokio::time::sleep(connect_timeout) => Err(anyhow!(
                        "connect timed out after {}ms",
                        connect_timeout.as_millis()
                    )),
                    result = connect_backend(&settings, io.clone()) => result,
                }
            })
            .with_context(|| format!("connecting Redis KV storage \"{storage_name}\""))?;
        tracing::info!(
            target: "kv",
            storage = %storage_name,
            driver = "redis",
            timeout_ms = settings.timeout.as_millis() as u64,
            "started Redis KV storage"
        );
        Ok(Arc::new(RedisDriver {
            backend,
            prefix: Arc::from(settings.prefix),
            timeout: settings.timeout,
            limits: settings.limits,
        }))
    }
}

fn is_sentinel_failover_error(err: &RedisError) -> bool {
    err.is_unrecoverable_error()
        || err.is_timeout()
        || matches!(
            err.kind(),
            ErrorKind::Server(ServerErrorKind::ReadOnly | ServerErrorKind::MasterDown)
        )
}

fn should_skip_refresh(
    current_gen: u64,
    failed_gen: u64,
    last_attempt: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    current_gen != failed_gen
        || last_attempt.is_some_and(|at| now.saturating_duration_since(at) < cooldown)
}

// A fixed-address connection manager could reconnect to a former primary after failover.
// https://redis.io/docs/latest/develop/reference/sentinel-clients/#handle-reconnections
#[derive(Clone)]
struct SentinelLease {
    connection: MultiplexedConnection,
    generation: u64,
}

struct SentinelState {
    lease: SentinelLease,
    primary_addr: ConnectionAddr,
    // The active lookup owns the client. A disconnect during a probe needs one more lookup.
    client: Option<SentinelClient>,
    pending_reconnect: bool,
    last_lookup: Option<Instant>,
    last_reconnect: Option<Instant>,
}

struct SentinelConn {
    state: Mutex<SentinelState>,
    config: AsyncConnectionConfig,
    connect_timeout: Duration,
    io: Handle,
}

struct Primary {
    addr: ConnectionAddr,
    connection: MultiplexedConnection,
}

impl SentinelConn {
    fn state(&self) -> std::sync::MutexGuard<'_, SentinelState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if is_sentinel_failover_error(err) {
            self.trigger_refresh(failed_gen, true);
        }
    }

    fn trigger_refresh(self: &Arc<Self>, failed_gen: u64, force: bool) {
        let mut state = self.state();
        let last = if force {
            state.last_reconnect
        } else {
            state.last_lookup
        };
        if should_skip_refresh(
            state.lease.generation,
            failed_gen,
            last,
            Instant::now(),
            SENTINEL_REFRESH_COOLDOWN,
        ) {
            return;
        }
        let Some(mut client) = state.client.take() else {
            state.pending_reconnect |= force;
            return;
        };
        let this = Arc::clone(self);
        self.io.spawn(async move {
            let mut force = force;
            loop {
                let result = this.refresh_primary(&mut client, force).await;
                if let Err(err) = &result {
                    tracing::warn!(target: "kv", "redis sentinel primary refresh failed: {err:#}");
                }
                let mut state = this.state();
                let now = Instant::now();
                state.last_lookup = Some(now);
                if let Ok(Some(primary)) = result {
                    // A new primary can fail immediately. Allow a reconnect on the first failure.
                    state.last_reconnect = (state.primary_addr == primary.addr).then_some(now);
                    state.primary_addr = primary.addr;
                    state.lease.connection = primary.connection;
                    state.lease.generation = state.lease.generation.wrapping_add(1);
                } else if force {
                    state.last_reconnect = Some(now);
                }
                if std::mem::take(&mut state.pending_reconnect)
                    && !force
                    && state.lease.generation == failed_gen
                {
                    force = true;
                    continue;
                }
                state.client = Some(client);
                break;
            }
        });
    }

    async fn refresh_primary(
        &self,
        sentinel: &mut SentinelClient,
        force: bool,
    ) -> Result<Option<Primary>> {
        let limit = self.connect_timeout;
        let client = tokio::time::timeout(limit, sentinel.async_get_client())
            .await
            .context("Sentinel lookup timed out")??;
        let addr = client.get_connection_info().addr().clone();
        if !force {
            let current = {
                let state = self.state();
                (state.primary_addr == addr).then(|| state.lease.connection.clone())
            };
            // A short operation timeout can expire on a healthy socket.
            if let Some(mut conn) = current
                && let Ok(reply) =
                    tokio::time::timeout(limit, redis::cmd("PING").query_async::<()>(&mut conn))
                        .await
                && (reply.is_ok()
                    || reply.is_err_and(|e| e.kind() == ErrorKind::Server(ServerErrorKind::NoPerm)))
            {
                return Ok(None);
            }
        }
        let connection = client
            .get_multiplexed_async_connection_with_config(&self.config)
            .await
            .context("connecting to Redis Sentinel primary")?;
        Ok(Some(Primary { addr, connection }))
    }
}

type ClusterConnection = redis::cluster_async::ClusterConnection<ClusterNode>;

#[derive(Clone)]
struct ClusterNode(MultiplexedConnection);

impl Connect for ClusterNode {
    fn connect_with_config<'a, T>(info: T, config: AsyncConnectionConfig) -> RedisFuture<'a, Self>
    where
        T: redis::IntoConnectionInfo + Send + 'a,
    {
        Box::pin(async move {
            MultiplexedConnection::connect_with_config(info, config)
                .await
                .map(Self)
        })
    }
}

impl ConnectionLike for ClusterNode {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(async move {
            let reply = self.0.send_packed_command(cmd).await?;
            // A denied PING proves this node answered. Handle it before redis-rs combines replies
            // so OneSucceeded can finish while another primary is silent.
            // https://github.com/redis-rs/redis-rs/blob/2c10a590cc9ff91f5c9dfa23a37d2caa47e6df07/redis/src/cluster_handling/async_connection/mod.rs#L687-L722
            if let Value::ServerError(err) = &reply
                && err.kind() == Some(ServerErrorKind::NoPerm)
                && matches!(cmd.args_iter().next(), Some(redis::Arg::Simple(b"PING")))
            {
                return Ok(Value::Okay);
            }
            Ok(reply)
        })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        self.0.req_packed_commands(pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.0.get_db()
    }
}

struct ClusterConn {
    seeds: Vec<ClusterClient>,
    connect_timeout: Duration,
    io: Handle,
    state: Mutex<ClusterState>,
}

struct ClusterState {
    conn: Option<ClusterConnection>,
    generation: u64,
    last_attempt: Option<Instant>,
    recovery: Option<watch::Receiver<()>>,
}

struct ClusterLease {
    conn: ClusterConnection,
    generation: u64,
}

async fn connect_cluster(seeds: &[ClusterClient]) -> RedisResult<ClusterConnection> {
    // Each attempt includes discovery of the shards. A seed can answer PING and then stall.
    let attempts = seeds
        .iter()
        .map(|seed| Box::pin(seed.get_async_generic_connection::<ClusterNode>()));
    select_ok(attempts).await.map(|(connection, _)| connection)
}

async fn probe_cluster(
    mut conn: ClusterConnection,
    policy: ResponsePolicy,
    limit: Duration,
) -> bool {
    let route = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, Some(policy)));
    matches!(
        tokio::time::timeout(limit, conn.route_command(redis::cmd("PING"), route)).await,
        Ok(Ok(_))
    )
}

impl ClusterConn {
    fn state(&self) -> std::sync::MutexGuard<'_, ClusterState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn get(self: &Arc<Self>) -> Result<ClusterLease, KvError> {
        let generation = {
            let state = self.state();
            if let Some(conn) = &state.conn {
                return Ok(ClusterLease {
                    conn: conn.clone(),
                    generation: state.generation,
                });
            }
            state.generation
        };
        if let Some(mut pending) = self.trigger_refresh(generation) {
            let _ = pending.changed().await;
        }
        let state = self.state();
        let conn = state.conn.clone().ok_or_else(|| {
            KvError::Backend("Redis cluster connection recovery in progress".to_owned())
        })?;
        Ok(ClusterLease {
            conn,
            generation: state.generation,
        })
    }

    fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if err.is_unrecoverable_error() {
            self.trigger_refresh(failed_gen);
        }
    }

    fn trigger_refresh(self: &Arc<Self>, failed_gen: u64) -> Option<watch::Receiver<()>> {
        let mut state = self.state();
        if let Some(pending) = &state.recovery {
            return Some(pending.clone());
        }
        if should_skip_refresh(
            state.generation,
            failed_gen,
            state.last_attempt,
            Instant::now(),
            CLUSTER_REFRESH_COOLDOWN,
        ) {
            return None;
        }
        // Closing the sender wakes all commands that have no usable cluster connection.
        let (done, pending) = watch::channel(());
        state.recovery = Some(pending.clone());
        let current = state.conn.clone();
        let this = Arc::clone(self);
        self.io.spawn(async move {
            this.recover(current).await;
            let mut state = this.state();
            state.last_attempt = Some(Instant::now());
            state.recovery = None;
            drop(done);
        });
        Some(pending)
    }

    async fn recover(&self, current: Option<ClusterConnection>) {
        let limit = self.connect_timeout;
        if let Some(conn) = &current
            && probe_cluster(conn.clone(), ResponsePolicy::AllSucceeded, limit).await
        {
            return;
        }
        match tokio::time::timeout(limit, connect_cluster(&self.seeds)).await {
            Ok(Ok(fresh)) => {
                let mut state = self.state();
                state.conn = Some(fresh);
                state.generation = state.generation.wrapping_add(1);
                return;
            }
            Ok(Err(err)) => {
                tracing::warn!(target: "kv", "redis cluster connection refresh failed: {err}")
            }
            Err(_) => {
                tracing::warn!(target: "kv", "redis cluster connection refresh timed out after {}ms", limit.as_millis())
            }
        }
        // Keep serving available shards if a new connection cannot reach every primary.
        if let Some(conn) = current
            && !probe_cluster(
                conn,
                ResponsePolicy::OneSucceeded,
                limit.min(Duration::from_millis(500)),
            )
            .await
        {
            self.state().conn = None;
        }
    }
}

#[derive(Clone)]
enum RedisBackend {
    Standalone(ConnectionManager),
    Sentinel(Arc<SentinelConn>),
    Cluster(Arc<ClusterConn>),
}

async fn connect_backend(settings: &Settings, io: Handle) -> Result<RedisBackend> {
    let keepalive = TcpKeepalive::new()
        .with_time(settings.connect_timeout.max(Duration::from_secs(1)))
        .with_interval(Duration::from_secs(1));
    let tcp = TcpSettings::default().set_keepalive(keepalive);
    match &settings.topology {
        Topology::Standalone(info) => {
            let client = Client::open(info.clone().set_tcp_settings(tcp))
                .context("building Redis client")?;
            // A handle can extend the storage timeout. Only run_bounded sets a reply deadline.
            let config = ConnectionManagerConfig::new()
                .set_connection_timeout(Some(settings.connect_timeout))
                .set_response_timeout(None);
            let mut mgr = ConnectionManager::new_with_config(client, config)
                .await
                .context("opening Redis connection")?;
            // RESP2 setup can ignore NOAUTH on CLIENT SETINFO. An authenticated user can lack PING permission.
            if let Err(err) = redis::cmd("PING").query_async::<()>(&mut mgr).await
                && err.kind() != ErrorKind::Server(ServerErrorKind::NoPerm)
            {
                return Err(err).context("checking Redis connection");
            }
            Ok(RedisBackend::Standalone(mgr))
        }
        Topology::Cluster(nodes) => {
            let db = nodes[0].redis_settings().db();
            let seeds = nodes
                .iter()
                .map(|seed| {
                    ClusterClientBuilder::new([seed.clone()])
                        .database_id(db)
                        .connection_timeout(settings.connect_timeout)
                        .tcp_settings(tcp.clone())
                        .build()
                })
                .collect::<RedisResult<Vec<_>>>()
                .context("building Redis Cluster clients")?;
            let conn = connect_cluster(&seeds)
                .await
                .context("opening Redis Cluster connection")?;
            Ok(RedisBackend::Cluster(Arc::new(ClusterConn {
                seeds,
                connect_timeout: settings.connect_timeout,
                io,
                state: Mutex::new(ClusterState {
                    conn: Some(conn),
                    generation: 0,
                    last_attempt: None,
                    recovery: None,
                }),
            })))
        }
        Topology::Sentinel {
            sentinels,
            service_name,
            username,
            password,
            db,
            resp3,
            tls_mode,
        } => {
            let mut redis_info = RedisConnectionInfo::default().set_db(*db);
            if let Some(u) = username {
                redis_info = redis_info.set_username(u);
            }
            if let Some(p) = password {
                redis_info = redis_info.set_password(p);
            }
            if *resp3 {
                redis_info = redis_info.set_protocol(ProtocolVersion::RESP3);
            }
            let mut node_info = SentinelNodeConnectionInfo::default()
                .set_redis_connection_info(redis_info)
                .set_tcp_settings(tcp);
            if let Some(mode) = *tls_mode {
                node_info = node_info.set_tls_mode(mode);
            }
            let mut sentinel = SentinelClient::build(
                sentinels.clone(),
                service_name.clone(),
                Some(node_info),
                SentinelServerType::Master,
            )
            .context("building Redis Sentinel client")?;
            let config = AsyncConnectionConfig::new()
                .set_connection_timeout(Some(settings.connect_timeout))
                .set_response_timeout(None);
            let client = sentinel
                .async_get_client()
                .await
                .context("resolving Redis primary from Sentinel")?;
            let connection = client
                .get_multiplexed_async_connection_with_config(&config)
                .await
                .context("connecting to Redis Sentinel primary")?;
            Ok(RedisBackend::Sentinel(Arc::new(SentinelConn {
                state: Mutex::new(SentinelState {
                    lease: SentinelLease {
                        connection,
                        generation: 0,
                    },
                    primary_addr: client.get_connection_info().addr().clone(),
                    client: Some(sentinel),
                    pending_reconnect: false,
                    last_lookup: None,
                    last_reconnect: None,
                }),
                config,
                connect_timeout: settings.connect_timeout,
                io,
            })))
        }
    }
}

/// Redis / Valkey KV storage backend.
pub struct RedisDriver {
    backend: RedisBackend,
    prefix: Arc<[u8]>,
    timeout: Duration,
    limits: StorageLimits,
}

enum RefreshTarget {
    Sentinel {
        conn: Arc<SentinelConn>,
        generation: u64,
        force: bool,
    },
    Cluster {
        conn: Arc<ClusterConn>,
        generation: u64,
    },
}

fn timeout_error(timeout: Duration) -> KvError {
    let us = timeout.as_micros();
    if us.is_multiple_of(1000) {
        KvError::Timeout(format!("Redis operation timed out after {}ms", us / 1000))
    } else {
        KvError::Timeout(format!("Redis operation timed out after {us}us"))
    }
}

fn run_bounded<T: Send + 'static>(
    started_at: tokio::time::Instant,
    timeout: Duration,
    refresh: Option<RefreshTarget>,
    operation: impl Future<Output = Result<T, KvError>> + Send + 'static,
) -> KvStep<T> {
    // PHP_INT_MAX can exceed the clock range.
    let deadline = started_at.checked_add(timeout);
    KvStep::Pending(Box::pin(async move {
        let Some(deadline) = deadline else {
            return operation.await;
        };
        // Tokio polls the operation first, even if the timer is ready.
        if tokio::time::Instant::now() >= deadline {
            return Err(timeout_error(timeout));
        }
        if let Ok(result) = tokio::time::timeout_at(deadline, operation).await
            && tokio::time::Instant::now() < deadline
        {
            return result;
        }
        match refresh {
            Some(RefreshTarget::Sentinel {
                conn,
                generation,
                force,
            }) => conn.trigger_refresh(generation, force),
            Some(RefreshTarget::Cluster { conn, generation }) => {
                conn.trigger_refresh(generation);
            }
            None => {}
        }
        Err(timeout_error(timeout))
    }))
}

impl RedisDriver {
    fn run<T: Send + 'static>(
        &self,
        timeout: KvTimeout,
        operation: impl Future<Output = Result<T, KvError>> + Send + 'static,
    ) -> KvStep<T> {
        let effective = timeout.duration.unwrap_or(self.timeout);
        let refresh = match &self.backend {
            RedisBackend::Sentinel(conn) => Some(RefreshTarget::Sentinel {
                conn: Arc::clone(conn),
                generation: conn.state().lease.generation,
                force: effective >= self.timeout,
            }),
            RedisBackend::Cluster(conn) => Some(RefreshTarget::Cluster {
                conn: Arc::clone(conn),
                generation: conn.state().generation,
            }),
            RedisBackend::Standalone(_) => None,
        };
        run_bounded(timeout.started_at, effective, refresh, operation)
    }
}

fn map_redis_error(err: RedisError) -> KvError {
    if err.is_timeout() || err.kind() == ErrorKind::Io && err.to_string().contains("timed out") {
        KvError::Timeout(err.to_string())
    } else {
        KvError::Backend(err.to_string())
    }
}

/// Rounds a positive microsecond TTL up to whole milliseconds (never 0, which deletes in Redis).
pub(crate) fn ttl_to_px_ms(ttl: Duration) -> u64 {
    let ms = ttl.as_micros().div_ceil(1_000).max(1);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Passes `prefix + key` to `f`, using a stack buffer up to `STACK_KEY_CAP` bytes to avoid heap allocation.
fn with_prefixed_key<R>(prefix: &[u8], key: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    if prefix.is_empty() {
        return f(key);
    }
    let total = prefix.len() + key.len();
    if total <= STACK_KEY_CAP {
        let mut buf = [0u8; STACK_KEY_CAP];
        buf[..prefix.len()].copy_from_slice(prefix);
        buf[prefix.len()..total].copy_from_slice(key);
        f(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(prefix);
        buf.extend_from_slice(key);
        f(&buf)
    }
}

pub(crate) fn prefix_key(prefix: &[u8], key: &KvKey) -> KvKey {
    if prefix.is_empty() {
        return key.clone();
    }
    let total = prefix.len() + key.len();
    if total <= KV_KEY_INLINE_CAP {
        let mut buf = [0u8; KV_KEY_INLINE_CAP];
        buf[..prefix.len()].copy_from_slice(prefix);
        buf[prefix.len()..total].copy_from_slice(key.as_slice());
        KvKey::copy_from_slice(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(prefix);
        buf.extend_from_slice(key.as_slice());
        KvKey::from(buf)
    }
}

/// Escapes Redis `SCAN MATCH` glob metacharacters (`\`, `*`, `?`, `[`, `]`) in `prefix` and appends `*`.
pub(crate) fn escape_glob_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1);
    for &b in prefix {
        if matches!(b, b'\\' | b'*' | b'?' | b'[' | b']') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'*');
    out
}

/// Groups prefixed entries by Redis Cluster hash slot (`crc16::XMODEM % 16384`).
pub(crate) fn group_by_slot(entries: Vec<KvEntry>) -> HashMap<Slot, Vec<KvEntry>> {
    let mut groups: HashMap<Slot, Vec<KvEntry>> = HashMap::new();
    for entry in entries {
        groups
            .entry(Slot::for_key(&entry.key))
            .or_default()
            .push(entry);
    }
    groups
}

/// Groups prefixed keys by Redis Cluster hash slot so every batch targets one primary.
pub(crate) fn group_keys_by_slot<K: AsRef<[u8]>>(keys: Vec<K>) -> HashMap<Slot, Vec<K>> {
    let mut groups: HashMap<Slot, Vec<K>> = HashMap::new();
    for key in keys {
        groups
            .entry(Slot::for_key(key.as_ref()))
            .or_default()
            .push(key);
    }
    groups
}

async fn exec_cmd<T: redis::FromRedisValue>(backend: RedisBackend, cmd: Cmd) -> Result<T, KvError> {
    match backend {
        RedisBackend::Standalone(mut conn) => cmd.query_async(&mut conn).await,
        RedisBackend::Sentinel(s) => {
            let mut lease = s.state().lease.clone();
            cmd.query_async(&mut lease.connection)
                .await
                .inspect_err(|err| s.maybe_refresh(lease.generation, err))
        }
        RedisBackend::Cluster(cluster) => {
            let mut lease = cluster.get().await?;
            cmd.query_async(&mut lease.conn)
                .await
                .inspect_err(|err| cluster.maybe_refresh(lease.generation, err))
        }
    }
    .map_err(map_redis_error)
}

async fn exec_pipeline<T: redis::FromRedisValue>(
    backend: RedisBackend,
    pipe: redis::Pipeline,
) -> Result<T, KvError> {
    match backend {
        RedisBackend::Standalone(mut conn) => pipe.query_async(&mut conn).await,
        RedisBackend::Sentinel(s) => {
            let mut lease = s.state().lease.clone();
            pipe.query_async(&mut lease.connection)
                .await
                .inspect_err(|err| s.maybe_refresh(lease.generation, err))
        }
        RedisBackend::Cluster(cluster) => {
            let mut lease = cluster.get().await?;
            pipe.query_async(&mut lease.conn)
                .await
                .inspect_err(|err| cluster.maybe_refresh(lease.generation, err))
        }
    }
    .map_err(map_redis_error)
}

async fn clear_standalone<C: ConnectionLike>(conn: &mut C, prefix: &[u8]) -> RedisResult<()> {
    if prefix.is_empty() {
        return redis::cmd("FLUSHDB").arg("ASYNC").query_async(conn).await;
    }
    let pattern = escape_glob_prefix(prefix);
    let mut cursor = b"0".to_vec();
    loop {
        let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::cmd("SCAN")
            .arg(&cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(conn)
            .await?;
        if !keys.is_empty() {
            let mut del = redis::cmd("UNLINK");
            for key in &keys {
                del.arg(key);
            }
            let _: i64 = del.query_async(conn).await?;
        }
        if next_cursor == b"0" {
            break;
        }
        cursor = next_cursor;
    }
    Ok(())
}

fn build_scan_cmd(cursor: &[u8], pattern: Option<&[u8]>) -> Cmd {
    let mut cmd = redis::cmd("SCAN");
    cmd.arg(cursor);
    if let Some(pat) = pattern {
        cmd.arg("MATCH").arg(pat);
    }
    cmd.arg("COUNT").arg(SCAN_COUNT);
    cmd
}

struct NodeEndpoint<'a> {
    host: &'a str,
    port: u16,
}

fn unexpected_reply(msg: &'static str) -> RedisError {
    (ErrorKind::UnexpectedReturnType, msg).into()
}

fn split_node_addr(addr: &str) -> RedisResult<NodeEndpoint<'_>> {
    let (host, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| unexpected_reply("malformed cluster node address"))?;
    if host.is_empty() {
        return Err(unexpected_reply("malformed cluster node address"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| unexpected_reply("malformed cluster node port"))?;
    Ok(NodeEndpoint { host, port })
}

fn parse_slot_index(val: &Value, msg: &'static str) -> RedisResult<usize> {
    let Value::Int(raw) = val else {
        return Err(unexpected_reply(msg));
    };
    let idx = usize::try_from(*raw).map_err(|_| unexpected_reply(msg))?;
    if idx >= CLUSTER_SLOTS {
        return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
    }
    Ok(idx)
}

fn parse_primary_addr(node: Value, answering_host: &str) -> RedisResult<String> {
    let Value::Array(mut parts) = node else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    };
    if parts.len() < 2 {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    }
    let host_raw = match parts.remove(0) {
        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::SimpleString(s) => s,
        Value::Nil => String::new(),
        _ => return Err(unexpected_reply("malformed CLUSTER SLOTS primary host")),
    };
    if host_raw == "?" {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot range has unknown primary",
        )
            .into());
    }
    let host = if host_raw.is_empty() || host_raw == "0.0.0.0" || host_raw == "::" {
        answering_host
    } else {
        host_raw.trim_start_matches('[').trim_end_matches(']')
    };
    if host.is_empty() {
        return Err(unexpected_reply("empty CLUSTER SLOTS primary host"));
    }
    let Value::Int(port_raw) = parts.remove(0) else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary port"));
    };
    let port = u16::try_from(port_raw)
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| unexpected_reply("invalid CLUSTER SLOTS primary port"))?;
    Ok(format!("{host}:{port}"))
}

/// Parses `CLUSTER SLOTS` into the set of primary `host:port` keys matching `redis-rs`'s `AllMasters`
/// map keys, verifying full coverage of all 16384 slots so `clear()` never silently skips a shard.
fn parse_cluster_slot_primaries(
    slots_val: Value,
    answering_host: &str,
) -> RedisResult<HashSet<String>> {
    let Value::Array(ranges) = slots_val else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let mut covered = [false; CLUSTER_SLOTS];
    let mut primaries = HashSet::new();
    for range in ranges {
        let Value::Array(mut items) = range else {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        };
        if items.len() < 3 {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        }
        let start = parse_slot_index(&items[0], "invalid CLUSTER SLOTS range start")?;
        let end = parse_slot_index(&items[1], "invalid CLUSTER SLOTS range end")?;
        if start > end {
            return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
        }
        primaries.insert(parse_primary_addr(items.swap_remove(2), answering_host)?);
        covered[start..=end].fill(true);
    }
    if !covered.iter().all(|&c| c) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot coverage is incomplete",
        )
            .into());
    }
    Ok(primaries)
}

async fn cluster_expected_primaries(conn: &mut ClusterConnection) -> RedisResult<HashSet<String>> {
    let reply = conn
        .route_command(
            redis::cmd("CLUSTER").arg("SLOTS").clone(),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;
    let Value::Map(entries) = reply else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let Some((addr_val, slots_val)) = entries.into_iter().next() else {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "no reachable cluster primaries for CLUSTER SLOTS",
        )
            .into());
    };
    let addr_str: String = redis::from_redis_value(addr_val)?;
    let answering = split_node_addr(&addr_str)?;
    let slots_val = slots_val.extract_error()?;
    parse_cluster_slot_primaries(slots_val, answering.host)
}

/// Sends one single-slot `UNLINK` per hash slot concurrently so an unreachable primary always errors.
async fn unlink_cluster_keys<K: AsRef<[u8]>>(
    cluster: &ClusterConnection,
    keys: Vec<K>,
) -> RedisResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let groups = group_keys_by_slot(keys);
    let futs = groups.into_values().map(|batch| {
        let mut conn = cluster.clone();
        async move {
            let mut del = redis::cmd("UNLINK");
            for key in &batch {
                del.arg(key.as_ref());
            }
            let _: i64 = del.query_async(&mut conn).await?;
            Ok::<(), RedisError>(())
        }
    });
    try_join_all(futs).await?;
    Ok(())
}

struct ScannedNode {
    addr: String,
    reply: Value,
}

async fn clear_cluster(conn: &mut ClusterConnection, prefix: &[u8]) -> RedisResult<()> {
    let expected = cluster_expected_primaries(conn).await?;
    let pattern = (!prefix.is_empty()).then(|| escape_glob_prefix(prefix));
    let initial = conn
        .route_command(
            build_scan_cmd(b"0", pattern.as_deref()),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;

    let Value::Map(nodes) = initial else {
        return Err((
            ErrorKind::UnexpectedReturnType,
            "unexpected cluster SCAN response shape",
        )
            .into());
    };

    let mut seen = HashSet::with_capacity(nodes.len());
    let mut scanned = Vec::with_capacity(nodes.len());
    for (addr_val, resp_val) in nodes {
        let reply = resp_val.extract_error()?;
        let addr: String = redis::from_redis_value(addr_val)?;
        seen.insert(addr.clone());
        scanned.push(ScannedNode { addr, reply });
    }
    if !expected.iter().all(|addr| seen.contains(addr)) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster primary is unreachable during clear",
        )
            .into());
    }

    for node in scanned {
        let (mut cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(node.reply)?;
        unlink_cluster_keys(conn, keys).await?;

        if cursor == b"0" {
            continue;
        }
        let endpoint = split_node_addr(&node.addr)?;

        while cursor != b"0" {
            let next = conn
                .route_command(
                    build_scan_cmd(&cursor, pattern.as_deref()),
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                        host: endpoint.host.to_owned(),
                        port: endpoint.port,
                    }),
                )
                .await?
                .extract_error()?;
            let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(next)?;
            unlink_cluster_keys(conn, keys).await?;
            cursor = next_cursor;
        }
    }

    Ok(())
}

impl KvDriver for RedisDriver {
    fn limits(&self) -> StorageLimits {
        self.limits
    }

    fn get(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<Option<KvBytes>> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("GET");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let val: Option<Vec<u8>> = exec_cmd(backend, cmd).await?;
            Ok(val.map(KvBytes::from))
        })
    }

    fn get_many(&self, timeout: KvTimeout, keys: Vec<KvKey>) -> KvStep<Vec<KvEntry>> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(Vec::new()));
        }
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("MGET");
        for key in &keys {
            with_prefixed_key(&self.prefix, key.as_slice(), |pk| {
                cmd.arg(pk);
            });
        }
        self.run(timeout, async move {
            let values: Vec<Option<Vec<u8>>> = exec_cmd(backend, cmd).await?;
            let mut out = Vec::with_capacity(values.len());
            for (key, maybe_val) in keys.into_iter().zip(values) {
                if let Some(val) = maybe_val {
                    out.push(KvEntry {
                        key,
                        value: KvBytes::from(val),
                    });
                }
            }
            Ok(out)
        })
    }

    fn has(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<bool> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("EXISTS");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let count: i64 = exec_cmd(backend, cmd).await?;
            Ok(count > 0)
        })
    }

    fn set(
        &self,
        timeout: KvTimeout,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("SET");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        cmd.arg(value);
        if let Some(ttl) = ttl {
            cmd.arg("PX").arg(ttl_to_px_ms(ttl));
        }
        self.run(timeout, async move {
            let _: () = exec_cmd(backend, cmd).await?;
            Ok(())
        })
    }

    fn set_many(
        &self,
        timeout: KvTimeout,
        entries: Vec<KvEntry>,
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        if entries.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        match backend {
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => match ttl {
                None => {
                    let mut cmd = redis::cmd("MSET");
                    for entry in &entries {
                        with_prefixed_key(&self.prefix, entry.key.as_slice(), |pk| {
                            cmd.arg(pk);
                        });
                        cmd.arg(entry.value.as_slice());
                    }
                    self.run(timeout, async move {
                        let _: () = exec_cmd(backend, cmd).await?;
                        Ok(())
                    })
                }
                Some(ttl) => {
                    let ms = ttl_to_px_ms(ttl);
                    let mut pipe = redis::pipe();
                    for entry in &entries {
                        with_prefixed_key(&self.prefix, entry.key.as_slice(), |pk| {
                            pipe.cmd("SET")
                                .arg(pk)
                                .arg(entry.value.as_slice())
                                .arg("PX")
                                .arg(ms)
                                .ignore();
                        });
                    }
                    self.run(timeout, async move {
                        let _: () = exec_pipeline(backend, pipe).await?;
                        Ok(())
                    })
                }
            },
            RedisBackend::Cluster(cluster) => {
                let prefix = Arc::clone(&self.prefix);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    let prefixed: Vec<KvEntry> = entries
                        .into_iter()
                        .map(|entry| KvEntry {
                            key: prefix_key(&prefix, &entry.key),
                            value: entry.value,
                        })
                        .collect();
                    let groups = group_by_slot(prefixed);
                    let px_ms = ttl.map(ttl_to_px_ms);
                    let futs = groups.into_values().map(|batch| {
                        let mut conn = lease.conn.clone();
                        async move {
                            match px_ms {
                                None => {
                                    let mut cmd = redis::cmd("MSET");
                                    for entry in &batch {
                                        cmd.arg(entry.key.as_slice()).arg(entry.value.as_slice());
                                    }
                                    let _: () = cmd.query_async(&mut conn).await?;
                                }
                                Some(ms) => {
                                    let mut pipe = redis::pipe();
                                    for entry in &batch {
                                        pipe.cmd("SET")
                                            .arg(entry.key.as_slice())
                                            .arg(entry.value.as_slice())
                                            .arg("PX")
                                            .arg(ms)
                                            .ignore();
                                    }
                                    let _: () = pipe.query_async(&mut conn).await?;
                                }
                            }
                            Ok::<(), RedisError>(())
                        }
                    });
                    try_join_all(futs)
                        .await
                        .inspect_err(|err| cluster.maybe_refresh(lease.generation, err))
                        .map_err(map_redis_error)?;
                    Ok(())
                })
            }
        }
    }

    fn delete(&self, timeout: KvTimeout, key: &[u8]) -> KvStep<()> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("UNLINK");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let _: i64 = exec_cmd(backend, cmd).await?;
            Ok(())
        })
    }

    fn delete_many(&self, timeout: KvTimeout, keys: Vec<KvKey>) -> KvStep<()> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        match backend {
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => {
                let mut cmd = redis::cmd("UNLINK");
                for key in &keys {
                    with_prefixed_key(&self.prefix, key.as_slice(), |pk| {
                        cmd.arg(pk);
                    });
                }
                self.run(timeout, async move {
                    let _: i64 = exec_cmd(backend, cmd).await?;
                    Ok(())
                })
            }
            RedisBackend::Cluster(cluster) => {
                let prefix = Arc::clone(&self.prefix);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    let prefixed: Vec<KvKey> =
                        keys.iter().map(|k| prefix_key(&prefix, k)).collect();
                    unlink_cluster_keys(&lease.conn, prefixed)
                        .await
                        .inspect_err(|err| cluster.maybe_refresh(lease.generation, err))
                        .map_err(map_redis_error)
                })
            }
        }
    }

    fn set_ttl(&self, timeout: KvTimeout, key: &[u8], ttl: Option<Duration>) -> KvStep<bool> {
        let backend = self.backend.clone();
        match ttl {
            Some(ttl) => {
                let mut cmd = redis::cmd("PEXPIRE");
                with_prefixed_key(&self.prefix, key, |pk| {
                    cmd.arg(pk);
                });
                cmd.arg(ttl_to_px_ms(ttl));
                self.run(timeout, async move {
                    let updated: i64 = exec_cmd(backend, cmd).await?;
                    Ok(updated == 1)
                })
            }
            None => {
                // PERSIST alone returns 0 both for missing keys and persistent keys.
                // A single-key MULTI/EXEC checks existence atomically in 1 RTT (Cluster-safe).
                let mut pipe = redis::pipe();
                with_prefixed_key(&self.prefix, key, |pk| {
                    pipe.atomic().cmd("EXISTS").arg(pk).cmd("PERSIST").arg(pk);
                });
                self.run(timeout, async move {
                    let (exists, _persisted): (i64, i64) = exec_pipeline(backend, pipe).await?;
                    Ok(exists > 0)
                })
            }
        }
    }

    fn clear(&self, timeout: KvTimeout) -> KvStep<()> {
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(timeout, async move {
            match backend {
                RedisBackend::Standalone(mut conn) => clear_standalone(&mut conn, &prefix).await,
                RedisBackend::Sentinel(s) => {
                    let mut lease = s.state().lease.clone();
                    clear_standalone(&mut lease.connection, &prefix)
                        .await
                        .inspect_err(|err| s.maybe_refresh(lease.generation, err))
                }
                RedisBackend::Cluster(cluster) => {
                    let mut lease = cluster.get().await?;
                    clear_cluster(&mut lease.conn, &prefix)
                        .await
                        .inspect_err(|err| cluster.maybe_refresh(lease.generation, err))
                }
            }
            .map_err(map_redis_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_rounds_up_to_at_least_one_millisecond() {
        struct Case {
            us: u64,
            want_ms: u64,
        }
        let cases = [
            Case { us: 1, want_ms: 1 },
            Case {
                us: 999,
                want_ms: 1,
            },
            Case {
                us: 1_000,
                want_ms: 1,
            },
            Case {
                us: 1_001,
                want_ms: 2,
            },
            Case {
                us: 2_500,
                want_ms: 3,
            },
        ];
        for case in cases {
            assert_eq!(ttl_to_px_ms(Duration::from_micros(case.us)), case.want_ms);
        }
    }

    #[test]
    fn escape_glob_prefix_escapes_scan_match_metacharacters() {
        struct Case {
            prefix: &'static [u8],
            want: &'static [u8],
        }
        let cases = [
            Case {
                prefix: b"sess:",
                want: b"sess:*",
            },
            Case {
                prefix: b"a*b?c[d]e\\f:",
                want: br"a\*b\?c\[d\]e\\f:*",
            },
            Case {
                prefix: b"",
                want: b"*",
            },
        ];
        for case in cases {
            assert_eq!(escape_glob_prefix(case.prefix), case.want);
        }
    }

    #[test]
    fn group_by_slot_keeps_hash_tagged_keys_in_one_slot() {
        let entries = vec![
            KvEntry {
                key: KvKey::copy_from_slice(b"{tenant}:a"),
                value: KvBytes::copy_from_slice(b"1"),
            },
            KvEntry {
                key: KvKey::copy_from_slice(b"{tenant}:b"),
                value: KvBytes::copy_from_slice(b"2"),
            },
            KvEntry {
                key: KvKey::copy_from_slice(b"{other}:c"),
                value: KvBytes::copy_from_slice(b"3"),
            },
        ];
        let groups = group_by_slot(entries);
        let tenant_slot = Slot::for_key(b"{tenant}:a");
        assert_eq!(groups[&tenant_slot].len(), 2);
        let total: usize = groups.values().map(Vec::len).sum();
        assert_eq!(total, 3);

        let key_groups = group_keys_by_slot(vec![
            KvKey::copy_from_slice(b"{tenant}:a"),
            KvKey::copy_from_slice(b"{tenant}:b"),
            KvKey::copy_from_slice(b"{other}:c"),
        ]);
        assert_eq!(key_groups[&tenant_slot].len(), 2);
    }

    #[test]
    fn split_node_addr_handles_ipv4_ipv6_and_rejects_malformed() {
        let v4 = split_node_addr("127.0.0.1:6379").unwrap();
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 6379);

        let v6 = split_node_addr("dead::beef:30001").unwrap();
        assert_eq!(v6.host, "dead::beef");
        assert_eq!(v6.port, 30001);

        assert!(split_node_addr("no-port").is_err());
        assert!(split_node_addr(":6379").is_err());
        assert!(split_node_addr("127.0.0.1:bad").is_err());
    }

    #[test]
    fn parse_cluster_slot_primaries_validates_full_coverage_and_hosts() {
        fn slot_range(start: i64, end: i64, host: Value, port: i64) -> Value {
            Value::Array(vec![
                Value::Int(start),
                Value::Int(end),
                Value::Array(vec![host, Value::Int(port)]),
            ])
        }

        let complete = Value::Array(vec![
            slot_range(0, 5460, Value::BulkString(b"10.0.0.1".to_vec()), 7001),
            slot_range(5461, 10922, Value::BulkString(b"0.0.0.0".to_vec()), 7002),
            slot_range(10923, 16383, Value::BulkString(b"[::1]".to_vec()), 7003),
        ]);
        let primaries = parse_cluster_slot_primaries(complete, "10.0.0.9").unwrap();
        assert_eq!(
            primaries,
            HashSet::from([
                "10.0.0.1:7001".to_owned(),
                "10.0.0.9:7002".to_owned(),
                "::1:7003".to_owned(),
            ])
        );

        let incomplete = Value::Array(vec![slot_range(
            0,
            10000,
            Value::BulkString(b"10.0.0.1".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(incomplete, "10.0.0.9").is_err());

        let unknown_primary = Value::Array(vec![slot_range(
            0,
            16383,
            Value::BulkString(b"?".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(unknown_primary, "10.0.0.9").is_err());
    }

    #[test]
    fn sentinel_failover_detection_and_refresh_deduplication() {
        let timeout_err = RedisError::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ));
        let reset_err = RedisError::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        let readonly_err =
            RedisError::from((ErrorKind::Server(ServerErrorKind::ReadOnly), "READONLY"));
        let masterdown_err =
            RedisError::from((ErrorKind::Server(ServerErrorKind::MasterDown), "MASTERDOWN"));
        let generic_err = RedisError::from((
            ErrorKind::Server(ServerErrorKind::ResponseError),
            "ERR bad arg",
        ));

        assert!(is_sentinel_failover_error(&timeout_err));
        assert!(is_sentinel_failover_error(&reset_err));
        assert!(is_sentinel_failover_error(&readonly_err));
        assert!(is_sentinel_failover_error(&masterdown_err));
        assert!(!is_sentinel_failover_error(&generic_err));

        let t0 = Instant::now();
        assert!(!should_skip_refresh(
            0,
            0,
            None,
            t0,
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(should_skip_refresh(
            1,
            0,
            None,
            t0,
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + Duration::from_millis(100),
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(!should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + SENTINEL_REFRESH_COOLDOWN,
            SENTINEL_REFRESH_COOLDOWN
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn operation_deadline_includes_command_preparation_and_queue_time() {
        let start = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_millis(10)).await;
        let KvStep::Pending(fut) = run_bounded(
            start,
            Duration::from_millis(50),
            None,
            std::future::pending::<Result<(), KvError>>(),
        ) else {
            panic!("expected pending operation")
        };
        tokio::time::advance(Duration::from_millis(30)).await;
        assert_eq!(
            fut.await,
            Err(KvError::Timeout(
                "Redis operation timed out after 50ms".into()
            ))
        );
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }

    #[tokio::test(start_paused = true)]
    async fn operation_that_expires_during_preparation_does_not_send_a_command() {
        let start = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_micros(501)).await;
        let KvStep::Pending(fut) =
            run_bounded::<()>(start, Duration::from_micros(500), None, async {
                panic!("polled an expired command");
            })
        else {
            panic!("expected pending operation")
        };
        assert_eq!(
            fut.await,
            Err(KvError::Timeout(
                "Redis operation timed out after 500us".into()
            ))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_wins_when_the_reply_and_deadline_are_both_ready() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let KvStep::Pending(mut fut) = run_bounded(
            tokio::time::Instant::now(),
            Duration::from_millis(5),
            None,
            async { Ok(rx.await.unwrap()) },
        ) else {
            panic!("expected pending operation")
        };
        assert!(futures_util::FutureExt::now_or_never(&mut fut).is_none());
        tokio::time::advance(Duration::from_millis(6)).await;
        tx.send(7).unwrap();
        assert_eq!(
            fut.await,
            Err(KvError::Timeout(
                "Redis operation timed out after 5ms".into()
            ))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn largest_php_timeout_allows_the_reply() {
        let KvStep::Pending(fut) = run_bounded(
            tokio::time::Instant::now(),
            Duration::from_micros(i64::MAX as u64),
            None,
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(42)
            },
        ) else {
            panic!("expected pending operation")
        };
        assert_eq!(fut.await, Ok(42));
    }
}
