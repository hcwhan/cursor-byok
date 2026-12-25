//! Maps request IDs to active transports and recently closed routes.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use tokio::sync::{mpsc, Mutex, Notify};

use crate::{
    cursor::{
        conversation::ConversationRegistry, prompting::PromptCompiler,
        services::observability::CursorTraceService, tools::semantic_search::SemanticPackage,
    },
    plugin::PluginRegistry,
    provider::Provider,
    search::WebCache,
    store::Store,
    Result,
};

use super::{MessageModes, OutputHub, TransportHandle};

#[derive(Clone)]
pub struct TransportRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    local: Mutex<HashMap<String, LocalTransport>>,
    next_local_generation: AtomicU64,
    upstream: Mutex<HashMap<String, UpstreamRoute>>,
    next_upstream_generation: AtomicU64,
    closed: parking_lot::Mutex<ClosedRoutes>,
    // Active RunSSE route waiters mark a request_id whose closed route is being
    // reopened by a new run that may reuse the same ID.
    reopen_waiters: parking_lot::Mutex<HashMap<String, usize>>,
    route_changed: Notify,
    #[cfg(test)]
    route_waiters: AtomicUsize,
    store: Store,
    traces: CursorTraceService,
    web_cache: WebCache,
    plugins: Option<PluginRegistry>,
    conversations: ConversationRegistry,
    message_modes: MessageModes,
}

const CLOSED_ROUTE_TTL: Duration = Duration::from_secs(600);
const CLOSED_ROUTE_CAPACITY: usize = 4096;
// Upstream routes that never received a RunSSE stream are swept lazily once
// they outlive this window, so a failed or abandoned first append does not
// leave an entry behind forever.
const UPSTREAM_ORPHAN_TTL: Duration = Duration::from_secs(900);

#[derive(Clone, Copy)]
struct UpstreamRoute {
    generation: u64,
    attached: bool,
    created_at: Instant,
}

/// Recently closed routes wake waiting BidiAppend requests that have no
/// transport left, while keeping the table bounded for long-lived servers.
///
/// Route removal retires the marker and route insertion clears it while the
/// matching local or upstream route lock is held, so lifecycle updates stay
/// ordered with route replacement. The ordered index keeps capacity eviction
/// at O(log n).
#[derive(Default)]
struct ClosedRoutes {
    entries: HashMap<String, Instant>,
    order: BTreeSet<(Instant, String)>,
}

impl ClosedRoutes {
    fn retire(&mut self, request_id: &str) {
        let now = Instant::now();
        if let Some(previous) = self.entries.insert(request_id.to_owned(), now) {
            self.order.remove(&(previous, request_id.to_owned()));
        } else if self.entries.len() > CLOSED_ROUTE_CAPACITY {
            if let Some((_, oldest)) = self.order.pop_first() {
                self.entries.remove(&oldest);
            }
        }
        self.order.insert((now, request_id.to_owned()));
    }

    fn clear(&mut self, request_id: &str) {
        if let Some(previous) = self.entries.remove(request_id) {
            self.order.remove(&(previous, request_id.to_owned()));
        }
    }

    fn clear_all(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn contains(&self, request_id: &str) -> bool {
        self.entries
            .get(request_id)
            .is_some_and(|retired_at| retired_at.elapsed() < CLOSED_ROUTE_TTL)
    }

    #[cfg(test)]
    fn backdate(&mut self, request_id: &str, retired_at: Instant) {
        if let Some(previous) = self.entries.insert(request_id.to_owned(), retired_at) {
            self.order.remove(&(previous, request_id.to_owned()));
        }
        self.order.insert((retired_at, request_id.to_owned()));
    }
}

#[cfg(test)]
struct RouteWaiterGuard<'a>(&'a AtomicUsize);

#[cfg(test)]
impl<'a> RouteWaiterGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

#[cfg(test)]
impl Drop for RouteWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ReopenWaiterGuard<'a> {
    inner: &'a RegistryInner,
    request_id: &'a str,
}

impl<'a> ReopenWaiterGuard<'a> {
    fn enter(inner: &'a RegistryInner, request_id: &'a str) -> Self {
        *inner
            .reopen_waiters
            .lock()
            .entry(request_id.to_owned())
            .or_default() += 1;
        Self { inner, request_id }
    }
}

impl Drop for ReopenWaiterGuard<'_> {
    fn drop(&mut self) {
        let mut waiters = self.inner.reopen_waiters.lock();
        let Some(count) = waiters.get_mut(self.request_id) else {
            return;
        };
        if *count > 1 {
            *count -= 1;
            return;
        }
        waiters.remove(self.request_id);
        drop(waiters);
        self.inner.route_changed.notify_waiters();
    }
}

impl RegistryInner {
    fn has_reopen_waiter(&self, request_id: &str) -> bool {
        self.reopen_waiters.lock().contains_key(request_id)
    }

    fn closed_without_reopen_waiter(&self, request_id: &str) -> bool {
        if !self.closed.lock().contains(request_id) {
            return false;
        }
        !self.has_reopen_waiter(request_id)
    }
}

#[derive(Clone)]
struct LocalTransport {
    generation: u64,
    handle: TransportHandle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportRoute {
    Local,
    Upstream(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteWait {
    Local,
    Upstream(u64),
    Closed,
}

impl From<TransportRoute> for RouteWait {
    fn from(route: TransportRoute) -> Self {
        match route {
            TransportRoute::Local => Self::Local,
            TransportRoute::Upstream(generation) => Self::Upstream(generation),
        }
    }
}

impl TransportRegistry {
    pub fn new(store: Store, provider: Arc<dyn Provider>, compiler: PromptCompiler) -> Self {
        Self::with_web_cache(store, provider, compiler, WebCache::default())
    }

    pub fn with_web_cache(
        store: Store,
        provider: Arc<dyn Provider>,
        compiler: PromptCompiler,
        web_cache: WebCache,
    ) -> Self {
        Self::build(
            store,
            provider,
            compiler,
            web_cache,
            None,
            None,
            env!("CARGO_PKG_VERSION").into(),
            None,
            None,
        )
    }

    /// 附带本地 rules 目录的构造;编译请求上下文时会合并该目录下的 md 规则。
    pub fn with_local_rules(
        store: Store,
        provider: Arc<dyn Provider>,
        compiler: PromptCompiler,
        local_rules_dir: std::path::PathBuf,
    ) -> Self {
        Self::build(
            store,
            provider,
            compiler,
            WebCache::default(),
            None,
            Some(local_rules_dir),
            env!("CARGO_PKG_VERSION").into(),
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_plugins(
        store: Store,
        provider: Arc<dyn Provider>,
        compiler: PromptCompiler,
        web_cache: WebCache,
        plugins: PluginRegistry,
        local_rules_dir: std::path::PathBuf,
        app_version: String,
        acp_agent: Option<std::sync::Arc<crate::provider::acp::AcpAgentManager>>,
        acp_mcp: Option<crate::provider::acp::AcpMcpServer>,
    ) -> Self {
        Self::build(
            store,
            provider,
            compiler,
            web_cache,
            Some(plugins),
            Some(local_rules_dir),
            app_version,
            acp_agent,
            acp_mcp,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        store: Store,
        provider: Arc<dyn Provider>,
        compiler: PromptCompiler,
        web_cache: WebCache,
        plugins: Option<PluginRegistry>,
        local_rules_dir: Option<std::path::PathBuf>,
        app_version: String,
        acp_agent: Option<std::sync::Arc<crate::provider::acp::AcpAgentManager>>,
        acp_mcp: Option<crate::provider::acp::AcpMcpServer>,
    ) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                local: Mutex::new(HashMap::new()),
                next_local_generation: AtomicU64::new(1),
                upstream: Mutex::new(HashMap::new()),
                next_upstream_generation: AtomicU64::new(1),
                closed: parking_lot::Mutex::new(ClosedRoutes::default()),
                reopen_waiters: parking_lot::Mutex::new(HashMap::new()),
                route_changed: Notify::new(),
                #[cfg(test)]
                route_waiters: AtomicUsize::new(0),
                traces: CursorTraceService::new(store.clone()),
                message_modes: MessageModes::default(),
                conversations: ConversationRegistry::new(
                    store.clone(),
                    provider,
                    compiler,
                    web_cache.clone(),
                    SemanticPackage::managed(store.clone(), app_version),
                    local_rules_dir,
                    plugins.clone(),
                    acp_agent,
                    acp_mcp,
                ),
                store,
                web_cache,
                plugins,
            }),
        }
    }

    pub fn message_modes(&self) -> &MessageModes {
        &self.inner.message_modes
    }

    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    pub fn trace(
        &self,
        request_id: &str,
    ) -> crate::cursor::services::observability::CursorTraceRecorder {
        self.inner.traces.recorder(request_id)
    }

    pub fn web_cache(&self) -> &WebCache {
        &self.inner.web_cache
    }

    pub fn plugins(&self) -> Option<&PluginRegistry> {
        self.inner.plugins.as_ref()
    }

    pub fn conversations(&self) -> &ConversationRegistry {
        &self.inner.conversations
    }

    pub async fn get_or_create(&self, request_id: &str) -> Result<TransportHandle> {
        self.get_or_create_for_append(request_id, false).await
    }

    pub(crate) async fn get_or_create_for_append(
        &self,
        request_id: &str,
        replace_closing: bool,
    ) -> Result<TransportHandle> {
        let mut local = self.inner.local.lock().await;
        if let Some(transport) = local.get(request_id) {
            if transport.handle.accepting_appends() || !replace_closing {
                return Ok(transport.handle.clone());
            }
        }
        local.remove(request_id);
        let (commands, receiver) = mpsc::channel(128);
        let output = Arc::new(OutputHub::default());
        let trace = self.inner.traces.recorder(request_id);
        trace.resume();
        let handle = TransportHandle::new(request_id.into(), commands, output, trace);
        let generation = self
            .inner
            .next_local_generation
            .fetch_add(1, Ordering::Relaxed);
        // Clear the closed marker before publishing the route while the local
        // lock is held, so waiters never observe a new route next to a stale
        // closed entry.
        self.inner.closed.lock().clear(request_id);
        local.insert(
            request_id.into(),
            LocalTransport {
                generation,
                handle: handle.clone(),
            },
        );
        drop(local);
        self.inner.route_changed.notify_waiters();
        self.inner
            .conversations
            .bind_transport(handle.clone(), receiver);

        let registry = Arc::downgrade(&self.inner);
        let request_id = request_id.to_string();
        let lifecycle = handle.clone();
        tokio::spawn(async move {
            lifecycle.wait_transport_closed().await;
            if let Some(registry) = registry.upgrade() {
                let mut local = registry.local.lock().await;
                // The generation check and tombstone write happen under the
                // local lock so a newer route cannot take over in between.
                if local
                    .get(&request_id)
                    .is_some_and(|transport| transport.generation == generation)
                {
                    local.remove(&request_id);
                    registry.closed.lock().retire(&request_id);
                    drop(local);
                    registry.route_changed.notify_waiters();
                }
            }
        });
        Ok(handle)
    }

    pub async fn local(&self, request_id: &str) -> Option<TransportHandle> {
        self.inner
            .local
            .lock()
            .await
            .get(request_id)
            .map(|transport| transport.handle.clone())
    }

    pub async fn mark_upstream(&self, request_id: &str) -> u64 {
        let now = Instant::now();
        let generation = {
            let mut upstream = self.inner.upstream.lock().await;
            let mut expired = Vec::new();
            upstream.retain(|id, route| {
                let keep = id == request_id
                    || route.attached
                    || now.duration_since(route.created_at) < UPSTREAM_ORPHAN_TTL;
                if !keep {
                    expired.push(id.clone());
                }
                keep
            });
            let generation = self
                .inner
                .next_upstream_generation
                .fetch_add(1, Ordering::Relaxed);
            // Clear the closed marker before publishing the route while the
            // upstream lock is held.
            let mut closed = self.inner.closed.lock();
            closed.clear(request_id);
            for id in expired {
                closed.retire(&id);
            }
            upstream.insert(
                request_id.into(),
                UpstreamRoute {
                    generation,
                    attached: false,
                    created_at: now,
                },
            );
            drop(closed);
            generation
        };
        self.inner.route_changed.notify_waiters();
        generation
    }

    pub async fn mark_upstream_attached(&self, request_id: &str, generation: u64) {
        let mut upstream = self.inner.upstream.lock().await;
        if let Some(route) = upstream.get_mut(request_id) {
            if route.generation == generation {
                route.attached = true;
            }
        }
    }

    pub async fn release_upstream(&self, request_id: &str, generation: u64) -> bool {
        let removed = {
            let mut upstream = self.inner.upstream.lock().await;
            if upstream
                .get(request_id)
                .is_some_and(|route| route.generation == generation)
            {
                upstream.remove(request_id);
                self.inner.closed.lock().retire(request_id);
                true
            } else {
                false
            }
        };
        if removed {
            self.inner.route_changed.notify_waiters();
        }
        removed
    }

    pub fn mark_closed(&self, request_id: &str) {
        self.inner.closed.lock().retire(request_id);
        self.inner.route_changed.notify_waiters();
    }

    pub async fn upstream(&self, request_id: &str) -> bool {
        self.inner.upstream.lock().await.contains_key(request_id)
    }

    async fn current_route(&self, request_id: &str) -> Option<TransportRoute> {
        if self.inner.local.lock().await.contains_key(request_id) {
            return Some(TransportRoute::Local);
        }
        self.inner
            .upstream
            .lock()
            .await
            .get(request_id)
            .map(|route| TransportRoute::Upstream(route.generation))
    }

    pub async fn wait_route(&self, request_id: &str) -> TransportRoute {
        let _reopen = ReopenWaiterGuard::enter(self.inner.as_ref(), request_id);
        #[cfg(test)]
        let _waiter = RouteWaiterGuard::enter(&self.inner.route_waiters);
        loop {
            let changed = self.inner.route_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(route) = self.current_route(request_id).await {
                return route;
            }
            changed.await;
        }
    }

    pub async fn wait_route_or_closed(&self, request_id: &str) -> RouteWait {
        #[cfg(test)]
        let _waiter = RouteWaiterGuard::enter(&self.inner.route_waiters);
        loop {
            let changed = self.inner.route_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(route) = self.current_route(request_id).await {
                return route.into();
            }
            if self.inner.closed_without_reopen_waiter(request_id) {
                // The route checks and closed-marker read use separate locks, so
                // re-check active routes before reporting Closed: a route that
                // appeared after the first check must win. The same re-check
                // covers a RunSSE waiter that starts waiting while a closed
                // request_id is being reopened.
                if let Some(route) = self.current_route(request_id).await {
                    return route.into();
                }
                if self.inner.closed_without_reopen_waiter(request_id) {
                    return RouteWait::Closed;
                }
            }
            changed.await;
        }
    }

    pub fn finish_upstream(&self, request_id: String, generation: u64) {
        let registry = self.clone();
        tokio::spawn(async move {
            registry.release_upstream(&request_id, generation).await;
        });
    }

    #[cfg(test)]
    pub(crate) fn route_waiters(&self) -> usize {
        self.inner.route_waiters.load(Ordering::Relaxed)
    }

    pub async fn shutdown(&self) {
        self.inner.conversations.shutdown().await;
        let handles = std::mem::take(&mut *self.inner.local.lock().await);
        self.inner.upstream.lock().await.clear();
        self.inner.closed.lock().clear_all();
        for transport in handles.into_values() {
            transport.handle.disconnect().await;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                transport.handle.wait_transport_closed(),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::ModelInvocation,
        provider::{Provider, ProviderStream},
    };
    use tokio_util::sync::CancellationToken;

    struct UnusedProvider;

    impl Provider for UnusedProvider {
        fn stream(&self, _: ModelInvocation, _: CancellationToken) -> ProviderStream {
            panic!("upstream route tests do not start inference")
        }
    }

    async fn registry() -> (TransportRegistry, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            temp.path().join("state.db").display()
        ))
        .await
        .unwrap();
        let compiler =
            PromptCompiler::new(crate::cursor::prompting::PromptAssets::embedded().unwrap());
        let registry = TransportRegistry::new(store, Arc::new(UnusedProvider), compiler);
        (registry, temp)
    }

    #[tokio::test]
    async fn stale_release_after_route_removal_keeps_reopened_upstream_route() {
        let (registry, _temp) = registry().await;
        let first = registry.mark_upstream("reopened").await;
        assert!(registry.release_upstream("reopened", first).await);

        let second = registry.mark_upstream("reopened").await;
        assert!(second > first);
        assert!(!registry.release_upstream("reopened", first).await);
        assert!(registry.upstream("reopened").await);
    }

    #[tokio::test]
    async fn closed_route_waits_for_reopen_while_runsse_waiter_is_active() {
        let (registry, _temp) = registry().await;
        registry.mark_closed("reused");

        let sse = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.wait_route("reused").await })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while registry.route_waiters() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("RunSSE waiter must register");

        let mut heartbeat = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.wait_route_or_closed("reused").await })
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut heartbeat)
                .await
                .is_err(),
            "closed route heartbeat must wait while a new run is opening"
        );

        let generation = registry.mark_upstream("reused").await;
        assert_eq!(heartbeat.await.unwrap(), RouteWait::Upstream(generation));
        assert_eq!(sse.await.unwrap(), TransportRoute::Upstream(generation));
    }

    #[tokio::test]
    async fn orphan_upstream_routes_expire_without_an_attached_stream() {
        let (registry, _temp) = registry().await;
        let attached = registry.mark_upstream("attached").await;
        registry.mark_upstream_attached("attached", attached).await;
        registry.mark_upstream("orphan").await;
        {
            let mut upstream = registry.inner.upstream.lock().await;
            let expired = Instant::now() - UPSTREAM_ORPHAN_TTL - Duration::from_secs(1);
            for route in upstream.values_mut() {
                route.created_at = expired;
            }
        }

        registry.mark_upstream("fresh").await;

        assert!(!registry.upstream("orphan").await);
        assert!(registry.upstream("attached").await);
        assert!(registry.upstream("fresh").await);
        assert_eq!(
            registry.wait_route_or_closed("orphan").await,
            RouteWait::Closed
        );
    }

    #[test]
    fn closed_routes_expire_after_the_ttl() {
        let mut closed = ClosedRoutes::default();
        closed.retire("expired");
        closed.backdate(
            "expired",
            Instant::now() - CLOSED_ROUTE_TTL - Duration::from_secs(1),
        );
        closed.retire("fresh");

        assert!(!closed.contains("expired"));
        assert!(closed.contains("fresh"));
    }

    #[test]
    fn closed_routes_evict_oldest_entries_at_capacity() {
        let mut closed = ClosedRoutes::default();
        closed.retire("expired");
        closed.backdate(
            "expired",
            Instant::now() - CLOSED_ROUTE_TTL - Duration::from_secs(1),
        );
        closed.retire("oldest");
        closed.backdate(
            "oldest",
            Instant::now() - CLOSED_ROUTE_TTL + Duration::from_secs(60),
        );
        for index in 0..CLOSED_ROUTE_CAPACITY - 2 {
            closed.retire(&format!("route-{index}"));
        }
        assert_eq!(closed.entries.len(), CLOSED_ROUTE_CAPACITY);
        assert_eq!(closed.order.len(), CLOSED_ROUTE_CAPACITY);

        closed.retire("first-overflow");
        assert_eq!(closed.entries.len(), CLOSED_ROUTE_CAPACITY);
        assert_eq!(closed.order.len(), CLOSED_ROUTE_CAPACITY);
        assert!(!closed.entries.contains_key("expired"));
        assert!(closed.entries.contains_key("oldest"));

        closed.retire("second-overflow");
        assert_eq!(closed.entries.len(), CLOSED_ROUTE_CAPACITY);
        assert_eq!(closed.order.len(), CLOSED_ROUTE_CAPACITY);
        assert!(!closed.entries.contains_key("oldest"));
        assert!(closed.entries.contains_key("second-overflow"));
    }

    #[test]
    fn closed_routes_refreshing_and_clearing_keep_the_index_in_sync() {
        let mut closed = ClosedRoutes::default();
        closed.retire("reused");
        closed.retire("other");
        closed.retire("reused");
        assert_eq!(closed.entries.len(), 2);
        assert_eq!(closed.order.len(), 2);

        closed.clear("reused");
        assert_eq!(closed.entries.len(), 1);
        assert_eq!(closed.order.len(), 1);
        assert!(!closed.contains("reused"));
        assert!(closed.contains("other"));
    }

    #[tokio::test]
    async fn reopened_local_route_clears_the_closed_marker() {
        let (registry, _temp) = registry().await;
        let request_id = "reused-local";
        registry.mark_closed(request_id);
        assert_eq!(
            registry.wait_route_or_closed(request_id).await,
            RouteWait::Closed
        );

        let handle = registry
            .get_or_create_for_append(request_id, true)
            .await
            .unwrap();
        assert_eq!(
            registry.wait_route_or_closed(request_id).await,
            RouteWait::Local
        );

        handle.disconnect().await;
        let deadline = Instant::now() + Duration::from_secs(1);
        while registry.local(request_id).await.is_some() {
            assert!(
                Instant::now() < deadline,
                "local route must close after disconnect"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            registry.wait_route_or_closed(request_id).await,
            RouteWait::Closed
        );
    }

    #[tokio::test]
    async fn active_local_route_wins_over_a_stale_closed_marker() {
        let (registry, _temp) = registry().await;
        let request_id = "stale-closed-marker";
        let handle = registry
            .get_or_create_for_append(request_id, true)
            .await
            .unwrap();
        registry.mark_closed(request_id);

        assert_eq!(
            registry.wait_route_or_closed(request_id).await,
            RouteWait::Local
        );
        handle.disconnect().await;
    }
}
