//! A corporate file that does not load must refuse the decision that needs it.
//! The display readers skip such a file, which would drop its restrictions.

use super::settings_files::SettingsEnvGuard;
use super::*;
use std::path::PathBuf;

/// Restricts what is written above the broken line, then fails to parse.
const BROKEN_CORP: &str = "[images]\ncatalog = false\nbroken = [\n";

struct BrokenCorp {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    _env: SettingsEnvGuard,
    _dir: tempfile::TempDir,
    settings: PathBuf,
    corp: PathBuf,
}

async fn broken_corp() -> BrokenCorp {
    let lock = SETTINGS_ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let (env, settings, corp) = install_empty_settings_env(&dir);
    // No catalog, so that no decision here reaches a registry.
    std::fs::write(&settings, "[images]\ncatalog = false\n").unwrap();
    std::fs::write(&corp, BROKEN_CORP).unwrap();
    BrokenCorp {
        _lock: lock,
        _env: env,
        _dir: dir,
        settings,
        corp,
    }
}

impl BrokenCorp {
    fn assert_named(&self, error: &str) {
        let path = self.corp.display().to_string();
        assert!(error.contains(&path) && error.contains("parse"), "{error}");
    }
}

#[tokio::test]
async fn an_image_decision_is_refused() {
    if crate::tests::ran_in_own_process(concat!(module_path!(), "::an_image_decision_is_refused")) {
        return;
    }
    let broken = broken_corp().await;
    let app = build_service_router(make_test_state());

    let (status, body) = route_request(app, axum::http::Method::GET, "/images", None).await;

    assert!(!status.is_success(), "{status} {body}");
    broken.assert_named(body["error"].as_str().unwrap_or_default());
}

#[tokio::test]
async fn a_policy_edit_is_refused_and_writes_nothing() {
    if crate::tests::ran_in_own_process(concat!(module_path!(), "::a_policy_edit_is_refused_and_writes_nothing")) {
        return;
    }
    let broken = broken_corp().await;
    let before = std::fs::read(&broken.settings).unwrap();
    let route = crate::policy_mutation::MutationRoute {
        name: "mcp_default_test",
        target_kind: "mcp_default",
        target_key: "default.mcp",
        operation: "permission",
    };

    let refused = crate::policy_mutation::apply_policy_mutation(
        &make_test_state(),
        &operator_actor(),
        route,
        |edit, corp, actor| {
            edit.set_mcp_default_permission(corp, capsem_core::net::policy_config::SecurityRuleAction::Allow, actor)
        },
    )
    .await;

    broken.assert_named(&refused.expect_err("the corp locks are unknown").body.error);
    assert_eq!(std::fs::read(&broken.settings).unwrap(), before);
    drop(broken);
}

/// The corp file may keep evidence longer than the default does.
#[tokio::test]
async fn failed_session_evidence_is_kept_while_retention_cannot_be_read() {
    if crate::tests::ran_in_own_process(concat!(
        module_path!(),
        "::failed_session_evidence_is_kept_while_retention_cannot_be_read"
    )) {
        return;
    }
    let _broken = broken_corp().await;
    let state = make_test_state();
    let failed = state.run_dir.join("sessions").join("vm-failed-old");
    std::fs::create_dir_all(&failed).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 86_400);
    std::fs::File::open(&failed).unwrap().set_modified(old).unwrap();

    assert_eq!(state.cull_failed_sessions().unwrap(), 0);
    assert!(failed.exists());
}

#[tokio::test]
async fn automatic_updates_stay_off() {
    if crate::tests::ran_in_own_process(concat!(module_path!(), "::automatic_updates_stay_off")) {
        return;
    }
    let _broken = broken_corp().await;

    assert!(!crate::router_runtime::automatic_updates_enabled());
}

#[tokio::test]
async fn a_launch_is_refused() {
    if crate::tests::ran_in_own_process(concat!(module_path!(), "::a_launch_is_refused")) {
        return;
    }
    let broken = broken_corp().await;

    let refused = make_test_state().ensure_disk_for_launch();

    broken.assert_named(&format!("{:#}", refused.expect_err("the VM limits are unknown")));
    drop(broken);
}

/// The corp file names the collector, so the environment's may not stand in.
#[tokio::test]
async fn metrics_are_not_sent_to_the_environments_collector() {
    if crate::tests::ran_in_own_process(concat!(
        module_path!(),
        "::metrics_are_not_sent_to_the_environments_collector"
    )) {
        return;
    }
    let _broken = broken_corp().await;

    let destination = crate::service_runtime::telemetry_export::export_destination(|name| {
        (name == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://127.0.0.1:1".to_string())
    });

    assert!(destination.is_none());
}
