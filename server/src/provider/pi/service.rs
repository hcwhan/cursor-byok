//! Coordinates Pi runtime management, sign-in, and the saved model catalog.
use std::{
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use tokio::sync::Mutex;

use crate::{store::Store, Error, Result};

use super::{
    auth::PiAuthManager,
    binary::{detect_version, find_binary, resolve_binary, version_lt},
    install::PiInstaller,
    types::{
        default_ultra_models, PiAuthState, PiAuthStatus, PiCatalog, PiConnect, PiCustomize,
        PiModel, PiRuntimeState, PiRuntimeStatus, PiStatus, DEFAULT_GROUP, PI_VERSION,
    },
};

pub(crate) trait PiRuntimeHooks: Send + Sync {
    fn clear_sessions(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    fn discover_models<'a>(
        &'a self,
        binary: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PiModel>>> + Send + 'a>>;

    fn set_binary_path(&self, _path: Option<String>) {}
}

pub(crate) struct PiChannel {
    store: Store,
    data_dir: PathBuf,
    installer: PiInstaller,
    auth: PiAuthManager,
    hooks: Arc<dyn PiRuntimeHooks>,
    catalog_lock: Mutex<()>,
}

impl PiChannel {
    pub(crate) fn new(store: Store, data_dir: PathBuf, hooks: Arc<dyn PiRuntimeHooks>) -> Self {
        Self {
            store,
            installer: PiInstaller::new(data_dir.clone()),
            auth: PiAuthManager::new(data_dir.clone()),
            data_dir,
            hooks,
            catalog_lock: Mutex::new(()),
        }
    }

    pub(crate) async fn status(&self) -> Result<PiStatus> {
        let catalog = self.catalog().await?;
        let configured = configured_path(&catalog);
        let binary = find_binary(&self.data_dir, configured);
        let mut runtime = self.installer.status();
        let installed_version = match binary.as_deref() {
            Some(path) => detect_version(path).await,
            None => None,
        };
        let mut auth = self.auth.check(binary.as_deref()).await;
        // Older Pi binaries (such as 1.5.x) lack google-ai-ultra or lag behind the
        // required minimum version. Flag them for upgrade instead of failing at login.
        let outdated = binary.is_some()
            && (installed_version
                .as_deref()
                .is_some_and(|version| version_lt(version, PI_VERSION))
                || auth.reason.as_deref() == Some("provider_not_found"));
        runtime.installed_version = installed_version;
        runtime.upgrade_available = outdated;
        if outdated && !runtime.managed_installed {
            runtime.binary_path = binary
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            if runtime.state != PiRuntimeState::Initializing
                && runtime.state != PiRuntimeState::Failed
                && runtime.state != PiRuntimeState::Unsupported
            {
                runtime.state = PiRuntimeState::Uninitialized;
            }
            auth = PiAuthStatus {
                state: PiAuthState::NotInstalled,
                auth_url: None,
                reason: auth.reason.or_else(|| Some("version_outdated".into())),
                error: None,
            };
        } else {
            runtime.binary_path = binary
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            if runtime.state != PiRuntimeState::Initializing {
                if binary.is_some() && runtime.state != PiRuntimeState::Failed {
                    runtime.state = PiRuntimeState::Ready;
                    runtime.error = None;
                } else if binary.is_none() {
                    if let Some(path) = configured {
                        runtime.state = PiRuntimeState::Failed;
                        runtime.error = self
                            .resolved_binary_for_catalog(Some(path))
                            .err()
                            .map(|error| error.to_string());
                    }
                }
            }
        }
        Ok(PiStatus {
            runtime,
            auth,
            catalog,
        })
    }

    pub(crate) async fn install(&self) -> Result<PiRuntimeStatus> {
        // When upgrading away from an outdated custom path, clear the stale override
        // so the newly installed managed Pi binary takes precedence immediately.
        if let Some(mut catalog) = self.catalog().await? {
            if let Some(custom) = catalog.binary_path.as_deref() {
                if let Some(path) = find_binary(&self.data_dir, Some(custom)) {
                    let outdated = detect_version(&path)
                        .await
                        .as_deref()
                        .is_some_and(|version| version_lt(version, PI_VERSION))
                        || self.auth.check(Some(&path)).await.reason.as_deref()
                            == Some("provider_not_found");
                    if outdated {
                        catalog.binary_path = None;
                        self.store.save_pi_catalog(Some(&catalog)).await?;
                        self.hooks.set_binary_path(None);
                        self.hooks.clear_sessions().await;
                    }
                }
            }
        }
        Ok(self.installer.start(self.store.clone()))
    }

    pub(crate) async fn cancel_install(&self) -> Result<PiRuntimeStatus> {
        Ok(self.installer.cancel())
    }

    pub(crate) async fn start_login(&self) -> Result<PiAuthStatus> {
        let catalog = self.catalog().await?;
        let binary = self.resolved_binary_for_catalog(configured_path(&catalog))?;
        let version = detect_version(&binary).await;
        let current = self.auth.check(Some(&binary)).await;
        if version
            .as_deref()
            .is_some_and(|v| version_lt(v, PI_VERSION))
            || current.reason.as_deref() == Some("provider_not_found")
        {
            let found = version.unwrap_or_else(|| "unknown".into());
            return Err(Error::Config(format!(
                "Pi {found} at {} does not support Google AI Ultra; upgrade Pi to {PI_VERSION} first",
                binary.display()
            )));
        }
        self.auth.start_login(&binary).await
    }

    pub(crate) async fn submit_login_callback(&self, callback_url: &str) -> Result<PiAuthStatus> {
        self.auth.submit_callback(callback_url).await
    }

    pub(crate) async fn cancel_login(&self) -> Result<PiAuthStatus> {
        let catalog = self.catalog().await?;
        let binary = find_binary(&self.data_dir, configured_path(&catalog));
        Ok(self.auth.cancel_login(binary.as_deref()).await)
    }

    pub(crate) async fn logout(&self) -> Result<PiAuthStatus> {
        let _guard = self.catalog_lock.lock().await;
        let catalog = self.catalog().await?;
        let binary = find_binary(&self.data_dir, configured_path(&catalog));
        self.store.save_pi_catalog(None).await?;
        self.hooks.set_binary_path(None);
        // Stop old Pi processes before removing credentials they could refresh.
        self.hooks.clear_sessions().await;
        self.auth.logout(binary.as_deref()).await
    }

    pub(crate) async fn connect(&self, input: PiConnect) -> Result<PiStatus> {
        let _guard = self.catalog_lock.lock().await;
        let custom = input
            .binary_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let binary = self.resolved_binary_for_catalog(custom)?;
        let auth = self.auth.check(Some(&binary)).await;
        if auth.state != PiAuthState::Ready {
            let detail = auth
                .error
                .or(auth.reason)
                .unwrap_or_else(|| "Google credentials are not ready".into());
            return Err(Error::Config(format!(
                "sign in to Google AI Ultra before connecting Pi: {detail}"
            )));
        }

        let models = match self.hooks.discover_models(&binary).await {
            Ok(models) if !models.is_empty() => models,
            Ok(_) => default_ultra_models(),
            Err(error) => {
                tracing::warn!(%error, "Pi model discovery failed; using the pinned Google AI Ultra catalog");
                default_ultra_models()
            }
        };
        let (disabled, aliases, group_name) = self
            .catalog()
            .await?
            .map(|catalog| (catalog.disabled, catalog.aliases, catalog.group_name))
            .unwrap_or_default();
        let catalog = PiCatalog {
            binary_path: custom.map(str::to_owned),
            models,
            disabled,
            aliases,
            group_name,
        };
        self.store.save_pi_catalog(Some(&catalog)).await?;
        self.hooks.set_binary_path(catalog.binary_path.clone());
        self.hooks.clear_sessions().await;
        self.status().await
    }

    pub(crate) async fn disconnect(&self) -> Result<()> {
        let _guard = self.catalog_lock.lock().await;
        self.store.save_pi_catalog(None).await?;
        self.hooks.set_binary_path(None);
        self.hooks.clear_sessions().await;
        Ok(())
    }

    pub(crate) async fn select(&self, ids: Vec<String>) -> Result<()> {
        let _guard = self.catalog_lock.lock().await;
        let mut catalog = self
            .catalog()
            .await?
            .ok_or_else(|| Error::Config("Pi is not connected".into()))?;
        let enabled: HashSet<_> = ids.into_iter().collect();
        for model in &catalog.models {
            if enabled.contains(&model.id) {
                catalog.disabled.remove(&model.id);
            } else {
                catalog.disabled.insert(model.id.clone());
            }
        }
        self.store.save_pi_catalog(Some(&catalog)).await
    }

    pub(crate) async fn customize(&self, input: PiCustomize) -> Result<Option<PiCatalog>> {
        let _guard = self.catalog_lock.lock().await;
        let mut catalog = self
            .catalog()
            .await?
            .ok_or_else(|| Error::Config("Pi is not connected".into()))?;
        if let Some(group) = input.group_name {
            let group = group.trim();
            catalog.group_name =
                (!group.is_empty() && group != DEFAULT_GROUP).then(|| group.to_owned());
        }
        for (id, alias) in input.aliases.unwrap_or_default() {
            if !catalog.models.iter().any(|model| model.id == id) {
                return Err(Error::Config(format!("Pi has no model {id}")));
            }
            let alias = alias.trim();
            if alias.is_empty() {
                catalog.aliases.remove(&id);
            } else {
                catalog.aliases.insert(id, alias.to_owned());
            }
        }
        let previous_binary = catalog.binary_path.clone();
        if let Some(path) = input.binary_path {
            let path = path.trim();
            if !path.is_empty() {
                self.resolved_binary_for_catalog(Some(path))?;
            }
            catalog.binary_path = (!path.is_empty()).then(|| path.to_owned());
        }
        self.store.save_pi_catalog(Some(&catalog)).await?;
        if previous_binary != catalog.binary_path {
            self.hooks.set_binary_path(catalog.binary_path.clone());
            self.hooks.clear_sessions().await;
        }
        Ok(Some(catalog))
    }

    pub(crate) async fn catalog(&self) -> Result<Option<PiCatalog>> {
        self.store.pi_catalog().await
    }

    pub(crate) fn resolved_binary_for_catalog(&self, configured: Option<&str>) -> Result<PathBuf> {
        resolve_binary(&self.data_dir, configured)
    }
}

fn configured_path(catalog: &Option<PiCatalog>) -> Option<&str> {
    catalog.as_ref()?.binary_path.as_deref()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct Hooks {
        clears: AtomicUsize,
        discoveries: AtomicUsize,
    }

    impl PiRuntimeHooks for Hooks {
        fn clear_sessions(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {
                self.clears.fetch_add(1, Ordering::Relaxed);
            })
        }

        fn discover_models<'a>(
            &'a self,
            binary: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<PiModel>>> + Send + 'a>> {
            Box::pin(async move {
                assert!(binary.ends_with("custom-pi"));
                self.discoveries.fetch_add(1, Ordering::Relaxed);
                Ok(vec![])
            })
        }
    }

    #[tokio::test]
    async fn connect_requires_ultra_and_refresh_preserves_selection_and_names() {
        let (temp, store) = crate::store::testing::temp_store().await;
        let hooks = Arc::new(Hooks::default());
        let channel = PiChannel::new(store, temp.path().to_owned(), hooks.clone());
        let profile = super::super::binary::agent_dir(temp.path());
        let binary = temp.path().join("custom-pi");
        fs::write(
            &binary,
            r#"#!/bin/sh
if /usr/bin/grep -q '"google-ai-ultra"' "$PI_CODING_AGENT_DIR/auth.json" 2>/dev/null; then
    printf '{"status":"ready"}\n'
else
    printf '{"status":"not_ready","reason":"credentials_not_configured"}\n'
    exit 1
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let input = PiConnect {
            binary_path: Some(binary.to_string_lossy().into_owned()),
        };
        assert!(channel
            .connect(input.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("sign in to Google AI Ultra"));
        assert_eq!(hooks.discoveries.load(Ordering::Relaxed), 0);
        fs::write(
            profile.join("auth.json"),
            r#"{"google-ai-ultra":{"type":"oauth"},"other":{"type":"api_key"}}"#,
        )
        .unwrap();

        let connected = channel.connect(input.clone()).await.unwrap();
        assert_eq!(connected.runtime.state, PiRuntimeState::Ready);
        assert_eq!(connected.catalog.unwrap().models, default_ultra_models());
        channel
            .select(vec!["gemini-4-hydrogen".into()])
            .await
            .unwrap();
        channel
            .customize(PiCustomize {
                group_name: Some(" My Ultra ".into()),
                aliases: Some([("gemini-4-hydrogen".into(), " Fast ".into())].into()),
                binary_path: None,
            })
            .await
            .unwrap();
        let refreshed = channel
            .connect(input.clone())
            .await
            .unwrap()
            .catalog
            .unwrap();
        assert_eq!(refreshed.group_name(), "My Ultra");
        assert_eq!(
            refreshed
                .configurations()
                .map(|model| model.display_name)
                .collect::<Vec<_>>(),
            ["Fast"]
        );

        channel.disconnect().await.unwrap();
        assert!(channel.catalog().await.unwrap().is_none());
        assert_eq!(
            channel.auth.check(Some(&binary)).await.state,
            PiAuthState::Ready
        );
        channel.connect(input).await.unwrap();
        assert_eq!(
            channel.logout().await.unwrap().state,
            PiAuthState::LoggedOut
        );
        assert!(channel.catalog().await.unwrap().is_none());
        assert_eq!(hooks.clears.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn stale_custom_pi_without_google_ai_ultra_rejects_login_with_install_guidance() {
        let (temp, store) = crate::store::testing::temp_store().await;
        let binary = temp.path().join("old-pi");
        fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '1.5.1'; exit 0; fi\necho '{\"status\":\"not_ready\",\"reason\":\"provider_not_found\"}'\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();

        let hooks = Arc::new(Hooks::default());
        let channel = PiChannel::new(store.clone(), temp.path().to_path_buf(), hooks);
        store
            .save_pi_catalog(Some(&PiCatalog {
                binary_path: Some(binary.to_string_lossy().into_owned()),
                models: default_ultra_models(),
                disabled: HashSet::new(),
                aliases: Default::default(),
                group_name: None,
            }))
            .await
            .unwrap();

        let status = channel.status().await.unwrap();
        assert_eq!(status.runtime.installed_version.as_deref(), Some("1.5.1"));
        assert!(status.runtime.upgrade_available);
        assert_eq!(status.runtime.state, PiRuntimeState::Uninitialized);

        let error = channel.start_login().await.unwrap_err();
        assert!(error
            .to_string()
            .contains("does not support Google AI Ultra"));
    }
}
