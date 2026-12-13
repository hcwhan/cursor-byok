//! Shared fixtures for control API tests.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{
    model::ModelInvocation,
    plugin::{PluginRegistry, PluginRuntime},
    provider::{acp::AcpPool, Provider, ProviderStream},
    store::Store,
};

use super::ControlService;

pub(super) const TEST_VERSION: &str = "0.1.0";

pub(super) struct NoProvider;

impl Provider for NoProvider {
    fn stream(&self, _: ModelInvocation, _: CancellationToken) -> ProviderStream {
        panic!("control API test fixtures must not start inference")
    }
}

pub(super) fn test_service(store: Store) -> ControlService {
    let runtime = PluginRuntime::managed().unwrap();
    let plugins =
        PluginRegistry::managed(store.clone(), runtime.clone(), TEST_VERSION.into()).unwrap();
    let clients = crate::network::NetworkClients::new(store.clone());
    let remote = crate::remote::RemoteControl::new(
        store.clone(),
        plugins.clone(),
        Default::default(),
        Default::default(),
    );
    let pool = AcpPool::managed(store.clone(), TEST_VERSION).unwrap();
    ControlService::new(
        store,
        Arc::new(NoProvider),
        Arc::new(pool),
        runtime,
        plugins,
        clients,
        remote,
        TEST_VERSION.into(),
    )
    .unwrap()
}
