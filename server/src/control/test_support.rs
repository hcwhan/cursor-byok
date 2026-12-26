//! Shared fixtures for control API tests.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{
    model::ModelInvocation,
    provider::{Provider, ProviderStream},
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
    let clients = crate::network::NetworkClients::new(store.clone());
    ControlService::new(store, Arc::new(NoProvider), clients, TEST_VERSION.into()).unwrap()
}
