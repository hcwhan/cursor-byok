//! Shared constants and wire/storage types for the built-in Pi (Google AI Ultra) channel.
use std::collections::{BTreeMap, HashSet};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::model::{GatewayCapabilities, ModelConfig, ModelType};

pub(crate) const PREFIX: &str = "pi-";
pub(crate) const PROVIDER_URL: &str = "pi://google-ai-ultra";
pub(crate) const DEFAULT_GROUP: &str = "Google AI Ultra (Pi)";
pub(crate) const PI_PROVIDER_ID: &str = "google-ai-ultra";
pub(crate) const PI_VERSION: &str = "1.9.0";
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;
pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 65_536;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PiRuntimeState {
    Uninitialized,
    Initializing,
    Ready,
    Failed,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PiRuntimePhase {
    Checking,
    Downloading,
    Verifying,
    Installing,
    Validating,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PiRuntimeStatus {
    pub state: PiRuntimeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<PiRuntimePhase>,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub upgrade_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    pub managed_installed: bool,
    pub downloaded_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PiAuthState {
    NotInstalled,
    LoggedOut,
    LoggingIn,
    Ready,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PiAuthStatus {
    pub state: PiAuthState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PiModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Thinking levels accepted by `pi` (`set_thinking_level` / `--thinking`).
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default = "default_true")]
    pub supports_images: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PiCatalog {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    pub models: Vec<PiModel>,
    #[serde(default)]
    pub disabled: HashSet<String>,
    /// Display overrides by Pi model id, preserved across refreshes.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Provider group display name; defaults to "Google AI Ultra (Pi)".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
}

impl PiCatalog {
    pub(crate) fn group_name(&self) -> &str {
        self.group_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GROUP)
    }

    pub(crate) fn configurations(&self) -> impl Iterator<Item = ModelConfig> + '_ {
        self.models
            .iter()
            .filter(|model| !self.disabled.contains(&model.id))
            .map(move |model| ModelConfig {
                supports_images: model.supports_images,
                model_hash: format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&model.id)),
                sort_order: i64::MAX,
                display_name: self
                    .aliases
                    .get(&model.id)
                    .or(model.name.as_ref())
                    .unwrap_or(&model.id)
                    .clone(),
                group_name: Some(self.group_name().to_owned()),
                // `provider_type()` / `request_url()` detect the `pi-` hash prefix,
                // so the stored wire kind is presentation-only.
                model_type: ModelType::OpenAi,
                base_url: PROVIDER_URL.into(),
                use_full_url: true,
                api_key: String::new(),
                tooltip_data: self.group_name().to_owned(),
                model_id: model.id.clone(),
                reasoning_effort: None,
                openai_endpoint: String::new(),
                openai_extra_params_enabled: false,
                openai_extra_params: json!({}),
                custom_headers_enabled: false,
                custom_headers: json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: json!({}),
                context_window_tokens: model.context_window.or(Some(DEFAULT_CONTEXT_WINDOW)),
                max_completion_tokens: Some(DEFAULT_MAX_OUTPUT_TOKENS),
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                gateway_capabilities: Some(GatewayCapabilities {
                    thinking: !model.efforts.is_empty(),
                    efforts: model.efforts.clone(),
                }),
            })
    }
}

/// Official Google AI Ultra models exposed by `earendil-works/pi` v1.9.0.
pub(crate) fn default_ultra_models() -> Vec<PiModel> {
    vec![
        PiModel {
            id: "gemini-4-hydrogen".into(),
            name: Some("Gemini 4 Hydrogen".into()),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            context_window: Some(DEFAULT_CONTEXT_WINDOW),
            supports_images: true,
        },
        PiModel {
            id: "gemini-4-neon".into(),
            name: Some("Gemini 4 Neon".into()),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            context_window: Some(DEFAULT_CONTEXT_WINDOW),
            supports_images: true,
        },
        PiModel {
            id: "gemini-4-carbon".into(),
            name: Some("Gemini 4 Carbon".into()),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            context_window: Some(DEFAULT_CONTEXT_WINDOW),
            supports_images: true,
        },
        PiModel {
            id: "gemini-3.5-flash-lite".into(),
            name: Some("Gemini 3.5 Flash Lite".into()),
            efforts: vec![
                "minimal".into(),
                "low".into(),
                "medium".into(),
                "high".into(),
            ],
            context_window: Some(DEFAULT_CONTEXT_WINDOW),
            supports_images: true,
        },
    ]
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PiConnect {
    #[serde(default)]
    pub binary_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PiCustomize {
    #[serde(default)]
    pub group_name: Option<String>,
    #[serde(default)]
    pub aliases: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub binary_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PiLoginCallback {
    pub callback_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PiStatus {
    pub runtime: PiRuntimeStatus,
    pub auth: PiAuthStatus,
    pub catalog: Option<PiCatalog>,
}
