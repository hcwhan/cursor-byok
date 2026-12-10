//! Built-in Pi (Google AI Ultra) channel: managed binary installer, official OAuth login, RPC proxy, and exclusive tool bridge.
mod asset;
mod auth;
mod binary;
mod bridge;
mod install;
mod provider;
mod proxy;
mod rpc;
mod service;
pub(crate) mod types;

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, RwLock},
};

use crate::{store::Store, Result};

pub(crate) use bridge::PiBridgeServer;
pub(crate) use provider::{PiPool, PiProvider};
pub(crate) use service::{PiChannel, PiRuntimeHooks};
pub(crate) use types::{PiModel, PREFIX, PROVIDER_URL};

/// Connects `PiChannel` control operations to the live `PiPool` and its configured binary path.
struct PoolHooks {
    pool: Arc<PiPool>,
    configured_binary: Arc<RwLock<Option<String>>>,
}

impl PiRuntimeHooks for PoolHooks {
    fn clear_sessions(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.pool.clear_sessions())
    }

    fn discover_models<'a>(
        &'a self,
        binary: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PiModel>>> + Send + 'a>> {
        Box::pin(self.pool.discover_models(binary))
    }

    fn set_binary_path(&self, path: Option<String>) {
        if let Ok(mut guard) = self.configured_binary.write() {
            *guard = path;
        }
    }
}

/// No-op hooks for unit tests that build a `ControlService` without starting a live Pi bridge.
struct NoopHooks;

impl PiRuntimeHooks for NoopHooks {
    fn clear_sessions(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    fn discover_models<'a>(
        &'a self,
        _binary: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PiModel>>> + Send + 'a>> {
        Box::pin(async { Ok(types::default_ultra_models()) })
    }
}

/// Builds the managed Pi pool and control channel backed by one shared configured binary path.
pub(crate) async fn managed(
    store: Store,
    data_dir: PathBuf,
) -> Result<(Arc<PiPool>, Arc<PiChannel>)> {
    let initial_binary = store
        .pi_catalog()
        .await?
        .and_then(|catalog| catalog.binary_path);
    let configured_binary = Arc::new(RwLock::new(initial_binary));
    let resolver_data = data_dir.clone();
    let resolver_binary = configured_binary.clone();
    let binary_resolver = Arc::new(move || {
        let configured = resolver_binary.read().ok().and_then(|guard| guard.clone());
        binary::resolve_binary(&resolver_data, configured.as_deref())
    });
    let bridge = PiBridgeServer::start().await?;
    let pool = PiPool::managed(data_dir.clone(), binary_resolver, bridge);
    let hooks = Arc::new(PoolHooks {
        pool: pool.clone(),
        configured_binary,
    });
    let channel = Arc::new(PiChannel::new(store, data_dir, hooks));
    Ok((pool, channel))
}

/// Builds a standalone control channel for tests that do not attach a live `PiPool`.
pub(crate) fn standalone_channel(store: Store, data_dir: PathBuf) -> Arc<PiChannel> {
    Arc::new(PiChannel::new(store, data_dir, Arc::new(NoopHooks)))
}
