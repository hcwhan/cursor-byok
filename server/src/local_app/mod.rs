//! Exposes the local desktop application integration.
pub(crate) mod account;
mod agent_host;
pub use agent_host::{
    AgentHostState, AgentHostStatus, LastStop, StopPhase, StopReason, StopResult,
};
pub mod browser_host;
mod ca;
mod proxy;
mod settings;
mod ssh_agent;
pub use ssh_agent::SshAgentSetup;
pub mod workspace_extension;

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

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
    pub daemon_guard_enabled: bool,
    pub agent_host: Option<AgentHostStatus>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct SetEnabled {
    pub enabled: bool,
}

#[derive(Clone)]
pub struct CursorHarness {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct SshProxyState {
    proxy: ProxyRuntime,
    secret: Option<String>,
    quic_tunnel: Option<remote_link::proxy_tunnel::ProxyTunnelHost>,
}

struct Inner {
    store: Store,
    ca: CaManager,
    ca_initialization: Mutex<()>,
    backend_addr: RwLock<Option<SocketAddr>>,
    tab_mode: Arc<RwLock<TabMode>>,
    proxy: Mutex<ProxyRuntime>,
    ssh_proxy: Mutex<SshProxyState>,
    agent_host: Mutex<Option<agent_host::AgentHostSupervisor>>,
    /// Set by the Cursor relay when a turn takes the bidi `Run` path, so the
    /// supervisor can prompt without blocking that request.
    run_observed: Arc<AtomicBool>,
    /// The supervisor that ran first belongs to application start (T1); every
    /// later one is a takeover or guard toggle (T2).
    agent_host_started: AtomicBool,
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
                agent_host: Mutex::new(None),
                run_observed: Arc::new(AtomicBool::new(false)),
                agent_host_started: AtomicBool::new(false),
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

    /// Apply the proxy before a subsequently opened editor reads its user settings.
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
        let daemon_guard_enabled = self.inner.store.agent_host_guard_enabled().await?;
        let agent_host = {
            let supervisor = self.inner.agent_host.lock().await;
            supervisor
                .as_ref()
                .map(agent_host::AgentHostSupervisor::status)
        };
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
            daemon_guard_enabled,
            agent_host,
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

    pub async fn prepare_ssh_agent(&self) -> Result<SshAgentSetup> {
        let desktop_proxy = self.inner.proxy.lock().await;
        if !desktop_proxy.running() {
            return Err(Error::Config(
                "enable BYOK takeover before preparing a Grok Build SSH Agent".into(),
            ));
        }
        let ca_pem = std::fs::read_to_string(self.inner.ca.cert_path())?;
        let mut ssh = self.inner.ssh_proxy.lock().await;
        if let (Some(port), Some(secret)) = (ssh.proxy.port(), ssh.secret.as_ref()) {
            let ticket = ssh.quic_tunnel.as_ref().map(|host| host.ticket().encode());
            return Ok(ssh_agent::setup(port, secret, ca_pem, ticket));
        }
        let backend_addr =
            self.inner.backend_addr.read().ok_or_else(|| {
                Error::Config("desktop backend is not ready for SSH Agents".into())
            })?;
        let file = crate::config::managed_data_dir()?.join("ssh-proxy-binding.json");
        let mut binding = ssh_agent::Binding::load(&file)?.unwrap_or_else(|| ssh_agent::Binding {
            port: 0,
            secret: uuid::Uuid::new_v4().simple().to_string(),
            quic_key: None,
            quic_port: 0,
        });
        let auth_header = ssh_agent::authorization(&binding.secret);
        let (_, port) = ssh
            .proxy
            .start_ssh(
                backend_addr,
                self.inner.ca.load()?,
                self.inner.tab_mode.clone(),
                auth_header.clone(),
                binding.port,
            )
            .await?;
        binding.port = port;

        let identity = match binding.quic_key {
            Some(key) => remote_link::Identity {
                key,
                port: binding.quic_port,
            },
            None => {
                let generated = remote_link::Identity::generate();
                binding.quic_key = Some(generated.key);
                generated
            }
        };
        let relay = self
            .inner
            .store
            .relay_settings()
            .await
            .ok()
            .and_then(|settings| {
                let trimmed = settings.trimmed();
                (!trimmed.address.is_empty()).then(|| remote_link::Relay {
                    address: trimmed.address,
                    token: (!trimmed.token.is_empty()).then_some(trimmed.token),
                })
            });
        let local_proxy_addr = SocketAddr::from(([127, 0, 0, 1], port));
        let auth_str = auth_header.to_str().unwrap_or_default().to_owned();
        let quic_ticket = match remote_link::proxy_tunnel::ProxyTunnelHost::start(
            relay,
            &identity,
            binding.secret.clone(),
            local_proxy_addr,
            auth_str,
        )
        .await
        {
            Ok(host) => {
                binding.quic_port = host.port().unwrap_or(0);
                let ticket = host.ticket().encode();
                tracing::info!(
                    quic_port = binding.quic_port,
                    "SSH agent iroh QUIC proxy tunnel ready"
                );
                ssh.quic_tunnel = Some(host);
                Some(ticket)
            }
            Err(error) => {
                tracing::warn!(%error, "failed to start SSH agent iroh QUIC proxy tunnel");
                None
            }
        };

        if let Err(error) = binding.save(&file) {
            if let Some(tunnel) = ssh.quic_tunnel.take() {
                tunnel.stop().await;
            }
            ssh.proxy.stop().await;
            return Err(error);
        }
        let setup = ssh_agent::setup(port, &binding.secret, ca_pem, quic_ticket);
        ssh.secret = Some(binding.secret);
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
            drop(proxy);
            self.ensure_agent_host_supervisor(None).await?;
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
                self.inner.run_observed.clone(),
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
        drop(proxy);
        self.ensure_agent_host_supervisor(None).await?;
        Ok(())
    }

    async fn ensure_agent_host_supervisor(&self, release_error: Option<String>) -> Result<()> {
        let guard_enabled = self.inner.store.agent_host_guard_enabled().await?;
        let mut supervisor = self.inner.agent_host.lock().await;
        if supervisor.is_none() {
            let first_check = if self.inner.agent_host_started.swap(true, Ordering::Relaxed) {
                agent_host::StopReason::Toggle
            } else {
                agent_host::StopReason::Startup
            };
            let started = agent_host::AgentHostSupervisor::start(
                guard_enabled,
                release_error,
                first_check,
                self.inner.run_observed.clone(),
            );
            let status = started.status();
            tracing::info!(
                state = ?status.state,
                plan = status.plan,
                "starting the Agent Host supervisor for BYOK"
            );
            *supervisor = Some(started);
        }
        Ok(())
    }

    pub async fn set_agent_host_guard(&self, enabled: bool) -> Result<CursorHarnessStatus> {
        let previous = self.inner.store.agent_host_guard_enabled().await?;
        self.inner
            .store
            .set_agent_host_guard_enabled(enabled)
            .await?;
        if previous != enabled {
            let takeover = self.inner.store.cursor_takeover_enabled().await?;
            if takeover {
                let release_errors = self.release_agent_host_supervisor().await;
                for error in &release_errors {
                    tracing::warn!(%error, "failed to release the Agent Host guard");
                }
                let release_error = if enabled {
                    None
                } else {
                    release_errors.first().cloned()
                };
                self.ensure_agent_host_supervisor(release_error).await?;
            }
        }
        self.status().await
    }

    async fn release_agent_host_supervisor(&self) -> Vec<String> {
        let supervisor = { self.inner.agent_host.lock().await.take() };
        match supervisor {
            Some(supervisor) => supervisor.stop().await,
            None => Vec::new(),
        }
    }

    /// Starts the stop the user confirmed in the stale daemon dialog. The work
    /// runs in the supervisor loop, so the response carries the phase it just set.
    pub async fn stop_stale_daemon(&self) -> Result<CursorHarnessStatus> {
        {
            let supervisor = self.inner.agent_host.lock().await;
            let supervisor = supervisor.as_ref().ok_or_else(|| {
                Error::Config(
                    "enable BYOK takeover before stopping an HTTP/2 Agent Host daemon".into(),
                )
            })?;
            supervisor.stop_stale_daemon()?;
        }
        self.status().await
    }

    /// Records "later" for the stale daemon dialog; the throttle keeps it closed
    /// for five minutes.
    pub async fn dismiss_stale_daemon(&self) -> Result<CursorHarnessStatus> {
        {
            let supervisor = self.inner.agent_host.lock().await;
            if let Some(supervisor) = supervisor.as_ref() {
                supervisor.dismiss_stale_daemon();
            }
        }
        self.status().await
    }

    pub async fn disable(&self) -> Result<()> {
        for error in self.release_agent_host_supervisor().await {
            tracing::warn!(%error, "failed to release the Agent Host guard");
        }
        let mut proxy = self.inner.proxy.lock().await;
        if let Some(port) = proxy.port() {
            settings::clear_stale_managed_settings(port)?;
        }
        let mut ssh = self.inner.ssh_proxy.lock().await;
        if let Some(tunnel) = ssh.quic_tunnel.take() {
            tunnel.stop().await;
        }
        ssh.proxy.stop().await;
        ssh.secret = None;
        proxy.stop().await;
        Ok(())
    }
}
