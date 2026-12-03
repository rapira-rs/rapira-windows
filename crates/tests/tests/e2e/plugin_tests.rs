use std::net::SocketAddr;

use http::header::SET_COOKIE;
use rapira_config::Mode;
use tests::wire::submit_async;
use tests::{Resp, drain_resp_async, fixture, req};

use crate::harness::Spawn;

/// Sends one request on its own connection and reads the response to its end.
async fn exchange(addr: SocketAddr, uri: &str) -> anyhow::Result<Resp> {
    Ok(drain_resp_async(submit_async(addr, req(uri)).await?).await)
}

fn check(res: &Resp, want: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        res.ended && !res.truncated,
        "the reply must end whole (ended={}, truncated={})",
        res.ended,
        res.truncated
    );
    anyhow::ensure!(res.status() == 200, "expected 200, got {}", res.status());
    anyhow::ensure!(
        res.body == want.as_bytes(),
        "expected body {want:?}, got {:?}",
        String::from_utf8_lossy(&res.body)
    );
    Ok(())
}

/// Sends two concurrent requests. Distinct bodies prove that both ran.
#[tokio::test]
async fn classic_mode_serves_exchanges() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("plugin_tests/driver-classic.php")).spawn();
    let (a, b) = tokio::join!(
        exchange(srv.addr, "/?from=a"),
        exchange(srv.addr, "/?from=b"),
    );
    check(&a?, "ok:a")?;
    check(&b?, "ok:b")?;
    Ok(())
}

/// A buffered head-only error response must clear the truncated flag so the plugin keeps the real 404 status.
async fn error_path(mode: Mode, script: &str) -> anyhow::Result<()> {
    let srv = Spawn::http(mode, fixture(script)).spawn();
    let resp = exchange(srv.addr, "/").await?;
    anyhow::ensure!(
        resp.ended && !resp.truncated,
        "the reply must end whole (ended={}, truncated={})",
        resp.ended,
        resp.truncated
    );
    anyhow::ensure!(resp.status() == 404, "expected 404, got {}", resp.status());
    anyhow::ensure!(
        resp.header(SET_COOKIE.as_str()).is_some(),
        "the session Set-Cookie must survive the buffered error path"
    );
    Ok(())
}

#[tokio::test]
async fn buffered_error_response_arrives_whole_worker() -> anyhow::Result<()> {
    error_path(Mode::Worker, "shared/error-keeps-headers-worker.php").await
}

#[tokio::test]
async fn buffered_error_response_arrives_whole_classic() -> anyhow::Result<()> {
    error_path(Mode::Classic, "shared/error-keeps-headers.php").await
}
