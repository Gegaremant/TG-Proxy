use crate::cfproxy::{
    acquire_cfproxy_attempt_slot, cfproxy_429_cooldown_remaining, clear_cfproxy_429_cooldown,
    mark_cfproxy_429_cooldown,
};
use crate::ldebug;
use crate::ws::{ws_connect_full_opts, RawWebSocket};
use futures_util::{stream::FuturesUnordered, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: f64 = 4.0;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(9);
const ROUTE_COOLDOWN: Duration = Duration::from_secs(30);
const SEARCH_COOLDOWN: Duration = Duration::from_secs(3);
const PARALLEL_ATTEMPTS: usize = 3;

type Route = (String, bool);

#[derive(Default)]
struct DcRoutes {
    preferred: Mutex<Option<Route>>,
    failures: Mutex<HashMap<Route, RouteFailure>>,
    search: tokio::sync::Mutex<Option<Instant>>,
}

struct RouteFailure {
    retry_after: Instant,
    timed_out: bool,
}

#[derive(Default)]
pub(crate) struct CfWebSocket {
    routes: Mutex<HashMap<i32, Arc<DcRoutes>>>,
}

impl CfWebSocket {
    fn routes_for(&self, dc: i32) -> Arc<DcRoutes> {
        self.routes.lock().entry(dc).or_default().clone()
    }

    pub fn prefers_tls(&self, dc: i32) -> bool {
        self.routes_for(dc)
            .preferred
            .lock()
            .as_ref()
            .is_none_or(|route| route.1)
    }

    pub fn tls_in_cooldown(&self, dc: i32, name: &str) -> bool {
        !cfproxy_429_cooldown_remaining(name).is_zero()
            || self
                .routes_for(dc)
                .failures
                .lock()
                .get(&(name.to_owned(), true))
                .is_some_and(|failure| failure.timed_out && Instant::now() < failure.retry_after)
    }

    pub async fn connect(
        &self,
        dc: i32,
        domains: &[String],
        secure: bool,
        relay_init: &[u8],
    ) -> Option<RawWebSocket> {
        let routes = self.routes_for(dc);
        let mut tried = None;
        loop {
            let preferred = routes.preferred.lock().clone();
            if let Some(route) = preferred.filter(|route| {
                (secure || !route.1) && domains.contains(&route.0) && tried.as_ref() != Some(route)
            }) {
                if let Some(ws) = routes.dial(dc, &route, relay_init).await {
                    return Some(ws);
                }
                tried = Some(route);
                continue;
            }

            let mut retry_after = routes.search.lock().await;
            let preferred = routes.preferred.lock().clone();
            if preferred.as_ref().is_some_and(|route| {
                (secure || !route.1) && domains.contains(&route.0) && tried.as_ref() != Some(route)
            }) {
                // The previous search found a working route. Clients can dial it in parallel.
                continue;
            }
            if retry_after.is_some_and(|until| Instant::now() < until) {
                return None;
            }

            let tls_first = secure && preferred.as_ref().is_none_or(|route| route.1);
            let mut candidates = Vec::with_capacity(domains.len() * 2);
            for name in domains {
                candidates.push((name.clone(), tls_first));
                if secure {
                    candidates.push((name.clone(), !tls_first));
                }
            }
            let mut candidates = candidates
                .into_iter()
                .filter(|route| tried.as_ref() != Some(route));
            let search = async {
                let mut attempts = FuturesUnordered::new();
                for route in candidates.by_ref().take(PARALLEL_ATTEMPTS) {
                    attempts.push(routes.dial_candidate(dc, route, relay_init));
                }
                while let Some(result) = attempts.next().await {
                    if result.is_some() {
                        return result;
                    }
                    if let Some(route) = candidates.next() {
                        attempts.push(routes.dial_candidate(dc, route, relay_init));
                    }
                }
                None
            };
            if let Ok(Some((ws, route))) = tokio::time::timeout(SEARCH_TIMEOUT, search).await {
                crate::balancer::BALANCER
                    .write()
                    .update_domain_for_dc(dc, &route.0);
                *routes.preferred.lock() = Some(route);
                *retry_after = None;
                return Some(ws);
            }
            *retry_after = Some(Instant::now() + SEARCH_COOLDOWN);
            return None;
        }
    }
}

impl DcRoutes {
    async fn dial_candidate(
        &self,
        dc: i32,
        route: Route,
        relay_init: &[u8],
    ) -> Option<(RawWebSocket, Route)> {
        let ws = self.dial(dc, &route, relay_init).await?;
        Some((ws, route))
    }

    async fn dial(&self, dc: i32, route: &Route, relay_init: &[u8]) -> Option<RawWebSocket> {
        let (name, tls) = route;
        let _permit = acquire_cfproxy_attempt_slot().await?;
        if self
            .failures
            .lock()
            .get(route)
            .is_some_and(|failure| Instant::now() < failure.retry_after)
            || !cfproxy_429_cooldown_remaining(name).is_zero()
        {
            return None;
        }
        let host = format!("kws{dc}.{name}");
        let result = async {
            let ws = ws_connect_full_opts("", &host, "/apiws", CONNECT_TIMEOUT, None, Some(*tls))
                .await?;
            ws.send(relay_init).await?;
            Ok::<_, crate::ws::WsError>(ws)
        }
        .await;
        match result {
            Ok(ws) => {
                self.failures.lock().remove(route);
                clear_cfproxy_429_cooldown(name);
                Some(ws)
            }
            Err(error) => {
                let mut failures = self.failures.lock();
                let now = Instant::now();
                if failures
                    .get(route)
                    .is_none_or(|failure| now >= failure.retry_after)
                {
                    failures.retain(|_, failure| now < failure.retry_after);
                    failures.insert(
                        route.clone(),
                        RouteFailure {
                            retry_after: now + ROUTE_COOLDOWN,
                            timed_out: error.is_timeout(),
                        },
                    );
                    if error.handshake_status() == Some(429) {
                        mark_cfproxy_429_cooldown(name, &error);
                    }
                    ldebug!(
                        "CF WebSocket DC{} failed (host={} tls={}): {}",
                        dc,
                        host,
                        tls,
                        error.compact()
                    );
                }
                None
            }
        }
    }
}
