//! Implements settings management endpoints.
use crate::Result;
use axum::{
    extract::State,
    http::{header, HeaderMap},
    Extension, Json,
};
use serde::{Deserialize, Serialize};

use crate::store::{
    CommitMode, CommitPromptLocale, CommitSettings, DesktopSettings, ExternalApiSettings,
    LocalRunSettings, PortSettings, ProxySettings, ProxySettingsInput, StatisticsStorage,
    StatisticsStorageScope, TabSettings,
};

use super::{ControlService, ObservabilitySettings};

macro_rules! json_settings {
    ($($get:ident, $put:ident: $input:ty => $output:ty, $read:ident, $write:ident;)*) => {
        $(pub async fn $get(State(service): State<ControlService>) -> Result<Json<$output>> {
            Ok(Json(service.$read().await?))
        }
        pub async fn $put(State(service): State<ControlService>, Json(value): Json<$input>) -> Result<Json<$output>> {
            Ok(Json(service.$write(value).await?))
        })*
    };
}

json_settings! {
    get, update: ObservabilitySettings => ObservabilitySettings, observability, set_observability;
    get_ports, update_ports: PortSettings => PortSettings, ports, set_ports;
    get_retention, update_retention: crate::store::RetentionSettings => crate::store::RetentionSettings, retention_settings, set_retention_settings;
    get_proxy, update_proxy: ProxySettingsInput => ProxySettings, proxy_settings, set_proxy_settings;
    get_tab, update_tab: TabSettings => TabSettings, tab_settings, set_tab_settings;
}

#[derive(Serialize)]
pub struct ExternalApiView {
    #[serde(flatten)]
    settings: ExternalApiSettings,
    base_url: Option<String>,
}

pub async fn get_external_api(
    State(service): State<ControlService>,
    address: Option<Extension<super::InferenceAddress>>,
) -> Result<Json<ExternalApiView>> {
    Ok(Json(ExternalApiView {
        settings: service.external_api_settings().await?,
        base_url: address.map(|Extension(address)| address.local_client_url()),
    }))
}

pub async fn update_external_api(
    State(service): State<ControlService>,
    address: Option<Extension<super::InferenceAddress>>,
    Json(settings): Json<ExternalApiSettings>,
) -> Result<Json<ExternalApiView>> {
    Ok(Json(ExternalApiView {
        settings: service.set_external_api_settings(settings).await?,
        base_url: address.map(|Extension(address)| address.local_client_url()),
    }))
}

pub async fn get_storage(State(service): State<ControlService>) -> Result<Json<StatisticsStorage>> {
    Ok(Json(service.statistics_storage().await?))
}

pub async fn clear_storage(
    State(service): State<ControlService>,
    input: Option<Json<ClearStorageInput>>,
) -> Result<Json<StatisticsStorage>> {
    let scope = input.map(|Json(input)| input.scope).unwrap_or_default();
    let storage = match scope {
        StatisticsStorageScope::Details => service.clear_statistics_storage().await?,
        StatisticsStorageScope::All => service.clear_all_statistics_storage().await?,
    };
    Ok(Json(storage))
}

#[derive(Deserialize)]
pub struct ClearStorageInput {
    #[serde(default)]
    pub scope: StatisticsStorageScope,
}

/// VACUUM rewrites the whole file while holding the write session, so the
/// request can legitimately take long on a large database.
pub async fn compact_storage(
    State(service): State<ControlService>,
) -> Result<Json<crate::store::Compaction>> {
    Ok(Json(service.compact_storage().await?))
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct SemanticSearchSettings {
    pub enabled: bool,
}

macro_rules! switch_routes {
    ($get:ident, $put:ident: $view:ident, $read:ident, $write:ident) => {
        pub async fn $get(State(service): State<ControlService>) -> Result<Json<$view>> {
            Ok(Json($view {
                enabled: service.$read().await?,
            }))
        }
        pub async fn $put(
            State(service): State<ControlService>,
            Json(value): Json<$view>,
        ) -> Result<Json<$view>> {
            service.$write(value.enabled).await?;
            Ok(Json(value))
        }
    };
}

switch_routes!(get_semantic_search, update_semantic_search: SemanticSearchSettings, semantic_search_enabled, set_semantic_search_enabled);

#[derive(Deserialize, Serialize)]
pub struct CacheWarmupSettings {
    pub enabled: bool,
}

switch_routes!(get_cache_warmup, update_cache_warmup: CacheWarmupSettings, cache_warmup_enabled, set_cache_warmup_enabled);

#[derive(Deserialize, Serialize)]
pub struct MinimalModeSettings {
    pub enabled: bool,
}

switch_routes!(get_minimal_mode, update_minimal_mode: MinimalModeSettings, minimal_mode_enabled, set_minimal_mode_enabled);

pub async fn get_vision(
    State(service): State<ControlService>,
) -> Result<Json<crate::store::VisionSettings>> {
    Ok(Json(service.vision_settings().await?))
}
pub async fn update_vision(
    State(service): State<ControlService>,
    Json(settings): Json<crate::store::VisionSettings>,
) -> Result<Json<crate::store::VisionSettings>> {
    service.set_vision_settings(&settings).await?;
    Ok(Json(settings))
}

pub async fn get_desktop(State(service): State<ControlService>) -> Result<Json<DesktopSettings>> {
    Ok(Json(service.desktop_settings().await?))
}

pub async fn update_desktop(
    State(service): State<ControlService>,
    Json(settings): Json<DesktopSettings>,
) -> Result<Json<DesktopSettings>> {
    service.set_desktop_settings(settings).await?;
    get_desktop(State(service)).await
}

#[derive(Deserialize)]
pub struct DesktopLanguage {
    pub language: String,
}

/// The desktop app reports its interface language here, so prompts the server
/// writes into Cursor (the local_run approval) follow it.
pub async fn update_desktop_language(
    State(service): State<ControlService>,
    Json(body): Json<DesktopLanguage>,
) -> Result<Json<DesktopSettings>> {
    Ok(Json(service.set_desktop_language(&body.language).await?))
}

#[derive(Serialize)]
pub struct LocalRunSettingsView {
    pub auto_allow_ssh_hosts: Vec<String>,
    pub known_ssh_hosts: Vec<String>,
}

pub async fn get_local_run(
    State(service): State<ControlService>,
) -> Result<Json<LocalRunSettingsView>> {
    let settings = service.local_run_settings().await?;
    Ok(Json(local_run_view(settings)))
}

pub async fn update_local_run(
    State(service): State<ControlService>,
    Json(settings): Json<LocalRunSettings>,
) -> Result<Json<LocalRunSettingsView>> {
    let saved = service.set_local_run_settings(settings).await?;
    Ok(Json(local_run_view(saved)))
}

fn local_run_view(settings: LocalRunSettings) -> LocalRunSettingsView {
    LocalRunSettingsView {
        known_ssh_hosts: discover_ssh_hosts(&settings.auto_allow_ssh_hosts),
        auto_allow_ssh_hosts: settings.auto_allow_ssh_hosts,
    }
}

fn discover_ssh_hosts(saved: &[String]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut hosts = Vec::new();
    let mut push = |host: &str| {
        let host = host.trim();
        if host.is_empty() {
            return;
        }
        if seen.insert(host.to_ascii_lowercase()) {
            hosts.push(host.to_owned());
        }
    };
    if let Ok(dir) = crate::config::managed_data_dir() {
        if let Ok(text) = std::fs::read_to_string(dir.join("ssh-agent-hosts.json")) {
            if let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(&text) {
                for entry in entries {
                    if let Some(host) = entry.get("host").and_then(serde_json::Value::as_str) {
                        push(host);
                    }
                }
            }
        }
    }
    for host in saved {
        push(host);
    }
    if let Some(home) = dirs::home_dir() {
        if let Ok(text) = std::fs::read_to_string(home.join(".ssh").join("config")) {
            for line in text.lines() {
                let line = line.split('#').next().unwrap_or("").trim();
                let mut parts = line.split_whitespace();
                let Some(keyword) = parts.next() else {
                    continue;
                };
                if !keyword.eq_ignore_ascii_case("host") {
                    continue;
                }
                for alias in parts {
                    if alias.contains('*')
                        || alias.contains('?')
                        || alias.starts_with('!')
                        || alias.ends_with("-byok-tunnel")
                    {
                        continue;
                    }
                    push(alias);
                }
            }
        }
    }
    hosts
}

/// Settings view for commit message generation. `mode` selects the backend:
/// `direct` forwards the original Cursor RPC to the Cursor backend, `public`
/// forwards it to the shared public service, and `model` generates locally
/// through the configured built-in or plugin model in `model_id`. Empty
/// `prompt` means "use the built-in default".
#[derive(Serialize)]
pub struct CommitSettingsView {
    pub mode: CommitMode,
    pub model_id: String,
    pub prompt: String,
    pub prompt_locale: CommitPromptLocale,
    pub default_prompt: &'static str,
}

impl CommitSettingsView {
    fn new(settings: CommitSettings, default_locale: CommitPromptLocale) -> Self {
        Self {
            mode: settings.mode,
            model_id: settings.model_id,
            prompt: settings.prompt,
            prompt_locale: settings.prompt_locale,
            default_prompt: default_locale.default_prompt(),
        }
    }
}

pub async fn get_commit(
    State(service): State<ControlService>,
    headers: HeaderMap,
) -> Result<Json<CommitSettingsView>> {
    let settings = service.commit_settings().await?;
    Ok(Json(CommitSettingsView::new(
        settings,
        requested_commit_locale(&headers),
    )))
}

pub async fn update_commit(
    State(service): State<ControlService>,
    Json(settings): Json<CommitSettings>,
) -> Result<Json<CommitSettingsView>> {
    let saved = service.set_commit_settings(settings).await?;
    let default_locale = saved.prompt_locale;
    Ok(Json(CommitSettingsView::new(saved, default_locale)))
}

fn requested_commit_locale(headers: &HeaderMap) -> CommitPromptLocale {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .map(CommitPromptLocale::from_interface_language)
        .unwrap_or(CommitPromptLocale::EnUs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_default_prompt_locale_comes_from_interface_language() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, "zh-CN".parse().unwrap());
        assert_eq!(requested_commit_locale(&headers), CommitPromptLocale::ZhCn);

        headers.insert(header::ACCEPT_LANGUAGE, "en-US".parse().unwrap());
        assert_eq!(requested_commit_locale(&headers), CommitPromptLocale::EnUs);

        headers.insert(header::ACCEPT_LANGUAGE, "pt-BR".parse().unwrap());
        assert_eq!(requested_commit_locale(&headers), CommitPromptLocale::EnUs);
    }
}
