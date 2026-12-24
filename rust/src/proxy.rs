use crate::cf_websocket::CfWebSocket;
use crate::cfproxy::refresh_cfproxy_domains;
use crate::config::*;
use crate::crypto::*;
use crate::faketls;
use crate::ws::*;
use crate::{ldebug, linfo, lwarn};
use byteorder::{ByteOrder, LittleEndian};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

// ---------------------------------------------------------------------------
// Fronting flag — proxy/pool.py::_WsPool.try_fronting_first.
// В оригинале starts False: сначала пробуем прямое WS-соединение.
// ---------------------------------------------------------------------------

static TRY_FRONTING_FIRST: AtomicBool = AtomicBool::new(false);

pub fn ws_pool_fronting_first() -> bool {
    TRY_FRONTING_FIRST.load(Ordering::Relaxed)
}

pub fn set_ws_pool_fronting_first(v: bool) {
    TRY_FRONTING_FIRST.store(v, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

pub fn resolve_configured_target(dc: i32, is_media: bool) -> Option<String> {
    let map = DC_OPT.read();
    if is_media {
        if let Some(t) = map.get(&(-dc)) {
            if !t.is_empty() {
                return Some(t.clone());
            }
        }
    }
    if let Some(t) = map.get(&dc) {
        if !t.is_empty() {
            return Some(t.clone());
        }
    }
    None
}

pub fn resolve_fallback_target(dc: i32, _is_media: bool, is_test: bool) -> String {
    if is_test {
        DC_TEST_IPS
            .get(&dc)
            .map(|s| s.to_string())
            .unwrap_or_default()
    } else {
        DC_DEFAULT_IPS
            .get(&dc)
            .map(|s| s.to_string())
            .unwrap_or_default()
    }
}

pub fn ws_domains(dc: i32, is_media: bool) -> Vec<String> {
    let mut effective_dc = dc;
    if let Some(o) = DC_OVERRIDES.get(&dc) {
        effective_dc = *o;
    }
    if is_media {
        vec![
            format!("kws{}-1.web.telegram.org", effective_dc),
            format!("kws{}.web.telegram.org", effective_dc),
        ]
    } else {
        // utils.py::ws_domains — для обычных (не media) соединений только
        // один домен: kws{dc}.web.telegram.org
        vec![format!("kws{}.web.telegram.org", effective_dc)]
    }
}

pub fn ws_path_for(is_test: bool) -> &'static str {
    if is_test {
        WS_PATH_TEST
    } else {
        WS_PATH
    }
}

pub fn media_tag(is_media: bool) -> &'static str {
    if is_media {
        " media"
    } else {
        ""
    }
}

pub fn is_media_int(b: bool) -> i32 {
    if b {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// WsPool — порт proxy/pool.py::_WsPool
// refilling-backoff (1s..3600s), rotation протухших, fronting-first.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct DcSlot {
    pub dc: i32,
    pub is_media: i32,
    // pool.py::_WsPool: key = (dc, is_media, is_test_dc)
    pub is_test: i32,
}

pub struct PoolEntry {
    pub ws: RawWebSocket,
    pub created: f64, // monotonic, как time.monotonic() в оригинале
}

struct SlotState {
    queue: Mutex<VecDeque<PoolEntry>>,
    refilling: AtomicI32,
}

pub struct WsPool {
    slots: Mutex<HashMap<DcSlot, Arc<SlotState>>>,
    rotating: Mutex<HashSet<DcSlot>>,
    refill_failures: Mutex<HashMap<DcSlot, (u32, f64)>>,
    cancel_token: CancellationToken,
    tasks: TaskTracker,
}

impl WsPool {
    pub fn new(cancel_token: CancellationToken) -> WsPool {
        WsPool {
            slots: Mutex::new(HashMap::new()),
            rotating: Mutex::new(HashSet::new()),
            refill_failures: Mutex::new(HashMap::new()),
            cancel_token,
            tasks: TaskTracker::new(),
        }
    }

    async fn get_slot(&self, slot: DcSlot) -> Arc<SlotState> {
        let mut map = self.slots.lock().await;
        map.entry(slot)
            .or_insert_with(|| {
                Arc::new(SlotState {
                    queue: Mutex::new(VecDeque::with_capacity(16)),
                    refilling: AtomicI32::new(0),
                })
            })
            .clone()
    }

    pub async fn get(
        self: &Arc<Self>,
        dc: i32,
        is_media: bool,
        is_test: bool,
    ) -> Option<RawWebSocket> {
        if POOL_SIZE.load(Ordering::Relaxed) <= 0 {
            return None;
        }
        let slot = DcSlot {
            dc,
            is_media: is_media_int(is_media),
            is_test: is_media_int(is_test),
        };
        let state = self.get_slot(slot).await;
        let now = now_monotonic();

        let mut ws: Option<RawWebSocket> = None;
        {
            let mut q = state.queue.lock().await;
            while let Some(entry) = q.pop_front() {
                let age = now - entry.created;
                if age >= WS_POOL_REUSE_MAX_AGE || entry.ws.is_closed() {
                    continue;
                }
                STATS.pool_hits.fetch_add(1, Ordering::Relaxed);
                ldebug!(
                    "WS pool hit DC{}{} (age={:.1}s, left={})",
                    dc,
                    if is_media { "m" } else { "" },
                    age,
                    q.len()
                );
                ws = Some(entry.ws);
                break;
            }
            if ws.is_none() {
                STATS.pool_misses.fetch_add(1, Ordering::Relaxed);
            }
        }

        ws
    }

    async fn schedule_refill(
        self: &Arc<Self>,
        slot: DcSlot,
        target_ip: String,
        domains: Vec<String>,
    ) {
        // Backoff как в оригинале: не раньше _refill_after.
        {
            let failures = self.refill_failures.lock().await;
            if let Some((_, after)) = failures.get(&slot) {
                if now_monotonic() < *after {
                    return;
                }
            }
        }
        let state = self.get_slot(slot).await;
        if state
            .refilling
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        // pool_size <= 0 — преконнект отключён (как pool_size=0 в оригинале).
        if POOL_SIZE.load(Ordering::Relaxed) <= 0 {
            state.refilling.store(0, Ordering::SeqCst);
            return;
        }
        let pool = self.clone();
        spawn_refill_task(pool, slot, state, target_ip, domains);
    }

    async fn refill(
        self: Arc<Self>,
        slot: DcSlot,
        state: Arc<SlotState>,
        target_ip: String,
        domains: Vec<String>,
    ) {
        let _guard = RefillGuard {
            state: state.clone(),
        };
        let cur_len = state.queue.lock().await.len();
        let pool_sz = POOL_SIZE.load(Ordering::Relaxed).max(0) as usize;
        if cur_len >= pool_sz || pool_sz == 0 {
            return;
        }
        let needed = pool_sz - cur_len;

        let mut connected = 0;
        {
            use futures_util::{stream::FuturesUnordered, StreamExt};
            let mut attempts: FuturesUnordered<_> = (0..needed)
                .map(|_| {
                    connect_one_ws_full(
                        &target_ip,
                        &domains,
                        ws_path_for(slot.is_test != 0),
                        WS_POOL_CONNECT_TIMEOUT,
                    )
                })
                .collect();
            while let Some(result) = attempts.next().await {
                if let Some(ws) = result {
                    let now = now_monotonic();
                    let mut q = state.queue.lock().await;
                    if q.len() < pool_sz {
                        q.push_back(PoolEntry { ws, created: now });
                        connected += 1;
                    }
                }
            }
        }

        if connected > 0 {
            self.report_success(slot.dc, slot.is_media != 0, slot.is_test != 0)
                .await;
            self.schedule_rotation(slot, target_ip, domains).await;
        } else {
            // Экспоненциальный backoff 1s..3600s как в оригинале.
            let mut failures = self.refill_failures.lock().await;
            let count = failures.get(&slot).map(|(c, _)| *c).unwrap_or(0) + 1;
            let shift = (count - 1).min(12);
            let delay = (WS_POOL_REFILL_BACKOFF_INITIAL * (2u64.pow(shift) as f64))
                .min(WS_POOL_REFILL_BACKOFF_MAX);
            let retry_at = now_monotonic() + delay;
            failures.insert(slot, (count, retry_at));
            drop(failures);
            ldebug!(
                "WS pool refill failed for DC{}{}, retry in {:.0}s",
                slot.dc,
                if slot.is_media != 0 { "m" } else { "" },
                delay
            );
            // Даже при нуле подключений ротация должна жить и разбудить пул
            // в момент окончания backoff (pool.py::_rotate крутится всегда).
            self.schedule_rotation(slot, target_ip, domains).await;
        }
        ldebug!(
            "WS pool refilled DC{}{}: {} ready",
            slot.dc,
            if slot.is_media != 0 { "m" } else { "" },
            state.queue.lock().await.len()
        );
    }

    pub async fn report_success(&self, dc: i32, is_media: bool, is_test: bool) {
        let slot = DcSlot {
            dc,
            is_media: is_media_int(is_media),
            is_test: is_media_int(is_test),
        };
        self.refill_failures.lock().await.remove(&slot);
    }

    async fn schedule_rotation(
        self: &Arc<Self>,
        slot: DcSlot,
        target_ip: String,
        domains: Vec<String>,
    ) {
        {
            let mut rotating = self.rotating.lock().await;
            if rotating.contains(&slot) {
                return;
            }
            rotating.insert(slot);
        }
        let pool = self.clone();
        let cancel = self.cancel_token.clone();
        spawn_rotate_task(pool, slot, target_ip, domains, cancel);
    }

    async fn rotate(
        self: Arc<Self>,
        slot: DcSlot,
        target_ip: String,
        domains: Vec<String>,
        cancel: CancellationToken,
    ) {
        loop {
            // Спим до ближайшего протухания, но не реже CHECK_INTERVAL.
            let sleep_dur = {
                let map = self.slots.lock().await;
                let failures = self.refill_failures.lock().await;
                let now = now_monotonic();
                // pool.py::_rotate: wake_at = min(now+5s, ближайшее протухание,
                // refill backoff). Пустая очередь НЕ останавливает ротацию.
                let mut wake_at = now + WS_POOL_CHECK_INTERVAL;
                if let Some(state) = map.get(&slot) {
                    let q = state.queue.lock().await;
                    let min_expires = q
                        .iter()
                        .map(|e| e.created + WS_POOL_REUSE_MAX_AGE)
                        .fold(f64::INFINITY, f64::min);
                    if min_expires.is_finite() {
                        wake_at = wake_at.min(min_expires);
                    }
                }
                if let Some((_, after)) = failures.get(&slot).filter(|(_, after)| *after > now) {
                    wake_at = wake_at.min(*after);
                }
                (wake_at - now).clamp(0.0, WS_POOL_CHECK_INTERVAL)
            };
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs_f64(sleep_dur)) => {}
            }

            let now = now_monotonic();
            let expired_count: usize;
            let ready_count: usize;
            {
                let map = self.slots.lock().await;
                let state = match map.get(&slot) {
                    Some(s) => s.clone(),
                    None => break,
                };
                let mut q = state.queue.lock().await;
                let mut ready = VecDeque::with_capacity(q.len());
                let mut expired = Vec::new();
                while let Some(e) = q.pop_front() {
                    if now - e.created >= WS_POOL_REUSE_MAX_AGE || e.ws.is_closed() {
                        expired.push(e.ws);
                    } else {
                        ready.push_back(e);
                    }
                }
                expired_count = expired.len();
                *q = ready;
                ready_count = q.len();
            }
            if expired_count > 0 {
                ldebug!(
                    "WS pool rotated DC{}{}: {} stale, {} ready",
                    slot.dc,
                    if slot.is_media != 0 { "m" } else { "" },
                    expired_count,
                    ready_count
                );
            }
            let pool_sz = POOL_SIZE.load(Ordering::Relaxed).max(0) as usize;
            // ready_count == 0 не завершает ротацию: пул должен пополниться
            // через schedule_refill (с учётом backoff) и продолжить жить.
            if ready_count < pool_sz {
                self.schedule_refill(slot, target_ip.clone(), domains.clone())
                    .await;
            }
        }
        self.rotating.lock().await.remove(&slot);
    }

    pub async fn warmup(self: &Arc<Self>, dc_opt_map: &HashMap<i32, String>) {
        let mut ndcs = 0;
        for (dc, target_ip) in dc_opt_map {
            if target_ip.is_empty() {
                continue;
            }
            ndcs += 1;
            for is_media in [false, true] {
                let domains = ws_domains(*dc, is_media);
                let slot = DcSlot {
                    dc: *dc,
                    is_media: is_media_int(is_media),
                    is_test: 0,
                };
                self.schedule_refill(slot, target_ip.clone(), domains).await;
            }
        }
        if ndcs > 0 {
            ldebug!("WS pool warmup started for {} DC(s)", ndcs);
        }
    }

    pub async fn idle_count(&self) -> usize {
        let map = self.slots.lock().await;
        let mut count = 0;
        for s in map.values() {
            count += s.queue.lock().await.len();
        }
        count
    }

    pub async fn close_all(&self) {
        let map = self.slots.lock().await;
        for s in map.values() {
            let mut q = s.queue.lock().await;
            q.clear();
        }
    }

    pub async fn reset(&self) {
        self.close_all().await;
        self.slots.lock().await.clear();
        self.rotating.lock().await.clear();
        self.refill_failures.lock().await.clear();
        // pool.py::_WsPool.reset(): try_fronting_first = False
        set_ws_pool_fronting_first(false);
    }
}

// RefillGuard снимает флаг refilling при выходе (аналог finally: discard).
struct RefillGuard {
    state: Arc<SlotState>,
}
impl Drop for RefillGuard {
    fn drop(&mut self) {
        self.state.refilling.store(0, Ordering::SeqCst);
    }
}

// Синхронные спавн-хелперы: разрывают цикл типов async-future
// (schedule_refill → refill → schedule_rotation → rotate → schedule_refill),
// о который спотыкается rustc (E0391). Sync-fn не вкладывает future одной
// async-функции в другую — внутри только JoinHandle.
fn spawn_refill_task(
    pool: Arc<WsPool>,
    slot: DcSlot,
    state: Arc<SlotState>,
    target_ip: String,
    domains: Vec<String>,
) {
    let tasks = pool.tasks.clone();
    tasks.spawn(async move {
        let cancel = pool.cancel_token.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            _ = pool.refill(slot, state, target_ip, domains) => {},
        }
    });
}

fn spawn_rotate_task(
    pool: Arc<WsPool>,
    slot: DcSlot,
    target_ip: String,
    domains: Vec<String>,
    cancel: CancellationToken,
) {
    let tasks = pool.tasks.clone();
    tasks.spawn(async move {
        pool.rotate(slot, target_ip, domains, cancel).await;
    });
}

// ---------------------------------------------------------------------------
// CfWorkerPool — порт proxy/pool.py::_CfWorkerPool
// ---------------------------------------------------------------------------

pub struct CfWorkerEntry {
    pub ws: RawWebSocket,
    pub created: f64,
    pub worker_domain: String,
}

pub struct CfWorkerPool {
    idle: Mutex<HashMap<i32, VecDeque<CfWorkerEntry>>>,
    rotating: Mutex<HashMap<i32, Arc<tokio::sync::Notify>>>,
    exhausted_until: Mutex<HashMap<String, f64>>,
    try_tls_first: AtomicBool,
    cancel_token: CancellationToken,
    tasks: TaskTracker,
}

impl CfWorkerPool {
    pub fn new(cancel_token: CancellationToken) -> CfWorkerPool {
        CfWorkerPool {
            idle: Mutex::new(HashMap::new()),
            rotating: Mutex::new(HashMap::new()),
            exhausted_until: Mutex::new(HashMap::new()),
            try_tls_first: AtomicBool::new(true),
            cancel_token,
            tasks: TaskTracker::new(),
        }
    }

    pub async fn get(
        self: &Arc<Self>,
        dc: i32,
        fallback_dst: String,
        worker_domains: Vec<String>,
    ) -> Option<(RawWebSocket, String)> {
        if POOL_SIZE.load(Ordering::Relaxed) <= 0 || worker_domains.is_empty() {
            return None;
        }
        let now = now_monotonic();
        let entry = {
            let mut map = self.idle.lock().await;
            let bucket = map.entry(dc).or_insert_with(VecDeque::new);
            let mut hit = None;
            while let Some(e) = bucket.pop_front() {
                if now - e.created >= CF_WORKER_POOL_MAX_AGE || e.ws.is_closed() {
                    continue;
                }
                hit = Some(e);
                break;
            }
            hit
        };
        self.schedule_rotation(dc, fallback_dst, worker_domains)
            .await;
        match entry {
            Some(e) => {
                STATS.cf_pool_hits.fetch_add(1, Ordering::Relaxed);
                ldebug!(
                    "CF worker pool hit DC{} via {} (age={:.1}s)",
                    dc,
                    e.worker_domain,
                    now - e.created
                );
                Some((e.ws, e.worker_domain))
            }
            None => {
                STATS.cf_pool_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    async fn schedule_rotation(
        self: &Arc<Self>,
        dc: i32,
        fallback_dst: String,
        worker_domains: Vec<String>,
    ) {
        let mut rotating = self.rotating.lock().await;
        if let Some(wake) = rotating.get(&dc) {
            wake.notify_one();
            return;
        }
        let wake = Arc::new(tokio::sync::Notify::new());
        rotating.insert(dc, wake.clone());
        let pool = self.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = pool.cancel_token.cancelled() => {},
                _ = pool.rotate(dc, &fallback_dst, &worker_domains, &wake) => {},
            }
        });
    }

    async fn rotate(&self, dc: i32, dst: &str, domains: &[String], wake: &tokio::sync::Notify) {
        let mut failures = 0;
        let mut retry_after: f64 = 0.0;
        loop {
            let now = now_monotonic();
            let target =
                CF_WORKER_PER_DC_LIMIT.min(POOL_SIZE.load(Ordering::Relaxed).max(0) as usize);
            let (ready, max_wait) = {
                let mut idle = self.idle.lock().await;
                let bucket = idle.entry(dc).or_default();
                bucket.retain(|entry| {
                    target > 0
                        && now - entry.created < CF_WORKER_POOL_MAX_AGE
                        && !entry.ws.is_closed()
                });
                let max_wait = bucket.front().map_or(WS_POOL_CHECK_INTERVAL, |entry| {
                    (entry.created + CF_WORKER_POOL_MAX_AGE - now).min(WS_POOL_CHECK_INTERVAL)
                });
                (bucket.len(), max_wait)
            };
            let mut wait = max_wait;
            if ready < target {
                let available_at = self.first_available(domains, now).await;
                let due = if available_at > now {
                    available_at
                } else {
                    retry_after
                };
                if due <= now {
                    if let Some((ws, worker_domain)) = self.connect_one(domains, dst, dc, 8.0).await
                    {
                        self.idle
                            .lock()
                            .await
                            .entry(dc)
                            .or_default()
                            .push_back(CfWorkerEntry {
                                ws,
                                created: now_monotonic(),
                                worker_domain,
                            });
                        failures = 0;
                        retry_after = 0.0;
                        continue;
                    }
                    let now = now_monotonic();
                    let available_at = self.first_available(domains, now).await;
                    if available_at > now {
                        retry_after = available_at;
                    } else {
                        let delay = (WS_POOL_REFILL_BACKOFF_INITIAL * 2_f64.powi(failures.min(12)))
                            .min(WS_POOL_REFILL_BACKOFF_MAX);
                        failures += 1;
                        retry_after = now + delay;
                    }
                    wait = wait.min(retry_after - now);
                } else {
                    wait = wait.min(due - now);
                }
            }
            tokio::select! {
                _ = wake.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {},
            }
        }
    }

    async fn first_available(&self, domains: &[String], now: f64) -> f64 {
        let exhausted = self.exhausted_until.lock().await;
        domains
            .iter()
            .map(|domain| exhausted.get(domain).copied().unwrap_or(now))
            .fold(f64::INFINITY, f64::min)
    }

    async fn connect_one(
        &self,
        worker_domains: &[String],
        fallback_dst: &str,
        dc: i32,
        timeout: f64,
    ) -> Option<(RawWebSocket, String)> {
        let allow_tls = !DISABLE_SECURE.load(Ordering::Relaxed);
        let first = self.try_tls_first.load(Ordering::Relaxed);
        let modes: &[bool] = if allow_tls {
            &[first, !first]
        } else {
            &[false]
        };
        let query = format!("dst={}&dc={}", fallback_dst, dc);
        let path = format!("/apiws?{}", query);
        for worker_domain in self.available_domains(worker_domains).await {
            for (index, &tls) in modes.iter().enumerate() {
                match ws_connect_full_opts("", &worker_domain, &path, timeout, None, Some(tls))
                    .await
                {
                    Ok(ws) => {
                        self.try_tls_first.store(tls, Ordering::Relaxed);
                        return Some((ws, worker_domain));
                    }
                    Err(error) => {
                        ldebug!(
                            "CF worker DC{} via {} failed (tls={}): {}",
                            dc,
                            worker_domain,
                            tls,
                            error.compact()
                        );
                        if !error.is_timeout() || index + 1 == modes.len() {
                            self.report_failure(&worker_domain, &error).await;
                            break;
                        }
                    }
                }
            }
        }
        None
    }

    async fn available_domains(&self, worker_domains: &[String]) -> Vec<String> {
        let now = now_monotonic();
        let mut exhausted = self.exhausted_until.lock().await;
        let mut domains = Vec::new();
        let mut seen = HashSet::new();
        for domain in worker_domains {
            if !seen.insert(domain) {
                continue;
            }
            if let Some(until) = exhausted.get(domain) {
                if *until > now {
                    continue;
                }
            }
            exhausted.remove(domain);
            domains.push(domain.clone());
        }
        drop(exhausted);
        // random.shuffle как в оригинале.
        {
            use rand::seq::SliceRandom;
            let mut rng = rand::rng();
            domains.shuffle(&mut rng);
        }
        domains
    }

    async fn report_failure(&self, domain: &str, error: &WsError) {
        let delay = match error {
            WsError::Handshake(h) if h.status_code == 429 => {
                86400.0 - now_unix_f64().rem_euclid(86400.0)
            }
            WsError::Handshake(h) if h.status_code >= 500 => 60.0,
            WsError::Io(_) | WsError::Dns(_) | WsError::Timeout => 60.0,
            _ => return,
        };
        let now = now_monotonic();
        let mut exhausted = self.exhausted_until.lock().await;
        if exhausted.get(domain).is_some_and(|until| *until > now) {
            return;
        }
        exhausted.insert(domain.to_owned(), now + delay);
        lwarn!(
            "CF worker {} paused for {:.0}s: {}",
            domain,
            delay,
            error.compact()
        );
    }

    pub async fn warmup(self: &Arc<Self>, dc_opt_map: &HashMap<i32, String>) {
        let worker_domains = CF_WORKER_DOMAINS.read().clone();
        if worker_domains.is_empty() || POOL_SIZE.load(Ordering::Relaxed) <= 0 {
            return;
        }
        // CF worker греем только для DC, которых НЕТ в прямых редиректах.
        let fallbacks: Vec<(i32, String)> = DC_DEFAULT_IPS
            .iter()
            .filter(|(dc, _)| !dc_opt_map.contains_key(dc))
            .map(|(dc, ip)| (*dc, ip.to_string()))
            .collect();
        if fallbacks.is_empty() {
            return;
        }
        for (dc, fallback_dst) in &fallbacks {
            self.schedule_rotation(*dc, fallback_dst.clone(), worker_domains.clone())
                .await;
        }
        linfo!(
            "CF worker pool warmup started for {} DC(s)",
            fallbacks.len()
        );
    }

    pub async fn close_all(&self) {
        let mut map = self.idle.lock().await;
        for bucket in map.values_mut() {
            bucket.clear();
        }
    }

    pub async fn reset(&self) {
        self.close_all().await;
        self.idle.lock().await.clear();
        self.rotating.lock().await.clear();
        self.exhausted_until.lock().await.clear();
    }
}

// ---------------------------------------------------------------------------
// Shared pools (WS + CF worker) — один Arc на соединение.
// ---------------------------------------------------------------------------

pub struct ProxyPools {
    pub ws: Arc<WsPool>,
    pub cf_worker: Arc<CfWorkerPool>,
    cf_ws: CfWebSocket,
    h2: Option<Arc<crate::cf_h2::CfH2Pool>>,
    direct_dials: parking_lot::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    route_warning_after: parking_lot::Mutex<HashMap<DcKey, f64>>,
    tcp_backoff: parking_lot::Mutex<HashMap<(std::net::IpAddr, u16), Arc<Mutex<TcpBackoff>>>>,
}

impl ProxyPools {
    pub fn new(cancel_token: CancellationToken) -> Self {
        ProxyPools {
            ws: Arc::new(WsPool::new(cancel_token.clone())),
            cf_worker: Arc::new(CfWorkerPool::new(cancel_token)),
            cf_ws: CfWebSocket::default(),
            h2: H2_ENABLED
                .load(Ordering::Relaxed)
                .then(|| Arc::new(crate::cf_h2::CfH2Pool::new())),
            direct_dials: parking_lot::Mutex::new(HashMap::new()),
            route_warning_after: parking_lot::Mutex::new(HashMap::new()),
            tcp_backoff: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    pub async fn warmup(&self, dc_opt_map: &HashMap<i32, String>) {
        self.ws.warmup(dc_opt_map).await;
        self.cf_worker.warmup(dc_opt_map).await;
    }

    pub async fn close(&self) {
        self.ws.tasks.close();
        self.cf_worker.tasks.close();
        tokio::join!(self.ws.tasks.wait(), self.cf_worker.tasks.wait());
        self.ws.reset().await;
        self.cf_worker.reset().await;
        if let Some(pool) = &self.h2 {
            pool.close().await;
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP transport detection
// ---------------------------------------------------------------------------

pub fn is_http_transport(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    &data[..4] == b"POST"
        || &data[..3] == b"GET"
        || &data[..4] == b"HEAD"
        || (data.len() >= 7 && &data[..7] == b"OPTIONS")
}

// ---------------------------------------------------------------------------
// Bridge WS — generic core + TcpStream wrapper.
// Сессионная статистика как в bridge_ws_reencrypt оригинала.
// ---------------------------------------------------------------------------

pub async fn bridge_ws<R, W>(
    conn_read: R,
    conn_write: W,
    ws: RawWebSocket,
    label: String,
    dc: i32,
    is_media: bool,
    mut splitter: Option<MsgSplitter>,
    mut clt_dec: TrackedStream,
    mut clt_enc: TrackedStream,
    mut tg_enc: TrackedStream,
    mut tg_dec: TrackedStream,
    cancel_token: CancellationToken,
) where
    R: AsyncReadExt + Unpin + Send + 'static,
    W: AsyncWriteExt + Unpin + Send + 'static,
{
    let dc_tag = format!("DC{}{}", dc, if is_media { "m" } else { "" });
    let last_activity = parking_lot::Mutex::new(std::time::Instant::now());
    let start = now_monotonic();

    let mut conn_read = conn_read;
    let mut conn_write = conn_write;

    // ping keepalive (мобильное улучшение поверх оригинала).
    let ping = async {
        let mut interval = tokio::time::interval(BRIDGE_PING_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let idle = last_activity.lock().elapsed();
            if idle >= BRIDGE_PING_INTERVAL && ws.send_ping().await.is_err() {
                break;
            }
        }
    };

    // up: client -> ws
    let mut up_bytes = 0;
    let mut up_packets = 0;
    let mut down_bytes = 0;
    let mut down_packets = 0;
    let close_reason = {
        let up = async {
            let mut buf = vec![0u8; WS_BRIDGE_CHUNK_SIZE];
            loop {
                let read_res =
                    tokio::time::timeout(BRIDGE_READ_TIMEOUT, conn_read.read(&mut buf)).await;
                let n = match read_res {
                    Ok(Ok(0)) => {
                        // EOF: flush splitter tail
                        if let Some(sp) = splitter.as_mut() {
                            let tail = sp.flush();
                            if !tail.is_empty() {
                                let r = if tail.len() > 1 {
                                    ws.send_batch(&tail).await
                                } else {
                                    ws.send(&tail[0]).await
                                };
                                if r.is_err() {
                                    return "upstream: send_failed".to_string();
                                }
                            }
                        }
                        return "client: EOF".to_string();
                    }
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => {
                        return format!("client: {}", e.kind());
                    }
                    Err(_) => {
                        return "client: timeout".to_string();
                    }
                };

                let chunk = &mut buf[..n];
                STATS.bytes_up.fetch_add(n as i64, Ordering::Relaxed);
                up_bytes += n as i64;
                up_packets += 1;
                *last_activity.lock() = std::time::Instant::now();

                clt_dec.xor(chunk);
                tg_enc.xor(chunk);

                let send_err = {
                    if let Some(sp) = splitter.as_mut() {
                        let parts = sp.split(chunk);
                        if parts.len() > 1 {
                            ws.send_batch(&parts).await.is_err()
                        } else if parts.len() == 1 {
                            ws.send(&parts[0]).await.is_err()
                        } else {
                            false
                        }
                    } else {
                        ws.send(chunk).await.is_err()
                    }
                };
                if send_err {
                    return "upstream: send_failed".to_string();
                }
            }
        };

        // down: ws -> client
        let down = async {
            loop {
                let mut data = match ws.recv_with_timeout(BRIDGE_READ_TIMEOUT).await {
                    Ok(d) => d,
                    Err(WsError::Timeout) => {
                        return "upstream: timeout".to_string();
                    }
                    Err(_) => {
                        return "upstream: ws_close".to_string();
                    }
                };
                let n = data.len();
                STATS.bytes_down.fetch_add(n as i64, Ordering::Relaxed);
                down_bytes += n as i64;
                down_packets += 1;
                *last_activity.lock() = std::time::Instant::now();

                tg_dec.xor(&mut data);
                clt_enc.xor(&mut data);
                if conn_write.write_all(&data).await.is_err() {
                    return "client: write_failed".to_string();
                }
            }
        };
        tokio::select! {
            _ = cancel_token.cancelled() => return,
            reason = up => reason,
            reason = down => reason,
            _ = ping => "upstream: ping failed".to_string(),
        }
    };
    let elapsed = now_monotonic() - start;
    ldebug!(
        "[{}] {} WS session closed ({}): ^{}{} ({} pkts) v{}{} ({} pkts) in {:.1}s",
        label,
        dc_tag,
        close_reason,
        human_bytes(up_bytes),
        "",
        up_packets,
        human_bytes(down_bytes),
        "",
        down_packets,
        elapsed
    );

    ws.close().await;
}

/// Совместимость: bridge по TcpStream (разрезаем внутри).
pub async fn bridge_ws_stream(
    conn: TcpStream,
    ws: RawWebSocket,
    label: String,
    dc: i32,
    is_media: bool,
    splitter: Option<MsgSplitter>,
    clt_dec: TrackedStream,
    clt_enc: TrackedStream,
    tg_enc: TrackedStream,
    tg_dec: TrackedStream,
    cancel_token: CancellationToken,
) {
    let (conn_read, conn_write) = tokio::io::split(conn);
    bridge_ws(
        conn_read,
        conn_write,
        ws,
        label,
        dc,
        is_media,
        splitter,
        clt_dec,
        clt_enc,
        tg_enc,
        tg_dec,
        cancel_token,
    )
    .await;
}

// ---------------------------------------------------------------------------
// Bridge TCP — generic core + wrapper.
// ---------------------------------------------------------------------------

pub async fn bridge_tcp<CR, CW>(
    mut c_read: CR,
    mut c_write: CW,
    mut remote: TcpStream,
    mut clt_dec: TrackedStream,
    mut clt_enc: TrackedStream,
    mut tg_enc: TrackedStream,
    mut tg_dec: TrackedStream,
    cancel_token: CancellationToken,
) where
    CR: AsyncReadExt + Unpin + Send + 'static,
    CW: AsyncWriteExt + Unpin + Send + 'static,
{
    let (mut r_read, mut r_write) = remote.split();

    let up = async {
        let mut buf = vec![0u8; 131072];
        loop {
            let n = match tokio::time::timeout(BRIDGE_READ_TIMEOUT, c_read.read(&mut buf)).await {
                Ok(Ok(n)) if n != 0 => n,
                _ => break,
            };
            let chunk = &mut buf[..n];
            STATS.bytes_up.fetch_add(n as i64, Ordering::Relaxed);
            clt_dec.xor(chunk);
            tg_enc.xor(chunk);
            if !matches!(
                tokio::time::timeout(TCP_BRIDGE_WRITE_TIMEOUT, r_write.write_all(chunk)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };

    let down = async {
        let mut buf = vec![0u8; 131072];
        loop {
            let n = match tokio::time::timeout(BRIDGE_READ_TIMEOUT, r_read.read(&mut buf)).await {
                Ok(Ok(n)) if n != 0 => n,
                _ => break,
            };
            let chunk = &mut buf[..n];
            STATS.bytes_down.fetch_add(n as i64, Ordering::Relaxed);
            tg_dec.xor(chunk);
            clt_enc.xor(chunk);
            if !matches!(
                tokio::time::timeout(TCP_BRIDGE_WRITE_TIMEOUT, c_write.write_all(chunk)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };

    // Drop the other direction even if it is waiting for socket write capacity.
    tokio::select! {
        _ = cancel_token.cancelled() => {},
        _ = up => {},
        _ = down => {},
    }
}

#[cfg(test)]
#[tokio::test]
async fn tcp_bridge_exits_on_client_eof_while_downstream_write_is_blocked() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (remote, (mut upstream, _)) = tokio::try_join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    )
    .unwrap();
    let (from_client, mut client_input) = tokio::io::duplex(1);
    let (to_client, mut client_output) = tokio::io::duplex(1);
    let cipher = || new_aes_ctr(&[0; 32], &[0; 16]);
    let bridge = tokio::spawn(bridge_tcp(
        from_client,
        to_client,
        remote,
        cipher(),
        cipher(),
        cipher(),
        cipher(),
        CancellationToken::new(),
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        upstream.write_all(&[1; 32]).await.unwrap();
        assert_eq!(client_output.read_u8().await.unwrap(), 1);
        // Keep the one-byte client receive buffer open without draining it.
        client_input.shutdown().await.unwrap();
        bridge.await.unwrap();
    })
    .await
    .expect("TCP bridge must stop despite a stalled write");
}

pub async fn bridge_tcp_stream(
    client: TcpStream,
    remote: TcpStream,
    clt_dec: TrackedStream,
    clt_enc: TrackedStream,
    tg_enc: TrackedStream,
    tg_dec: TrackedStream,
    cancel_token: CancellationToken,
) {
    let (c_read, c_write) = tokio::io::split(client);
    bridge_tcp(
        c_read,
        c_write,
        remote,
        clt_dec,
        clt_enc,
        tg_enc,
        tg_dec,
        cancel_token,
    )
    .await;
}

// ---------------------------------------------------------------------------
// TCP fallback — порт bridge._tcp_fallback
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TcpBackoff {
    failures: i32,
    retry_after: f64,
}

async fn connect_tcp_fallback(pools: &ProxyPools, dst: &str, init: &[u8]) -> Option<Upstream> {
    let ip = dst.parse::<std::net::IpAddr>().ok()?;
    let port = 443;
    let endpoint = pools
        .tcp_backoff
        .lock()
        .entry((ip, port))
        .or_default()
        .clone();
    let mut state = endpoint.lock().await;
    if now_monotonic() < state.retry_after {
        return None;
    }

    let address = std::net::SocketAddr::new(ip, port);
    let setup = tokio::time::timeout(Duration::from_secs(10), async {
        let mut remote = TcpStream::connect(address).await?;
        set_sock_opts(&remote);
        remote.write_all(init).await?;
        Ok::<_, std::io::Error>(remote)
    })
    .await
    .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
    let remote = match setup {
        Ok(remote) => remote,
        Err(error) => {
            let backoff =
                (TCP_BACKOFF_INITIAL * 2f64.powi(state.failures.min(7))).min(TCP_BACKOFF_MAX);
            state.failures += 1;
            state.retry_after = now_monotonic() + backoff;
            ldebug!(
                "TCP fallback to {} failed: {}; retry in {:.0}s",
                address,
                error,
                backoff
            );
            return None;
        }
    };
    *state = TcpBackoff::default();
    Some(Upstream::Tcp(remote))
}

// ---------------------------------------------------------------------------
// Route setup owns only upstream connections. The local client is handed to
// the winning route after setup, so another route can start while one stalls.
// ---------------------------------------------------------------------------

enum Upstream {
    Direct(RawWebSocket),
    Worker(RawWebSocket),
    Cf(RawWebSocket),
    H2(Arc<crate::cf_h2::H2Channel>),
    Tcp(TcpStream),
}

async fn first_route<T>(
    preferred: impl Future<Output = Option<T>>,
    alternate: impl Future<Output = Option<T>>,
    head_start: Duration,
) -> Option<T> {
    tokio::pin!(preferred, alternate);
    tokio::select! {
        biased;
        result = &mut preferred => return match result {
            Some(route) => Some(route),
            None => alternate.await,
        },
        _ = tokio::time::sleep(head_start) => {}
    }
    tokio::select! {
        biased;
        result = &mut preferred => match result {
            Some(route) => Some(route),
            None => alternate.await,
        },
        result = &mut alternate => match result {
            Some(route) => Some(route),
            None => preferred.await,
        },
    }
}

#[cfg(test)]
#[tokio::test]
async fn stalled_preferred_route_does_not_block_fallback() {
    let winner = tokio::time::timeout(
        Duration::from_secs(1),
        first_route(
            std::future::pending(),
            async { Some(2) },
            Duration::from_millis(10),
        ),
    )
    .await
    .unwrap();
    assert_eq!(winner, Some(2));
    let winner = first_route(
        async { Some(1) },
        async { panic!("fast route should win") },
        Duration::ZERO,
    )
    .await;
    assert_eq!(winner, Some(1));
}

async fn connect_fallback(
    pools: &ProxyPools,
    relay_init: &[u8],
    label: &str,
    dc: i32,
    is_test: bool,
    is_media: bool,
) -> Option<Upstream> {
    let fallback_dst = resolve_fallback_target(dc, is_media, is_test);
    let use_cf = CFPROXY_ENABLED.load(Ordering::Relaxed) && !is_test;
    let worker_domains = CF_WORKER_DOMAINS.read().clone();
    let secure = !DISABLE_SECURE.load(Ordering::Relaxed);
    let worker_or_h2 = async {
        if !worker_domains.is_empty() && !fallback_dst.is_empty() {
            let pooled = if is_test {
                None
            } else {
                pools
                    .cf_worker
                    .get(dc, fallback_dst.clone(), worker_domains.clone())
                    .await
            };
            let worker = match pooled {
                Some(worker) => Some(worker),
                None => {
                    pools
                        .cf_worker
                        .connect_one(&worker_domains, &fallback_dst, dc, 10.0)
                        .await
                }
            };
            if let Some((ws, _)) = worker {
                if ws.send(relay_init).await.is_ok() {
                    return Some(Upstream::Worker(ws));
                }
            }
        }
        if use_cf && secure && is_media && pools.cf_ws.prefers_tls(dc) {
            if let Some(pool) = &pools.h2 {
                return pool.open(dc, label, &pools.cf_ws).await.map(Upstream::H2);
            }
        }
        None
    };
    let cf_ws = async {
        if !use_cf {
            return None;
        }
        let domains = crate::balancer::BALANCER.read().get_domains_for_dc(dc);
        pools
            .cf_ws
            .connect(dc, &domains, secure, relay_init)
            .await
            .map(Upstream::Cf)
    };
    first_route(
        first_route(worker_or_h2, cf_ws, Duration::from_millis(650)),
        connect_tcp_fallback(pools, &fallback_dst, relay_init),
        Duration::from_millis(1250),
    )
    .await
}

// ---------------------------------------------------------------------------
// Client serving — порт tg_ws_proxy._handle_client (dd + ee/FakeTLS).
// ---------------------------------------------------------------------------

async fn read_proxy_protocol_line(conn: &mut TcpStream) -> Option<String> {
    let mut line = Vec::with_capacity(108);
    let mut byte = [0u8; 1];
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = conn.read(&mut byte).await.map_err(|_| ())?;
            if n == 0 {
                return Err(());
            }
            line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
            if line.len() > 108 {
                break;
            }
        }
        Ok::<(), ()>(())
    })
    .await;
    match res {
        Ok(Ok(())) => Some(String::from_utf8_lossy(&line).to_string()),
        _ => None,
    }
}

pub async fn handle_client(
    pools: Arc<ProxyPools>,
    mut conn: TcpStream,
    cancel_token: CancellationToken,
) {
    STATS.connections_total.fetch_add(1, Ordering::Relaxed);
    STATS.connections_active.fetch_add(1, Ordering::Relaxed);
    struct ActiveGuard;
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            STATS.connections_active.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _guard = ActiveGuard;

    let peer = conn
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let mut label = peer;

    set_sock_opts(&conn);

    let current_secret = PROXY_SECRET.read().clone();
    let secret_bytes = hex::decode(&current_secret).unwrap_or_default();

    // PROXY protocol (proxy_config.proxy_protocol в оригинале).
    if PROXY_PROTOCOL.load(Ordering::Relaxed) {
        match read_proxy_protocol_line(&mut conn).await {
            Some(line) => {
                let text = line.trim().to_string();
                if text.starts_with("PROXY ") {
                    let parts: Vec<&str> = text.split_whitespace().collect();
                    if parts.len() >= 6 {
                        label = format!("{}:{}", parts[2], parts[4]);
                    }
                    ldebug!("[{}] PROXY protocol: {}", label, text);
                } else {
                    let preview: String = text.chars().take(60).collect();
                    ldebug!("[{}] expected PROXY header, got: {:?}", label, preview);
                }
            }
            None => {
                ldebug!("[{}] disconnected during PROXY header", label);
                return;
            }
        }
    }

    // FakeTLS (ee-secret): первый байт решает всё — как _read_client_init.
    let masking = FAKE_TLS_DOMAIN.read().clone();
    if !masking.is_empty() {
        let mut first = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(10), conn.read_exact(&mut first)).await {
            Ok(Ok(_)) => {}
            _ => {
                ldebug!("[{}] client disconnected before handshake", label);
                return;
            }
        }
        if first[0] == faketls::TLS_RECORD_HANDSHAKE {
            match faketls::server_handshake(conn, first[0], &secret_bytes, &masking, &label).await {
                Some(plain) => {
                    serve_core(
                        &pools,
                        plain.read,
                        plain.write,
                        label,
                        secret_bytes,
                        cancel_token,
                    )
                    .await;
                }
                None => {}
            }
            return;
        } else {
            ldebug!(
                "[{}] non-TLS byte 0x{:02X} -> HTTP redirect",
                label,
                first[0]
            );
            let redirect = format!(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                masking
            );
            let _ = conn.write_all(redirect.as_bytes()).await;
            return;
        }
    }

    let (conn_read, conn_write) = tokio::io::split(conn);
    serve_core(
        &pools,
        conn_read,
        conn_write,
        label,
        secret_bytes,
        cancel_token,
    )
    .await;
}

/// Ядро обслуживания соединения: 64-байтный handshake → маршрут → bridge.
/// Generic над транспортом (TcpStream-halves или FakeTLS-duplex-halves).
async fn serve_core<R, W>(
    pools: &ProxyPools,
    mut conn_read: R,
    mut conn_write: W,
    label: String,
    secret_bytes: Vec<u8>,
    cancel_token: CancellationToken,
) where
    R: AsyncReadExt + Unpin + Send + 'static,
    W: AsyncWriteExt + Unpin + Send + 'static,
{
    // 64-байтный handshake
    let mut handshake = [0u8; 64];
    match tokio::time::timeout(
        Duration::from_secs(10),
        conn_read.read_exact(&mut handshake),
    )
    .await
    {
        Ok(Ok(_)) => {}
        _ => {
            ldebug!("[{}] client disconnected before handshake", label);
            return;
        }
    }

    if is_http_transport(&handshake) {
        STATS
            .connections_http_reject
            .fetch_add(1, Ordering::Relaxed);
        let _ = conn_write
            .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")
            .await;
        let _ = conn_write.shutdown().await;
        return;
    }

    // _try_handshake: key = SHA256(prekey + secret).
    let clt_dec_prekey = &handshake[SKIP_LEN..SKIP_LEN + PREKEY_LEN];
    let clt_dec_iv = &handshake[SKIP_LEN + PREKEY_LEN..SKIP_LEN + PREKEY_LEN + IV_LEN];
    let mut hash_dec = Sha256::new();
    hash_dec.update(clt_dec_prekey);
    hash_dec.update(&secret_bytes);
    let mut clt_decryptor = new_aes_ctr(&hash_dec.finalize(), clt_dec_iv);

    let mut decrypted = handshake;
    clt_decryptor.xor(&mut decrypted);

    let proto_tag = &decrypted[PROTO_TAG_POS..PROTO_TAG_POS + 4];
    let proto = LittleEndian::read_u32(proto_tag);
    if !valid_proto(proto) {
        STATS.connections_bad.fetch_add(1, Ordering::Relaxed);
        lwarn!("[{}] bad handshake (wrong secret or proto)", label);
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            let mut reader = (&mut conn_read).take(64 * 1024);
            tokio::io::copy(&mut reader, &mut tokio::io::sink()).await
        })
        .await;
        return;
    }

    let dc_raw = LittleEndian::read_u16(&decrypted[DC_IDX_POS..DC_IDX_POS + 2]) as i16;
    let mut dc = dc_raw as i32;
    if dc < 0 {
        dc = -dc;
    }
    let is_media = dc_raw < 0;

    // Test DC: proxy_config.force_test_dc или dc >= 10000.
    let is_test_dc = FORCE_TEST_DC.load(Ordering::Relaxed) || dc >= 10000;
    if dc >= 10000 {
        linfo!("[{}] test DC{} -> DC{}", label, dc, dc - 10000);
        dc -= 10000;
    }
    let m_tag = if is_media { " media" } else { "" };

    let proto_int = proto; // u32 tag; MsgSplitter маппит через proto_tag_to_type
    let dc_idx = if is_media { -dc } else { dc };

    ldebug!(
        "[{}] handshake ok: DC{}{} proto=0x{:08X}{}",
        label,
        dc,
        m_tag,
        proto_int,
        if is_test_dc { " test" } else { "" }
    );

    // relayInit генерация (1-в-1 c Go + RESERVED из utils.py).
    let mut relay_init = [0u8; 64];
    loop {
        rand::fill(&mut relay_init);
        if relay_init[0] == RESERVED_FIRST_BYTE {
            continue;
        }
        if is_reserved_start(&relay_init[..4]) {
            continue;
        }
        if relay_init[4] == 0 && relay_init[5] == 0 && relay_init[6] == 0 && relay_init[7] == 0 {
            continue;
        }
        break;
    }

    let mut tg_dec_prekey_and_iv = [0u8; 48];
    for i in 0..48 {
        tg_dec_prekey_and_iv[i] = relay_init[8 + 47 - i];
    }

    let mut tg_encryptor = new_aes_ctr(&relay_init[8..40], &relay_init[40..56]);
    let tg_decryptor = new_aes_ctr(&tg_dec_prekey_and_iv[..32], &tg_dec_prekey_and_iv[32..]);

    let mut dc_bytes = [0u8; 2];
    LittleEndian::write_u16(&mut dc_bytes, dc_idx as u16);

    let mut tail_plain = [0u8; 8];
    tail_plain[0..4].copy_from_slice(proto_tag);
    tail_plain[4..6].copy_from_slice(&dc_bytes);
    rand::fill(&mut tail_plain[6..8]);

    let mut encrypted_full = relay_init;
    tg_encryptor.xor(&mut encrypted_full);

    let mut keystream_tail = [0u8; 8];
    for i in 0..8 {
        keystream_tail[i] = encrypted_full[56 + i] ^ relay_init[56 + i];
        relay_init[56 + i] = tail_plain[i] ^ keystream_tail[i];
    }

    // clt_encryptor: prekey/iv = reverse(client_dec_prekey_iv), key=SHA256+secret.
    let mut clt_enc_prekey_and_iv = [0u8; 48];
    for i in 0..48 {
        clt_enc_prekey_and_iv[i] = handshake[8 + 47 - i];
    }
    let mut hash_enc = Sha256::new();
    hash_enc.update(&clt_enc_prekey_and_iv[..32]);
    hash_enc.update(&secret_bytes);
    let clt_encryptor = new_aes_ctr(&hash_enc.finalize(), &clt_enc_prekey_and_iv[32..]);

    let dc_key = DcKey::new(dc, is_media, is_test_dc);
    let route = {
        let configured_target = (!is_test_dc)
            .then(|| resolve_configured_target(dc, is_media))
            .flatten();
        let direct = connect_direct(
            pools,
            dc_key,
            configured_target.as_deref().unwrap_or(""),
            &relay_init,
        );
        let fallback = connect_fallback(pools, &relay_init, &label, dc, is_test_dc, is_media);
        if configured_target.is_none() && !is_test_dc {
            tokio::time::timeout(
                Duration::from_secs(14),
                first_route(direct, fallback, Duration::from_millis(250)),
            )
            .await
            .ok()
            .flatten()
        } else {
            match direct.await {
                Some(route) => Some(route),
                None => fallback.await,
            }
        }
    };

    let Some(route) = route else {
        let mut warnings = pools.route_warning_after.lock();
        let now = now_monotonic();
        if now >= *warnings.get(&dc_key).unwrap_or(&0.0) {
            warnings.insert(dc_key, now + 30.0);
            lwarn!("DC{}{}: no upstream route available", dc, m_tag);
        }
        return;
    };

    let is_worker = matches!(&route, Upstream::Worker(_));
    let ws = match route {
        Upstream::Direct(ws) => {
            STATS.connections_ws.fetch_add(1, Ordering::Relaxed);
            ws
        }
        Upstream::Cf(ws) => {
            STATS.connections_cfproxy.fetch_add(1, Ordering::Relaxed);
            ldebug!("DC{}{} -> CF WebSocket", dc, m_tag);
            ws
        }
        Upstream::Worker(ws) => {
            STATS.connections_cfproxy.fetch_add(1, Ordering::Relaxed);
            ldebug!("DC{}{} -> CF worker", dc, m_tag);
            ws
        }
        Upstream::H2(channel) => {
            STATS.connections_h2.fetch_add(1, Ordering::Relaxed);
            STATS.connections_cfproxy.fetch_add(1, Ordering::Relaxed);
            ldebug!("DC{} media -> H2 channel", dc);
            crate::cf_h2::bridge_h2(
                conn_read,
                conn_write,
                channel,
                clt_decryptor,
                clt_encryptor,
                proto_int,
                label,
                cancel_token,
            )
            .await;
            return;
        }
        Upstream::Tcp(remote) => {
            STATS
                .connections_tcp_fallback
                .fetch_add(1, Ordering::Relaxed);
            ldebug!("DC{}{} -> TCP fallback", dc, m_tag);
            bridge_tcp(
                conn_read,
                conn_write,
                remote,
                clt_decryptor,
                clt_encryptor,
                tg_encryptor,
                tg_decryptor,
                cancel_token,
            )
            .await;
            return;
        }
    };
    let splitter = (!is_worker)
        .then(|| MsgSplitter::new(&relay_init, proto_int))
        .flatten();
    bridge_ws(
        conn_read,
        conn_write,
        ws,
        label,
        dc,
        is_media,
        splitter,
        clt_decryptor,
        clt_encryptor,
        tg_encryptor,
        tg_decryptor,
        cancel_token,
    )
    .await;
}

async fn connect_direct(
    pools: &ProxyPools,
    key: DcKey,
    target: &str,
    relay_init: &[u8],
) -> Option<Upstream> {
    let is_media = key.is_media != 0;
    let is_test = key.is_test != 0;
    let domains = ws_domains(key.dc, is_media);
    let slot = DcSlot {
        dc: key.dc,
        is_media: key.is_media,
        is_test: key.is_test,
    };
    if !is_test {
        if let Some(ws) = pools.ws.get(key.dc, is_media, is_test).await {
            if ws.send(relay_init).await.is_ok() {
                pools
                    .ws
                    .schedule_refill(slot, target.to_owned(), domains)
                    .await;
                return Some(Upstream::Direct(ws));
            }
        }
    }

    let dial_key = if target.is_empty() {
        &domains[0]
    } else {
        target
    };
    let dial = pools
        .direct_dials
        .lock()
        .entry(dial_key.to_owned())
        .or_default()
        .clone();
    let _guard = dial.lock().await;
    let now = now_monotonic();
    if WS_BLACKLIST.read().get(&key).copied().unwrap_or(false)
        || DC_FAIL_UNTIL
            .read()
            .get(&key)
            .is_some_and(|until| now < *until)
        || IP_FAIL_UNTIL
            .read()
            .get(dial_key)
            .is_some_and(|until| now < *until)
    {
        return None;
    }

    let mut all_redirects = true;
    for domain in &domains {
        let error = match ws_connect_full_opts(
            target,
            domain,
            ws_path_for(is_test),
            WS_DIRECT_TIMEOUT,
            None,
            None,
        )
        .await
        {
            Ok(ws) => match ws.send(relay_init).await {
                Ok(()) => {
                    if !is_test {
                        pools.ws.report_success(key.dc, is_media, is_test).await;
                        pools
                            .ws
                            .schedule_refill(slot, target.to_owned(), domains)
                            .await;
                    }
                    return Some(Upstream::Direct(ws));
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        STATS.ws_errors.fetch_add(1, Ordering::Relaxed);
        ldebug!(
            "DC{} direct WebSocket via {} failed: {}",
            key.dc,
            domain,
            error.compact()
        );
        all_redirects &= matches!(&error, WsError::Handshake(response) if response.is_redirect());
        if error.is_timeout() && !target.is_empty() {
            IP_FAIL_UNTIL
                .write()
                .insert(target.to_owned(), now_monotonic() + DC_FAIL_COOLDOWN);
            break;
        }
    }
    if all_redirects {
        WS_BLACKLIST.write().insert(key, true);
    } else {
        DC_FAIL_UNTIL
            .write()
            .insert(key, now_monotonic() + DC_FAIL_COOLDOWN);
    }
    None
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

pub async fn run_proxy(
    host: String,
    port: u16,
    dc_opt_map: HashMap<i32, String>,
    cancel_root: CancellationToken,
    mut listener: TcpListener,
    network_changed: Arc<Notify>,
) {
    {
        let mut m = DC_OPT.write();
        *m = dc_opt_map.clone();
    }

    linfo!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    linfo!("  TG WS Proxy запущен");
    linfo!("  Адрес: {}:{}", host, port);
    linfo!("  Target DC IPs:");
    let mut dcs: Vec<i32> = dc_opt_map.keys().copied().collect();
    dcs.sort();
    for dc in dcs {
        if let Some(ip) = dc_opt_map.get(&dc) {
            linfo!("    DC{}: {}", dc, ip);
        }
    }
    if CFPROXY_ENABLED.load(Ordering::Relaxed) {
        linfo!("  CF proxy:      enabled");
    }
    if !CF_WORKER_DOMAINS.read().is_empty() {
        linfo!(
            "  CF worker:     enabled ({})",
            CF_WORKER_DOMAINS.read().join(", ")
        );
    }
    if DISABLE_SECURE.load(Ordering::Relaxed) {
        linfo!("  No secure:     enabled (port 80 for CF proxy/worker)");
    }
    if !FAKE_TLS_DOMAIN.read().is_empty() {
        linfo!("  Fake TLS:      {}", FAKE_TLS_DOMAIN.read().clone());
    }

    while !cancel_root.is_cancelled() {
        let Some(bound_listener) = run_network(
            (&host, port),
            &dc_opt_map,
            &cancel_root,
            listener,
            &network_changed,
        )
        .await
        else {
            break;
        };
        listener = bound_listener;
        clear_route_state();
        linfo!("Сеть изменилась: маршруты прокси будут выбраны заново");
    }
}

pub(crate) fn clear_route_state() {
    WS_BLACKLIST.write().clear();
    DC_FAIL_UNTIL.write().clear();
    IP_FAIL_UNTIL.write().clear();
    crate::cfproxy::clear_cfproxy_429_cooldowns();
    crate::cfproxy::clear_doh_cache();
    crate::balancer::BALANCER.write().clear_preferences();
    set_ws_pool_fronting_first(false);
    faketls::set_profiled_appdata_len(None);
}

async fn run_network(
    (host, port): (&str, u16),
    dc_opt_map: &HashMap<i32, String>,
    cancel_root: &CancellationToken,
    mut listener: TcpListener,
    network_changed: &Notify,
) -> Option<TcpListener> {
    let cancel_network = cancel_root.child_token();
    let pools = Arc::new(ProxyPools::new(cancel_network.clone()));
    let mut tasks = JoinSet::new();
    tasks.spawn(refresh_cfproxy_domains());
    let masking = FAKE_TLS_DOMAIN.read().clone();
    if !masking.is_empty() {
        tasks.spawn(async move {
            match faketls::probe_appdata_len(&masking).await {
                Some(len) => {
                    faketls::set_profiled_appdata_len(Some(len));
                    linfo!("Fake TLS profile: first encrypted record {} bytes", len);
                }
                None => {
                    ldebug!("Fake TLS profile unavailable, ServerHello uses random record sizes")
                }
            }
        });
    }
    pools.warmup(dc_opt_map).await;
    let mut stats_interval = tokio::time::interval(Duration::from_secs(60));
    stats_interval.tick().await;

    let next_listener = loop {
        tokio::select! {
            biased;
            _ = cancel_network.cancelled() => break None,
            _ = network_changed.notified() => break Some(listener),
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result {
                    lwarn!("Proxy task failed: {}", error);
                }
            }
            _ = stats_interval.tick() => linfo!(" {}", STATS.summary_ru()),
            accept = listener.accept() => {
                match accept {
                    Ok((conn, _)) => {
                        let p = pools.clone();
                        let cancel = cancel_network.child_token();
                        tasks.spawn(async move {
                            handle_client(p, conn, cancel).await;
                        });
                    }
                    Err(error) => {
                        if matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted) {
                            continue;
                        }
                        lwarn!("Listener accept failed: {}", error);
                        let invalid_listener = matches!(error.kind(), std::io::ErrorKind::NotConnected | std::io::ErrorKind::InvalidInput);
                        tokio::select! {
                            _ = cancel_network.cancelled() => break None,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                        }
                        if invalid_listener {
                            drop(listener);
                            let rebound = tokio::select! {
                                _ = cancel_network.cancelled() => break None,
                                result = TcpListener::bind((host, port)) => result,
                            };
                            match rebound {
                                Ok(new_listener) => listener = new_listener,
                                Err(error) => {
                                    lwarn!("Listener could not restart: {}", error);
                                    break None;
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    cancel_network.cancel();
    tasks.shutdown().await;
    pools.close().await;
    next_listener
}

pub fn parse_cidr_pool(cidrs_str: &str) -> HashMap<i32, String> {
    let mut result = HashMap::new();
    if cidrs_str.trim().is_empty() {
        return result;
    }
    for pair in cidrs_str.split(',') {
        if let Some((dc, ip)) = pair.split_once(':') {
            let ip = ip.trim();
            let ip = ip
                .strip_prefix('[')
                .and_then(|ip| ip.strip_suffix(']'))
                .unwrap_or(ip);
            if let (Ok(dc), Ok(ip)) = (dc.trim().parse::<i32>(), ip.parse::<std::net::IpAddr>()) {
                result.insert(dc, ip.to_string());
            }
        }
    }
    result
}
