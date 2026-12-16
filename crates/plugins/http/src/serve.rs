//! The shared listener sends each HTTP connection to one local Tokio runtime.

use std::cell::Cell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use http::{Method, Request as HttpRequest, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use rapira_http_middleware::{MiddlewareChain, Peer};
use rapira_net::Serve;
use rapira_otel::Otel;
use rapira_otel::opentelemetry_sdk::trace::SdkTracer;
use rapira_sapi::CgiExchange;
use rapira_sapi::work::{Intake, Refused, Unit, now_unix_f64};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::LocalSet;

use crate::intake::{self, Admit, Dispatch, IntakeLimits, Prepared};
use crate::io::{ConnPhase, RequestScope, TimedIo, TrackBody};
use crate::php::ExchangeState;
use crate::responder::{HttpResponder, ResponseBody, build_php_response, build_short_response};
use crate::{Config, Server};

/// Maximum HTTP/1.x request head size in bytes (`431 Request Header Fields Too Large` above this).
const MAX_HEADER_BYTES: usize = 64 << 10;

struct Shared {
    cfg: Config,
    intake: Intake,
    chain: MiddlewareChain,
    builder: http1::Builder,
    tracer: Option<SdkTracer>,
    closing: AtomicBool,
}

struct Shard {
    shared: Arc<Shared>,
    otel: crate::otel::ServerInfo,
    inflight: Rc<Cell<usize>>,
}

struct Connection {
    shard: Rc<Shard>,
    phase: Rc<ConnPhase>,
    otel: crate::otel::ConnCache,
    remote: SocketAddr,
    server: SocketAddr,
}

async fn handle_request(
    conn: Rc<Connection>,
    mut req: HttpRequest<Incoming>,
) -> Result<Response<TrackBody<ResponseBody>>, std::convert::Infallible> {
    let mut scope = RequestScope::new(Rc::clone(&conn.phase));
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

    let prepared = match intake::admit(req, peer, &shared.chain, &limits) {
        Ok(Admit::Ready(dispatch)) => Ok(Prepared::Dispatch(dispatch)),
        Ok(Admit::Pending(pending)) => pending.finish(&shared.chain, &limits).await,
        Err(status) => Err(status),
    };
    let Dispatch {
        request,
        multipart,
        budget_bytes,
        extensions,
    } = match prepared {
        Ok(Prepared::Dispatch(dispatch)) => dispatch,
        Ok(Prepared::Short(reply)) => {
            let closing = shared.closing.load(Ordering::Acquire);
            return Ok(
                match build_short_response(&shared.chain, is_head, closing, reply).await {
                    Ok(resp) => scope.track(resp),
                    Err(status) => scope.refuse(status),
                },
            );
        }
        Err(status) => return Ok(scope.refuse(status)),
    };

    let responder = HttpResponder::with_slot(scope.response_slot(), is_head);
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

struct Accepted {
    socket: std::net::TcpStream,
    remote: SocketAddr,
    server: SocketAddr,
    // Count the connection from acceptance until the task releases the socket.
    open: watch::Receiver<()>,
}

impl Connection {
    fn spawn(shard: &Rc<Shard>, accepted: Accepted) {
        let conn = Rc::new(Self {
            shard: Rc::clone(shard),
            phase: ConnPhase::new(Rc::clone(&shard.inflight)),
            otel: crate::otel::ConnCache::default(),
            remote: accepted.remote,
            server: accepted.server,
        });
        tokio::task::spawn_local(conn.serve(accepted.socket, accepted.open));
    }

    async fn serve(self: Rc<Self>, stream: std::net::TcpStream, _open: watch::Receiver<()>) {
        let stream = match TcpStream::from_std(stream) {
            Ok(stream) => stream,
            Err(e) => {
                tracing::debug!(target: "http", "registering connection from {:?}: {e}", self.remote);
                return;
            }
        };
        let shared = &self.shard.shared;
        let io = TimedIo::new(
            stream,
            Rc::clone(&self.phase),
            shared.cfg.keepalive_timeout,
            shared.cfg.write_timeout,
        );
        let svc = service_fn(|req| handle_request(Rc::clone(&self), req));
        if let Err(err) = shared.builder.serve_connection(io, svc).await {
            tracing::debug!(target: "http", "connection closed with error: {err}");
        }
    }
}

fn run_shard(
    shared: Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<Accepted>,
    ready: oneshot::Sender<std::io::Result<()>>,
) -> usize {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return 0;
        }
    };
    let _ = ready.send(Ok(()));
    let shard = Rc::new(Shard {
        otel: crate::otel::ServerInfo::new(&shared.cfg.server_name, shared.cfg.server_port),
        shared,
        inflight: Rc::default(),
    });
    let run = async move {
        let tasks = LocalSet::new();
        tasks
            .run_until(async {
                while let Some(accepted) = rx.recv().await {
                    Connection::spawn(&shard, accepted);
                }
            })
            .await;
        // Count unfinished requests before the local tasks drop their request scopes.
        shard.inflight.get()
    };
    // Dropping the runtime during unwinding waits for blocking file operations.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(run)));
    rt.shutdown_background();
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

struct Serving {
    shared: Arc<Shared>,
    open: watch::Sender<()>,
    senders: Vec<mpsc::UnboundedSender<Accepted>>,
    threads: Vec<thread::JoinHandle<usize>>,
}

async fn wait_shards_ready(ready: Vec<oneshot::Receiver<std::io::Result<()>>>) -> Result<()> {
    for (i, status) in ready.into_iter().enumerate() {
        status
            .await
            .with_context(|| format!("HTTP IO thread {i} exited during startup"))?
            .with_context(|| format!("starting HTTP IO runtime {i}"))?;
    }
    Ok(())
}

/// Waits for the first shard receiver to close unexpectedly.
async fn wait_shard_exit(senders: &[mpsc::UnboundedSender<Accepted>]) -> Result<()> {
    let mut pending: FuturesUnordered<_> = senders
        .iter()
        .enumerate()
        .map(|(i, tx)| async move {
            tx.closed().await;
            i
        })
        .collect();
    let i = pending
        .next()
        .await
        .expect("serving starts at least one HTTP IO shard");
    Err(anyhow::anyhow!("HTTP IO thread {i} exited while serving"))
}

impl Serving {
    async fn start(shared: Arc<Shared>) -> Result<Self> {
        let count = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(16);
        let mut serving = Self {
            shared,
            open: watch::Sender::default(),
            senders: Vec::with_capacity(count),
            threads: Vec::with_capacity(count),
        };
        let mut ready = Vec::with_capacity(count);
        for i in 0..count {
            let (tx, rx) = mpsc::unbounded_channel();
            let (started, status) = oneshot::channel();
            let shared = Arc::clone(&serving.shared);
            let thread = thread::Builder::new()
                .name(format!("rapira-io-{i}"))
                .spawn(move || run_shard(shared, rx, started))
                .with_context(|| format!("spawning HTTP IO thread {i}"))?;
            serving.senders.push(tx);
            serving.threads.push(thread);
            ready.push(status);
        }
        wait_shards_ready(ready).await?;
        Ok(serving)
    }

    async fn stop(mut self, result: Result<()>, grace: Duration) -> Result<()> {
        if let Err(err) = result {
            self.senders.clear();
            // Report the failure now. The server starts its stop deadline on this error.
            tokio::task::spawn_blocking(move || drop(self));
            return Err(err);
        }
        self.shared.closing.store(true, Ordering::Release);
        let open = self.open.receiver_count();
        tracing::info!(target: "http", "draining {open} open connections");
        let _ = tokio::time::timeout(grace, self.open.closed()).await;
        self.senders.clear();
        let stranded = tokio::task::spawn_blocking(move || self.join()).await??;
        ensure!(
            stranded == 0,
            "http drain timed out after {grace:?} with {stranded} request(s) in flight; their responses were cut short"
        );
        tracing::info!(target: "http", "drained cleanly; accept loop stopped");
        Ok(())
    }

    fn join(&mut self) -> Result<usize> {
        self.senders.clear();
        let mut stranded = 0;
        let mut failed = false;
        for thread in self.threads.drain(..) {
            match thread.join() {
                Ok(count) => stranded += count,
                Err(_) => failed = true,
            }
        }
        ensure!(!failed, "HTTP IO thread panicked");
        Ok(stranded)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        // Also join threads if another thread fails to start.
        let _ = self.join();
    }
}

// The Winsock accept loop owns this value on its blocking thread.
struct Listener {
    listen: SocketAddr,
    open: watch::Sender<()>,
    senders: Vec<mpsc::UnboundedSender<Accepted>>,
    next: Cell<usize>,
}

impl Serve for Listener {
    fn spawn_tcp(&self, socket: std::net::TcpStream, remote: SocketAddr) {
        let server = if self.listen.ip().is_unspecified() {
            match socket.local_addr() {
                Ok(addr) => addr,
                Err(e) => {
                    tracing::debug!(target: "http", "connection from {remote} dropped: {e}");
                    return;
                }
            }
        } else {
            self.listen
        };
        let i = self.next.get();
        self.next.set((i + 1) % self.senders.len());
        let _ = self.senders[i].send(Accepted {
            socket,
            remote,
            server,
            open: self.open.subscribe(),
        });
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
        mut config,
        prepared,
    } = server;
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .auto_date_header(true)
        .writev(true)
        .max_buf_size(MAX_HEADER_BYTES)
        .max_header_size(MAX_HEADER_BYTES)
        .header_read_timeout(None);
    let shared = Arc::new(Shared {
        builder,
        chain: MiddlewareChain::new(std::mem::take(&mut config.middleware)),
        tracer: otel.as_deref().map(Otel::tracer),
        closing: AtomicBool::new(false),
        cfg: config,
        intake,
    });
    let serving = Serving::start(shared).await?;
    let listener = Listener {
        listen: serving.shared.cfg.listen,
        open: serving.open.clone(),
        senders: serving.senders.clone(),
        next: Cell::new(0),
    };
    let result = tokio::select! {
        biased;
        result = prepared.run(stop, listener) => result,
        result = wait_shard_exit(&serving.senders) => result,
    };
    serving.stop(result, drain_grace).await
}

#[cfg(test)]
mod tests {
    use std::io;
    use windows_sys::Win32::Foundation::ERROR_TOO_MANY_OPEN_FILES;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn wait_shard_exit_reports_first_closed_shard() {
        enum Action {
            KeepOpen,
            CloseBeforePoll(usize),
            CloseAfterPoll(usize),
        }
        struct Case {
            name: &'static str,
            shards: usize,
            action: Action,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "all receivers stay open",
                shards: 3,
                action: Action::KeepOpen,
                want_err: None,
            },
            Case {
                name: "single shard closes after wait parks",
                shards: 1,
                action: Action::CloseAfterPoll(0),
                want_err: Some("HTTP IO thread 0 exited while serving"),
            },
            Case {
                name: "shard 0 closes before wait starts",
                shards: 3,
                action: Action::CloseBeforePoll(0),
                want_err: Some("HTTP IO thread 0 exited while serving"),
            },
            Case {
                name: "shard 2 closes after wait parks",
                shards: 3,
                action: Action::CloseAfterPoll(2),
                want_err: Some("HTTP IO thread 2 exited while serving"),
            },
        ];

        for case in cases {
            let mut senders = Vec::with_capacity(case.shards);
            let mut receivers = Vec::with_capacity(case.shards);
            for _ in 0..case.shards {
                let (tx, rx) = mpsc::unbounded_channel();
                senders.push(tx);
                receivers.push(Some(rx));
            }
            if let Action::CloseBeforePoll(i) = case.action {
                receivers[i].take();
            }
            let mut wait = std::pin::pin!(wait_shard_exit(&senders));
            let early = tokio::select! {
                biased;
                res = &mut wait => Some(res),
                () = async {
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                } => None,
            };
            let got = match case.action {
                Action::KeepOpen | Action::CloseBeforePoll(_) => early,
                Action::CloseAfterPoll(i) => {
                    assert!(early.is_none(), "{}: resolved early: {early:?}", case.name);
                    receivers[i].take();
                    Some(wait.await)
                }
            };
            match (case.want_err, got) {
                (None, None) => {}
                (Some(needle), Some(Err(err))) => {
                    let msg = format!("{err:#}");
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
                (want, got) => panic!("{}: want={want:?}, got={got:?}", case.name),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_shards_ready_propagates_startup_failures() {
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
                want_err_contains: Some("starting HTTP IO runtime 1"),
            },
            Case {
                name: "shard exiting before signaling returns Err with shard index",
                shards: &[Outcome::Exited, Outcome::Ok],
                want_err_contains: Some("HTTP IO thread 0 exited during startup"),
            },
        ];

        for case in cases {
            let mut rxs = Vec::with_capacity(case.shards.len());
            for outcome in case.shards {
                let (tx, rx) = oneshot::channel();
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
            let got = wait_shards_ready(rxs).await;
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
