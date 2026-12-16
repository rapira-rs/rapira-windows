use rapira_config::Mode;
use serde_json::{Value, json};
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, req};

use crate::harness::Spawn;

#[test]
fn temporal_bridge_classes_are_absent_in_cli() -> anyhow::Result<()> {
    let out = Spawn::php()
        .arg(fixture("temporal/bridge_classes.php"))
        .output()?;
    assert!(
        out.status.success(),
        "rapira php exited {}: stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(data, json!({"sapi": "cli", "classes": []}));
    Ok(())
}

#[cfg(not(feature = "temporal"))]
#[test]
fn temporal_bridge_classes_are_absent_in_default_server() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("temporal/bridge_classes.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "{body}");
    let data: Value = serde_json::from_str(&body)?;
    assert_eq!(data["classes"], json!([]));
    Ok(())
}

#[cfg(feature = "temporal")]
#[test]
fn temporal_bridge_exceptions_and_runtime_in_serve_http() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("temporal/runtime_worker.php")).spawn();
    for path in ["/", "/second"] {
        let StatusBody { status, body } = drain(submit(srv.addr, req(path))?);
        assert_eq!(status, 200, "path={path} body={body:?}");
        let data: Value = serde_json::from_str(&body)?;
        assert_eq!(data["uri"], path);
        assert_eq!(data["bridge_is_runtime"], true);
        assert_eq!(data["rpc_is_bridge"], true);
        assert_eq!(data["rpc_code"], 14);
        assert_eq!(data["rpc_get_code"], 14);
        assert_eq!(data["rpc_message"], "unavailable");
        assert_eq!(data["rpc_details_hex"], "080e");
        assert_eq!(data["rpc_prev"], true);
        assert_eq!(data["rpc_defaults_empty"], true);
        assert_eq!(data["sub_rpc_code"], 3);
        assert_eq!(data["readonly_blocked"], true);
        assert_eq!(data["reconstruct_single_error"], true);
        assert_eq!(data["deadlock_is_error"], true);
        assert_eq!(data["default_shutdown"], false);
        assert_eq!(data["created_shutdown"], false);
        assert_eq!(data["private_ctor_blocked"], true);
        assert_eq!(data["clone_blocked"], true);
        assert_eq!(data["serialize_blocked"], true);
        assert_eq!(data["reflection_blocked"], true);
    }
    let held = submit(srv.addr, req("/drain"))?;
    assert!(crate::harness::wait_log_contains(
        &srv,
        "temporal-waiting-for-stop",
        crate::harness::BOOT
    ));
    srv.stop();
    let StatusBody { status, body } = drain(held);
    assert_eq!(status, 200);
    assert_eq!(body, "stopping");
    Ok(())
}
