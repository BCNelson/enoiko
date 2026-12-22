//! Manager-level tests for the admin management surface (install / toggle /
//! remove) and disabled-state persistence. These drive a real Extism sandbox,
//! so they run only under `cargo test --features plugins`.
//!
//! The `.wasm` fixtures are the same ones the runtime tests use, built by
//! `scripts/build-plugin-hello.sh`.

use super::ExtismPluginManager;
use super::executor::InProcessExecutor;
use crate::application::ports::plugin_ports::{PluginDispatchPort, PluginManagementPort};
use crate::common::config::PluginConfig;

fn cfg() -> PluginConfig {
    PluginConfig::default()
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/plugins/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!("missing fixture {path}: {e}\n  run scripts/build-plugin-hello.sh to (re)build it")
    })
}

/// A valid manifest for the `hello.wasm` fixture (subscribes to both events).
fn hello_manifest() -> String {
    r#"
[plugin]
id = "com.example.hello"
name = "Hello"
version = "0.1.0"
abi = 0
entrypoint = "hello.wasm"

[events]
subscribe = ["file.uploaded", "user.login"]
"#
    .to_string()
}

/// A manifest that parses fine but points at the `wrong_abi.wasm` fixture,
/// which reports ABI 1 at runtime.
fn wrong_abi_manifest() -> String {
    r#"
[plugin]
id = "com.example.wrongabi"
name = "Wrong ABI"
version = "0.1.0"
abi = 0
entrypoint = "wrong_abi.wasm"

[events]
subscribe = ["file.uploaded"]
"#
    .to_string()
}

#[tokio::test]
async fn install_loads_plugin_and_writes_files() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    assert_eq!(mgr.loaded_count(), 0);

    let info = mgr
        .install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .expect("install should succeed");

    assert_eq!(info.id, "com.example.hello");
    assert_eq!(info.name, "Hello");
    assert!(info.enabled);
    assert_eq!(info.subscriptions, vec!["file.uploaded", "user.login"]);
    assert_eq!(mgr.loaded_count(), 1);

    let plugin_dir = tmp.path().join("com.example.hello");
    assert!(plugin_dir.join("plugin.toml").exists());
    assert!(plugin_dir.join("hello.wasm").exists());

    // The live dispatch path sees it immediately.
    assert!(mgr.has_subscribers("file.uploaded"));
}

/// Build an in-memory `.zip` with the given entries (name, bytes).
fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

#[tokio::test]
async fn install_bundle_from_zip_loads_plugin() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());

    // Wrap everything under a top-level folder to exercise prefix resolution.
    let zip = make_zip(&[
        ("hello/plugin.toml", hello_manifest().as_bytes()),
        ("hello/hello.wasm", &fixture("hello.wasm")),
    ]);

    let info = mgr
        .install_bundle(zip)
        .await
        .expect("bundle install should succeed");
    assert_eq!(info.id, "com.example.hello");
    assert!(info.enabled);
    assert_eq!(mgr.loaded_count(), 1);
    assert!(
        tmp.path()
            .join("com.example.hello")
            .join("hello.wasm")
            .exists()
    );
}

#[tokio::test]
async fn install_bundle_without_manifest_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());

    let zip = make_zip(&[("hello.wasm", &fixture("hello.wasm"))]);
    let err = mgr
        .install_bundle(zip)
        .await
        .expect_err("a zip without plugin.toml must be rejected");
    assert_eq!(err.reason(), "no_manifest_in_zip");
    assert_eq!(mgr.loaded_count(), 0);
}

#[tokio::test]
async fn install_bundle_missing_entrypoint_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());

    // Manifest declares entrypoint = "hello.wasm", but the zip omits it.
    let zip = make_zip(&[("plugin.toml", hello_manifest().as_bytes())]);
    let err = mgr
        .install_bundle(zip)
        .await
        .expect_err("a zip missing the entrypoint wasm must be rejected");
    assert_eq!(err.reason(), "entrypoint_not_in_zip");
    assert_eq!(mgr.loaded_count(), 0);
}

#[tokio::test]
async fn install_bundle_oversized_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    // Tiny decompressed ceiling so the ~130 KiB wasm fixture trips it cheaply.
    let mut config = cfg();
    config.max_bundle_decompressed_bytes = 1024;
    let mgr = ExtismPluginManager::load_from_dir(config, tmp.path(), InProcessExecutor::factory());

    let zip = make_zip(&[
        ("plugin.toml", hello_manifest().as_bytes()),
        ("hello.wasm", &fixture("hello.wasm")),
    ]);
    let err = mgr
        .install_bundle(zip)
        .await
        .expect_err("a bundle over the decompressed ceiling must be rejected");
    assert_eq!(err.reason(), "too_large");
    assert_eq!(mgr.loaded_count(), 0);
}

#[tokio::test]
async fn install_bundle_with_garbage_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    let err = mgr
        .install_bundle(b"not a zip file".to_vec())
        .await
        .expect_err("non-zip bytes must be rejected");
    assert_eq!(err.reason(), "bad_zip");
}

#[tokio::test]
async fn install_duplicate_id_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .unwrap();

    let err = mgr
        .install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .expect_err("second install of the same id must fail");
    assert_eq!(err.reason(), "id_exists");
    assert_eq!(mgr.loaded_count(), 1);
}

#[tokio::test]
async fn install_wrong_abi_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());

    let err = mgr
        .install(&wrong_abi_manifest(), fixture("wrong_abi.wasm"))
        .await
        .expect_err("a plugin reporting the wrong ABI must be rejected");
    assert_eq!(err.reason(), "abi_mismatch");
    assert_eq!(mgr.loaded_count(), 0);
    // Nothing should have been written to disk.
    assert!(!tmp.path().join("com.example.wrongabi").exists());
}

#[tokio::test]
async fn disable_stops_dispatch_and_persists_across_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .unwrap();
    assert!(mgr.has_subscribers("file.uploaded"));

    mgr.set_enabled("com.example.hello", false).unwrap();
    assert!(!mgr.has_subscribers("file.uploaded"));
    assert!(
        tmp.path()
            .join("com.example.hello")
            .join(".disabled")
            .exists()
    );

    // A fresh manager re-reads the marker and loads it disabled.
    drop(mgr);
    let reloaded =
        ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    assert_eq!(reloaded.loaded_count(), 1);
    let info = reloaded.list();
    assert_eq!(info.len(), 1);
    assert!(!info[0].enabled);
    assert!(!reloaded.has_subscribers("file.uploaded"));

    // Re-enabling removes the marker.
    reloaded.set_enabled("com.example.hello", true).unwrap();
    assert!(reloaded.has_subscribers("file.uploaded"));
    assert!(
        !tmp.path()
            .join("com.example.hello")
            .join(".disabled")
            .exists()
    );
}

#[tokio::test]
async fn set_enabled_unknown_id_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    let err = mgr.set_enabled("does.not.exist", false).unwrap_err();
    assert_eq!(err.reason(), "not_found");
}

#[tokio::test]
async fn remove_unloads_and_deletes_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .unwrap();
    let plugin_dir = tmp.path().join("com.example.hello");
    assert!(plugin_dir.exists());

    mgr.remove("com.example.hello").await.unwrap();
    assert_eq!(mgr.loaded_count(), 0);
    assert!(!plugin_dir.exists());

    let err = mgr.remove("com.example.hello").await.unwrap_err();
    assert_eq!(err.reason(), "not_found");
}

/// Regression guard: dispatch must persist a log entry for *every* invocation,
/// including a successful one (it previously only logged failures). We dispatch
/// a `file.uploaded` event and then poll the plugin's structured log until an
/// `outcome` row appears.
#[tokio::test(flavor = "multi_thread")]
async fn dispatch_writes_outcome_row_on_success() {
    use crate::application::ports::plugin_ports::{EVENT_FILE_UPLOADED, LogQuery, PluginEvent};

    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&hello_manifest(), fixture("hello.wasm"))
        .await
        .unwrap();

    mgr.dispatch(PluginEvent {
        name: EVENT_FILE_UPLOADED,
        user_id: None,
        invocation_id: "test-invocation".to_string(),
        payload: serde_json::json!({ "path": "/x.txt", "size": 1, "mime": "text/plain" }),
    });

    // dispatch is fire-and-forget on the blocking pool, and the log write is an
    // ordered async hand-off; poll until the outcome row is durable.
    let mut found = false;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let page = mgr
            .read_logs(
                "com.example.hello",
                LogQuery {
                    level: None,
                    search: None,
                    offset: 0,
                    limit: 100,
                },
            )
            .await
            .unwrap();
        if page.entries.iter().any(|e| e.kind == "outcome") {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "dispatch should persist an outcome row for the invocation"
    );
}

// ---- Permissions and upgrades -----------------------------------------------
// docs/plan/plugin-actions-and-permissions.md § Permissions. These run on the
// in-memory grant store; the Postgres store and the per-call check are pinned
// in `host_calls_test.rs`.

use crate::application::ports::plugin_ports::{GrantState, PluginMgmtError, UpgradeMode};

/// A v1 manifest for the `calls.wasm` fixture at `version`, declaring
/// `permissions` (`name`, required).
fn v1_manifest(version: &str, permissions: &[(&str, bool)]) -> String {
    let mut m = format!(
        r#"
[plugin]
id = "com.example.calls"
name = "Calls"
version = "{version}"
abi = 1
entrypoint = "calls.wasm"

[events]
subscribe = ["file.uploaded"]

[permissions]
"#
    );
    for (name, required) in permissions {
        m.push_str(&format!(
            "\"{name}\" = {{ reason = \"because {name}\", required = {required} }}\n"
        ));
    }
    m
}

const ID: &str = "com.example.calls";

fn admin() -> uuid::Uuid {
    uuid::Uuid::from_u128(7)
}

fn grant_of(info: &crate::application::ports::plugin_ports::PluginInfo, name: &str) -> GrantState {
    info.permissions
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} not declared"))
        .grant
}

#[tokio::test]
async fn a_new_install_grants_nothing_and_a_missing_required_permission_keeps_it_inactive() {
    // Deny by default: declaring a permission is not getting it. A required
    // one left undecided must keep events away from the plugin, or a plugin
    // would run without what it said it cannot work without.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    let info = mgr
        .install(
            &v1_manifest("0.1.0", &[("test.echo", true), ("test.sleep", false)]),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert!(info.enabled);
    assert!(!info.active);
    assert_eq!(info.missing_required, vec!["test.echo"]);
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Undecided);
    assert_eq!(grant_of(&info, "test.sleep"), GrantState::Undecided);
    assert!(mgr.enabled_plugin_ids().is_empty());
    assert!(!mgr.has_subscribers("file.uploaded"));

    let info = mgr
        .set_permission(ID, "test.echo", true, admin())
        .await
        .unwrap();
    assert!(info.active);
    assert!(info.missing_required.is_empty());
    assert_eq!(mgr.enabled_plugin_ids(), vec![ID]);

    // Denying it again takes the plugin out of dispatch at once.
    let info = mgr
        .set_permission(ID, "test.echo", false, admin())
        .await
        .unwrap();
    assert!(!info.active);
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Denied);
}

#[tokio::test]
async fn a_permission_the_manifest_does_not_declare_cannot_be_granted() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(
        &v1_manifest("0.1.0", &[("test.echo", false)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    let err = mgr
        .set_permission(ID, "test.sleep", true, admin())
        .await
        .unwrap_err();
    assert_eq!(err.reason(), "not_declared");
}

#[tokio::test]
async fn an_upgrade_with_no_new_permission_activates_and_keeps_the_grants() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(
        &v1_manifest("0.1.0", &[("test.echo", true)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    mgr.set_permission(ID, "test.echo", true, admin())
        .await
        .unwrap();

    // Marking the granted permission `required` now is not a new permission.
    let info = mgr
        .install(
            &v1_manifest("0.2.0", &[("test.echo", true)]),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert_eq!(info.version, "0.2.0");
    assert!(info.held_upgrade.is_none());
    assert!(info.active);
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Granted);
    let on_disk = std::fs::read_to_string(tmp.path().join(ID).join("plugin.toml")).unwrap();
    assert!(on_disk.contains("0.2.0"));
}

#[tokio::test]
async fn an_upgrade_with_a_new_permission_is_held_while_the_old_version_runs() {
    // The default: an upgrade never grants itself anything. Holding it must
    // leave the running version, its files and its grants exactly as they
    // were until an admin approves.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(
        &v1_manifest("0.1.0", &[("test.echo", false)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    mgr.set_permission(ID, "test.echo", true, admin())
        .await
        .unwrap();

    let info = mgr
        .install(
            &v1_manifest("0.2.0", &[("test.echo", false), ("test.sleep", true)]),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert_eq!(info.upgrade_mode, UpgradeMode::Hold);
    assert_eq!(info.version, "0.1.0", "the running version stays");
    assert!(info.active);
    let held = info.held_upgrade.expect("held");
    assert_eq!(held.version, "0.2.0");
    let new: Vec<_> = held
        .new_permissions
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        new,
        vec!["test.sleep"],
        "only what the running version lacks"
    );
    let live = std::fs::read_to_string(tmp.path().join(ID).join("plugin.toml")).unwrap();
    assert!(live.contains("0.1.0"));

    // It survives a restart.
    let reloaded =
        ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    assert_eq!(
        reloaded.list()[0].held_upgrade.as_ref().unwrap().version,
        "0.2.0"
    );
    assert_eq!(
        reloaded.loaded_count(),
        1,
        "the held copy is not loaded as a plugin"
    );

    // Granting something the upgrade does not add is refused.
    let err = mgr
        .approve_upgrade(ID, vec!["test.fail".into()], admin())
        .await
        .unwrap_err();
    assert_eq!(err.reason(), "not_a_new_permission");

    let info = mgr
        .approve_upgrade(ID, vec!["test.sleep".into()], admin())
        .await
        .unwrap();
    assert_eq!(info.version, "0.2.0");
    assert!(info.held_upgrade.is_none());
    assert!(info.active);
    assert_eq!(grant_of(&info, "test.sleep"), GrantState::Granted);
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Granted);
    assert!(!tmp.path().join(".held").join(ID).exists());
}

#[tokio::test]
async fn approving_without_granting_a_new_required_permission_leaves_it_inactive() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&v1_manifest("0.1.0", &[]), fixture("calls.wasm"))
        .await
        .unwrap();
    mgr.install(
        &v1_manifest("0.2.0", &[("test.sleep", true)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    let info = mgr.approve_upgrade(ID, vec![], admin()).await.unwrap();
    assert_eq!(info.version, "0.2.0");
    assert_eq!(grant_of(&info, "test.sleep"), GrantState::Denied);
    assert!(!info.active);
    assert_eq!(info.missing_required, vec!["test.sleep"]);
}

#[tokio::test]
async fn a_rejected_upgrade_is_discarded() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&v1_manifest("0.1.0", &[]), fixture("calls.wasm"))
        .await
        .unwrap();
    mgr.install(
        &v1_manifest("0.2.0", &[("test.sleep", false)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    let info = mgr.reject_upgrade(ID, admin()).await.unwrap();
    assert_eq!(info.version, "0.1.0");
    assert!(info.held_upgrade.is_none());
    assert!(!tmp.path().join(".held").join(ID).exists());
    assert!(matches!(
        mgr.reject_upgrade(ID, admin()).await,
        Err(PluginMgmtError::NothingHeld)
    ));
    assert!(matches!(
        mgr.approve_upgrade(ID, vec![], admin()).await,
        Err(PluginMgmtError::NothingHeld)
    ));
}

#[tokio::test]
async fn apply_denied_activates_at_once_with_the_new_permissions_denied() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(&v1_manifest("0.1.0", &[]), fixture("calls.wasm"))
        .await
        .unwrap();
    let info = mgr
        .set_upgrade_mode(ID, Some(UpgradeMode::ApplyDenied), admin())
        .await
        .unwrap();
    assert_eq!(info.upgrade_mode, UpgradeMode::ApplyDenied);

    let info = mgr
        .install(
            &v1_manifest("0.2.0", &[("test.echo", false), ("test.sleep", true)]),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert_eq!(info.version, "0.2.0");
    assert!(info.held_upgrade.is_none());
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Denied);
    assert_eq!(grant_of(&info, "test.sleep"), GrantState::Denied);
    // A newly required permission, denied, leaves it inactive.
    assert!(!info.active);

    // Clearing the override falls back to the instance default.
    let info = mgr.set_upgrade_mode(ID, None, admin()).await.unwrap();
    assert_eq!(info.upgrade_mode_override, None);
    assert_eq!(info.upgrade_mode, UpgradeMode::Hold);
}

#[tokio::test]
async fn a_reinstall_after_remove_starts_undecided() {
    // Grants belong to an installation, not to an id: whoever installs the
    // same id later must not inherit the earlier plugin's grants.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    mgr.install(
        &v1_manifest("0.1.0", &[("test.echo", false)]),
        fixture("calls.wasm"),
    )
    .await
    .unwrap();
    mgr.set_permission(ID, "test.echo", true, admin())
        .await
        .unwrap();
    mgr.remove(ID).await.unwrap();
    let info = mgr
        .install(
            &v1_manifest("0.1.0", &[("test.echo", false)]),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert_eq!(grant_of(&info, "test.echo"), GrantState::Undecided);
}

// ---- step 5: limits and settings -------------------------------------------

fn with_extra(version: &str, extra: &str) -> String {
    format!("{}\n{extra}", v1_manifest(version, &[]))
}

fn limit_of<'a>(
    info: &'a crate::application::ports::plugin_ports::PluginInfo,
    key: &str,
) -> &'a crate::application::ports::plugin_ports::LimitInfo {
    info.limits.iter().find(|l| l.key == key).unwrap()
}

fn setting_of<'a>(
    info: &'a crate::application::ports::plugin_ports::PluginInfo,
    key: &str,
) -> &'a crate::application::ports::plugin_ports::SettingInfo {
    info.settings.iter().find(|s| s.key == key).unwrap()
}

// The effective limit is override > recommendation > default, capped at the
// instance ceiling, and a capped value says so: the admin must be told that
// what runs is below what the plugin needs (docs/plan § Limits).
#[tokio::test]
async fn limits_resolve_override_then_recommendation_then_default_and_report_the_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    let info = mgr
        .install(
            &with_extra(
                "0.1.0",
                "[limits]\nrun_timeout_ms = 2000\nmax_inflight = 999\n",
            ),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    let t = limit_of(&info, "run_timeout_ms");
    assert_eq!(
        (t.recommended, t.effective, t.capped),
        (Some(2000), 2000, false)
    );
    let m = limit_of(&info, "memory_pages");
    assert_eq!(
        (m.recommended, m.effective),
        (None, cfg().max_memory_pages as u64)
    );
    let i = limit_of(&info, "max_inflight");
    assert!(i.capped, "999 is over the default ceiling of 256");
    assert_eq!(i.effective, i.ceiling);

    let mut changes = std::collections::BTreeMap::new();
    changes.insert("run_timeout_ms".to_string(), Some(500));
    let info = mgr.set_limits(ID, changes, admin()).await.unwrap();
    let t = limit_of(&info, "run_timeout_ms");
    assert_eq!((t.override_value, t.effective), (Some(500), 500));
    assert!(t.below_recommendation);

    let mut changes = std::collections::BTreeMap::new();
    changes.insert("run_timeout_ms".to_string(), None);
    let info = mgr.set_limits(ID, changes, admin()).await.unwrap();
    assert_eq!(limit_of(&info, "run_timeout_ms").effective, 2000);

    for bad in [("no_such", Some(1)), ("run_fuel", Some(0))] {
        let mut changes = std::collections::BTreeMap::new();
        changes.insert(bad.0.to_string(), bad.1);
        let err = mgr.set_limits(ID, changes, admin()).await.unwrap_err();
        assert_eq!(err.reason(), "invalid_value", "{bad:?}");
    }
}

// Settings are a schema the admin UI renders; every write is checked
// against it, so a plugin never reads a value its own schema refuses.
#[tokio::test]
async fn settings_are_checked_against_the_schema_and_survive_an_upgrade_that_narrows_them() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ExtismPluginManager::load_from_dir(cfg(), tmp.path(), InProcessExecutor::factory());
    let schema = |opts: &str| {
        format!(
            "[settings]\nlinks = {{ type = \"choice\", label = \"Links\", options = [{opts}], default = \"disable\" }}\n"
        )
    };
    let info = mgr
        .install(
            &with_extra("0.1.0", &schema("\"disable\", \"keep\"")),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    assert_eq!(
        setting_of(&info, "links").value,
        serde_json::json!("disable")
    );

    let set = |k: &str, v: serde_json::Value| {
        let mut m = serde_json::Map::new();
        m.insert(k.to_string(), v);
        m
    };
    let info = mgr
        .set_settings(ID, set("links", serde_json::json!("keep")), admin())
        .await
        .unwrap();
    assert!(setting_of(&info, "links").is_set);
    for bad in [
        set("links", serde_json::json!("delete")),
        set("links", serde_json::json!(3)),
        set("nope", serde_json::json!("x")),
    ] {
        let err = mgr.set_settings(ID, bad, admin()).await.unwrap_err();
        assert_eq!(err.reason(), "invalid_value");
    }

    // 0.2.0 drops "keep": the stored value is kept but not used.
    let info = mgr
        .install(
            &with_extra("0.2.0", &schema("\"disable\"")),
            fixture("calls.wasm"),
        )
        .await
        .unwrap();
    let s = setting_of(&info, "links");
    assert_eq!(s.value, serde_json::json!("disable"));
    assert!(s.stored_invalid);
}
