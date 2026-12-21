use std::net::SocketAddr;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::watch;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinSock::{
    FD_ACCEPT, FD_CLOSE, SOCKET, SOCKET_ERROR, WSA_INFINITE, WSA_INVALID_EVENT, WSA_WAIT_EVENT_0,
    WSA_WAIT_TIMEOUT, WSACloseEvent, WSACreateEvent, WSAEINTR, WSAEINVAL, WSAEMFILE, WSAENOTSOCK,
    WSAESHUTDOWN, WSAEVENT, WSAEnumNetworkEvents, WSAEventSelect, WSAGetLastError,
    WSANETWORKEVENTS, WSAWaitForMultipleEvents,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

mod listen;
pub use listen::{PreparedListener, bind};

/// The accepted connections of one listener. Dropping the owner cuts open connections.
#[derive(Default)]
pub struct Connections(watch::Sender<()>);

impl Connections {
    pub fn spawn(&self, connection: impl Future<Output = ()> + Send + 'static) {
        let mut cut = self.0.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cut.changed() => {}
                () = connection => {}
            }
        });
    }

    /// Waits for open connections to close within `grace`.
    pub async fn drain(&self, grace: Duration) -> bool {
        tokio::time::timeout(grace, self.0.closed()).await.is_ok()
    }
}

/// Starts a connection for each raw nonblocking socket that [`PreparedListener::run`] accepts.
/// Accepted sockets are not registered on an IO reactor, so callers can register them on the
/// current Tokio runtime or move them to a dedicated IO shard runtime.
pub trait Serve {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: SocketAddr);
}

impl<T: Serve + ?Sized> Serve for Arc<T> {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: SocketAddr) {
        (**self).spawn_tcp(stream, peer);
    }
}

/// Caps one raw accept burst so the loop yields to check stop under continuous connection churn.
const ACCEPT_BATCH_LIMIT: usize = 64;

struct StopEvent(HANDLE);

// SAFETY: Win32 event handles can be waited on, signaled, and closed from any thread.
unsafe impl Send for StopEvent {}
// SAFETY: `SetEvent` and wait functions on an event handle are thread-safe.
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn new() -> std::io::Result<Self> {
        // Manual-reset, initially nonsignaled Win32 event.
        // https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-createeventw
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn signal(&self) {
        // SAFETY: `self.0` is a valid event handle while `self` lives.
        unsafe {
            SetEvent(self.0);
        }
    }

    fn is_signaled(&self) -> bool {
        // SAFETY: `self.0` is a valid event handle while `self` lives.
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned by this guard and closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct WsaEvent(WSAEVENT);

// SAFETY: `WSAEVENT` is a Win32 event handle that can be waited on and closed from any thread.
unsafe impl Send for WsaEvent {}

impl WsaEvent {
    fn new() -> std::io::Result<Self> {
        // SAFETY: `WSACreateEvent` creates a manual-reset Winsock event or returns `WSA_INVALID_EVENT`.
        let event = unsafe { WSACreateEvent() };
        if event == WSA_INVALID_EVENT {
            return Err(wsa_last_error());
        }
        Ok(Self(event))
    }

    fn raw(&self) -> WSAEVENT {
        self.0
    }

    fn as_handle(&self) -> HANDLE {
        self.0 as HANDLE
    }
}

impl Drop for WsaEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned by this guard and closed once.
        unsafe {
            WSACloseEvent(self.0);
        }
    }
}

struct RunGuard {
    stop_evt: Arc<StopEvent>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.stop_evt.signal();
        self.watcher.abort();
    }
}

impl PreparedListener {
    /// Accepts nonblocking connections until `stop` is true or its sender closes.
    pub async fn run(
        self,
        mut stop: watch::Receiver<bool>,
        serve: impl Serve + Send + 'static,
    ) -> Result<()> {
        if *stop.borrow_and_update() {
            return Ok(());
        }
        let addr = *self.addr();
        let stop_evt = Arc::new(StopEvent::new().context("creating listener stop event")?);
        let accept_evt = WsaEvent::new().context("creating listener accept event")?;
        let listener_raw = self.socket.as_raw_socket() as SOCKET;
        // Associate FD_ACCEPT and FD_CLOSE with `accept_evt`; this also sets nonblocking mode.
        // https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsaeventselect
        if unsafe {
            WSAEventSelect(
                listener_raw,
                accept_evt.raw(),
                (FD_ACCEPT | FD_CLOSE) as i32,
            )
        } == SOCKET_ERROR
        {
            return Err(wsa_last_error())
                .with_context(|| format!("registering listener on {addr}"));
        }

        let watcher_stop = Arc::clone(&stop_evt);
        let watcher = tokio::runtime::Handle::current().spawn(async move {
            let _ = stop.wait_for(|&s| s).await;
            watcher_stop.signal();
        });
        let _guard = RunGuard {
            stop_evt: Arc::clone(&stop_evt),
            watcher,
        };

        let socket = self.socket;
        tokio::task::spawn_blocking(move || accept_loop(accept_evt, socket, addr, stop_evt, serve))
            .await
            .map_err(|e| anyhow::anyhow!("listener task failed on {addr}: {e}"))?
    }
}

fn accept_loop(
    accept_evt: WsaEvent,
    socket: std::net::TcpListener,
    addr: SocketAddr,
    stop_evt: Arc<StopEvent>,
    serve: impl Serve,
) -> Result<()> {
    let raw = socket.as_raw_socket() as SOCKET;
    let events = [stop_evt.raw(), accept_evt.as_handle()];
    let mut last_limit_log = None;
    loop {
        // `stop_evt` sits at index 0 so shutdown wins when both events are signaled.
        let wait = unsafe {
            WSAWaitForMultipleEvents(events.len() as u32, events.as_ptr(), 0, WSA_INFINITE, 0)
        };
        if wait == WSA_WAIT_EVENT_0 as u32 {
            return Ok(());
        }
        if wait != (WSA_WAIT_EVENT_0 as u32) + 1 {
            return Err(wsa_last_error()).with_context(|| format!("waiting on listener {addr}"));
        }

        let mut net_events = WSANETWORKEVENTS::default();
        if unsafe { WSAEnumNetworkEvents(raw, accept_evt.raw(), &mut net_events) } == SOCKET_ERROR {
            let err = wsa_last_error();
            if is_fatal_accept(&err) {
                return Err(err).with_context(|| format!("listener failed on {addr}"));
            }
            tracing::warn!(target: "net", "accept event enumeration failed on {addr}: {err}");
            if wait_backoff(&stop_evt)
                .with_context(|| format!("waiting on listener stop event for {addr}"))?
            {
                return Ok(());
            }
            continue;
        }

        for _ in 0..ACCEPT_BATCH_LIMIT {
            match socket.accept() {
                Ok((stream, peer)) => {
                    last_limit_log = None;
                    // Accepted sockets inherit the listener's WSAEventSelect association; clear it before handing the socket to a shard IOCP runtime.
                    // https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsaeventselect
                    if unsafe { WSAEventSelect(stream.as_raw_socket() as SOCKET, 0, 0) }
                        == SOCKET_ERROR
                    {
                        let err = wsa_last_error();
                        tracing::debug!(target: "net", "clearing event select for {peer}: {err}");
                        continue;
                    }
                    if let Err(err) = stream.set_nonblocking(true) {
                        tracing::debug!(target: "net", "setting nonblocking for {peer}: {err}");
                        continue;
                    }
                    let _ = stream.set_nodelay(true);
                    serve.spawn_tcp(stream, peer);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if is_fatal_accept(&e) => {
                    return Err(e).with_context(|| format!("listener failed on {addr}"));
                }
                Err(e) if is_skipped_accept(&e) => {
                    tracing::debug!(target: "net", "accept skipped on {addr}: {e}");
                    break;
                }
                Err(e) => {
                    // A queued connection cannot get a socket when the descriptor limit is reached.
                    // https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-accept
                    if e.raw_os_error() == Some(WSAEMFILE) {
                        if should_log_socket_limit(&mut last_limit_log, Instant::now()) {
                            tracing::error!(target: "net", "accept failed on {addr}: {e}");
                        }
                    } else {
                        tracing::warn!(target: "net", "accept failed on {addr}: {e}");
                    }
                    if wait_backoff(&stop_evt)
                        .with_context(|| format!("waiting on listener stop event for {addr}"))?
                    {
                        return Ok(());
                    }
                    break;
                }
            }
        }

        if stop_evt.is_signaled() {
            return Ok(());
        }
    }
}

/// Waits 100 ms unless `stop_evt` signals. Returns `true` when stopped.
fn wait_backoff(stop_evt: &StopEvent) -> std::io::Result<bool> {
    let handle = stop_evt.raw();
    // SAFETY: `handle` is a valid event handle while `stop_evt` lives.
    let wait = unsafe { WSAWaitForMultipleEvents(1, &handle, 0, 100, 0) };
    if wait == WSA_WAIT_EVENT_0 as u32 {
        Ok(true)
    } else if wait == WSA_WAIT_TIMEOUT {
        Ok(false)
    } else {
        Err(wsa_last_error())
    }
}

fn wsa_last_error() -> std::io::Error {
    // SAFETY: `WSAGetLastError` reads the calling thread's last Winsock error code.
    std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

fn should_log_socket_limit(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|at| now.duration_since(at) < Duration::from_secs(5)) {
        return false;
    }
    *last = Some(now);
    true
}

fn is_fatal_accept(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(WSAEINVAL | WSAENOTSOCK | WSAESHUTDOWN)
    )
}

fn is_skipped_accept(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
    ) || e.raw_os_error() == Some(WSAEINTR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{WSAECONNABORTED, WSAECONNRESET};

    #[test]
    fn socket_limit_logs_once_per_five_seconds() {
        let start = Instant::now();
        let mut last = None;
        assert!(should_log_socket_limit(&mut last, start));
        assert!(!should_log_socket_limit(
            &mut last,
            start + Duration::from_millis(4999)
        ));
        assert!(should_log_socket_limit(
            &mut last,
            start + Duration::from_secs(5)
        ));
    }

    struct Case {
        name: &'static str,
        error: std::io::Error,
        fatal: bool,
        skipped: bool,
    }

    /// Only an error that proves the listener is unusable ends the accept loop.
    #[test]
    fn accept_errors_end_the_loop_only_when_the_listener_is_gone() {
        let cases = [
            Case {
                name: "WSAEINVAL means the socket is not listening",
                error: std::io::Error::from_raw_os_error(WSAEINVAL),
                fatal: true,
                skipped: false,
            },
            Case {
                name: "WSAENOTSOCK means the descriptor is not a socket",
                error: std::io::Error::from_raw_os_error(WSAENOTSOCK),
                fatal: true,
                skipped: false,
            },
            Case {
                name: "WSAESHUTDOWN means the listener was shut down",
                error: std::io::Error::from_raw_os_error(WSAESHUTDOWN),
                fatal: true,
                skipped: false,
            },
            Case {
                name: "WSAEMFILE is the socket limit",
                error: std::io::Error::from_raw_os_error(WSAEMFILE),
                fatal: false,
                skipped: false,
            },
            Case {
                name: "WSAECONNABORTED concerns one connection",
                error: std::io::Error::from_raw_os_error(WSAECONNABORTED),
                fatal: false,
                skipped: true,
            },
            Case {
                name: "WSAECONNRESET concerns one connection",
                error: std::io::Error::from_raw_os_error(WSAECONNRESET),
                fatal: false,
                skipped: true,
            },
            Case {
                name: "WSAEINTR interrupted the accept call",
                error: std::io::Error::from_raw_os_error(WSAEINTR),
                fatal: false,
                skipped: true,
            },
        ];
        for case in cases {
            assert_eq!(is_fatal_accept(&case.error), case.fatal, "{}", case.name);
            assert_eq!(
                is_skipped_accept(&case.error),
                case.skipped,
                "{}",
                case.name
            );
        }
    }
}
