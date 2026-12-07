//! Accept loop, sharded `current_thread` `LocalSet` IO runtimes running `hyper` 1.x, and graceful drain.

use std::cell::Cell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use http::{Extensions, Method, Request as HttpRequest, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use rapira_http_middleware::{MiddlewareChain, Peer};
use rapira_net::Serve;
use rapira_otel::Otel;
use rapira_otel::opentelemetry_sdk::trace::SdkTracer;
use rapira_sapi::CgiExchange;
use rapira_sapi::work::{Intake, Refused, Unit, now_unix_f64};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::LocalSet;

use crate::intake::{self, Admit, IntakeLimits, Prepared};
use crate::io::{
    ConnPhase, Inflight, InflightShard, LocalInflight, RawIo, RequestScope, ShardIo, TrackBody,
};
use crate::php::ExchangeState;
use crate::responder::{HttpResponder, ResponseBody, build_php_response, build_short_response};
use crate::{Config, Server};

/// Maximum HTTP/1.x request head size in bytes (`431 Request Header Fields Too Large` above this).
const MAX_HEADER_BYTES: usize = 64 << 10;

/// State shared across every HTTP IO shard.
pub(crate) struct Shared {
    pub cfg: Config,
    pub intake: Intake,
    pub chain: Arc<MiddlewareChain>,
    pub inflight: Arc<Inflight>,
    pub tracer: Option<SdkTracer>,
    /// True while the listener drains. Each response then closes its connection.
    pub closing: Arc<AtomicBool>,
}

/// `!Send` state owned by one `LocalSet` IO shard to avoid cross-core atomics and `watch` mutexes.
pub(crate) struct ShardState {
    pub shared: Arc<Shared>,
    pub otel: crate::otel::OtelShard,
    pub inflight: Rc<LocalInflight>,
    local_open: Cell<usize>,
    draining: Cell<bool>,
    drained: Notify,
}

impl ShardState {
    #[inline]
    fn inc_open(&self) {
        self.local_open.set(self.local_open.get() + 1);
    }

    #[inline]
    fn dec_open(&self) {
        let next = self.local_open.get() - 1;
        self.local_open.set(next);
        if next == 0 && self.draining.get() {
            self.drained.notify_one();
        }
    }
}

/// `!Send` per-connection context passed by `Rc::clone` into `service_fn`, avoiding per-request `Arc` atomics.
pub(crate) struct ConnCtx {
    pub shard: Rc<ShardState>,
    pub phase: Rc<ConnPhase>,
    pub otel: crate::otel::ConnCache,
    pub remote: SocketAddr,
    pub server: SocketAddr,
}

/// Handles one HTTP request on the connection's IO shard.
async fn handle_request(
    conn: Rc<ConnCtx>,
    mut req: HttpRequest<Incoming>,
) -> Result<Response<TrackBody<ResponseBody>>, std::convert::Infallible> {
    let mut scope = RequestScope::new(Rc::clone(&conn.phase), Rc::clone(&conn.shard.inflight));
    let shared = &conn.shard.shared;
    if let Some(tracer) = &shared.tracer {
        let (mut parts, body) = req.into_parts();
        if let Some(span) = crate::otel::start_request(
            tracer,
            &mut parts,
            &conn.remote,
            &conn.otel,
            &conn.shard.otel,
        ) {
            scope.attach_span(span);
        }
        req = HttpRequest::from_parts(parts, body);
    }
    let is_head = req.method() == Method::HEAD;

    let peer = Peer {
        remote: conn.remote,
        server: conn.server,
        https: false,
        received_at: now_unix_f64(),
    };

    let limits = IntakeLimits {
        superglobals: shared.cfg.superglobals,
        max_body_size: shared.cfg.max_body_size,
        body_timeout: shared.cfg.keepalive_timeout,
        uploads: shared.cfg.uploads.as_ref(),
    };

    let (request, multipart, budget_bytes, extensions) =
        match intake::admit(req, peer, &shared.chain, &limits) {
            Ok(Admit::Ready(request)) => (request, None, 0, Extensions::new()),
            Ok(Admit::Pending(pending)) => match pending.finish(&shared.chain, &limits).await {
                Ok(Prepared::Short {
                    outer_depth,
                    short,
                    extensions,
                }) => {
                    let closing = shared.closing.load(Ordering::Acquire);
                    return Ok(
                        match build_short_response(
                            &shared.chain,
                            outer_depth,
                            is_head,
                            closing,
                            &extensions,
                            short,
                        )
                        .await
                        {
                            Ok(resp) => scope.track(resp),
                            Err(status) => scope.refuse(status),
                        },
                    );
                }
                Ok(Prepared::Dispatch {
                    request,
                    multipart,
                    budget_bytes,
                    extensions,
                }) => (request, multipart, budget_bytes, extensions),
                Err(status) => return Ok(scope.refuse(status)),
            },
            Err(status) => return Ok(scope.refuse(status)),
        };

    let slot = conn.phase.take_or_alloc_slot();
    let responder = HttpResponder::with_slot(Arc::clone(&slot), is_head);
    scope.attach_slot(slot);
    let unit = if shared.cfg.superglobals {
        Unit::Cgi(Box::new(CgiExchange::new(request, Box::new(responder))))
    } else {
        Unit::Dispatcher(Box::new(ExchangeState::new(request, multipart, responder)))
    };
    if let Err(refused) = shared.intake.submit(unit, budget_bytes).await {
        let status = match refused {
            Refused::OverBudget | Refused::Saturated => StatusCode::SERVICE_UNAVAILABLE,
        };
        return Ok(scope.refuse(status));
    }
    let start = match scope.wait_start().await {
        Ok(start) => start,
        Err(()) => return Ok(scope.refuse(StatusCode::BAD_GATEWAY)),
    };

    let closing = shared.closing.load(Ordering::Acquire);
    Ok(
        match build_php_response(&shared.chain, is_head, closing, &extensions, start).await {
            Ok(resp) => scope.track(resp),
            Err(status) => scope.refuse(status),
        },
    )
}

struct OpenConnGuard(Rc<ShardState>);

impl Drop for OpenConnGuard {
    fn drop(&mut self) {
        self.0.dec_open();
    }
}

/// Runs one dedicated single-threaded IO shard (`current_thread` runtime + `!Send` `LocalSet`).
fn run_shard(
    shared: Arc<Shared>,
    inflight_atomic: Arc<InflightShard>,
    mut rx: mpsc::UnboundedReceiver<(std::net::TcpStream, SocketAddr)>,
    mut cut: watch::Receiver<bool>,
    ready: std_mpsc::SyncSender<std::io::Result<()>>,
    rx_drained: oneshot::Sender<usize>,
    done: oneshot::Sender<()>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => {
            let _ = ready.send(Ok(()));
            rt
        }
        Err(e) => {
            tracing::error!(target: "http", "failed to start HTTP IO shard runtime: {e}");
            let _ = ready.send(Err(e));
            let _ = done.send(());
            return;
        }
    };

    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .auto_date_header(true)
        .writev(true)
        .max_buf_size(MAX_HEADER_BYTES)
        .max_header_size(MAX_HEADER_BYTES)
        .header_read_timeout(None);
    let builder = Rc::new(builder);

    // Cache the local address when bound to a specific non-ephemeral TCP socket to skip per-accept `local_addr`.
    let fixed_tcp_local = (!shared.cfg.listen.ip().is_unspecified()
        && shared.cfg.listen.port() != 0)
        .then_some(shared.cfg.listen);

    let otel = crate::otel::OtelShard::new(&shared.cfg);
    let shard_state = Rc::new(ShardState {
        shared,
        otel,
        inflight: Rc::new(LocalInflight::new(inflight_atomic)),
        local_open: Cell::new(0),
        draining: Cell::new(false),
        drained: Notify::new(),
    });

    let local = LocalSet::new();
    rt.block_on(local.run_until(async move {
        loop {
            let (stream, peer) = tokio::select! {
                biased;
                res = rx.recv() => match res {
                    Some(conn) => conn,
                    None => break,
                },
                _ = cut.wait_for(|&c| c) => break,
            };
            let server = match fixed_tcp_local {
                Some(addr) => addr,
                None => match stream.local_addr() {
                    Ok(server) => server,
                    Err(e) => {
                        tracing::debug!(target: "http", "connection from {peer} dropped: {e}");
                        continue;
                    }
                },
            };
            // Bind each accepted Winsock handle to this shard's IOCP runtime.
            let raw = match RawIo::from_tcp(stream) {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(target: "http", "registering tcp connection from {peer}: {e}");
                    continue;
                }
            };
            spawn_shard_conn(&builder, &shard_state, raw, peer, server);
        }
        shard_state.draining.set(true);
        let _ = rx_drained.send(shard_state.local_open.get());
        if shard_state.local_open.get() > 0 {
            let drained = shard_state.drained.notified();
            tokio::select! {
                biased;
                _ = cut.wait_for(|&c| c) => {}
                () = drained => {}
            }
        }
    }));
    {
        let _enter = rt.enter();
        drop(local);
    }
    rt.shutdown_background();
    let _ = done.send(());
}

fn spawn_shard_conn(
    builder: &Rc<http1::Builder>,
    shard_state: &Rc<ShardState>,
    raw: RawIo,
    remote: SocketAddr,
    server: SocketAddr,
) {
    shard_state.inc_open();
    let open_guard = OpenConnGuard(Rc::clone(shard_state));
    let builder = Rc::clone(builder);
    let phase = ConnPhase::new();
    let keepalive = shard_state.shared.cfg.keepalive_timeout;
    let write_timeout = shard_state.shared.cfg.write_timeout;
    let conn = Rc::new(ConnCtx {
        shard: Rc::clone(shard_state),
        phase: Rc::clone(&phase),
        otel: crate::otel::ConnCache::new(),
        remote,
        server,
    });
    tokio::task::spawn_local(async move {
        let _open_guard = open_guard;
        let io = ShardIo::new(raw, phase, keepalive, write_timeout);
        let svc = service_fn(move |req| handle_request(Rc::clone(&conn), req));
        if let Err(err) = builder.serve_connection(io, svc).await {
            tracing::debug!(target: "http", "connection closed with error: {err}");
        }
    });
}

struct ShardDispatch {
    senders: Vec<mpsc::UnboundedSender<(std::net::TcpStream, SocketAddr)>>,
    next: AtomicUsize,
}

/// Sends accepted raw TCP sockets round-robin to the IO shards.
#[derive(Clone)]
struct ShardedListener {
    inner: Arc<ShardDispatch>,
}

impl ShardedListener {
    fn dispatch(&self, stream: std::net::TcpStream, peer: SocketAddr) {
        let idx = self.inner.next.fetch_add(1, Ordering::Relaxed) % self.inner.senders.len();
        let _ = self.inner.senders[idx].send((stream, peer));
    }
}

impl Serve for ShardedListener {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: SocketAddr) {
        self.dispatch(stream, peer);
    }
}

/// Everything the accept loop hands to the IO shards, and the drain that follows it.
struct Serving {
    shared: Arc<Shared>,
    cut: watch::Sender<bool>,
    rx_drained_rxs: Vec<oneshot::Receiver<usize>>,
    done_rxs: Vec<oneshot::Receiver<()>>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.cut.send_replace(true);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn wait_shards_ready(ready_rxs: Vec<std_mpsc::Receiver<std::io::Result<()>>>) -> Result<()> {
    for (i, ready_rx) in ready_rxs.into_iter().enumerate() {
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(e).with_context(|| format!("starting HTTP IO shard {i} runtime"));
            }
            Err(_) => {
                return Err(anyhow!("HTTP IO shard {i} exited before runtime startup"));
            }
        }
    }
    Ok(())
}

impl Serving {
    fn start(
        intake: Intake,
        mut config: Config,
        otel: Option<Arc<Otel>>,
    ) -> Result<(Self, ShardedListener)> {
        let cpus = thread::available_parallelism().map_or(1, usize::from);
        let num_shards = cpus.clamp(1, 16);
        let chain = Arc::new(MiddlewareChain::new(std::mem::take(&mut config.middleware)));
        let shared = Arc::new(Shared {
            cfg: config,
            intake,
            chain,
            inflight: Arc::new(Inflight::with_shards(num_shards)),
            tracer: otel.as_deref().map(Otel::tracer),
            closing: Arc::new(AtomicBool::new(false)),
        });
        let (cut, _) = watch::channel(false);
        let mut senders = Vec::with_capacity(num_shards);
        let mut serving = Self {
            shared,
            cut,
            rx_drained_rxs: Vec::with_capacity(num_shards),
            done_rxs: Vec::with_capacity(num_shards),
            handles: Vec::with_capacity(num_shards),
        };
        let mut ready_rxs = Vec::with_capacity(num_shards);
        for i in 0..num_shards {
            let (tx, rx) = mpsc::unbounded_channel();
            let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
            let (rx_drained_tx, rx_drained_rx) = oneshot::channel();
            let (done_tx, done_rx) = oneshot::channel();
            let shard = serving.shared.inflight.shard_at(i);
            let shared_clone = Arc::clone(&serving.shared);
            let cut_rx = serving.cut.subscribe();
            let handle = thread::Builder::new()
                .name(format!("rapira-io-{i}"))
                .spawn(move || {
                    run_shard(
                        shared_clone,
                        shard,
                        rx,
                        cut_rx,
                        ready_tx,
                        rx_drained_tx,
                        done_tx,
                    );
                })
                .with_context(|| format!("spawning HTTP IO shard {i}"))?;
            senders.push(tx);
            serving.rx_drained_rxs.push(rx_drained_rx);
            serving.done_rxs.push(done_rx);
            serving.handles.push(handle);
            ready_rxs.push(ready_rx);
        }
        wait_shards_ready(ready_rxs)?;
        let listener = ShardedListener {
            inner: Arc::new(ShardDispatch {
                senders,
                next: AtomicUsize::new(0),
            }),
        };
        Ok((serving, listener))
    }

    async fn join_shards(&mut self) {
        self.cut.send_replace(true);
        let handles = std::mem::take(&mut self.handles);
        let _ = tokio::task::spawn_blocking(move || {
            for handle in handles {
                let _ = handle.join();
            }
        })
        .await;
    }

    /// A held connection closes after its next response. An idle connection can stay open for the full grace period.
    async fn drain(mut self, grace: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + grace;
        self.shared.closing.store(true, Ordering::Release);
        let rx_drained_rxs = std::mem::take(&mut self.rx_drained_rxs);
        let mut open = 0usize;
        let _ = tokio::time::timeout_at(deadline, async {
            for rx in rx_drained_rxs {
                if let Ok(n) = rx.await {
                    open += n;
                }
            }
        })
        .await;
        tracing::info!(target: "http", "draining {open} open connections");
        let done_rxs = std::mem::take(&mut self.done_rxs);
        let _ = tokio::time::timeout_at(deadline, async move {
            for rx in done_rxs {
                let _ = rx.await;
            }
        })
        .await;
        let stranded = self.shared.inflight.count();
        self.join_shards().await;
        if stranded > 0 {
            return Err(anyhow!(
                "http drain timed out after {grace:?} with {stranded} request(s) in flight; \
                 their responses were cut short"
            ));
        }
        tracing::info!(target: "http", "drained cleanly; accept loop stopped");
        Ok(())
    }
}

pub(crate) async fn serve(
    server: Server,
    intake: Intake,
    otel: Option<Arc<Otel>>,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
) -> Result<()> {
    let Server {
        config,
        prepared,
        spool: _spool,
    } = server;
    let (mut serving, listener) = Serving::start(intake, config, otel)?;
    match prepared.run(stop, listener).await {
        Ok(()) => serving.drain(drain_grace).await,
        Err(e) => {
            serving.join_shards().await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use windows_sys::Win32::Foundation::ERROR_TOO_MANY_OPEN_FILES;

    use super::*;

    #[test]
    fn wait_shards_ready_propagates_startup_failures() {
        enum Outcome {
            Ok,
            BuildErr,
            Exited,
        }
        struct Case {
            name: &'static str,
            shards: &'static [Outcome],
            want_err_contains: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "all shards ready returns Ok",
                shards: &[Outcome::Ok, Outcome::Ok],
                want_err_contains: None,
            },
            Case {
                name: "shard runtime build error returns Err with shard index",
                shards: &[Outcome::Ok, Outcome::BuildErr],
                want_err_contains: Some("starting HTTP IO shard 1 runtime"),
            },
            Case {
                name: "shard exiting before signaling returns Err with shard index",
                shards: &[Outcome::Exited, Outcome::Ok],
                want_err_contains: Some("HTTP IO shard 0 exited before runtime startup"),
            },
        ];

        for case in cases {
            let mut rxs = Vec::with_capacity(case.shards.len());
            for outcome in case.shards {
                let (tx, rx) = std_mpsc::sync_channel(1);
                match outcome {
                    Outcome::Ok => tx.send(Ok(())).unwrap(),
                    Outcome::BuildErr => tx
                        .send(Err(io::Error::from_raw_os_error(
                            ERROR_TOO_MANY_OPEN_FILES as i32,
                        )))
                        .unwrap(),
                    Outcome::Exited => drop(tx),
                }
                rxs.push(rx);
            }
            let got = wait_shards_ready(rxs);
            match case.want_err_contains {
                None => assert!(got.is_ok(), "{}: got={got:?}", case.name),
                Some(needle) => {
                    let msg = format!("{:#}", got.expect_err(case.name));
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
            }
        }
    }
}
