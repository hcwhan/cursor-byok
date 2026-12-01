//! Exposes the local desktop application integration.
pub(crate) mod account;
pub mod browser_host;
mod ca;
#[cfg(target_os = "macos")]
mod grok_build;
mod proxy;
mod settings;
mod ssh_agent;
pub use ssh_agent::SshAgentSetup;
pub mod workspace_extension;

use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{
    store::{Store, TabMode, TabSettings},
    Error, Result,
};

use self::{ca::CaManager, proxy::ProxyRuntime};

pub use workspace_extension::WorkspaceExtensionStatus;

pub(crate) fn proxy_host_allowed(host: &str) -> bool {
    proxy::is_cursor_host(host)
}

pub(crate) fn request_uses_local_cursor_token(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(account::is_local_cursor_authorization)
}

#[cfg(test)]
pub(crate) fn local_cursor_authorization() -> String {
    format!("Bearer {}", account::local_token().unwrap())
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaState {
    Missing,
    Untrusted,
    Ready,
    Invalid,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationState {
    Disabled,
    Enabled,
    Degraded,
}

#[derive(Clone, Debug, Serialize)]
pub struct CursorHarnessStatus {
    pub platform: &'static str,
    pub ca: CaState,
    pub configured_models: usize,
    pub enabled_models: usize,
    pub integration: IntegrationState,
    pub settings_applied: bool,
    pub proxy_url: Option<String>,
    pub ca_install_command: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct SetEnabled {
    pub enabled: bool,
}

#[derive(Clone)]
pub struct CursorHarness {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    ca: CaManager,
    ca_initialization: Mutex<()>,
    backend_addr: RwLock<Option<SocketAddr>>,
    tab_mode: Arc<RwLock<TabMode>>,
    proxy: Mutex<ProxyRuntime>,
    ssh_proxy: Mutex<(ProxyRuntime, Option<String>)>,
    workspace_extensions: workspace_extension::WorkspaceExtensions,
}

impl CursorHarness {
    pub fn new(store: Store, app_version: String) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Inner {
                store: store.clone(),
                ca: CaManager::managed()?,
                ca_initialization: Mutex::new(()),
                backend_addr: RwLock::new(None),
                tab_mode: Arc::new(RwLock::new(TabMode::default())),
                proxy: Mutex::new(ProxyRuntime::default()),
                ssh_proxy: Mutex::default(),
                workspace_extensions: workspace_extension::WorkspaceExtensions::managed(
                    store,
                    app_version,
                )?,
            }),
        })
    }

    pub fn set_backend_addr(&self, addr: SocketAddr) {
        *self.inner.backend_addr.write() = Some(addr);
    }

    pub async fn proxy_port(&self) -> Option<u16> {
        self.inner.proxy.lock().await.port()
    }

    /// Restore the local desktop listener before a tray-only launch accepts any work.
    pub async fn restore_desktop(&self, address: SocketAddr) -> Result<()> {
        self.set_backend_addr(address);
        if self.inner.store.cursor_takeover_enabled().await?
            && matches!(self.inner.ca.state()?, CaState::Ready)
        {
            self.enable().await?;
            if crate::config::managed_data_dir()?
                .join("ssh-proxy-binding.json")
                .is_file()
            {
                if let Err(error) = self.prepare_ssh_agent().await {
                    tracing::warn!(%error, "failed to restore configured SSH inference proxy");
                }
            }
            Ok(())
        } else {
            settings::clear_stale_managed_settings(
                self.inner.store.port_settings().await?.proxy_port,
            )
        }
    }

    pub async fn status(&self) -> Result<CursorHarnessStatus> {
        let models = self.inner.store.configured_models().await?;
        let configured_models = models.len();
        let enabled_models = configured_models;
        let ca = self.inner.ca.state()?;
        let proxy = self.inner.proxy.lock().await;
        let proxy_url = proxy.url();
        let settings_applied = proxy_url
            .as_deref()
            .map(settings::settings_match)
            .transpose()?
            .unwrap_or(false);
        let integration = match (proxy.running(), settings_applied) {
            (false, false) => IntegrationState::Disabled,
            (true, true) => IntegrationState::Enabled,
            _ => IntegrationState::Degraded,
        };
        Ok(CursorHarnessStatus {
            platform: std::env::consts::OS,
            ca,
            configured_models,
            enabled_models,
            integration,
            settings_applied,
            proxy_url,
            ca_install_command: self.inner.ca.install_command(),
        })
    }

    pub async fn initialize_ca(&self) -> Result<CursorHarnessStatus> {
        let _initialization = self.inner.ca_initialization.lock().await;
        let manager = self.inner.ca.clone();
        tokio::task::spawn_blocking(move || manager.initialize_local())
            .await
            .map_err(|error| Error::Store(format!("CA initialization task failed: {error}")))??;
        self.status().await
    }

    pub async fn set_enabled(&self, enabled: bool) -> Result<CursorHarnessStatus> {
        if enabled {
            self.enable().await?;
            if let Err(error) = account::inject_if_missing().await {
                self.disable().await?;
                return Err(error);
            }
            self.inner.store.set_cursor_takeover_enabled(true).await?;
        } else {
            self.inner.store.set_cursor_takeover_enabled(false).await?;
            self.disable().await?;
            // Best effort: a failure here leaves a stale local login, which is
            // worse than a failed request but must not block disabling.
            if let Err(error) = account::remove_injected().await {
                tracing::warn!(%error, "failed to remove the injected local Cursor account");
            }
        }
        self.status().await
    }

    pub async fn set_tab_settings(&self, settings: TabSettings) -> Result<TabSettings> {
        let saved = self.inner.store.set_tab_settings(settings).await?;
        *self.inner.tab_mode.write() = saved.mode;
        Ok(saved)
    }

    pub async fn launch_grok_build(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            let proxy = self.inner.proxy.lock().await;
            let url = proxy.url().ok_or_else(|| {
                Error::Config("enable BYOK takeover before launching Grok Build".into())
            })?;
            grok_build::launch(&url, &self.inner.ca.cert_path()).await
        }
        #[cfg(not(target_os = "macos"))]
        Err(Error::Config(
            "Grok Build launch with BYOK is supported on macOS".into(),
        ))
    }

    pub async fn prepare_ssh_agent(&self) -> Result<SshAgentSetup> {
        let desktop_proxy = self.inner.proxy.lock().await;
        if !desktop_proxy.running() {
            return Err(Error::Config(
                "enable BYOK takeover before preparing a Grok Build SSH Agent".into(),
            ));
        }
        let ca_pem = std::fs::read_to_string(self.inner.ca.cert_path())?;
        let mut ssh = self.inner.ssh_proxy.lock().await;
        if let (Some(port), Some(secret)) = (ssh.0.port(), ssh.1.as_ref()) {
            return Ok(ssh_agent::setup(port, secret, ca_pem));
        }
        let backend_addr =
            self.inner.backend_addr.read().ok_or_else(|| {
                Error::Config("desktop backend is not ready for SSH Agents".into())
            })?;
        let file = crate::config::managed_data_dir()?.join("ssh-proxy-binding.json");
        let mut binding = ssh_agent::Binding::load(&file)?.unwrap_or_else(|| ssh_agent::Binding {
            port: 0,
            secret: uuid::Uuid::new_v4().simple().to_string(),
        });
        let (_, port) = ssh
            .0
            .start_ssh(
                backend_addr,
                self.inner.ca.load()?,
                self.inner.tab_mode.clone(),
                ssh_agent::authorization(&binding.secret),
                binding.port,
            )
            .await?;
        binding.port = port;
        if let Err(error) = binding.save(&file) {
            ssh.0.stop().await;
            return Err(error);
        }
        let setup = ssh_agent::setup(port, &binding.secret, ca_pem);
        ssh.1 = Some(binding.secret);
        Ok(setup)
    }

    pub async fn workspace_extension_status(
        &self,
    ) -> Result<workspace_extension::WorkspaceExtensionStatus> {
        self.inner.workspace_extensions.status().await
    }

    pub async fn install_workspace_extension(
        &self,
    ) -> Result<workspace_extension::WorkspaceExtensionStatus> {
        self.inner.workspace_extensions.install().await
    }

    pub async fn save_workspace_extension_vsix(&self) -> Result<PathBuf> {
        self.inner.workspace_extensions.save_vsix().await
    }

    async fn enable(&self) -> Result<()> {
        if !matches!(self.inner.ca.state()?, CaState::Ready) {
            return Err(Error::Config(
                "initialize and trust the CA before enabling Cursor".into(),
            ));
        }
        let backend_addr = self
            .inner
            .backend_addr
            .read()
            .ok_or_else(|| Error::Config("desktop management server is not ready".into()))?;
        let mut proxy = self.inner.proxy.lock().await;
        let settings_applied = proxy
            .url()
            .as_deref()
            .map(settings::settings_match)
            .transpose()?
            .unwrap_or(false);
        if proxy.running() {
            if !settings_applied {
                if let Some(url) = proxy.url() {
                    settings::write_proxy_settings(&url)?;
                }
            }
            return Ok(());
        }
        let ca = self.inner.ca.load()?;
        let requested_port = self.inner.store.port_settings().await?.proxy_port;
        *self.inner.tab_mode.write() = self.inner.store.tab_settings().await?.mode;
        let (url, actual_port) = proxy
            .start(
                backend_addr,
                ca,
                requested_port,
                self.inner.tab_mode.clone(),
            )
            .await?;
        if let Err(error) = self.inner.store.set_proxy_port(actual_port).await {
            proxy.stop().await;
            return Err(error);
        }
        if let Err(error) = settings::write_proxy_settings(&url) {
            proxy.stop().await;
            return Err(error);
        }
        Ok(())
    }

    pub async fn disable(&self) -> Result<()> {
        let mut proxy = self.inner.proxy.lock().await;
        if let Some(port) = proxy.port() {
            settings::clear_stale_managed_settings(port)?;
        }
        let mut ssh = self.inner.ssh_proxy.lock().await;
        ssh.0.stop().await;
        ssh.1 = None;
        proxy.stop().await;
        Ok(())
    }
}
