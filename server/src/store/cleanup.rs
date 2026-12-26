//! Removes persisted settings, call history, and managed files of retired features.

use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::Result;

use super::{now_ms, Store};

/// Setting rows written only by retired features.
const RETIRED_SETTING_KEYS: &[&str] = &[
    "magpie",
    "acp",
    "acp_agent_sessions",
    "pi",
    "external_api",
    "remote_enabled",
    "remote_identity",
    "remote_devices",
    "remote_relay",
    "semantic_search_enabled",
    "minimal_mode",
    "cache_warmup_enabled",
    "provider_presets",
];

/// Model hash prefixes issued only by the retired channels.
const RETIRED_MODEL_PREFIXES: &[&str] = &["magpie-", "acp-", "pi-"];

/// Namespaces issued only by the retired general plugin system.
const PLUGIN_MODEL_PREFIX: &str = "plugin:";
const PLUGIN_URL_PREFIX: &str = "plugin://";

/// Provider URLs recorded only by the retired channels.
const RETIRED_PROVIDER_URLS: &[&str] = &["acp://antigravity", "pi://google-ai-ultra"];

/// Call run ids issued only by the retired external API.
const RETIRED_CALL_RUN_PREFIXES: &[&str] = &["external-api:"];

/// Suffix appended only to replayed cache-warmup calls that share the original run id.
const CACHE_WARMUP_CALL_SUFFIX: &str = ":cache-warmup";

/// Terminal error prefixes written only by the retired provider fault drills.
const FAULT_DRILL_ERROR_PREFIXES: &[(&str, &str)] = &[
    ("provider", "provider error: provider fault drill HTTP "),
    ("internal", "protocol error: provider fault drill: "),
];

/// Managed data subtrees owned only by retired features.
const RETIRED_DATA_DIRS: &[&str] = &[
    "bin/pi",
    "pi-agent",
    "pi-sandbox",
    "acp-sandbox",
    "acp-proxy-gemini",
    "acp-agent-gemini",
    "semantic",
    "cache/semantic",
    "cache/semble",
    "plugins",
];

/// Managed files written only by the retired phone remote control.
const RETIRED_MANAGED_FILES: &[&str] = &["ssh-agent-hosts.json"];

const COMMIT_SETTINGS_KEY: &str = "commit_settings";
const VISION_SETTINGS_KEY: &str = "vision";
const PORT_SETTINGS_KEY: &str = "network_ports";

/// Native messaging host id registered by the retired browser extension.
const BROWSER_HOST_NAME: &str = "dev.cursor_byok.browser";

/// Connection files written into the managed data directory by the retired browser bridge.
const BROWSER_CONNECTION_FILES: &[&str] = &["browser.json", "browser.json.tmp"];

#[cfg(any(not(windows), test))]
const MACOS_BROWSER_PROFILES: &[&str] = &[
    "Google/Chrome",
    "Chromium",
    "Microsoft Edge",
    "BraveSoftware/Brave-Browser",
    "Arc/User Data",
];

#[cfg(any(not(windows), test))]
const LINUX_BROWSER_PROFILES: &[&str] = &[
    "google-chrome",
    "chromium",
    "microsoft-edge",
    "BraveSoftware/Brave-Browser",
];

#[cfg(windows)]
const BROWSER_REGISTRY_BROWSERS: &[&str] = &["Google\\Chrome", "Chromium"];

/// Removes retired state outside the database, such as managed files and system registrations.
pub(crate) type RetiredExternalCleanup = fn(&Path) -> (usize, usize);

type SettingReset = fn(&str) -> serde_json::Result<Option<String>>;

const RETAINED_SETTING_RESETS: &[(&str, SettingReset)] = &[
    (COMMIT_SETTINGS_KEY, reset_commit_settings),
    (VISION_SETTINGS_KEY, reset_vision_settings),
    (PORT_SETTINGS_KEY, remove_inference_port),
];

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CleanupReport {
    pub(crate) settings_removed: u64,
    pub(crate) settings_reset: usize,
    pub(crate) calls_removed: u64,
    pub(crate) prices_removed: u64,
    pub(crate) files_removed: usize,
    pub(crate) external_items_removed: usize,
    pub(crate) failures: usize,
}

impl CleanupReport {
    pub(crate) fn changed(&self) -> bool {
        self.settings_removed > 0
            || self.settings_reset > 0
            || self.calls_removed > 0
            || self.prices_removed > 0
            || self.files_removed > 0
            || self.external_items_removed > 0
    }
}

impl Store {
    /// Runs every retired-feature cleanup item, isolating failures so the server
    /// can continue starting and retry failed items on the next startup.
    pub(crate) async fn cleanup_retired_state(
        &self,
        data_dir: &Path,
        cleanup_external: RetiredExternalCleanup,
    ) -> CleanupReport {
        let mut report = CleanupReport::default();
        match self.cleanup_retired_settings().await {
            Ok((removed, resets, unreadable)) => {
                report.settings_removed = removed;
                report.settings_reset = resets;
                report.failures += unreadable;
            }
            Err(error) => {
                report.failures += 1;
                tracing::warn!(%error, "retired settings cleanup failed");
            }
        }
        match self.cleanup_retired_call_history().await {
            Ok((removed, prices_removed)) => {
                report.calls_removed = removed;
                report.prices_removed = prices_removed;
            }
            Err(error) => {
                report.failures += 1;
                tracing::warn!(%error, "retired call history cleanup failed");
            }
        }
        let (files_removed, file_failures) =
            cleanup_retired_files_with(data_dir, |path| fs::remove_dir_all(path));
        let (managed_files_removed, managed_file_failures) =
            cleanup_retired_managed_files_with(data_dir, |path| fs::remove_file(path));
        report.files_removed = files_removed + managed_files_removed;
        report.failures += file_failures + managed_file_failures;
        let (external_removed, external_failures) = cleanup_external(data_dir);
        report.external_items_removed = external_removed;
        report.failures += external_failures;
        report
    }

    async fn cleanup_retired_settings(&self) -> Result<(u64, usize, usize)> {
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let mut removed = 0;
        let mut resets = 0;
        let mut unreadable = 0;
        for key in RETIRED_SETTING_KEYS {
            removed += sqlx::query("DELETE FROM service_settings WHERE setting_key = ?")
                .bind(key)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        for (key, reset) in RETAINED_SETTING_RESETS {
            let raw = sqlx::query_scalar::<_, String>(
                "SELECT value_json FROM service_settings WHERE setting_key = ?",
            )
            .bind(*key)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(raw) = raw else {
                continue;
            };
            match reset(&raw) {
                Ok(Some(next)) => {
                    sqlx::query(
                        "UPDATE service_settings SET value_json = ?, updated_at_ms = ? WHERE setting_key = ?",
                    )
                    .bind(next)
                    .bind(now_ms())
                    .bind(*key)
                    .execute(&mut *tx)
                    .await?;
                    resets += 1;
                }
                Ok(None) => {}
                Err(error) => {
                    unreadable += 1;
                    tracing::warn!(%error, setting = %key, "skipping unreadable retained setting during cleanup");
                }
            }
        }
        tx.commit().await?;
        session.committed();
        Ok((removed, resets, unreadable))
    }

    async fn cleanup_retired_call_history(&self) -> Result<(u64, u64)> {
        let (predicate, args) = retired_call_predicate();
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let sql = format!(
                "DELETE FROM {table} WHERE call_id IN (SELECT call_id FROM llm_calls WHERE {predicate})"
            );
            let mut delete = sqlx::query(&sql);
            for arg in &args {
                delete = delete.bind(arg);
            }
            delete.execute(&mut *tx).await?;
        }
        let prices_removed =
            sqlx::query("DELETE FROM model_prices WHERE substr(provider_url, 1, length(?)) = ?")
                .bind(PLUGIN_URL_PREFIX)
                .bind(PLUGIN_URL_PREFIX)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        let sql = format!("DELETE FROM llm_calls WHERE {predicate}");
        let mut delete_calls = sqlx::query(&sql);
        for arg in &args {
            delete_calls = delete_calls.bind(arg);
        }
        let removed = delete_calls.execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        session.committed();
        Ok((removed, prices_removed))
    }
}

fn retired_call_predicate() -> (String, Vec<String>) {
    let mut clauses = Vec::new();
    let mut args = Vec::new();
    for prefix in RETIRED_MODEL_PREFIXES {
        clauses.push("model_hash LIKE ?");
        args.push(format!("{prefix}%"));
    }
    for url in RETIRED_PROVIDER_URLS {
        clauses.push("provider_url = ?");
        args.push((*url).to_owned());
    }
    for prefix in RETIRED_CALL_RUN_PREFIXES {
        clauses.push("substr(run_id, 1, length(?)) = ?");
        args.push((*prefix).to_owned());
        args.push((*prefix).to_owned());
    }
    clauses.push("provider_type = 'acp'");
    clauses.push("request_type = 'acp'");
    clauses.push("provider_type = 'plugin'");
    clauses.push("request_type = 'plugin'");
    for (clause, prefix) in [
        ("substr(provider_url, 1, length(?)) = ?", PLUGIN_URL_PREFIX),
        ("substr(request_url, 1, length(?)) = ?", PLUGIN_URL_PREFIX),
        ("substr(model_hash, 1, length(?)) = ?", PLUGIN_MODEL_PREFIX),
    ] {
        clauses.push(clause);
        args.push(prefix.to_owned());
        args.push(prefix.to_owned());
    }
    clauses.push("substr(call_id, -length(?)) = ?");
    args.push(CACHE_WARMUP_CALL_SUFFIX.to_owned());
    args.push(CACHE_WARMUP_CALL_SUFFIX.to_owned());
    for (error_kind, prefix) in FAULT_DRILL_ERROR_PREFIXES {
        clauses.push(
            "(status = 'error' AND error_kind = ? AND substr(error_message, 1, length(?)) = ?)",
        );
        args.push((*error_kind).to_owned());
        args.push((*prefix).to_owned());
        args.push((*prefix).to_owned());
    }
    (format!("({})", clauses.join(" OR ")), args)
}

fn retired_model_id(id: &str) -> bool {
    id.starts_with(PLUGIN_MODEL_PREFIX)
        || RETIRED_MODEL_PREFIXES
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

fn reset_commit_settings(raw: &str) -> serde_json::Result<Option<String>> {
    let mut value: Value = serde_json::from_str(raw)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    let Some(model_id) = object.get("model_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    if !retired_model_id(model_id) {
        return Ok(None);
    }
    object.insert("model_id".into(), Value::String(String::new()));
    if object
        .get("mode")
        .is_none_or(|mode| mode.as_str() == Some("model"))
    {
        object.insert("mode".into(), Value::String("direct".into()));
    }
    Ok(Some(serde_json::to_string(&value)?))
}

fn reset_vision_settings(raw: &str) -> serde_json::Result<Option<String>> {
    let value: Value = serde_json::from_str(raw)?;
    let retired = value.get("mode").and_then(Value::as_str) == Some("model")
        && value
            .get("model_id")
            .and_then(Value::as_str)
            .is_some_and(retired_model_id);
    if !retired {
        return Ok(None);
    }
    Ok(Some(serde_json::json!({ "mode": "cursor" }).to_string()))
}

fn remove_inference_port(raw: &str) -> serde_json::Result<Option<String>> {
    let mut value: Value = serde_json::from_str(raw)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    if object.remove("inference_port").is_none() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&value)?))
}

fn cleanup_retired_files_with<F>(data_dir: &Path, remove: F) -> (usize, usize)
where
    F: FnMut(&Path) -> std::io::Result<()>,
{
    let paths = RETIRED_DATA_DIRS
        .iter()
        .map(|relative| data_dir.join(*relative));
    cleanup_paths_with(paths, remove, "cannot remove retired data")
}

fn cleanup_retired_managed_files_with(
    data_dir: &Path,
    remove: impl FnMut(&Path) -> std::io::Result<()>,
) -> (usize, usize) {
    let paths = RETIRED_MANAGED_FILES
        .iter()
        .map(|relative| data_dir.join(*relative));
    cleanup_paths_with(paths, remove, "cannot remove retired feature file")
}

fn cleanup_paths_with(
    paths: impl IntoIterator<Item = PathBuf>,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
    failure_message: &'static str,
) -> (usize, usize) {
    let mut removed = 0;
    let mut failures = 0;
    for path in paths {
        match remove(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                failures += 1;
                tracing::warn!(path = %path.display(), %error, "{}", failure_message);
            }
        }
    }
    (removed, failures)
}

fn browser_host_data_paths(data_dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = BROWSER_CONNECTION_FILES
        .iter()
        .map(|file| data_dir.join(*file))
        .collect();
    #[cfg(windows)]
    paths.push(data_dir.join(format!("{BROWSER_HOST_NAME}.json")));
    paths
}

#[cfg(any(not(windows), test))]
fn browser_manifest_paths(config_dir: &Path, profiles: &[&str]) -> Vec<PathBuf> {
    profiles
        .iter()
        .map(|profile| {
            config_dir
                .join(*profile)
                .join("NativeMessagingHosts")
                .join(format!("{BROWSER_HOST_NAME}.json"))
        })
        .collect()
}

fn cleanup_browser_data_files_with(
    data_dir: &Path,
    remove: impl FnMut(&Path) -> io::Result<()>,
) -> (usize, usize) {
    cleanup_paths_with(
        browser_host_data_paths(data_dir),
        remove,
        "cannot remove retired browser host file",
    )
}

#[cfg(not(windows))]
fn cleanup_browser_manifest_files_with(
    config_dir: &Path,
    profiles: &[&str],
    remove: impl FnMut(&Path) -> io::Result<()>,
) -> (usize, usize) {
    cleanup_paths_with(
        browser_manifest_paths(config_dir, profiles),
        remove,
        "cannot remove retired browser host manifest",
    )
}

#[cfg(windows)]
fn browser_registry_keys() -> Vec<String> {
    BROWSER_REGISTRY_BROWSERS
        .iter()
        .map(|browser| format!("Software\\{browser}\\NativeMessagingHosts\\{BROWSER_HOST_NAME}"))
        .collect()
}

#[cfg(windows)]
fn cleanup_browser_registry_with(
    mut remove: impl FnMut(&str) -> io::Result<bool>,
) -> (usize, usize) {
    let mut removed = 0;
    let mut failures = 0;
    for key in browser_registry_keys() {
        match remove(&key) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(error) => {
                failures += 1;
                tracing::warn!(
                    registry_key = %key,
                    %error,
                    "cannot remove retired browser native messaging registration"
                );
            }
        }
    }
    (removed, failures)
}

#[cfg(windows)]
fn remove_browser_registry_key(key: &str) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegDeleteKeyW, RegDeleteTreeW, HKEY_CURRENT_USER};

    let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
    // SAFETY: the key is NUL-terminated and outlives both calls, which only read it.
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
    match status {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND => return Ok(false),
        status => return Err(io::Error::from_raw_os_error(status as i32)),
    }
    let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(true),
        status => Err(io::Error::from_raw_os_error(status as i32)),
    }
}

#[cfg(windows)]
pub(crate) fn cleanup_retired_external_state(data_dir: &Path) -> (usize, usize) {
    let (mut removed, mut failures) =
        cleanup_browser_data_files_with(data_dir, |path| fs::remove_file(path));
    let (registry_removed, registry_failures) =
        cleanup_browser_registry_with(remove_browser_registry_key);
    removed += registry_removed;
    failures += registry_failures;
    (removed, failures)
}

#[cfg(not(windows))]
pub(crate) fn cleanup_retired_external_state(data_dir: &Path) -> (usize, usize) {
    let (mut removed, mut failures) =
        cleanup_browser_data_files_with(data_dir, |path| fs::remove_file(path));
    if let Some(config_dir) = dirs::config_dir() {
        let profiles = if cfg!(target_os = "macos") {
            MACOS_BROWSER_PROFILES
        } else {
            LINUX_BROWSER_PROFILES
        };
        let (manifest_removed, manifest_failures) =
            cleanup_browser_manifest_files_with(&config_dir, profiles, |path| {
                fs::remove_file(path)
            });
        removed += manifest_removed;
        failures += manifest_failures;
    }
    (removed, failures)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use sqlx::Row;

    use super::*;
    use crate::model::{
        CanonicalMessage, CheckpointId, ConversationId, NewLlmCall, Origin, ProviderType, Role,
        Usage,
    };

    fn call(id: &str, model_hash: &str, provider_url: &str) -> NewLlmCall {
        NewLlmCall {
            call_id: id.into(),
            run_id: format!("run-{id}"),
            conversation_id: "conversation".into(),
            provider_call_index: 0,
            model_hash: model_hash.into(),
            provider_type: ProviderType::OpenAiChat,
            provider_url: provider_url.into(),
            request_type: ProviderType::OpenAiChat,
            request_url: provider_url.into(),
            model_id: "model".into(),
            display_name: "Model".into(),
            reasoning_effort: None,
            fast: false,
            message_count: 1,
            tool_count: 0,
            detailed: true,
        }
    }

    fn external_api_call(id: &str) -> NewLlmCall {
        let mut record = call(
            id,
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        record.run_id = id.into();
        record.conversation_id = id.into();
        record
    }

    async fn setting(store: &Store, key: &str) -> Option<String> {
        sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
            .bind(key)
            .fetch_optional(store.pool())
            .await
            .unwrap()
    }

    fn seed_data_dir(root: &Path) {
        for relative in RETIRED_DATA_DIRS {
            let directory = root.join(relative);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("marker"), b"retired").unwrap();
        }
        fs::create_dir_all(root.join("bin/other")).unwrap();
        fs::write(root.join("bin/other/tool"), b"kept").unwrap();
        fs::create_dir_all(root.join("cache/web")).unwrap();
        fs::write(root.join("cache/web/entry"), b"kept").unwrap();
        fs::write(root.join("rules.md"), b"kept").unwrap();
        fs::write(root.join("ssh-agent-hosts.json"), b"[]").unwrap();
        fs::write(root.join("ssh-proxy-binding.json"), b"{\"port\":4321}").unwrap();
        fs::create_dir_all(root.join("ssh")).unwrap();
        fs::write(root.join("ssh/dev.sock"), b"kept").unwrap();
    }

    async fn preserved_table_counts(store: &Store) -> Vec<(&'static str, i64)> {
        let mut counts = Vec::new();
        for table in [
            "conversations",
            "messages",
            "conversation_checkpoints",
            "checkpoint_messages",
            "runs",
            "tool_rounds",
            "tool_round_calls",
            "cursor_run_traces",
            "cursor_run_trace_artifacts",
            "blobs",
            "blob_edges",
            "image_descriptions",
            "model_configs",
            "model_prices",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(store.pool())
                .await
                .unwrap();
            counts.push((table, count));
        }
        counts
    }

    async fn seed_preserved_history(store: &Store) -> CheckpointId {
        let conversation = ConversationId::new("preserved-conversation");
        let message = CanonicalMessage::text("message-1", Role::User, Origin::User, "hello");
        let checkpoint = store
            .import_checkpoint(&conversation, &[message])
            .await
            .unwrap();
        store.set_detailed_logging(true).await.unwrap();
        assert!(store
            .start_cursor_trace_if_detailed(
                "trace-preserved",
                Some(conversation.as_str()),
                "local_byok",
                Some("model"),
            )
            .await
            .unwrap());
        store
            .append_cursor_trace_request(
                "trace-preserved",
                "request",
                "byok_server",
                b"request-body",
                &json!({"artifact": true}),
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO runs (run_id, conversation_id, cursor_request_id, base_checkpoint_id,
                head_checkpoint_id, run_kind, status, created_at_ms, updated_at_ms)
             VALUES ('preserved-run', ?, 'trace-preserved', ?, ?, 'root', 'completed', 1, 2)",
        )
        .bind(conversation.as_str())
        .bind(checkpoint.0)
        .bind(checkpoint.0)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tool_rounds (round_id, run_id, base_checkpoint_id, assistant_json,
                status, version, next_completion_seq, created_at_ms, updated_at_ms)
             VALUES ('preserved-round', 'preserved-run', ?, '{}', 'completed', 0, 1, 1, 2)",
        )
        .bind(checkpoint.0)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tool_round_calls (round_id, call_index, call_id, model_call_id,
                name, arguments_json, status)
             VALUES ('preserved-round', 0, 'call-0', 'model:0', 'Read', '{}', 'completed')",
        )
        .execute(store.pool())
        .await
        .unwrap();
        checkpoint
    }

    #[tokio::test]
    async fn retired_state_is_removed_while_other_data_survives_and_reruns_are_stable() {
        let (database, store) = crate::store::testing::temp_store().await;
        for (key, value) in [
            ("magpie", json!({"port": 3425})),
            ("acp", json!({"models": []})),
            ("acp_agent_sessions", json!([])),
            ("pi", json!({"models": []})),
            (
                "external_api",
                json!({"enabled": true, "api_key": "fixture-local-key"}),
            ),
            ("remote_enabled", json!(true)),
            ("remote_identity", json!({"key": [1, 2, 3], "port": 4321})),
            (
                "remote_devices",
                json!([{"id": "phone", "name": "Phone", "paired_at_ms": 1, "token_hash": [4, 5, 6]}]),
            ),
            (
                "remote_relay",
                json!({"address": "https://relay.invalid", "token": "fixture-relay-token"}),
            ),
            (
                "network_ports",
                json!({"proxy_port": 54321, "service_port": 54322, "inference_port": 3000}),
            ),
            ("semantic_search_enabled", json!(true)),
            ("minimal_mode", json!(true)),
            ("cache_warmup_enabled", json!(true)),
            (
                "provider_presets",
                json!({
                    "active_preset_id": "preset-a",
                    "presets": [{
                        "id": "preset-a",
                        "name": "Daily",
                        "note": "fixture",
                        "model_hashes": ["byok-manual"],
                        "updated_at_ms": 1
                    }]
                }),
            ),
            (
                "commit_settings",
                json!({"mode": "model", "model_id": "magpie-AAAA", "prompt": "keep me", "prompt_locale": "zh-CN"}),
            ),
            ("vision", json!({"mode": "model", "model_id": "acp-BBBB"})),
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)",
            )
            .bind(key)
            .bind(value.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        }
        for record in [
            call(
                "magpie-call",
                "magpie-AAAA",
                "http://127.0.0.1:3425/v1/chat/completions",
            ),
            call("acp-call", "acp-BBBB", "acp://antigravity"),
            call("pi-call", "pi-CCCC", "pi://google-ai-ultra"),
            external_api_call("external-api:retired"),
            call(
                "run-warmup:0:cache-warmup",
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            ),
            call(
                "manual-call",
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            ),
        ] {
            store.start_llm_call(&record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
        }
        let preserved_checkpoint = seed_preserved_history(&store).await;
        let preserved_before = preserved_table_counts(&store).await;

        let data_dir = database.path().join("managed");
        seed_data_dir(&data_dir);

        let first = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(
            first,
            CleanupReport {
                settings_removed: 13,
                settings_reset: 3,
                calls_removed: 5,
                prices_removed: 0,
                files_removed: RETIRED_DATA_DIRS.len() + RETIRED_MANAGED_FILES.len(),
                external_items_removed: 0,
                failures: 0,
            }
        );

        for key in RETIRED_SETTING_KEYS {
            assert_eq!(setting(&store, key).await, None, "{key} survived");
        }
        assert_eq!(setting(&store, "external_api").await, None);
        let ports: Value =
            serde_json::from_str(&setting(&store, "network_ports").await.unwrap()).unwrap();
        assert_eq!(ports, json!({"proxy_port": 54321, "service_port": 54322}));
        let commit: Value =
            serde_json::from_str(&setting(&store, "commit_settings").await.unwrap()).unwrap();
        assert_eq!(
            commit,
            json!({"mode": "direct", "model_id": "", "prompt": "keep me", "prompt_locale": "zh-CN"})
        );
        let vision: Value =
            serde_json::from_str(&setting(&store, "vision").await.unwrap()).unwrap();
        assert_eq!(vision, json!({"mode": "cursor"}));
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );
        assert_eq!(preserved_table_counts(&store).await, preserved_before);
        assert_eq!(
            store
                .load_checkpoint_messages(preserved_checkpoint)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(store.cursor_trace_exists("trace-preserved").await.unwrap());

        let calls: Vec<String> =
            sqlx::query_scalar("SELECT call_id FROM llm_calls ORDER BY call_id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(calls, ["manual-call"]);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, ["manual-call"], "unexpected {table} rows");
        }

        for relative in RETIRED_DATA_DIRS {
            assert!(!data_dir.join(relative).exists(), "{relative} survived");
        }
        assert!(data_dir.join("bin/other/tool").is_file());
        assert!(data_dir.join("cache/web/entry").is_file());
        assert!(data_dir.join("rules.md").is_file());
        assert_eq!(
            fs::read(data_dir.join("ssh-proxy-binding.json")).unwrap(),
            b"{\"port\":4321}"
        );
        assert_eq!(
            fs::read(data_dir.join("ssh").join("dev.sock")).unwrap(),
            b"kept"
        );

        let second = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(second, CleanupReport::default());
        assert_eq!(calls_after(&store).await, ["manual-call"]);
    }

    #[tokio::test]
    async fn minimal_mode_setting_is_removed_on_startup_while_other_data_survives() {
        let (database, store) = crate::store::testing::temp_store().await;
        let preserved_checkpoint = seed_preserved_history(&store).await;
        let kept = call(
            "kept-call",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        store.start_llm_call(&kept).await.unwrap();
        store
            .record_llm_request(
                &kept.call_id,
                &json!({"authorization": "secret"}),
                &json!({"messages": ["secret"]}),
                true,
            )
            .await
            .unwrap();
        store
            .record_llm_chunk(&kept.call_id, 0, 1, b"chunk", true)
            .await
            .unwrap();
        let preserved_before = preserved_table_counts(&store).await;
        let data_dir = database.path().join("managed");
        fs::create_dir_all(data_dir.join("cache/web")).unwrap();
        fs::write(data_dir.join("cache/web/entry"), b"kept").unwrap();

        for (value, expected_report) in [(Some("true"), 1), (Some("false"), 1), (None, 0)] {
            if let Some(value) = value {
                sqlx::query(
                    "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)
                     ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json",
                )
                .bind("minimal_mode")
                .bind(value)
                .execute(store.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)
                     ON CONFLICT(setting_key) DO NOTHING",
                )
                .bind("llm_detailed_logging")
                .bind("true")
                .execute(store.pool())
                .await
                .unwrap();
            }

            let report = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
            assert_eq!(report.settings_removed, expected_report);
            assert_eq!(report.failures, 0);
            assert_eq!(setting(&store, "minimal_mode").await, None);
            assert_eq!(
                setting(&store, "llm_detailed_logging").await.as_deref(),
                Some("true")
            );
            assert_eq!(preserved_table_counts(&store).await, preserved_before);
            assert_eq!(calls_after(&store).await, ["kept-call"]);
            assert_eq!(
                store
                    .load_checkpoint_messages(preserved_checkpoint)
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(fs::read(data_dir.join("cache/web/entry")).unwrap(), b"kept");
        }
    }

    #[tokio::test]
    async fn provider_presets_setting_is_removed_on_startup_while_other_data_survives() {
        let (database, store) = crate::store::testing::temp_store().await;
        let preserved_checkpoint = seed_preserved_history(&store).await;
        let preserved_model: crate::model::ModelConfigInput = serde_json::from_value(json!({
            "type": "openai",
            "display_name": "Preserved Model",
            "model_id": "fixture-preserved-model",
            "tooltip_data": "fixture",
            "base_url": "https://api.example.com/v1",
            "api_key": "fixture-key",
            "openai_endpoint": "/v1/responses"
        }))
        .unwrap();
        let preserved_model = store.create_model(&preserved_model).await.unwrap();
        let kept = call(
            "kept-call",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        store.start_llm_call(&kept).await.unwrap();
        store
            .record_llm_request(
                &kept.call_id,
                &json!({"authorization": "secret"}),
                &json!({"messages": ["secret"]}),
                true,
            )
            .await
            .unwrap();
        store
            .record_llm_chunk(&kept.call_id, 0, 1, b"chunk", true)
            .await
            .unwrap();
        let preserved_before = preserved_table_counts(&store).await;
        let data_dir = database.path().join("managed");
        let presets = json!({
            "active_preset_id": "preset-a",
            "presets": [{
                "id": "preset-a",
                "name": "Daily",
                "note": "fixture",
                "model_hashes": [preserved_model.model_hash],
                "updated_at_ms": 1
            }]
        });

        for expected_removed in [1, 0] {
            if expected_removed == 1 {
                sqlx::query(
                    "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)",
                )
                .bind("provider_presets")
                .bind(presets.to_string())
                .execute(store.pool())
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)
                     ON CONFLICT(setting_key) DO NOTHING",
                )
                .bind("llm_detailed_logging")
                .bind("true")
                .execute(store.pool())
                .await
                .unwrap();
            }

            let report = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
            assert_eq!(
                report,
                CleanupReport {
                    settings_removed: expected_removed,
                    ..Default::default()
                }
            );
            assert_eq!(setting(&store, "provider_presets").await, None);
            assert_eq!(
                setting(&store, "llm_detailed_logging").await.as_deref(),
                Some("true")
            );
            assert_eq!(preserved_table_counts(&store).await, preserved_before);
            assert_eq!(calls_after(&store).await, ["kept-call"]);
            assert_eq!(
                store
                    .load_checkpoint_messages(preserved_checkpoint)
                    .await
                    .unwrap()
                    .len(),
                1
            );
            let models = store.models().await.unwrap();
            assert_eq!(models.len(), 1);
            assert_eq!(models[0].model_hash, preserved_model.model_hash);
        }
    }

    #[tokio::test]
    async fn cache_warmup_setting_and_all_call_statuses_are_removed_while_lookalikes_survive() {
        let (database, store) = crate::store::testing::temp_store().await;
        let preserved_checkpoint = seed_preserved_history(&store).await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES ('cache_warmup_enabled', 'true', 0)",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let mut main = call(
            "run-main:0",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        main.run_id = "run-main".into();
        main.conversation_id = "conversation-main".into();
        let mut retry = call(
            "run-main:0:retry-1",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        retry.run_id = "run-main".into();
        retry.conversation_id = "conversation-main".into();
        let mut records = vec![(main, true), (retry, true)];
        let mut kept = vec!["run-main:0".to_owned(), "run-main:0:retry-1".to_owned()];
        for id in [
            "run-lookalike:0:cache-warmup-extra",
            "run-lookalike:0:cache-warmup:tail",
            "run-lookalike:0:CACHE-WARMUP",
            "run-lookalike:0:Cache-Warmup",
            "run-lookalike:0:cache-warmup ",
            "run-lookalike:0:cachewarmup",
            "run-lookalike:0:x-cache-warmup",
            "cache-warmup",
        ] {
            let mut lookalike = call(
                id,
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            );
            lookalike.conversation_id = "conversation-main".into();
            records.push((lookalike, true));
            kept.push(id.to_owned());
        }
        kept.sort();

        let mut warmups = Vec::new();
        for status in [
            "running",
            "completed",
            "error",
            "failed",
            "interrupted",
            "cancelled",
        ] {
            let id = if status == "completed" {
                "run-main:0:cache-warmup".to_owned()
            } else {
                format!("run-warmup-{status}:0:cache-warmup")
            };
            let mut record = call(
                &id,
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            );
            record.run_id = if status == "completed" {
                "run-main".into()
            } else {
                format!("run-warmup-{status}")
            };
            record.conversation_id = "conversation-main".into();
            // A failed replay may have no recorded bodies; cleanup must still remove its call.
            records.push((record, status != "failed"));
            warmups.push((id, status));
        }
        let mut retry_warmup = call(
            "run-main:0:retry-1:cache-warmup",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        retry_warmup.run_id = "run-main".into();
        retry_warmup.conversation_id = "conversation-main".into();
        records.push((retry_warmup, true));
        warmups.push(("run-main:0:retry-1:cache-warmup".to_owned(), "completed"));

        for (record, with_bodies) in &records {
            store.start_llm_call(record).await.unwrap();
            if *with_bodies {
                store
                    .record_llm_request(
                        &record.call_id,
                        &json!({"authorization": "secret"}),
                        &json!({"messages": ["secret"]}),
                        true,
                    )
                    .await
                    .unwrap();
                store
                    .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                    .await
                    .unwrap();
            }
        }
        for (id, status) in &warmups {
            sqlx::query("UPDATE llm_calls SET status = ? WHERE call_id = ?")
                .bind(status)
                .bind(id)
                .execute(store.pool())
                .await
                .unwrap();
        }
        store
            .record_llm_usage(
                "run-main:0:cache-warmup",
                Usage {
                    input_tokens: Some(60_000),
                    context_input_tokens: Some(60_000),
                    output_tokens: Some(10),
                    total_tokens: Some(60_010),
                    cache_read_tokens: Some(55_000),
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
        let shared_run_before: Vec<String> = sqlx::query_scalar(
            "SELECT call_id FROM llm_calls WHERE run_id = 'run-main' ORDER BY call_id",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(
            shared_run_before,
            [
                "run-main:0",
                "run-main:0:cache-warmup",
                "run-main:0:retry-1",
                "run-main:0:retry-1:cache-warmup",
            ]
        );
        let preserved_before = preserved_table_counts(&store).await;

        let data_dir = database.path().join("managed");
        fs::create_dir_all(data_dir.join("cache/web")).unwrap();
        fs::write(data_dir.join("cache/web/entry"), b"kept").unwrap();

        let first = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(
            first,
            CleanupReport {
                settings_removed: 1,
                calls_removed: warmups.len() as u64,
                ..Default::default()
            }
        );
        assert!(first.changed());
        assert_eq!(setting(&store, "cache_warmup_enabled").await, None);
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );
        assert_eq!(preserved_table_counts(&store).await, preserved_before);
        assert_eq!(calls_after(&store).await, kept);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, kept, "unexpected {table} rows");
        }
        assert_eq!(
            store
                .load_checkpoint_messages(preserved_checkpoint)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(data_dir.join("cache/web/entry")).unwrap(), b"kept");

        let second = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(second, CleanupReport::default());
        assert_eq!(calls_after(&store).await, kept);
    }

    async fn calls_after(store: &Store) -> Vec<String> {
        sqlx::query_scalar("SELECT call_id FROM llm_calls ORDER BY call_id")
            .fetch_all(store.pool())
            .await
            .unwrap()
    }

    async fn price_rows(store: &Store) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT provider_url, model_id FROM model_prices ORDER BY provider_url, model_id",
        )
        .fetch_all(store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn retained_settings_for_other_models_are_not_rewritten() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let commit = json!({"mode": "model", "model_id": "byok-manual", "prompt": "custom", "prompt_locale": "en-US"});
        let vision = json!({"mode": "model", "model_id": "mypi-1"});
        let ports = json!({"proxy_port": 54321, "service_port": 54322});
        for (key, value) in [
            ("commit_settings", commit.clone()),
            ("vision", vision.clone()),
            ("network_ports", ports.clone()),
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)",
            )
            .bind(key)
            .bind(value.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        }
        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(report, CleanupReport::default());
        assert_eq!(
            setting(&store, "commit_settings").await,
            Some(commit.to_string())
        );
        assert_eq!(setting(&store, "vision").await, Some(vision.to_string()));
        assert_eq!(
            setting(&store, "network_ports").await,
            Some(ports.to_string())
        );
    }

    #[tokio::test]
    async fn old_commit_settings_without_a_mode_switch_to_direct_and_preserve_the_prompt() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let old =
            json!({"model_id": "pi-DDDD", "prompt": "custom prompt", "prompt_locale": "en-US"});
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES ('commit_settings', ?, 0)",
        )
        .bind(old.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES ('vision', '{\"mode\":\"model\",\"model_id\":\"magpie-EEEE\"}', 0)",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            report,
            CleanupReport {
                settings_removed: 0,
                settings_reset: 2,
                calls_removed: 0,
                prices_removed: 0,
                files_removed: 0,
                external_items_removed: 0,
                failures: 0,
            }
        );
        assert!(report.changed());
        let commit: Value =
            serde_json::from_str(&setting(&store, "commit_settings").await.unwrap()).unwrap();
        assert_eq!(
            commit,
            json!({"mode": "direct", "model_id": "", "prompt": "custom prompt", "prompt_locale": "en-US"})
        );
        let vision: Value =
            serde_json::from_str(&setting(&store, "vision").await.unwrap()).unwrap();
        assert_eq!(vision, json!({"mode": "cursor"}));
    }

    #[tokio::test]
    async fn unreadable_retained_settings_do_not_block_other_cleanup_items() {
        let (_database, store) = crate::store::testing::temp_store().await;
        for key in [
            "commit_settings",
            "vision",
            "network_ports",
            "magpie",
            "external_api",
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, '{not json', 0)",
            )
            .bind(key)
            .execute(store.pool())
            .await
            .unwrap();
        }
        let data_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(data_dir.path().join("pi-sandbox")).unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(report.settings_removed, 2);
        assert_eq!(report.files_removed, 1);
        assert_eq!(report.failures, 3);
        assert_eq!(setting(&store, "magpie").await, None);
        assert_eq!(setting(&store, "external_api").await, None);
        assert_eq!(
            setting(&store, "commit_settings").await.as_deref(),
            Some("{not json")
        );
        assert_eq!(
            setting(&store, "vision").await.as_deref(),
            Some("{not json")
        );
        assert_eq!(
            setting(&store, "network_ports").await.as_deref(),
            Some("{not json")
        );
        assert!(!data_dir.path().join("pi-sandbox").exists());
        let retry = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            retry,
            CleanupReport {
                settings_removed: 0,
                settings_reset: 0,
                calls_removed: 0,
                prices_removed: 0,
                files_removed: 0,
                external_items_removed: 0,
                failures: 3,
            }
        );
        assert!(!retry.changed());
    }

    #[tokio::test]
    async fn call_cleanup_matches_each_retired_source_branch_and_keeps_lookalikes() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let records = [
            ("url-acp", "manual-url-acp", "acp://antigravity"),
            ("url-pi", "manual-url-pi", "pi://google-ai-ultra"),
            ("prefix-magpie", "magpie-ONLY", "https://gateway.test/v1"),
            ("prefix-acp", "acp-ONLY", "https://gateway.test/v1"),
            ("prefix-pi", "pi-ONLY", "https://gateway.test/v1"),
            ("typed-acp", "acp-TYPED", "acp://antigravity"),
            (
                "typed-provider-only",
                "manual-by-provider",
                "https://gateway.test/v1",
            ),
            (
                "typed-request-only",
                "manual-by-request",
                "https://gateway.test/v1",
            ),
            ("kept-near-prefix", "xpi-model", "https://gateway.test/v1"),
            ("kept-word", "pixel-model", "https://gateway.test/v1"),
            (
                "kept-near-url",
                "manual-near-url",
                "https://gateway.test/acp://antigravity",
            ),
        ];
        for (id, model_hash, provider_url) in records {
            let record = call(id, model_hash, provider_url);
            store.start_llm_call(&record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE llm_calls SET provider_type = 'acp', request_type = 'acp' WHERE call_id = 'typed-acp'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE llm_calls SET provider_type = 'acp' WHERE call_id = 'typed-provider-only'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE llm_calls SET request_type = 'acp' WHERE call_id = 'typed-request-only'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let mut external = call(
            "external-api:retired",
            "manual-byok",
            "https://gateway.test/v1",
        );
        external.run_id = external.call_id.clone();
        external.conversation_id = external.call_id.clone();
        let mut external_lookalike = call(
            "kept-external-lookalike",
            "manual-byok",
            "https://gateway.test/v1",
        );
        external_lookalike.run_id = "not-external-api:kept".into();
        let mut uppercase_external_lookalike = call(
            "kept-external-uppercase",
            "manual-byok",
            "https://gateway.test/v1",
        );
        uppercase_external_lookalike.run_id = "EXTERNAL-API:kept".into();
        for record in [
            &external,
            &external_lookalike,
            &uppercase_external_lookalike,
        ] {
            store.start_llm_call(record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
        }
        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            report,
            CleanupReport {
                settings_removed: 0,
                settings_reset: 0,
                calls_removed: 9,
                prices_removed: 0,
                files_removed: 0,
                external_items_removed: 0,
                failures: 0,
            }
        );
        let kept = [
            "kept-external-lookalike",
            "kept-external-uppercase",
            "kept-near-prefix",
            "kept-near-url",
            "kept-word",
        ];
        assert_eq!(calls_after(&store).await, kept);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, kept, "unexpected {table} rows");
        }
    }

    #[tokio::test]
    async fn fault_drill_cleanup_removes_only_terminal_synthetic_errors_with_their_bodies() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let checkpoint = seed_preserved_history(&store).await;
        let preserved_model: crate::model::ModelConfigInput = serde_json::from_value(json!({
            "type": "openai",
            "display_name": "Preserved Model",
            "model_id": "fixture-preserved-model",
            "tooltip_data": "fixture",
            "base_url": "https://api.example.com/v1",
            "api_key": "fixture-key",
            "openai_endpoint": "/v1/responses"
        }))
        .unwrap();
        let preserved_model = store.create_model(&preserved_model).await.unwrap();
        sqlx::query(
            "INSERT INTO model_prices(
                provider_url, model_id, input_per_million, output_per_million,
                currency, updated_at_ms, source)
             VALUES ('https://api.example.com/v1/responses', ?, 1.0, 2.0, 'USD', 0, NULL)",
        )
        .bind(&preserved_model.model_id)
        .execute(store.pool())
        .await
        .unwrap();
        let preserved_before = preserved_table_counts(&store).await;
        let records = [
            (
                "retired-fault-error",
                "error",
                Some("provider"),
                Some("provider error: provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "retired-fault-garbage",
                "error",
                Some("internal"),
                Some("protocol error: provider fault drill: fixture malformed stream"),
            ),
            ("kept-fault-cancelled", "cancelled", None, None),
            ("kept-fault-completed", "completed", None, None),
            (
                "kept-real-provider-error",
                "error",
                Some("provider"),
                Some("provider error: HTTP 503: upstream unavailable"),
            ),
            (
                "kept-misclassified-fault-message",
                "error",
                Some("provider"),
                Some("protocol error: provider fault drill: fixture malformed stream"),
            ),
            (
                "kept-embedded-fault-message",
                "error",
                Some("provider"),
                Some(
                    "provider error: upstream echoed provider error: provider fault drill HTTP 503",
                ),
            ),
            (
                "kept-fault-message-without-provider-display",
                "error",
                Some("provider"),
                Some("provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "kept-protocol-fault-wrong-kind",
                "error",
                Some("internal"),
                Some("provider error: provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "kept-fault-message-wrong-status",
                "completed",
                Some("provider"),
                Some("provider error: provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "kept-stall-idle-timeout",
                "error",
                Some("provider"),
                Some("provider error: provider stream idle timeout: no events received for 30 seconds (0 minutes)"),
            ),
            (
                "kept-connectivity-test-timeout",
                "error",
                Some("timeout"),
                Some("model connectivity test timed out after 45 seconds"),
            ),
            (
                "kept-fault-interrupted",
                "interrupted",
                Some("provider"),
                Some("provider error: provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "kept-fault-message-case",
                "error",
                Some("provider"),
                Some("Provider error: provider fault drill HTTP 503: fixture uppercase display"),
            ),
            (
                "kept-fault-kind-case",
                "error",
                Some("Provider"),
                Some("provider error: provider fault drill HTTP 503: fixture custom message"),
            ),
            (
                "kept-fault-missing-space",
                "error",
                Some("provider"),
                Some("provider error: provider fault drill HTTP503: fixture missing delimiter"),
            ),
            (
                "kept-protocol-fault-missing-space",
                "error",
                Some("internal"),
                Some("protocol error: provider fault drill:fixture missing delimiter"),
            ),
        ];
        for (id, status, error_kind, error_message) in records {
            let record = call(
                id,
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            );
            store.start_llm_call(&record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
            store
                .finish_llm_call(id, status, None, 1, error_kind, error_message)
                .await
                .unwrap();
        }
        let running = call(
            "kept-fault-running",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        store.start_llm_call(&running).await.unwrap();
        store
            .record_llm_request(
                &running.call_id,
                &json!({"authorization": "secret"}),
                &json!({"messages": ["secret"]}),
                true,
            )
            .await
            .unwrap();
        store
            .record_llm_chunk(&running.call_id, 0, 1, b"chunk", true)
            .await
            .unwrap();
        store
            .record_llm_usage(
                "kept-fault-completed",
                Usage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    total_tokens: Some(15),
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            report,
            CleanupReport {
                settings_removed: 0,
                settings_reset: 0,
                calls_removed: 2,
                prices_removed: 0,
                files_removed: 0,
                external_items_removed: 0,
                failures: 0,
            }
        );
        let kept = [
            "kept-connectivity-test-timeout",
            "kept-embedded-fault-message",
            "kept-fault-cancelled",
            "kept-fault-completed",
            "kept-fault-interrupted",
            "kept-fault-kind-case",
            "kept-fault-message-case",
            "kept-fault-message-without-provider-display",
            "kept-fault-message-wrong-status",
            "kept-fault-missing-space",
            "kept-fault-running",
            "kept-misclassified-fault-message",
            "kept-protocol-fault-missing-space",
            "kept-protocol-fault-wrong-kind",
            "kept-real-provider-error",
            "kept-stall-idle-timeout",
        ];
        assert_eq!(calls_after(&store).await, kept);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, kept, "unexpected {table} rows");
        }
        assert_eq!(preserved_table_counts(&store).await, preserved_before);
        assert_eq!(
            store
                .model(&preserved_model.model_hash)
                .await
                .unwrap()
                .expect("preserved model must remain")
                .model_id,
            preserved_model.model_id
        );
        let prices: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_prices WHERE provider_url = ? AND model_id = ?",
        )
        .bind("https://api.example.com/v1/responses")
        .bind(&preserved_model.model_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(prices, 1);
        let usage = sqlx::query(
            "SELECT input_tokens, output_tokens, total_tokens FROM llm_calls WHERE call_id = ?",
        )
        .bind("kept-fault-completed")
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(usage.get::<Option<i64>, _>("input_tokens"), Some(10));
        assert_eq!(usage.get::<Option<i64>, _>("output_tokens"), Some(5));
        assert_eq!(usage.get::<Option<i64>, _>("total_tokens"), Some(15));
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );
        assert_eq!(
            store
                .load_checkpoint_messages(checkpoint)
                .await
                .unwrap()
                .len(),
            1
        );
        let second = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(second, CleanupReport::default());
        assert_eq!(calls_after(&store).await, kept);
        assert_eq!(preserved_table_counts(&store).await, preserved_before);
    }

    #[tokio::test]
    async fn startup_store_removes_retired_running_calls_before_recovering_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("managed");
        let url = format!("sqlite://{}", dir.path().join("startup.db").display());
        let seeded = Store::connect(&url).await.unwrap();
        for (key, value) in [
            ("magpie", "{}"),
            (
                "external_api",
                r#"{"enabled":true,"api_key":"fixture-local-key"}"#,
            ),
            (
                "network_ports",
                r#"{"proxy_port":54321,"service_port":54322,"inference_port":3000}"#,
            ),
            ("remote_enabled", "true"),
            ("remote_identity", r#"{"key":[1,2,3],"port":4321}"#),
            (
                "remote_devices",
                r#"[{"id":"phone","name":"Phone","paired_at_ms":1,"token_hash":[4,5,6]}]"#,
            ),
            (
                "remote_relay",
                r#"{"address":"https://relay.invalid","token":"fixture-relay-token"}"#,
            ),
            (
                "commit_settings",
                r#"{"mode":"model","model_id":"plugin:dev.example/codex/gpt-test","prompt":"keep this prompt","prompt_locale":"zh-CN"}"#,
            ),
            (
                "vision",
                r#"{"mode":"model","model_id":"plugin:dev.example/codex/gpt-test"}"#,
            ),
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)",
            )
            .bind(key)
            .bind(value)
            .execute(seeded.pool())
            .await
            .unwrap();
        }
        fs::create_dir_all(data_dir.join("pi-sandbox")).unwrap();
        fs::write(data_dir.join("pi-sandbox").join("marker"), b"retired").unwrap();
        fs::create_dir_all(data_dir.join("plugins/installed")).unwrap();
        fs::write(data_dir.join("plugins/installed/plugin.json"), b"retired").unwrap();
        fs::write(data_dir.join("ssh-agent-hosts.json"), b"[]").unwrap();
        fs::create_dir_all(data_dir.join("ssh")).unwrap();
        fs::write(data_dir.join("ssh").join("dev.sock"), b"kept").unwrap();
        fs::write(data_dir.join("ssh-proxy-binding.json"), b"{\"port\":4321}").unwrap();
        for (id, run_id, conversation_id, model_hash, provider_url) in [
            (
                "retired-running",
                "run-retired-running",
                "conversation",
                "magpie-OLD",
                "http://127.0.0.1:3425/v1/chat/completions",
            ),
            (
                "external-api:0001",
                "external-api:0001",
                "external-api:0001",
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            ),
            (
                "plugin-running",
                "run-plugin-running",
                "conversation",
                "plugin:dev.example/codex/gpt-test",
                "plugin://dev.example/codex",
            ),
            (
                "manual-running",
                "run-manual-running",
                "conversation",
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            ),
        ] {
            sqlx::query(
                "INSERT INTO llm_calls (call_id, run_id, conversation_id, provider_call_index,
                    model_hash, provider_type, provider_url, request_type, request_url, model_id,
                    display_name, status, created_at_ms, message_count, tool_count, detailed)
                 VALUES (?, ?, ?, 0, ?, 'openai-chat', ?, 'openai-chat', ?, 'model',
                    'Model', 'running', 1, 0, 0, 0)",
            )
            .bind(id)
            .bind(run_id)
            .bind(conversation_id)
            .bind(model_hash)
            .bind(provider_url)
            .bind(provider_url)
            .execute(seeded.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO model_prices(
                provider_url, model_id, input_per_million, output_per_million,
                currency, updated_at_ms)
             VALUES ('plugin://dev.example/codex', 'gpt-test', 1.0, 2.0, 'USD', 0)",
        )
        .execute(seeded.pool())
        .await
        .unwrap();
        let conversation = ConversationId::new("conversation");
        let checkpoint = seeded
            .import_checkpoint(
                &conversation,
                &[CanonicalMessage::text(
                    "msg-1",
                    Role::User,
                    Origin::User,
                    "hello",
                )],
            )
            .await
            .unwrap();
        seeded.set_detailed_logging(true).await.unwrap();
        assert!(seeded
            .start_cursor_trace_if_detailed(
                "preserved-trace",
                Some(conversation.as_str()),
                "local_byok",
                Some("model"),
            )
            .await
            .unwrap());
        sqlx::query("CREATE TABLE update_audit (call_id TEXT NOT NULL, status TEXT NOT NULL)")
            .execute(seeded.pool())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER audit_call_status AFTER UPDATE OF status ON llm_calls
             BEGIN INSERT INTO update_audit(call_id, status) VALUES (NEW.call_id, NEW.status); END",
        )
        .execute(seeded.pool())
        .await
        .unwrap();
        seeded.pool().close().await;

        let store = crate::app::open_startup_store(&url, &data_dir, |_| (0, 0))
            .await
            .unwrap();

        let remaining: Vec<(String, String)> =
            sqlx::query_as("SELECT call_id, status FROM llm_calls ORDER BY call_id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(
            remaining,
            [("manual-running".to_owned(), "interrupted".to_owned())]
        );
        let audit: Vec<(String, String)> =
            sqlx::query_as("SELECT call_id, status FROM update_audit ORDER BY call_id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(
            audit,
            [("manual-running".to_owned(), "interrupted".to_owned())],
            "retired running calls must be deleted before recovery updates any status"
        );
        assert_eq!(setting(&store, "magpie").await, None);
        assert_eq!(setting(&store, "external_api").await, None);
        for key in [
            "remote_enabled",
            "remote_identity",
            "remote_devices",
            "remote_relay",
        ] {
            assert_eq!(setting(&store, key).await, None, "{key} survived");
        }
        let ports: Value =
            serde_json::from_str(&setting(&store, "network_ports").await.unwrap()).unwrap();
        assert_eq!(ports, json!({"proxy_port": 54321, "service_port": 54322}));
        let commit: Value =
            serde_json::from_str(&setting(&store, "commit_settings").await.unwrap()).unwrap();
        assert_eq!(
            commit,
            json!({
                "mode": "direct",
                "model_id": "",
                "prompt": "keep this prompt",
                "prompt_locale": "zh-CN",
            })
        );
        let vision: Value =
            serde_json::from_str(&setting(&store, "vision").await.unwrap()).unwrap();
        assert_eq!(vision, json!({"mode": "cursor"}));
        assert!(!data_dir.join("pi-sandbox").exists());
        assert!(!data_dir.join("plugins").exists());
        let prices: Vec<(String, String)> =
            sqlx::query_as("SELECT provider_url, model_id FROM model_prices")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert!(
            prices.is_empty(),
            "plugin prices survived startup cleanup: {prices:?}"
        );
        assert!(!data_dir.join("ssh-agent-hosts.json").exists());
        assert_eq!(
            fs::read(data_dir.join("ssh-proxy-binding.json")).unwrap(),
            b"{\"port\":4321}"
        );
        assert_eq!(
            fs::read(data_dir.join("ssh").join("dev.sock")).unwrap(),
            b"kept"
        );
        assert_eq!(
            store
                .load_checkpoint_messages(checkpoint)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(store.cursor_trace_exists("preserved-trace").await.unwrap());
    }

    #[test]
    fn one_failed_directory_does_not_block_the_rest_and_the_next_run_retries_it() {
        let data_dir = tempfile::tempdir().unwrap();
        seed_data_dir(data_dir.path());
        let failed = data_dir.path().join("pi-agent");
        let failures = Arc::new(Mutex::new(Vec::new()));
        let recorded = failures.clone();
        let failed_path = failed.clone();
        let (removed, failure_count) = cleanup_retired_files_with(data_dir.path(), move |path| {
            if path == failed_path {
                recorded.lock().unwrap().push(path.to_path_buf());
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected failure",
                ));
            }
            fs::remove_dir_all(path)
        });
        assert_eq!(removed, RETIRED_DATA_DIRS.len() - 1);
        assert_eq!(failure_count, 1);
        assert!(failed.is_dir());
        assert_eq!(failures.lock().unwrap().len(), 1);
        assert!(data_dir.path().join("bin/other/tool").is_file());

        let (removed, failure_count) =
            cleanup_retired_files_with(data_dir.path(), |path| fs::remove_dir_all(path));
        assert_eq!(removed, 1);
        assert_eq!(failure_count, 0);
        assert!(!failed.exists());

        let (removed, failure_count) =
            cleanup_retired_files_with(data_dir.path(), |path| fs::remove_dir_all(path));
        assert_eq!((removed, failure_count), (0, 0));
    }

    #[test]
    fn retired_phone_hosts_file_is_removed_and_failed_items_retry() {
        let data_dir = tempfile::tempdir().unwrap();
        let root = data_dir.path();
        let retired = root.join("ssh-agent-hosts.json");
        fs::write(&retired, b"[]").unwrap();
        fs::write(root.join("ssh-proxy-binding.json"), b"binding").unwrap();
        fs::create_dir_all(root.join("ssh")).unwrap();
        fs::write(root.join("ssh").join("dev.sock"), b"socket").unwrap();

        let (removed, failures) = cleanup_retired_managed_files_with(root, |path| {
            if path == retired.as_path() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected failure",
                ));
            }
            fs::remove_file(path)
        });
        assert_eq!((removed, failures), (0, 1));
        assert!(retired.is_file());
        assert!(root.join("ssh-proxy-binding.json").is_file());
        assert!(root.join("ssh").join("dev.sock").is_file());

        let (removed, failures) =
            cleanup_retired_managed_files_with(root, |path| fs::remove_file(path));
        assert_eq!((removed, failures), (1, 0));
        assert!(!retired.exists());
        assert!(root.join("ssh-proxy-binding.json").is_file());
        assert!(root.join("ssh").join("dev.sock").is_file());

        let (removed, failures) =
            cleanup_retired_managed_files_with(root, |path| fs::remove_file(path));
        assert_eq!((removed, failures), (0, 0));
    }

    #[tokio::test]
    async fn failed_phone_hosts_file_does_not_block_other_cleanup_and_retries_next_start() {
        let (_database, store) = crate::store::testing::temp_store().await;
        for (key, value) in [
            ("pi", "{}"),
            ("remote_enabled", "true"),
            ("remote_devices", "[]"),
            ("llm_detailed_logging", "true"),
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)
                 ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json",
            )
            .bind(key)
            .bind(value)
            .execute(store.pool())
            .await
            .unwrap();
        }
        let data_dir = tempfile::tempdir().unwrap();
        let root = data_dir.path();
        let blocked = root.join("ssh-agent-hosts.json");
        fs::create_dir_all(blocked.join("blocker")).unwrap();
        fs::create_dir_all(root.join("pi-sandbox")).unwrap();
        fs::write(root.join("pi-sandbox").join("marker"), b"retired").unwrap();
        fs::write(root.join("ssh-proxy-binding.json"), b"binding").unwrap();
        fs::create_dir_all(root.join("ssh")).unwrap();
        fs::write(root.join("ssh").join("dev.sock"), b"socket").unwrap();

        let first = store.cleanup_retired_state(root, |_| (0, 0)).await;
        assert_eq!(first.settings_removed, 3);
        assert_eq!(first.files_removed, 1);
        assert_eq!(first.failures, 1);
        for key in ["pi", "remote_enabled", "remote_devices"] {
            assert_eq!(setting(&store, key).await, None, "{key} survived");
        }
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );
        assert!(blocked.is_dir());
        assert_eq!(
            fs::read(root.join("ssh-proxy-binding.json")).unwrap(),
            b"binding"
        );
        assert_eq!(
            fs::read(root.join("ssh").join("dev.sock")).unwrap(),
            b"socket"
        );

        fs::remove_dir_all(&blocked).unwrap();
        let second = store.cleanup_retired_state(root, |_| (0, 0)).await;
        assert!(!blocked.exists());
        assert_eq!(second, CleanupReport::default());
        assert_eq!(
            fs::read(root.join("ssh-proxy-binding.json")).unwrap(),
            b"binding"
        );
        assert_eq!(
            fs::read(root.join("ssh").join("dev.sock")).unwrap(),
            b"socket"
        );
    }

    #[tokio::test]
    async fn cleanup_on_a_fresh_install_changes_nothing() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let data_dir = tempfile::tempdir().unwrap();
        let prices_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_prices")
            .fetch_one(store.pool())
            .await
            .unwrap();
        let before: Vec<(String, String)> = sqlx::query(
            "SELECT setting_key, value_json FROM service_settings ORDER BY setting_key",
        )
        .fetch_all(store.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>("setting_key"),
                row.get::<String, _>("value_json"),
            )
        })
        .collect();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(report, CleanupReport::default());
        let after: Vec<(String, String)> = sqlx::query(
            "SELECT setting_key, value_json FROM service_settings ORDER BY setting_key",
        )
        .fetch_all(store.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>("setting_key"),
                row.get::<String, _>("value_json"),
            )
        })
        .collect();
        assert_eq!(before, after);
        assert!(calls_after(&store).await.is_empty());
        let prices_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_prices")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(prices_before, prices_after);
        assert_eq!(prices_after, 0);
        assert!(!data_dir.path().join("plugins").exists());
        assert!(fs::read_dir(data_dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn browser_host_data_files_are_removed_and_failed_items_retry() {
        let data_dir = tempfile::tempdir().unwrap();
        let root = data_dir.path();
        let paths = browser_host_data_paths(root);
        assert_eq!(paths.len(), if cfg!(windows) { 3 } else { 2 });
        for path in &paths {
            fs::write(path, b"browser host state").unwrap();
        }
        fs::write(root.join("keep.txt"), b"keep").unwrap();
        let failed = root.join("browser.json.tmp");
        let (removed, failures) = cleanup_browser_data_files_with(root, |path| {
            if path == failed.as_path() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected failure",
                ));
            }
            fs::remove_file(path)
        });
        assert_eq!(
            (removed, failures),
            (browser_host_data_paths(root).len() - 1, 1)
        );
        assert!(failed.is_file());
        assert!(root.join("keep.txt").is_file());
        for path in paths
            .iter()
            .filter(|path| path.as_path() != failed.as_path())
        {
            assert!(!path.exists());
        }

        let (removed, failures) =
            cleanup_browser_data_files_with(root, |path| fs::remove_file(path));
        assert_eq!((removed, failures), (1, 0));
        assert!(!failed.exists());

        let (removed, failures) =
            cleanup_browser_data_files_with(root, |path| fs::remove_file(path));
        assert_eq!((removed, failures), (0, 0));
    }

    #[test]
    fn browser_manifest_targets_cover_the_registered_browser_profiles() {
        let config = Path::new("/profiles");
        let manifest = |profile: &str| {
            config
                .join(profile)
                .join("NativeMessagingHosts")
                .join("dev.cursor_byok.browser.json")
        };
        let macos: Vec<_> = [
            "Google/Chrome",
            "Chromium",
            "Microsoft Edge",
            "BraveSoftware/Brave-Browser",
            "Arc/User Data",
        ]
        .iter()
        .map(|profile| manifest(profile))
        .collect();
        assert_eq!(
            browser_manifest_paths(config, MACOS_BROWSER_PROFILES),
            macos
        );
        let linux: Vec<_> = [
            "google-chrome",
            "chromium",
            "microsoft-edge",
            "BraveSoftware/Brave-Browser",
        ]
        .iter()
        .map(|profile| manifest(profile))
        .collect();
        assert_eq!(
            browser_manifest_paths(config, LINUX_BROWSER_PROFILES),
            linux
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn browser_manifest_cleanup_removes_only_the_retired_host_from_existing_profiles() {
        let config = tempfile::tempdir().unwrap();
        for profile in LINUX_BROWSER_PROFILES {
            let directory = config.path().join(profile).join("NativeMessagingHosts");
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join("dev.cursor_byok.browser.json"),
                b"retired host",
            )
            .unwrap();
            fs::write(directory.join("other.example.json"), b"keep").unwrap();
        }
        let absent = config.path().join("absent-browser");
        let (removed, failures) =
            cleanup_browser_manifest_files_with(config.path(), LINUX_BROWSER_PROFILES, |path| {
                fs::remove_file(path)
            });
        assert_eq!((removed, failures), (LINUX_BROWSER_PROFILES.len(), 0));
        for profile in LINUX_BROWSER_PROFILES {
            let directory = config.path().join(profile).join("NativeMessagingHosts");
            assert!(!directory.join("dev.cursor_byok.browser.json").exists());
            assert!(directory.join("other.example.json").is_file());
            assert!(directory.is_dir());
        }
        assert!(!absent.exists());
        let (removed, failures) =
            cleanup_browser_manifest_files_with(config.path(), LINUX_BROWSER_PROFILES, |path| {
                fs::remove_file(path)
            });
        assert_eq!((removed, failures), (0, 0));
    }

    #[cfg(windows)]
    #[test]
    fn browser_registry_cleanup_removes_only_the_registered_hosts_and_retries_failed_entries() {
        use std::{cell::RefCell, collections::HashSet};

        let keys = browser_registry_keys();
        assert_eq!(
            keys,
            [
                "Software\\Google\\Chrome\\NativeMessagingHosts\\dev.cursor_byok.browser"
                    .to_owned(),
                "Software\\Chromium\\NativeMessagingHosts\\dev.cursor_byok.browser".to_owned(),
            ]
        );
        let present = RefCell::new(HashSet::from([keys[0].clone(), keys[1].clone()]));
        let attempted = RefCell::new(Vec::new());
        let (removed, failures) = cleanup_browser_registry_with(|key| {
            attempted.borrow_mut().push(key.to_owned());
            if key == keys[1] {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected failure",
                ));
            }
            let mut present = present.borrow_mut();
            Ok(present.remove(key))
        });
        assert_eq!((removed, failures), (1, 1));
        assert_eq!(*attempted.borrow(), keys);

        let (removed, failures) = cleanup_browser_registry_with(|key| {
            let mut present = present.borrow_mut();
            Ok(present.remove(key))
        });
        assert_eq!((removed, failures), (1, 0));
        assert!(present.borrow().is_empty());

        let (removed, failures) = cleanup_browser_registry_with(|key| {
            let mut present = present.borrow_mut();
            Ok(present.remove(key))
        });
        assert_eq!((removed, failures), (0, 0));
    }

    #[tokio::test]
    async fn browser_host_cleanup_counts_are_reported_and_failures_are_isolated() {
        let (_database, store) = crate::store::testing::temp_store().await;
        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (2, 1))
            .await;
        assert_eq!(report.external_items_removed, 2);
        assert_eq!(report.failures, 1);
        assert!(report.changed());
    }

    #[tokio::test]
    async fn plugin_state_is_removed_with_its_calls_and_prices_while_other_data_survives() {
        let (database, store) = crate::store::testing::temp_store().await;
        for (key, value) in [
            (
                "commit_settings",
                json!({
                    "mode": "model",
                    "model_id": "plugin:dev.example/codex/gpt-test",
                    "prompt": "keep this prompt",
                    "prompt_locale": "en-US",
                }),
            ),
            (
                "vision",
                json!({"mode": "model", "model_id": "plugin:dev.example/codex/gpt-test"}),
            ),
            ("llm_detailed_logging", json!(true)),
        ] {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)
                 ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json",
            )
            .bind(key)
            .bind(value.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        }

        let manual = call(
            "manual-call",
            "byok-manual",
            "https://api.example.com/v1/chat/completions",
        );
        let model_prefix = call(
            "model-prefix",
            "plugin:dev.example/codex/gpt-test",
            "https://gateway.test/v1",
        );
        let provider_typed = call("provider-typed", "byok-manual", "https://gateway.test/v1");
        let mut provider_url = call("provider-url", "byok-manual", "plugin://dev.example/codex");
        provider_url.request_url = "https://gateway.test/v1".into();
        let request_typed = call("request-typed", "byok-manual", "https://gateway.test/v1");
        let mut request_url = call("request-url", "byok-manual", "https://gateway.test/v1");
        request_url.request_url = "plugin://dev.example/codex".into();
        let lookalike_model = call(
            "kept-lookalike-model",
            "Plugin:dev.example/codex/gpt-test",
            "https://gateway.test/v1",
        );
        let lookalike_url = call(
            "kept-lookalike-url",
            "byok-manual",
            "https://gateway.test/plugin://dev.example/codex",
        );
        for record in [
            &manual,
            &model_prefix,
            &provider_typed,
            &provider_url,
            &request_typed,
            &request_url,
            &lookalike_model,
            &lookalike_url,
        ] {
            store.start_llm_call(record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE llm_calls SET provider_type = 'plugin' WHERE call_id = 'provider-typed'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query("UPDATE llm_calls SET request_type = 'plugin' WHERE call_id = 'request-typed'")
            .execute(store.pool())
            .await
            .unwrap();
        for (provider_url, model_id, source) in [
            ("plugin://dev.example/codex", "gpt-user-priced", None),
            (
                "plugin://dev.example/codex",
                "gpt-auto-priced",
                Some("models.dev"),
            ),
            (
                "https://api.example.com/v1/chat/completions",
                "gpt-4o",
                None,
            ),
        ] {
            sqlx::query(
                "INSERT INTO model_prices(
                    provider_url, model_id, input_per_million, output_per_million,
                    currency, updated_at_ms, source)
                 VALUES (?, ?, 1.0, 2.0, 'USD', 0, ?)",
            )
            .bind(provider_url)
            .bind(model_id)
            .bind(source)
            .execute(store.pool())
            .await
            .unwrap();
        }

        let data_dir = database.path().join("managed");
        let plugins = data_dir.join("plugins");
        fs::create_dir_all(plugins.join("installed")).unwrap();
        fs::write(plugins.join("installed/plugin.json"), b"retired").unwrap();
        fs::create_dir_all(data_dir.join("plugins-other")).unwrap();
        fs::write(data_dir.join("plugins-other/marker"), b"kept").unwrap();

        let first = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(
            first,
            CleanupReport {
                settings_removed: 0,
                settings_reset: 2,
                calls_removed: 5,
                prices_removed: 2,
                files_removed: 1,
                external_items_removed: 0,
                failures: 0,
            }
        );
        let commit: Value =
            serde_json::from_str(&setting(&store, "commit_settings").await.unwrap()).unwrap();
        assert_eq!(
            commit,
            json!({
                "mode": "direct",
                "model_id": "",
                "prompt": "keep this prompt",
                "prompt_locale": "en-US",
            })
        );
        let vision: Value =
            serde_json::from_str(&setting(&store, "vision").await.unwrap()).unwrap();
        assert_eq!(vision, json!({"mode": "cursor"}));
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );

        let kept = ["kept-lookalike-model", "kept-lookalike-url", "manual-call"];
        assert_eq!(calls_after(&store).await, kept);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, kept, "unexpected {table} rows");
        }
        let prices: Vec<(String, String)> =
            sqlx::query_as("SELECT provider_url, model_id FROM model_prices ORDER BY provider_url")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(
            prices,
            [(
                "https://api.example.com/v1/chat/completions".to_owned(),
                "gpt-4o".to_owned(),
            )]
        );
        assert!(!plugins.exists());
        assert_eq!(
            fs::read(data_dir.join("plugins-other/marker")).unwrap(),
            b"kept"
        );

        let second = store.cleanup_retired_state(&data_dir, |_| (0, 0)).await;
        assert_eq!(second, CleanupReport::default());
        assert_eq!(calls_after(&store).await, kept);
        let prices_after: Vec<(String, String)> =
            sqlx::query_as("SELECT provider_url, model_id FROM model_prices ORDER BY provider_url")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(prices_after, prices);
        let commit_after: Value =
            serde_json::from_str(&setting(&store, "commit_settings").await.unwrap()).unwrap();
        assert_eq!(commit_after, commit);
        let vision_after: Value =
            serde_json::from_str(&setting(&store, "vision").await.unwrap()).unwrap();
        assert_eq!(vision_after, vision);
        assert_eq!(
            setting(&store, "llm_detailed_logging").await.as_deref(),
            Some("true")
        );
        assert!(!plugins.exists());
        assert_eq!(
            fs::read(data_dir.join("plugins-other/marker")).unwrap(),
            b"kept"
        );
    }

    #[tokio::test]
    async fn orphan_plugin_price_rows_are_removed_and_counted_as_a_change() {
        let (_database, store) = crate::store::testing::temp_store().await;
        for (provider_url, model_id, source) in [
            ("plugin://dev.example/codex", "gpt-user-priced", None),
            (
                "plugin://dev.example/codex",
                "gpt-auto-priced",
                Some("models.dev"),
            ),
            (
                "https://api.example.com/v1/chat/completions",
                "gpt-4o",
                None,
            ),
        ] {
            sqlx::query(
                "INSERT INTO model_prices(
                    provider_url, model_id, input_per_million, output_per_million,
                    currency, updated_at_ms, source)
                 VALUES (?, ?, 1.0, 2.0, 'USD', 0, ?)",
            )
            .bind(provider_url)
            .bind(model_id)
            .bind(source)
            .execute(store.pool())
            .await
            .unwrap();
        }

        let data_dir = tempfile::tempdir().unwrap();
        let report = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            report,
            CleanupReport {
                prices_removed: 2,
                ..Default::default()
            }
        );
        assert!(report.changed());
        assert!(calls_after(&store).await.is_empty());
        let prices: Vec<(String, String)> =
            sqlx::query_as("SELECT provider_url, model_id FROM model_prices ORDER BY provider_url")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(
            prices,
            [(
                "https://api.example.com/v1/chat/completions".to_owned(),
                "gpt-4o".to_owned(),
            )]
        );

        let retry = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(retry, CleanupReport::default());
        assert!(!retry.changed());
    }

    #[tokio::test]
    async fn failed_plugin_call_cleanup_rolls_back_bodies_and_prices_until_retry() {
        let (_database, store) = crate::store::testing::temp_store().await;
        for record in [
            call(
                "manual-call",
                "byok-manual",
                "https://api.example.com/v1/chat/completions",
            ),
            call(
                "plugin-call",
                "plugin:dev.example/codex/gpt-test",
                "plugin://dev.example/codex",
            ),
        ] {
            store.start_llm_call(&record).await.unwrap();
            store
                .record_llm_request(
                    &record.call_id,
                    &json!({"authorization": "secret"}),
                    &json!({"messages": ["secret"]}),
                    true,
                )
                .await
                .unwrap();
            store
                .record_llm_chunk(&record.call_id, 0, 1, b"chunk", true)
                .await
                .unwrap();
        }
        for (provider_url, model_id) in [
            ("https://api.example.com/v1/chat/completions", "gpt-4o"),
            ("plugin://dev.example/codex", "gpt-test"),
        ] {
            sqlx::query(
                "INSERT INTO model_prices(
                    provider_url, model_id, input_per_million, output_per_million,
                    currency, updated_at_ms)
                 VALUES (?, ?, 1.0, 2.0, 'USD', 0)",
            )
            .bind(provider_url)
            .bind(model_id)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "CREATE TRIGGER fail_plugin_call_cleanup
             BEFORE DELETE ON llm_calls
             WHEN old.model_hash LIKE 'plugin:%'
             BEGIN SELECT RAISE(ABORT, 'injected plugin call cleanup failure'); END",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let first = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            first,
            CleanupReport {
                failures: 1,
                ..Default::default()
            }
        );
        let both = ["manual-call", "plugin-call"];
        assert_eq!(calls_after(&store).await, both);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, both, "{table} must roll back with the failed cleanup");
        }
        assert_eq!(
            price_rows(&store).await,
            [
                (
                    "https://api.example.com/v1/chat/completions".to_owned(),
                    "gpt-4o".to_owned(),
                ),
                (
                    "plugin://dev.example/codex".to_owned(),
                    "gpt-test".to_owned()
                ),
            ]
        );

        sqlx::query("DROP TRIGGER fail_plugin_call_cleanup")
            .execute(store.pool())
            .await
            .unwrap();
        let second = store
            .cleanup_retired_state(data_dir.path(), |_| (0, 0))
            .await;
        assert_eq!(
            second,
            CleanupReport {
                calls_removed: 1,
                prices_removed: 1,
                ..Default::default()
            }
        );
        assert_eq!(calls_after(&store).await, ["manual-call"]);
        for table in ["llm_call_requests", "llm_call_response_chunks"] {
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT DISTINCT call_id FROM {table} ORDER BY call_id"
            ))
            .fetch_all(store.pool())
            .await
            .unwrap();
            assert_eq!(ids, ["manual-call"]);
        }
        assert_eq!(
            price_rows(&store).await,
            [(
                "https://api.example.com/v1/chat/completions".to_owned(),
                "gpt-4o".to_owned(),
            )]
        );
    }

    #[test]
    fn failed_plugin_directory_cleanup_does_not_block_other_directories_and_retries() {
        let data_dir = tempfile::tempdir().unwrap();
        seed_data_dir(data_dir.path());
        let failed = data_dir.path().join("plugins");
        let (removed, failures) = cleanup_retired_files_with(data_dir.path(), |path| {
            if path == failed.as_path() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "injected failure",
                ));
            }
            fs::remove_dir_all(path)
        });
        assert_eq!(removed, RETIRED_DATA_DIRS.len() - 1);
        assert_eq!(failures, 1);
        assert!(failed.join("marker").is_file());
        assert!(data_dir.path().join("cache/web/entry").is_file());

        let (removed, failures) =
            cleanup_retired_files_with(data_dir.path(), |path| fs::remove_dir_all(path));
        assert_eq!((removed, failures), (1, 0));
        assert!(!failed.exists());
        assert!(data_dir.path().join("cache/web/entry").is_file());
    }
}
