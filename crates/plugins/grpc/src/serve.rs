//! The accept loop, one connectrpc connection per socket, and the drain at the stop.

use std::cell::RefCell;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Result, anyhow};
use bytes::Bytes;
use connectrpc::ConnectError;
use connectrpc::envelope::HEADER_SIZE;
use connectrpc::http_body::{Body, Frame, SizeHint};
use connectrpc::server::serve_connection;
use connectrpc::service::DEFAULT_MAX_MESSAGE_SIZE;
use connectrpc::{
    Chain, CompressionRegistry, ConnectRpcBody, ConnectRpcService, ConnectionConfig,
    ConnectionInfo, GzipProvider, Limits, Router, http,
};
use connectrpc_health::Status;
use hyper::body::Incoming;
use rapira_net::{Connections, Serve};
use rapira_otel::Otel;
use rapira_sapi::work::Intake;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, watch};
use tokio_util::io::InspectWriter;
use tower::Service as _;

use crate::Server;
use crate::dispatch::{PhpDispatcher, Routes, TIMED_REPLY};
use crate::otel::ServerEndpoint;

/// Counts one call in flight until it drops, also when the client leaves first.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn start(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Relaxed);
        Self(Arc::clone(count))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// Keep the call in the drain count until the transport drops the response body.
struct ResponseBody {
    inner: ConnectRpcBody,
    timed_stream: Option<http::HeaderValue>,
    _call: InFlight,
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let body = self.get_mut();
        if body.timed_stream.is_none() {
            return Pin::new(&mut body.inner).poll_frame(cx);
        }
        // Check only a poll that consumed a new message or end; a later poll can return the payload of an envelope whose header is already sent.
        TIMED_REPLY.sync_scope(RefCell::new(None), || {
            let frame = Pin::new(&mut body.inner).poll_frame(cx);
            if let Some(reply) = TIMED_REPLY.with(RefCell::take)
                && let Err(err) = reply.finish()
            {
                body.inner = error_response(err, body.timed_stream.take()).into_body();
                return Pin::new(&mut body.inner).poll_frame(cx);
            }
            frame
        })
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

// ConnectRPC selects the error format from Content-Type alone.
fn error_response(
    error: ConnectError,
    content_type: Option<http::HeaderValue>,
) -> http::Response<ConnectRpcBody> {
    let mut headers = http::HeaderMap::new();
    if let Some(value) = content_type {
        headers.insert(http::header::CONTENT_TYPE, value);
    }
    error.into_http_response(&headers)
}

const IDLE_ARMED: u8 = 0;
const IDLE_DISARMED: u8 = 1;
const IDLE_TIMED_OUT: u8 = 2;

/// Wraps an incoming request body to enforce an idle read timeout between non-empty data frames.
struct IdleBody<B> {
    body: B,
    idle_timeout: Duration,
    idle: Option<Pin<Box<tokio::time::Sleep>>>,
    state: Arc<AtomicU8>,
}

impl<B> IdleBody<B> {
    fn new(body: B, idle_timeout: Duration, state: Arc<AtomicU8>) -> Self {
        Self {
            body,
            idle_timeout,
            idle: None,
            state,
        }
    }

    fn disarm(&mut self) {
        self.idle = None;
        let _ = self
            .state
            .compare_exchange(IDLE_ARMED, IDLE_DISARMED, Relaxed, Relaxed);
    }
}

impl<B> Body for IdleBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        if this.state.load(Relaxed) != IDLE_ARMED {
            this.idle = None;
        }
        match Pin::new(&mut this.body).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(idle) = this.idle.as_mut()
                    && frame.data_ref().is_some_and(|data| !data.is_empty())
                {
                    idle.as_mut()
                        .reset(tokio::time::Instant::now() + this.idle_timeout);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.disarm();
                Poll::Ready(Some(Err(io::Error::other(err))))
            }
            Poll::Ready(None) => {
                this.disarm();
                Poll::Ready(None)
            }
            Poll::Pending => {
                if this.state.load(Relaxed) == IDLE_ARMED {
                    let idle = this
                        .idle
                        .get_or_insert_with(|| Box::pin(tokio::time::sleep(this.idle_timeout)));
                    if idle.as_mut().poll(cx).is_ready() {
                        this.idle = None;
                        let _ = this.state.compare_exchange(
                            IDLE_ARMED,
                            IDLE_TIMED_OUT,
                            Relaxed,
                            Relaxed,
                        );
                        if this.state.load(Relaxed) == IDLE_TIMED_OUT {
                            return Poll::Ready(Some(Err(io::ErrorKind::TimedOut.into())));
                        }
                    }
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Everything the accept loop hands to a connection, and the drain that follows it.
struct Serving {
    service: ConnectRpcService<Chain<Router, PhpDispatcher>>,
    connection: ConnectionConfig,
    health: watch::Sender<Status>,
    connections: Connections,
    inflight: Arc<AtomicUsize>,
}

impl Serving {
    fn spawn<I>(&self, io: I, info: ConnectionInfo)
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut stop = self.health.subscribe();
        let draining = stop.clone();
        // Trigger hyper's graceful_shutdown only for HTTP/2 (whose first server write starts with the 0 byte of the initial SETTINGS frame length: https://www.rfc-editor.org/rfc/rfc9113#section-3.4).
        // HTTP/1.1 keep-alive connections stay open to serve one final request with `Connection: close`.
        let h2 = Arc::new(Notify::new());
        let mut first = Some(Arc::clone(&h2));
        let io = InspectWriter::new(io, move |bytes| {
            if let Some(h2) = first.take()
                && bytes.first() == Some(&0)
            {
                h2.notify_one();
            }
        });
        let inflight = Arc::clone(&self.inflight);
        let idle_timeout = self.connection.http2_keepalive_timeout();
        let mut service = self.service.clone();
        let service = tower::service_fn(move |req: http::Request<Incoming>| {
            let http1 = req.version() < http::Version::HTTP_2;
            let draining = draining.clone();
            let counted = InFlight::start(&inflight);
            let content_type = req.headers().get(http::header::CONTENT_TYPE).cloned();
            let idle_state = Arc::new(AtomicU8::new(IDLE_ARMED));
            let req = req.map(|body| IdleBody::new(body, idle_timeout, Arc::clone(&idle_state)));
            let call = service.call(req);
            // Each RPC call has its own reply and deadline.
            TIMED_REPLY.scope(RefCell::new(None), async move {
                let response = call.await?;
                // Disarm on return so long-lived bidi streams (reflection) are not cut between messages.
                let mut response = if idle_state.swap(IDLE_DISARMED, Relaxed) == IDLE_TIMED_OUT {
                    error_response(
                        ConnectError::deadline_exceeded("request body idle timeout"),
                        content_type,
                    )
                } else {
                    response
                };
                let mut timed_stream = None;
                if let Some(reply) = TIMED_REPLY.with(RefCell::take) {
                    if let Err(err) = reply.finish() {
                        response = err.into_http_response(response.headers());
                    } else if matches!(response.body(), ConnectRpcBody::Streaming(_)) {
                        timed_stream = response.headers().get(http::header::CONTENT_TYPE).cloned();
                    }
                }
                status_in_trailers(response.headers_mut());
                if http1 && *draining.borrow() == Status::NotServing {
                    response.headers_mut().insert(
                        http::header::CONNECTION,
                        http::HeaderValue::from_static("close"),
                    );
                }
                Ok::<_, Infallible>(response.map(|inner| ResponseBody {
                    inner,
                    timed_stream,
                    _call: counted,
                }))
            })
        });
        let connection = serve_connection(io, info, service, self.connection.clone(), async move {
            let _ = stop.changed().await;
            h2.notified().await;
        });
        self.connections.spawn(async move {
            let closed = connection.await;
            tracing::debug!(target: "grpc", "connection closed: {:?}", closed.reason());
        });
    }

    /// Waits for the open connections after the listener stops or fails.
    async fn drain(self, run: Result<()>, grace: Duration) -> Result<()> {
        self.health.send_replace(Status::NotServing);
        drop(self.health);
        tracing::info!(target: "grpc", "draining open connections");
        let drained = self.connections.drain(grace).await;
        // An HTTP/1.1 connection that stays idle until the deadline holds no call, so only a call in flight fails the drain.
        let cut = self.inflight.load(Relaxed);
        let drain_err = (!drained && cut > 0).then(|| {
            anyhow!("grpc drain timed out after {grace:?}; {cut} call(s) in flight were cut")
        });
        if let Err(err) = run {
            if let Some(drain_err) = drain_err {
                tracing::warn!(target: "grpc", "{drain_err}");
            }
            return Err(err);
        }
        if let Some(drain_err) = drain_err {
            return Err(drain_err);
        }
        tracing::info!(target: "grpc", "drained cleanly; accept loop stopped");
        Ok(())
    }
}

impl Serve for Serving {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: SocketAddr) {
        match tokio::net::TcpStream::from_std(stream) {
            Ok(stream) => {
                let mut info = ConnectionInfo::new().with_peer_addr(peer);
                info.extensions_mut().insert(peer);
                self.spawn(stream, info);
            }
            Err(e) => {
                tracing::debug!(target: "grpc", "registering tcp connection from {peer}: {e}");
            }
        }
    }
}

/// A gRPC error carries its whole status in the trailers. connectrpc also copies the code and the message into the head. A client that takes the status from the head, such as tonic, then drops the details and the trailers. See https://github.com/connectrpc/connect-rust/issues/286. Only that copy puts these fields in a head, because PHP cannot set a `grpc-` field.
fn status_in_trailers(headers: &mut http::HeaderMap) {
    const GRPC_STATUS: http::HeaderName = http::HeaderName::from_static("grpc-status");
    if headers.remove(&GRPC_STATUS).is_some() {
        headers.remove("grpc-message");
    }
}

pub(crate) async fn serve(
    server: Server,
    intake: Intake,
    otel: Option<Arc<Otel>>,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
) -> Result<()> {
    let inflight = Arc::new(AtomicUsize::new(0));
    let dispatcher = PhpDispatcher(Arc::new(Routes {
        schema: server.schema,
        intake,
        tracer: otel.as_deref().map(Otel::tracer),
        server_addr: Some(ServerEndpoint::from_addr(*server.listener.addr())),
    }));
    // The plugin routes come first, so a configured service cannot hide health or reflection.
    let mut service = ConnectRpcService::new(Chain(server.router, dispatcher))
        // Only the wire limit includes the envelope. ConnectRPC checks the message size separately.
        .with_limits(
            Limits::default().with_max_request_body_size(DEFAULT_MAX_MESSAGE_SIZE + HEADER_SIZE),
        )
        .with_deadline_policy(server.deadlines)
        // The default registry offers every codec that the build compiles, zstd included.
        // The default policy compresses a reply of 1 KiB or more for a client that accepts gzip. The dispatcher turns it off per reply.
        .with_compression(CompressionRegistry::new().register(GzipProvider::default()));
    // The chain applies to PHP, health, reflection and unknown RPC paths.
    for interceptor in server.interceptors {
        service = service.with_interceptor_arc(interceptor);
    }
    let serving = Arc::new(Serving {
        service,
        connection: server.connection,
        health: server.health,
        connections: Connections::default(),
        inflight,
    });
    let run = server.listener.run(stop, Arc::clone(&serving)).await;
    let serving = Arc::into_inner(serving).expect("the accept loop has stopped");
    serving.drain(run, drain_grace).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    enum BodyEvent {
        Data(&'static [u8]),
        Wait(Duration),
        Err,
        End,
    }

    struct ScriptedBody {
        events: VecDeque<BodyEvent>,
        sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    }

    impl ScriptedBody {
        fn new(events: impl IntoIterator<Item = BodyEvent>) -> Self {
            Self {
                events: events.into_iter().collect(),
                sleep: None,
            }
        }
    }

    impl Body for ScriptedBody {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
            loop {
                if let Some(sleep) = self.sleep.as_mut() {
                    if sleep.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    self.sleep = None;
                }
                match self.events.pop_front() {
                    Some(BodyEvent::Wait(d)) => {
                        self.sleep = Some(Box::pin(tokio::time::sleep(d)));
                    }
                    Some(BodyEvent::Data(bytes)) => {
                        return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(bytes)))));
                    }
                    Some(BodyEvent::Err) => {
                        return Poll::Ready(Some(Err(io::Error::other("read failed"))));
                    }
                    Some(BodyEvent::End) | None => return Poll::Ready(None),
                }
            }
        }
    }

    async fn next_frame(
        body: &mut IdleBody<ScriptedBody>,
    ) -> Option<Result<Frame<Bytes>, io::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    #[tokio::test(start_paused = true)]
    async fn idle_body_enforces_frame_timeout_and_disarms() {
        enum Scenario {
            StalledTimesOut,
            NonEmptyFrameResetsTimeout,
            EmptyFrameDoesNotResetTimeout,
            EndDisarmsTimer,
            ErrorDisarmsTimer,
            ExternalDisarmStopsTimeout,
            SyncFramesSkipTimerAllocation,
        }
        struct Case {
            name: &'static str,
            scenario: Scenario,
        }
        let cases = [
            Case {
                name: "stalled body fails with TimedOut and sets IDLE_TIMED_OUT",
                scenario: Scenario::StalledTimesOut,
            },
            Case {
                name: "non-empty frames under idle_timeout succeed past total idle_timeout",
                scenario: Scenario::NonEmptyFrameResetsTimeout,
            },
            Case {
                name: "empty data frame does not reset idle timer",
                scenario: Scenario::EmptyFrameDoesNotResetTimeout,
            },
            Case {
                name: "end of stream disarms idle timer",
                scenario: Scenario::EndDisarmsTimer,
            },
            Case {
                name: "body error disarms idle timer",
                scenario: Scenario::ErrorDisarmsTimer,
            },
            Case {
                name: "external disarm allows long idle pause on bidi streams",
                scenario: Scenario::ExternalDisarmStopsTimeout,
            },
            Case {
                name: "synchronous frames never allocate an idle sleep timer",
                scenario: Scenario::SyncFramesSkipTimerAllocation,
            },
        ];

        let timeout = Duration::from_secs(1);
        for case in cases {
            let state = Arc::new(AtomicU8::new(IDLE_ARMED));
            match case.scenario {
                Scenario::StalledTimesOut => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([BodyEvent::Wait(Duration::from_secs(5))]),
                        timeout,
                        Arc::clone(&state),
                    );
                    let err = next_frame(&mut body)
                        .await
                        .expect("frame result")
                        .expect_err("timed out");
                    assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_TIMED_OUT, "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                }
                Scenario::NonEmptyFrameResetsTimeout => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([
                            BodyEvent::Wait(Duration::from_millis(700)),
                            BodyEvent::Data(b"a"),
                            BodyEvent::Wait(Duration::from_millis(700)),
                            BodyEvent::Data(b"b"),
                            BodyEvent::End,
                        ]),
                        timeout,
                        Arc::clone(&state),
                    );
                    let f1 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f1.into_data().unwrap().as_ref(), b"a", "{}", case.name);
                    let f2 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f2.into_data().unwrap().as_ref(), b"b", "{}", case.name);
                    assert!(next_frame(&mut body).await.is_none(), "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_DISARMED, "{}", case.name);
                }
                Scenario::EmptyFrameDoesNotResetTimeout => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([
                            BodyEvent::Wait(Duration::from_millis(600)),
                            BodyEvent::Data(b""),
                            BodyEvent::Wait(Duration::from_millis(600)),
                            BodyEvent::Data(b"late"),
                        ]),
                        timeout,
                        Arc::clone(&state),
                    );
                    let f1 = next_frame(&mut body).await.unwrap().unwrap();
                    assert!(f1.into_data().unwrap().is_empty(), "{}", case.name);
                    let err = next_frame(&mut body)
                        .await
                        .expect("frame result")
                        .expect_err("timed out");
                    assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_TIMED_OUT, "{}", case.name);
                }
                Scenario::EndDisarmsTimer => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([BodyEvent::End]),
                        timeout,
                        Arc::clone(&state),
                    );
                    assert!(next_frame(&mut body).await.is_none(), "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_DISARMED, "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                }
                Scenario::ErrorDisarmsTimer => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([BodyEvent::Err]),
                        timeout,
                        Arc::clone(&state),
                    );
                    let err = next_frame(&mut body)
                        .await
                        .expect("frame result")
                        .expect_err("body error");
                    assert_eq!(err.kind(), io::ErrorKind::Other, "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_DISARMED, "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                }
                Scenario::ExternalDisarmStopsTimeout => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([
                            BodyEvent::Data(b"first"),
                            BodyEvent::Wait(Duration::from_secs(5)),
                            BodyEvent::Data(b"later"),
                            BodyEvent::End,
                        ]),
                        timeout,
                        Arc::clone(&state),
                    );
                    let f1 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f1.into_data().unwrap().as_ref(), b"first", "{}", case.name);
                    state.store(IDLE_DISARMED, Relaxed);
                    let f2 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f2.into_data().unwrap().as_ref(), b"later", "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                    assert!(next_frame(&mut body).await.is_none(), "{}", case.name);
                }
                Scenario::SyncFramesSkipTimerAllocation => {
                    let mut body = IdleBody::new(
                        ScriptedBody::new([
                            BodyEvent::Data(b"a"),
                            BodyEvent::Data(b"b"),
                            BodyEvent::End,
                        ]),
                        timeout,
                        Arc::clone(&state),
                    );
                    assert!(body.idle.is_none(), "{}", case.name);
                    let f1 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f1.into_data().unwrap().as_ref(), b"a", "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                    let f2 = next_frame(&mut body).await.unwrap().unwrap();
                    assert_eq!(f2.into_data().unwrap().as_ref(), b"b", "{}", case.name);
                    assert!(body.idle.is_none(), "{}", case.name);
                    assert!(next_frame(&mut body).await.is_none(), "{}", case.name);
                    assert_eq!(state.load(Relaxed), IDLE_DISARMED, "{}", case.name);
                }
            }
        }
    }

    #[test]
    fn status_in_trailers_removes_grpc_status_headers_only() {
        struct Case {
            name: &'static str,
            headers: &'static [(&'static str, &'static str)],
            want: &'static [(&'static str, &'static str)],
        }
        let cases = [
            Case {
                name: "removes grpc-status and grpc-message while preserving other headers",
                headers: &[
                    ("grpc-status", "4"),
                    ("grpc-message", "timeout"),
                    ("content-type", "application/grpc"),
                    ("x-keep", "1"),
                ],
                want: &[("content-type", "application/grpc"), ("x-keep", "1")],
            },
            Case {
                name: "leaves response unchanged when status headers are absent",
                headers: &[
                    ("content-type", "application/json"),
                    ("vary", "accept-encoding"),
                ],
                want: &[
                    ("content-type", "application/json"),
                    ("vary", "accept-encoding"),
                ],
            },
        ];

        for case in cases {
            let mut headers = http::HeaderMap::new();
            for (k, v) in case.headers {
                headers.insert(
                    http::HeaderName::from_static(k),
                    http::HeaderValue::from_static(v),
                );
            }
            status_in_trailers(&mut headers);
            for (k, v) in case.want {
                assert_eq!(
                    headers.get(*k).and_then(|h| h.to_str().ok()),
                    Some(*v),
                    "{}: {k}",
                    case.name
                );
            }
            assert!(!headers.contains_key("grpc-status"), "{}", case.name);
            assert!(!headers.contains_key("grpc-message"), "{}", case.name);
        }
    }
}
