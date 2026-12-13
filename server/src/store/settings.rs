//! Persists application settings.
use serde::{Deserialize, Deserializer, Serialize};

use crate::Result;

use super::{now_ms, Store};

const PORT_SETTINGS_KEY: &str = "network_ports";
const PROXY_SETTINGS_KEY: &str = "outbound_proxy";
const TAB_SETTINGS_KEY: &str = "cursor_tab";
const DESKTOP_SETTINGS_KEY: &str = "desktop_lifecycle";
const COMMIT_SETTINGS_KEY: &str = "commit_settings";
const CURSOR_TAKEOVER_ENABLED_KEY: &str = "cursor_takeover_enabled";
const AGENT_HOST_GUARD_ENABLED_KEY: &str = "agent_host_guard_enabled";
const EXTERNAL_API_SETTINGS_KEY: &str = "external_api";
const RELAY_SETTINGS_KEY: &str = "remote_relay";
const REMOTE_ENABLED_KEY: &str = "remote_enabled";
const REMOTE_IDENTITY_KEY: &str = "remote_identity";
const REMOTE_DEVICES_KEY: &str = "remote_devices";
const SEMANTIC_SEARCH_ENABLED_KEY: &str = "semantic_search_enabled";
const CACHE_WARMUP_ENABLED_KEY: &str = "cache_warmup_enabled";
const MINIMAL_MODE_KEY: &str = "minimal_mode";
const RETENTION_SETTINGS_KEY: &str = "retention";
const LOCAL_RUN_SETTINGS_KEY: &str = "local_run";

/// Embedded default system prompts for commit message generation.
pub const DEFAULT_COMMIT_PROMPT_ZH_CN: &str = include_str!("../../prompt/cursor/commit/zh-CN.md");
pub const DEFAULT_COMMIT_PROMPT_EN_US: &str = include_str!("../../prompt/cursor/commit/en-US.md");

pub const PUBLIC_SERVICE_URL: &str = "https://tab.leokun.cn";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct PortSettings {
    pub proxy_port: u16,
    pub service_port: u16,
    #[serde(default)]
    pub inference_port: u16,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ExternalApiSettings {
    pub enabled: bool,
    pub api_key: String,
}

/// An open iroh relay anyone may use; it forwards encrypted traffic it cannot read.
pub const PUBLIC_RELAY_URL: &str = "https://relay-hk1.baocode.dev";

/// The server that connects phones which cannot reach this computer; none when empty.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RelaySettings {
    pub address: String,
    pub token: String,
}

/// A phone on mobile data reaches a computer that never set a relay up.
impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            address: PUBLIC_RELAY_URL.into(),
            token: String::new(),
        }
    }
}

/// What makes this computer the one its phones paired with.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct RemoteIdentity {
    pub key: [u8; 32],
    pub port: u16,
}

/// A phone that paired; its token itself is kept only there.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct RemoteDevice {
    pub id: String,
    pub name: String,
    pub paired_at_ms: i64,
    pub token_hash: [u8; 32],
    /// The install id the phone reports at pairing, by which a re-pairing
    /// finds this entry instead of adding the same phone again; absent in
    /// what was kept before there was one.
    #[serde(default)]
    pub device_id: Option<String>,
}

impl RelaySettings {
    pub fn trimmed(self) -> Self {
        Self {
            address: self.address.trim().to_owned(),
            token: self.token.trim().to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    Default,
    Custom,
}

impl ProxyMode {
    pub fn is_custom(self) -> bool {
        self == Self::Custom
    }
}

/// How long model call records are kept. Requests, responses and trace
/// artifacts go with their call; conversations are never touched.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionPolicy {
    #[default]
    #[serde(rename = "90_days")]
    Days90,
    #[serde(rename = "180_days")]
    Days180,
    /// Keep forever; `custom_days` is ignored.
    Unlimited,
    #[serde(rename = "custom")]
    Custom,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RetentionSettings {
    #[serde(default)]
    pub policy: RetentionPolicy,
    /// Days kept under `Custom`; always present so switching back restores it.
    #[serde(default = "default_custom_days")]
    pub custom_days: u32,
}

pub const MIN_CUSTOM_DAYS: u32 = 1;
pub const MAX_CUSTOM_DAYS: u32 = 3650;

fn default_custom_days() -> u32 {
    90
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            policy: RetentionPolicy::default(),
            custom_days: default_custom_days(),
        }
    }
}

impl RetentionSettings {
    /// Validates and normalizes a user input.
    pub fn checked(mut self) -> crate::Result<Self> {
        if self.policy == RetentionPolicy::Custom
            && !(MIN_CUSTOM_DAYS..=MAX_CUSTOM_DAYS).contains(&self.custom_days)
        {
            return Err(crate::Error::Config(format!(
                "custom retention must be {MIN_CUSTOM_DAYS}-{MAX_CUSTOM_DAYS} days"
            )));
        }
        self.custom_days = self.custom_days.clamp(MIN_CUSTOM_DAYS, MAX_CUSTOM_DAYS);
        Ok(self)
    }

    /// The cutoff before which call records are deleted, or None to keep all.
    pub fn cutoff_ms(self, now: i64) -> Option<i64> {
        let days = match self.policy {
            RetentionPolicy::Days90 => 90,
            RetentionPolicy::Days180 => 180,
            RetentionPolicy::Unlimited => return None,
            RetentionPolicy::Custom => i64::from(self.custom_days),
        };
        Some(now - days * 24 * 60 * 60 * 1000)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TabMode {
    Direct,
    #[default]
    Public,
    Custom,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct TabSettings {
    pub mode: TabMode,
    pub address: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct LocalRunSettings {
    /// SSH host aliases whose conversations may invoke `local_run` directly
    /// without per-conversation approval.
    #[serde(default)]
    pub auto_allow_ssh_hosts: Vec<String>,
}

impl LocalRunSettings {
    pub fn normalized(self) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        let mut hosts = Vec::new();
        for host in self.auto_allow_ssh_hosts {
            let trimmed = host.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_ascii_lowercase()) {
                hosts.push(trimmed.to_owned());
            }
        }
        hosts.sort();
        Self {
            auto_allow_ssh_hosts: hosts,
        }
    }

    pub fn allows_ssh_host(&self, host: &str) -> bool {
        let host = host.trim();
        !host.is_empty()
            && self
                .auto_allow_ssh_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct DesktopSettings {
    #[serde(default)]
    pub silent_start: bool,
    #[serde(default = "default_true")]
    pub show_dock_icon: bool,
    /// The interface language the desktop app last reported, e.g. zh-CN;
    /// empty until the app reports one.
    #[serde(default)]
    pub language: String,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            silent_start: false,
            show_dock_icon: true,
            language: String::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

impl TabSettings {
    pub fn service_url(&self) -> Option<&str> {
        match self.mode {
            TabMode::Direct => None,
            TabMode::Public => Some(PUBLIC_SERVICE_URL),
            TabMode::Custom => Some(&self.address),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum CommitPromptLocale {
    #[default]
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}

impl CommitPromptLocale {
    pub fn from_interface_language(value: &str) -> Self {
        if value.eq_ignore_ascii_case("zh-CN") {
            Self::ZhCn
        } else {
            Self::EnUs
        }
    }

    pub fn default_prompt(self) -> &'static str {
        match self {
            Self::ZhCn => DEFAULT_COMMIT_PROMPT_ZH_CN.trim(),
            Self::EnUs => DEFAULT_COMMIT_PROMPT_EN_US.trim(),
        }
    }
}

impl<'de> Deserialize<'de> for CommitPromptLocale {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_interface_language(&value))
    }
}

/// How a commit message request is answered: the Cursor backend, the shared
/// public service, or a configured model.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitMode {
    /// Forward the RPC to the Cursor backend unchanged.
    #[default]
    Direct,
    /// Forward the RPC to the shared public service.
    Public,
    /// Generate locally through the configured model.
    Model,
}

/// User preferences for Git commit message generation.
///
/// `direct` and `public` forward the original Cursor RPC unchanged and keep
/// `model_id` empty. `model` carries the stable identifier of a configured
/// built-in or plugin model, and the request is generated locally through it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(from = "CommitSettingsRow")]
pub struct CommitSettings {
    pub mode: CommitMode,
    pub model_id: String,
    pub prompt: String,
    pub prompt_locale: CommitPromptLocale,
}

/// A stored row; rows written before `mode` existed infer it from `model_id`.
#[derive(Deserialize)]
struct CommitSettingsRow {
    #[serde(default)]
    mode: Option<CommitMode>,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    prompt_locale: CommitPromptLocale,
}

impl From<CommitSettingsRow> for CommitSettings {
    fn from(row: CommitSettingsRow) -> Self {
        let mode = row.mode.unwrap_or_else(|| {
            if row.model_id.trim().is_empty() {
                CommitMode::Direct
            } else {
                CommitMode::Model
            }
        });
        Self {
            mode,
            model_id: row.model_id,
            prompt: row.prompt,
            prompt_locale: row.prompt_locale,
        }
    }
}

impl CommitSettings {
    pub fn effective_prompt(&self) -> &str {
        let trimmed = self.prompt.trim();
        if trimmed.is_empty() {
            self.prompt_locale.default_prompt()
        } else {
            trimmed
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ProxySettingsInput {
    pub mode: ProxyMode,
    pub address: String,
    pub auth_enabled: bool,
    pub username: String,
    pub password: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProxySettings {
    pub mode: ProxyMode,
    pub address: String,
    pub auth_enabled: bool,
    pub username: String,
    pub has_password: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct ProxySettingsSecret {
    pub mode: ProxyMode,
    pub address: String,
    pub auth_enabled: bool,
    pub username: String,
    pub password: String,
}

impl From<ProxySettingsSecret> for ProxySettings {
    fn from(value: ProxySettingsSecret) -> Self {
        Self {
            mode: value.mode,
            address: value.address,
            auth_enabled: value.auth_enabled,
            username: value.username,
            has_password: !value.password.is_empty(),
        }
    }
}

/// Reads the persisted outbound proxy row, falling back to "no proxy" when it
/// no longer parses.
///
/// `mode` is a closed enum whose stored wire value has already changed once, so
/// a row written by an older build can be unreadable by this one. Propagating
/// that error would be unrecoverable rather than merely noisy: every outbound
/// client is built from this value, and `set_proxy_settings` reads the row
/// before it writes, so the settings page could neither load nor replace the
/// row that broke it.
fn read_proxy_settings(value: &str) -> ProxySettingsSecret {
    serde_json::from_str(value).unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring unreadable outbound proxy settings");
        ProxySettingsSecret::default()
    })
}

impl Store {
    pub async fn external_api_settings(&self) -> Result<ExternalApiSettings> {
        Ok(self
            .setting(EXTERNAL_API_SETTINGS_KEY)
            .await?
            .unwrap_or_default())
    }

    pub async fn set_external_api_settings(
        &self,
        mut settings: ExternalApiSettings,
    ) -> Result<ExternalApiSettings> {
        settings.api_key = settings.api_key.trim().to_owned();
        if settings.enabled && settings.api_key.is_empty() {
            return Err(crate::Error::Config(
                "external API key is required when enabled".into(),
            ));
        }
        self.set_setting(EXTERNAL_API_SETTINGS_KEY, &settings)
            .await?;
        Ok(settings)
    }

    pub async fn relay_settings(&self) -> Result<RelaySettings> {
        Ok(self.setting(RELAY_SETTINGS_KEY).await?.unwrap_or_default())
    }

    pub async fn set_relay_settings(&self, settings: &RelaySettings) -> Result<()> {
        self.set_setting(RELAY_SETTINGS_KEY, settings).await
    }

    /// Whether phones were let in when the app last ran.
    pub(crate) async fn remote_enabled(&self) -> Result<bool> {
        Ok(self.setting(REMOTE_ENABLED_KEY).await?.unwrap_or(false))
    }

    pub(crate) async fn set_remote_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(REMOTE_ENABLED_KEY, &enabled).await
    }

    pub(crate) async fn remote_identity(&self) -> Result<Option<RemoteIdentity>> {
        self.setting(REMOTE_IDENTITY_KEY).await
    }

    pub(crate) async fn set_remote_identity(&self, identity: &RemoteIdentity) -> Result<()> {
        self.set_setting(REMOTE_IDENTITY_KEY, identity).await
    }

    pub(crate) async fn remote_devices(&self) -> Result<Vec<RemoteDevice>> {
        Ok(self.setting(REMOTE_DEVICES_KEY).await?.unwrap_or_default())
    }

    pub(crate) async fn set_remote_devices(&self, devices: &[RemoteDevice]) -> Result<()> {
        self.set_setting(REMOTE_DEVICES_KEY, devices).await
    }

    async fn raw_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    async fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        Ok(self
            .raw_setting(key)
            .await?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?)
    }

    async fn set_setting<T: Serialize + ?Sized>(&self, key: &str, value: &T) -> Result<()> {
        let value_json = serde_json::to_string(value)?;
        let _write = self.writes.lock().await;
        sqlx::query("INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms")
            .bind(key)
            .bind(value_json)
            .bind(now_ms())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn retention_settings(&self) -> Result<RetentionSettings> {
        Ok(self
            .setting(RETENTION_SETTINGS_KEY)
            .await?
            .unwrap_or_default())
    }

    pub async fn set_retention_settings(
        &self,
        settings: RetentionSettings,
    ) -> Result<RetentionSettings> {
        let settings = settings.checked()?;
        self.set_setting(RETENTION_SETTINGS_KEY, &settings).await?;
        Ok(settings)
    }

    /// SemanticSearch is on unless the user turned it off.
    pub async fn semantic_search_enabled(&self) -> Result<bool> {
        Ok(self
            .setting(SEMANTIC_SEARCH_ENABLED_KEY)
            .await?
            .unwrap_or(true))
    }

    pub async fn set_semantic_search_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(SEMANTIC_SEARCH_ENABLED_KEY, &enabled)
            .await
    }

    pub async fn minimal_mode_enabled(&self) -> Result<bool> {
        Ok(self.setting(MINIMAL_MODE_KEY).await?.unwrap_or(false))
    }

    pub async fn set_minimal_mode_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(MINIMAL_MODE_KEY, &enabled).await
    }

    pub async fn cache_warmup_enabled(&self) -> Result<bool> {
        Ok(self
            .setting(CACHE_WARMUP_ENABLED_KEY)
            .await?
            .unwrap_or(false))
    }

    pub async fn set_cache_warmup_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(CACHE_WARMUP_ENABLED_KEY, &enabled).await
    }

    pub(crate) async fn cursor_takeover_enabled(&self) -> Result<bool> {
        Ok(self
            .setting(CURSOR_TAKEOVER_ENABLED_KEY)
            .await?
            .unwrap_or(true))
    }

    pub(crate) async fn set_cursor_takeover_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(CURSOR_TAKEOVER_ENABLED_KEY, &enabled)
            .await
    }

    pub(crate) async fn agent_host_guard_enabled(&self) -> Result<bool> {
        Ok(self
            .setting(AGENT_HOST_GUARD_ENABLED_KEY)
            .await?
            .unwrap_or(false))
    }

    pub(crate) async fn set_agent_host_guard_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting(AGENT_HOST_GUARD_ENABLED_KEY, &enabled)
            .await
    }

    pub(crate) async fn proxy_settings_secret(&self) -> Result<ProxySettingsSecret> {
        Ok(self
            .raw_setting(PROXY_SETTINGS_KEY)
            .await?
            .as_deref()
            .map_or_else(ProxySettingsSecret::default, read_proxy_settings))
    }

    pub async fn proxy_settings(&self) -> Result<ProxySettings> {
        Ok(self.proxy_settings_secret().await?.into())
    }

    pub async fn set_proxy_settings(&self, input: ProxySettingsInput) -> Result<ProxySettings> {
        let existing = self.proxy_settings_secret().await?;
        let address = input.address.trim().to_owned();
        if input.mode.is_custom() {
            let parsed = url::Url::parse(&address)
                .map_err(|error| crate::Error::Config(format!("invalid proxy address: {error}")))?;
            if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
                return Err(crate::Error::Config(
                    "proxy address must use http, https, socks5, or socks5h".into(),
                ));
            }
            reqwest::Proxy::all(&address)?;
        }
        let password = if input.auth_enabled {
            input
                .password
                .filter(|password| !password.is_empty())
                .unwrap_or(existing.password)
        } else {
            String::new()
        };
        let settings = ProxySettingsSecret {
            mode: input.mode,
            address,
            auth_enabled: input.auth_enabled,
            username: input.username.trim().to_owned(),
            password,
        };
        self.set_setting(PROXY_SETTINGS_KEY, &settings).await?;
        Ok(settings.into())
    }

    pub async fn tab_settings(&self) -> Result<TabSettings> {
        Ok(self.setting(TAB_SETTINGS_KEY).await?.unwrap_or_default())
    }

    pub async fn set_tab_settings(&self, mut settings: TabSettings) -> Result<TabSettings> {
        settings.address = settings.address.trim().trim_end_matches('/').to_owned();
        if settings.mode == TabMode::Custom {
            let parsed = url::Url::parse(&settings.address).map_err(|error| {
                crate::Error::Config(format!("invalid TAB service address: {error}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(crate::Error::Config(
                    "TAB service address must use http or https".into(),
                ));
            }
            if parsed.host_str().is_none()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                return Err(crate::Error::Config(
                    "TAB service address must be a base URL without a query or fragment".into(),
                ));
            }
        }
        self.set_setting(TAB_SETTINGS_KEY, &settings).await?;
        Ok(settings)
    }

    pub async fn port_settings(&self) -> Result<PortSettings> {
        Ok(self.setting(PORT_SETTINGS_KEY).await?.unwrap_or_default())
    }

    pub async fn set_port_settings(&self, settings: PortSettings) -> Result<()> {
        self.set_setting(PORT_SETTINGS_KEY, &settings).await
    }

    pub async fn set_proxy_port(&self, port: u16) -> Result<()> {
        let mut settings = self.port_settings().await?;
        settings.proxy_port = port;
        self.set_port_settings(settings).await
    }

    pub async fn local_run_settings(&self) -> Result<LocalRunSettings> {
        Ok(self
            .raw_setting(LOCAL_RUN_SETTINGS_KEY)
            .await?
            .and_then(|value| serde_json::from_str::<LocalRunSettings>(&value).ok())
            .map(LocalRunSettings::normalized)
            .unwrap_or_default())
    }

    pub async fn set_local_run_settings(
        &self,
        settings: LocalRunSettings,
    ) -> Result<LocalRunSettings> {
        let settings = settings.normalized();
        self.set_setting(LOCAL_RUN_SETTINGS_KEY, &settings).await?;
        Ok(settings)
    }

    pub async fn desktop_settings(&self) -> Result<DesktopSettings> {
        Ok(self
            .setting(DESKTOP_SETTINGS_KEY)
            .await?
            .unwrap_or_default())
    }

    pub async fn set_desktop_settings(&self, settings: DesktopSettings) -> Result<()> {
        self.set_setting(DESKTOP_SETTINGS_KEY, &settings).await
    }

    /// Records the language the desktop interface is in, merging it into the
    /// saved desktop settings so a partial write cannot drop the others.
    pub async fn set_desktop_language(&self, language: &str) -> Result<DesktopSettings> {
        let mut settings = self.desktop_settings().await?;
        settings.language = language.into();
        self.set_desktop_settings(settings.clone()).await?;
        Ok(settings)
    }

    pub async fn commit_settings(&self) -> Result<CommitSettings> {
        Ok(self.setting(COMMIT_SETTINGS_KEY).await?.unwrap_or_default())
    }

    pub async fn set_commit_settings(&self, settings: CommitSettings) -> Result<CommitSettings> {
        let model_id = settings.model_id.trim().to_owned();
        let settings = CommitSettings {
            mode: settings.mode,
            model_id: match settings.mode {
                CommitMode::Model if model_id.is_empty() => {
                    return Err(crate::Error::Config(
                        "commit model is not configured; select a model in the commit settings"
                            .into(),
                    ));
                }
                CommitMode::Model => model_id,
                CommitMode::Direct | CommitMode::Public => String::new(),
            },
            prompt: settings.prompt.trim().to_owned(),
            prompt_locale: settings.prompt_locale,
        };
        self.set_setting(COMMIT_SETTINGS_KEY, &settings).await?;
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        read_proxy_settings, CommitMode, CommitPromptLocale, CommitSettings, ExternalApiSettings,
        LocalRunSettings, ProxyMode, ProxySettingsInput, ProxySettingsSecret, Store,
        DEFAULT_COMMIT_PROMPT_EN_US, DEFAULT_COMMIT_PROMPT_ZH_CN, PROXY_SETTINGS_KEY,
    };

    /// The `outbound_proxy` row exactly as builds before the `system` -> `default`
    /// rename wrote it.
    const LEGACY_PROXY_ROW: &str =
        r#"{"mode":"system","address":"","auth_enabled":false,"username":"","password":""}"#;

    #[test]
    fn commit_prompt_locale_maps_unknown_interface_languages_to_english() {
        assert_eq!(
            serde_json::from_str::<CommitPromptLocale>(r#""zh-CN""#).unwrap(),
            CommitPromptLocale::ZhCn
        );
        assert_eq!(
            serde_json::from_str::<CommitPromptLocale>(r#""en-US""#).unwrap(),
            CommitPromptLocale::EnUs
        );
        assert_eq!(
            serde_json::from_str::<CommitPromptLocale>(r#""pt-BR""#).unwrap(),
            CommitPromptLocale::EnUs
        );
        assert_eq!(
            serde_json::to_string(&CommitPromptLocale::EnUs).unwrap(),
            r#""en-US""#
        );
    }

    #[test]
    fn default_commit_prompt_follows_its_saved_locale() {
        for (prompt_locale, expected) in [
            (CommitPromptLocale::ZhCn, DEFAULT_COMMIT_PROMPT_ZH_CN),
            (CommitPromptLocale::EnUs, DEFAULT_COMMIT_PROMPT_EN_US),
        ] {
            let settings = CommitSettings {
                prompt_locale,
                ..CommitSettings::default()
            };
            assert_eq!(settings.effective_prompt(), expected.trim());
        }
    }

    #[test]
    fn custom_commit_prompt_does_not_change_with_locale() {
        for prompt_locale in [CommitPromptLocale::ZhCn, CommitPromptLocale::EnUs] {
            let settings = CommitSettings {
                prompt: "custom prompt".into(),
                prompt_locale,
                ..CommitSettings::default()
            };
            assert_eq!(settings.effective_prompt(), "custom prompt");
        }
    }

    #[test]
    fn stored_commit_settings_without_a_mode_infer_it_from_the_model() {
        let direct: CommitSettings =
            serde_json::from_str(r#"{"model_id":"","prompt":"","prompt_locale":"zh-CN"}"#).unwrap();
        assert_eq!(direct.mode, CommitMode::Direct);
        let model: CommitSettings =
            serde_json::from_str(r#"{"model_id":"byok-x","prompt":"","prompt_locale":"zh-CN"}"#)
                .unwrap();
        assert_eq!(model.mode, CommitMode::Model);
        assert_eq!(model.model_id, "byok-x");
        assert_eq!(
            serde_json::to_string(&CommitMode::Public).unwrap(),
            "\"public\""
        );
    }

    #[tokio::test]
    async fn saving_commit_settings_normalizes_the_model_to_the_mode() {
        let (_dir, store) = crate::store::testing::temp_store().await;
        let saved = store
            .set_commit_settings(CommitSettings {
                mode: CommitMode::Public,
                model_id: "byok-ignored".into(),
                prompt: "  prompt  ".into(),
                prompt_locale: CommitPromptLocale::ZhCn,
            })
            .await
            .unwrap();
        assert!(saved.model_id.is_empty());
        assert_eq!(saved.prompt, "prompt");
        assert_eq!(store.commit_settings().await.unwrap(), saved);

        let missing_model = store
            .set_commit_settings(CommitSettings {
                mode: CommitMode::Model,
                ..CommitSettings::default()
            })
            .await;
        assert!(missing_model.is_err());
    }

    #[test]
    fn default_proxy_mode_uses_the_default_wire_value() {
        assert_eq!(ProxyMode::default(), ProxyMode::Default);
        assert_eq!(
            serde_json::to_string(&ProxyMode::default()).unwrap(),
            "\"default\""
        );
        assert_eq!(
            serde_json::from_str::<ProxyMode>("\"default\"").unwrap(),
            ProxyMode::Default
        );
        assert!(serde_json::from_str::<ProxyMode>("\"system\"").is_err());
    }

    #[test]
    fn an_unreadable_proxy_row_reads_as_no_proxy() {
        assert!(serde_json::from_str::<ProxySettingsSecret>(LEGACY_PROXY_ROW).is_err());

        let settings = read_proxy_settings(LEGACY_PROXY_ROW);
        assert_eq!(settings.mode, ProxyMode::Default);
        assert!(settings.address.is_empty());
        assert!(!settings.auth_enabled);
    }

    #[tokio::test]
    async fn malformed_local_command_policy_grants_no_hosts_but_strict_settings_report_invalid_json(
    ) {
        let (_dir, store) = crate::store::testing::temp_store().await;
        for key in [
            super::LOCAL_RUN_SETTINGS_KEY,
            super::EXTERNAL_API_SETTINGS_KEY,
        ] {
            sqlx::query("INSERT OR REPLACE INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, 'false', 0)")
                .bind(key).execute(store.pool()).await.unwrap();
        }
        assert!(store
            .local_run_settings()
            .await
            .unwrap()
            .auto_allow_ssh_hosts
            .is_empty());
        assert!(matches!(
            store.external_api_settings().await,
            Err(crate::Error::Json(_))
        ));
    }

    #[tokio::test]
    async fn a_proxy_row_from_an_older_build_stays_replaceable() {
        let (_directory, store) = crate::store::testing::temp_store().await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, 0)",
        )
        .bind(PROXY_SETTINGS_KEY)
        .bind(LEGACY_PROXY_ROW)
        .execute(store.pool())
        .await
        .unwrap();

        // Reading must not fail: every outbound client is built from this value.
        assert_eq!(
            store.proxy_settings().await.unwrap().mode,
            ProxyMode::Default
        );

        // And the settings page must be able to overwrite the row that broke it.
        let saved = store
            .set_proxy_settings(ProxySettingsInput {
                mode: ProxyMode::Custom,
                address: "http://127.0.0.1:7890".into(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        assert_eq!(saved.mode, ProxyMode::Custom);
        assert_eq!(saved.address, "http://127.0.0.1:7890");
    }

    #[tokio::test]
    async fn startup_enables_takeover_by_default_and_remembers_opt_out() {
        let (directory, store) = crate::store::testing::temp_store().await;
        let url = format!("sqlite://{}", directory.path().join("test.db").display());
        assert!(store.cursor_takeover_enabled().await.unwrap());
        store.set_cursor_takeover_enabled(false).await.unwrap();
        assert!(!Store::connect(&url)
            .await
            .unwrap()
            .cursor_takeover_enabled()
            .await
            .unwrap());
        store.set_cursor_takeover_enabled(true).await.unwrap();
        assert!(store.cursor_takeover_enabled().await.unwrap());
    }

    #[tokio::test]
    async fn the_daemon_guard_is_disabled_by_default_and_remembers_opt_in() {
        let (directory, store) = crate::store::testing::temp_store().await;
        let url = format!("sqlite://{}", directory.path().join("test.db").display());
        assert!(!store.agent_host_guard_enabled().await.unwrap());
        store.set_agent_host_guard_enabled(true).await.unwrap();
        assert!(Store::connect(&url)
            .await
            .unwrap()
            .agent_host_guard_enabled()
            .await
            .unwrap());
        store.set_agent_host_guard_enabled(false).await.unwrap();
        assert!(!store.agent_host_guard_enabled().await.unwrap());
    }

    #[tokio::test]
    async fn external_api_requires_a_key_and_persists_its_switch() {
        let (directory, store) = crate::store::testing::temp_store().await;
        let url = format!("sqlite://{}", directory.path().join("test.db").display());

        assert_eq!(
            store.external_api_settings().await.unwrap(),
            ExternalApiSettings::default()
        );
        assert!(store
            .set_external_api_settings(ExternalApiSettings {
                enabled: true,
                api_key: String::new(),
            })
            .await
            .is_err());
        let settings = ExternalApiSettings {
            enabled: true,
            api_key: "local-test-key".into(),
        };
        assert_eq!(
            store
                .set_external_api_settings(settings.clone())
                .await
                .unwrap(),
            settings
        );
        assert_eq!(
            Store::connect(&url)
                .await
                .unwrap()
                .external_api_settings()
                .await
                .unwrap(),
            settings
        );
    }

    #[tokio::test]
    async fn local_run_settings_normalizes_and_persists_auto_allowed_ssh_hosts() {
        let (directory, store) = crate::store::testing::temp_store().await;
        let url = format!("sqlite://{}", directory.path().join("test.db").display());

        assert_eq!(
            store.local_run_settings().await.unwrap(),
            LocalRunSettings::default()
        );
        let saved = store
            .set_local_run_settings(LocalRunSettings {
                auto_allow_ssh_hosts: vec![
                    " linux-server ".into(),
                    "".into(),
                    "jd-server".into(),
                    "LINUX-SERVER".into(),
                ],
            })
            .await
            .unwrap();
        assert_eq!(
            saved.auto_allow_ssh_hosts,
            vec!["jd-server", "linux-server"]
        );
        assert!(saved.allows_ssh_host("linux-server"));
        assert!(saved.allows_ssh_host("Linux-Server"));
        assert!(!saved.allows_ssh_host("other-host"));
        assert_eq!(
            Store::connect(&url)
                .await
                .unwrap()
                .local_run_settings()
                .await
                .unwrap(),
            saved
        );
    }
}
