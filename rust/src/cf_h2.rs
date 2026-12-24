//! HTTP/2 media fallback — порт proxy/cf_h2.py.
//!
//! Одно соединение на CF-хост (kws{dc}.{base}), до 64 потоков, каналы с очередями
//! ответов, limited replay для «зависших» запросов и мост в MTProto-клиент.

use crate::config::*;
use crate::crypto::TrackedStream;
use crate::h2_transport::{H2Error, H2Response, H2Transport, MAX_PACKET, MAX_PLAIN_PADDING};
use crate::{ldebug, lwarn};
use parking_lot::Mutex as SyncMutex;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub const MAX_CHANNEL_REQUESTS: usize = 8;
pub const MAX_CHANNEL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_LANE_REQUESTS: usize = 64;
pub const MAX_LANE_BYTES: usize = 32 * 1024 * 1024;
const MAX_LANE_REPLY_BYTES: usize = 32 * 1024 * 1024;
pub const DOMAIN_COOLDOWN: Duration = Duration::from_secs(30);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(65);
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(8);

const REPLAY_IDLE: Duration = Duration::from_secs(1);
const REPLAY_REQUEST: Duration = Duration::from_secs(3);
const REPLAY_CHECK: Duration = Duration::from_millis(250);
const REPLAY_MAX_AGE: Duration = Duration::from_secs(30);
const REPLAY_HISTORY_BYTES: usize = 64 * 1024;
const REPLAY_HISTORY_PACKETS: usize = 16;
const MAX_CHANNEL_REPLAYS: usize = 2;
const REPLAY_SLOT: Duration = Duration::from_secs(30);
const REPLAY_RETRY: Duration = Duration::from_secs(2);
const REPLAY_MAX_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum CfH2Error {
    /// Код ошибки, который original отдаёт нативному клиенту 4-байтовым числом.
    Transport(i32),
    H2(String),
    Native(String),
    Buffer(String),
    Timeout,
    Closed,
}

impl std::fmt::Display for CfH2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CfH2Error::Transport(c) => write!(f, "MTProto transport error {}", c),
            CfH2Error::H2(s) | CfH2Error::Native(s) | CfH2Error::Buffer(s) => write!(f, "{}", s),
            CfH2Error::Timeout => write!(f, "timeout"),
            CfH2Error::Closed => write!(f, "H2 channel closed"),
        }
    }
}

impl CfH2Error {
    pub fn code(&self) -> i32 {
        match self {
            CfH2Error::Transport(c) => *c,
            _ => 0,
        }
    }
}

impl From<H2Error> for CfH2Error {
    fn from(e: H2Error) -> Self {
        match e {
            H2Error::Http(code, _) if matches!(code, 403 | 404 | 429 | 444) => {
                CfH2Error::Transport(-(code as i32))
            }
            H2Error::Http(code, msg) => CfH2Error::H2(format!("HTTP {}: {}", code, msg)),
            other => CfH2Error::H2(other.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// MTProto framing — cf_h2.py::_read_packet / _encode_reply
// ---------------------------------------------------------------------------

async fn read_exact_decrypted<R>(
    reader: &mut R,
    decryptor: &mut TrackedStream,
    count: usize,
) -> Result<Vec<u8>, CfH2Error>
where
    R: AsyncReadExt + Unpin,
{
    let mut buf = vec![0u8; count];
    tokio::time::timeout(REQUEST_TIMEOUT, reader.read_exact(&mut buf))
        .await
        .map_err(|_| CfH2Error::Timeout)?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                CfH2Error::Native("native EOF".to_string())
            } else {
                CfH2Error::Native(e.to_string())
            }
        })?;
    decryptor.xor(&mut buf);
    Ok(buf)
}

pub async fn read_native_packet<R>(
    reader: &mut R,
    decryptor: &mut TrackedStream,
    tag: u32,
) -> Result<(Vec<u8>, bool), CfH2Error>
where
    R: AsyncReadExt + Unpin,
{
    let (quick, length) = if tag == PROTO_TAG_ABRIDGED {
        let first = read_exact_decrypted(reader, decryptor, 1).await?[0];
        let words = (first & 0x7f) as usize;
        if words == 0x7f {
            let b = read_exact_decrypted(reader, decryptor, 3).await?;
            let w = u32::from_le_bytes([b[0], b[1], b[2], 0]) as usize;
            ((first & 0x80) != 0, w * 4)
        } else {
            ((first & 0x80) != 0, words * 4)
        }
    } else {
        let b = read_exact_decrypted(reader, decryptor, 4).await?;
        let value = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        ((value & 0x80000000) != 0, (value & 0x7fffffff) as usize)
    };

    let max_len = MAX_PACKET
        + if tag == PROTO_TAG_SECURE {
            MAX_PLAIN_PADDING
        } else {
            0
        };
    if length < 24 || length > max_len {
        return Err(CfH2Error::Native(format!(
            "native packet length outside supported range: {}",
            length
        )));
    }

    let mut body = read_exact_decrypted(reader, decryptor, length).await?;
    if tag == PROTO_TAG_SECURE {
        let packet_length = if body[..8] == [0u8; 8] {
            (u32::from_le_bytes([body[16], body[17], body[18], body[19]]) as usize)
                .saturating_add(20)
        } else {
            24 + ((length - 24) / 16) * 16
        };
        let max_padding = if body[..8] == [0u8; 8] {
            MAX_PLAIN_PADDING
        } else {
            15
        };
        let padding = length.saturating_sub(packet_length);
        if packet_length < 24 || packet_length > length || padding > max_padding {
            return Err(CfH2Error::Native(format!(
                "invalid padded native packet: frame={} packet={} padding={} limit={}",
                length, packet_length, padding, max_padding
            )));
        }
        body.truncate(packet_length);
    }
    if body.is_empty() || body.len() % 4 != 0 || body.len() > MAX_PACKET {
        return Err(CfH2Error::Native(
            "invalid packet alignment or size".to_string(),
        ));
    }
    Ok((body, quick))
}

pub fn encode_reply(body: &[u8], tag: u32) -> Result<Vec<u8>, CfH2Error> {
    if body.is_empty() || body.len() % 4 != 0 || body.len() > MAX_PACKET {
        return Err(CfH2Error::Buffer(format!(
            "invalid HTTP MTProto response length: {}",
            body.len()
        )));
    }
    let mut out = Vec::with_capacity(body.len() + 8);
    if tag == PROTO_TAG_ABRIDGED {
        let words = body.len() / 4;
        if words < 0x7f {
            out.push(words as u8);
        } else {
            out.push(0x7f);
            out.extend_from_slice(&(words as u32).to_le_bytes()[..3]);
        }
        out.extend_from_slice(body);
    } else {
        let padding_len = if tag == PROTO_TAG_SECURE {
            (rand::random::<u8>() % 4) as usize
        } else {
            0
        };
        out.extend_from_slice(&((body.len() + padding_len) as u32).to_le_bytes());
        out.extend_from_slice(body);
        let mut padding = vec![0u8; padding_len];
        rand::fill(&mut padding);
        out.extend_from_slice(&padding);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Lane
// ---------------------------------------------------------------------------

struct H2Lane {
    host: String,
    lane_id: u64,
    transport: H2Transport,
    capacity: SyncMutex<(usize, usize)>,
    reply_budget: Arc<Semaphore>,
    tasks: TaskTracker,
    closed: AtomicBool,
    notify: Arc<Notify>,
}

impl H2Lane {
    async fn reserve(&self, length: usize, wait: bool) -> Result<(), CfH2Error> {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let notified = self.notify.notified();
            if self.closed.load(Ordering::Acquire) {
                return Err(CfH2Error::Closed);
            }
            {
                let mut capacity = self.capacity.lock();
                if capacity.0 < MAX_LANE_REQUESTS && capacity.1 + length <= MAX_LANE_BYTES {
                    capacity.0 += 1;
                    capacity.1 += length;
                    return Ok(());
                }
            }
            if !wait {
                return Err(CfH2Error::Buffer("H2 lane capacity exhausted".to_string()));
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| CfH2Error::H2("H2 lane capacity exhausted".to_string()))?;
        }
    }

    fn release(&self, length: usize) {
        let mut capacity = self.capacity.lock();
        capacity.0 -= 1;
        capacity.1 -= length;
        self.notify.notify_waiters();
    }

    async fn post(
        &self,
        body: &[u8],
        channel_id: u64,
        receiving: &AtomicBool,
    ) -> Result<H2Response, CfH2Error> {
        STATS.h2_requests.fetch_add(1, Ordering::Relaxed);
        let started = tokio::time::Instant::now();

        let response = self
            .transport
            .request_tracked(
                "POST",
                "/api",
                body,
                &[
                    ("content-type", "application/octet-stream"),
                    ("accept-encoding", "identity"),
                ],
                REQUEST_TIMEOUT,
                Some((&self.reply_budget, receiving)),
            )
            .await?;

        if response.status == 403
            || response.status == 404
            || response.status == 429
            || response.status == 444
        {
            return Err(CfH2Error::Transport(-(response.status as i32)));
        }
        if response.status != 200 {
            return Err(CfH2Error::H2(format!("CF /api HTTP {}", response.status)));
        }
        if let Some(ct) = response.headers.get("content-type") {
            if ct.to_lowercase().contains("text/html") {
                return Err(CfH2Error::H2("CF /api returned HTML".to_string()));
            }
        }
        if let Some(len) = response.headers.get("content-length") {
            if let Ok(n) = len.parse::<usize>() {
                if n > MAX_PACKET {
                    return Err(CfH2Error::Buffer(
                        "H2 response Content-Length exceeds bound".to_string(),
                    ));
                }
            }
        }
        let content = &response.body;
        if !content.is_empty() && content.len() % 4 != 0 {
            return Err(CfH2Error::H2("CF /api response not aligned".to_string()));
        }
        if content.len() == 4 {
            let code = i32::from_le_bytes([content[0], content[1], content[2], content[3]]);
            if code < 0 {
                return Err(CfH2Error::Transport(code));
            }
        }

        let elapsed = started.elapsed();
        if elapsed >= Duration::from_secs(3) {
            ldebug!(
                "H2 SLOW lane={} host={} channel={} ms={} bytes={}",
                self.lane_id,
                self.host,
                channel_id,
                elapsed.as_millis(),
                content.len()
            );
        }
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// Channel
// ---------------------------------------------------------------------------

struct ReplayPacket {
    sent_at: tokio::time::Instant,
    body: Vec<u8>,
    sequence: u64,
    attempts: u32,
    last_attempt_at: Option<tokio::time::Instant>,
    replay: Option<(CancellationToken, Arc<AtomicBool>)>,
    receiving: Arc<AtomicBool>,
    original_done: bool,
    reply_id: Option<Vec<u8>>,
}

pub struct H2Channel {
    id: u64,
    label: String,
    lane: Arc<H2Lane>,
    closed: AtomicBool,
    cancel: CancellationToken,
    send_lock: Mutex<()>,
    reply_tx: mpsc::Sender<(Vec<u8>, OwnedSemaphorePermit)>,
    reply_rx: SyncMutex<Option<mpsc::Receiver<(Vec<u8>, OwnedSemaphorePermit)>>>,
    reply_budget: Arc<Semaphore>,
    failure: SyncMutex<Option<CfH2Error>>,
    pending: AtomicI64,
    pending_bytes: AtomicI64,
    notify: Arc<Notify>,
    replay_history: SyncMutex<VecDeque<ReplayPacket>>,
    replay_key: SyncMutex<Option<[u8; 8]>>,
    replay_pending: AtomicI64,
    sequence: AtomicU64,
}

impl H2Channel {
    fn new(id: u64, label: String, lane: Arc<H2Lane>) -> Arc<Self> {
        let (tx, rx) = mpsc::channel(16);
        let channel = Arc::new(H2Channel {
            id,
            label,
            lane,
            closed: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            send_lock: Mutex::new(()),
            reply_tx: tx,
            reply_rx: SyncMutex::new(Some(rx)),
            reply_budget: Arc::new(Semaphore::new(MAX_CHANNEL_BYTES)),
            failure: SyncMutex::new(None),
            pending: AtomicI64::new(0),
            pending_bytes: AtomicI64::new(0),
            notify: Arc::new(Notify::new()),
            replay_history: SyncMutex::new(VecDeque::new()),
            replay_key: SyncMutex::new(None),
            replay_pending: AtomicI64::new(0),
            sequence: AtomicU64::new(0),
        });
        channel
    }

    fn take_receiver(self: &Arc<Self>) -> Option<mpsc::Receiver<(Vec<u8>, OwnedSemaphorePermit)>> {
        self.reply_rx.lock().take()
    }

    fn has_capacity(&self, length: usize) -> bool {
        self.pending.load(Ordering::Relaxed) < MAX_CHANNEL_REQUESTS as i64
            && self.pending_bytes.load(Ordering::Relaxed) + length as i64
                <= MAX_CHANNEL_BYTES as i64
    }

    async fn wait_capacity(&self, length: usize) -> Result<(), CfH2Error> {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let notified = self.notify.notified();
            if self.closed.load(Ordering::Acquire) {
                return Err(CfH2Error::Closed);
            }
            if self.has_capacity(length) {
                return Ok(());
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| CfH2Error::H2("H2 channel capacity exhausted".to_string()))?;
        }
    }

    fn remember(
        &self,
        body: &[u8],
        now: tokio::time::Instant,
        receiving: Arc<AtomicBool>,
    ) -> Option<u64> {
        if body.len() < 8 {
            return None;
        }
        let key = [
            body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
        ];
        if key == [0u8; 8] {
            return None;
        }
        let mut replay_key = self.replay_key.lock();
        if *replay_key != Some(key) {
            self.replay_history.lock().clear();
            *replay_key = Some(key);
        }
        drop(replay_key);
        if body.len() > REPLAY_HISTORY_BYTES {
            return None;
        }
        let mut history = self.replay_history.lock();
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        history.push_back(ReplayPacket {
            sent_at: now,
            body: body.to_vec(),
            sequence: seq,
            attempts: 0,
            last_attempt_at: None,
            replay: None,
            receiving,
            original_done: false,
            reply_id: None,
        });
        while history.len() > REPLAY_HISTORY_PACKETS
            || history.iter().map(|e| e.body.len()).sum::<usize>() > REPLAY_HISTORY_BYTES
        {
            history.pop_front();
        }
        Some(seq)
    }

    /// Отправка нативного пакета в H2. `replay` — повторный зондирующий запрос.
    async fn send(self: &Arc<Self>, body: &[u8], replay_sequence: Option<u64>) -> bool {
        let replay = replay_sequence.is_some();
        let _send = if replay {
            let Ok(lock) = self.send_lock.try_lock() else {
                return false;
            };
            lock
        } else {
            self.send_lock.lock().await
        };
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if replay && self.replay_pending.load(Ordering::Relaxed) >= MAX_CHANNEL_REPLAYS as i64 {
            return false;
        }
        if replay && !self.has_capacity(body.len()) {
            return false;
        }
        if self.wait_capacity(body.len()).await.is_err() {
            return false;
        }
        if self.lane.reserve(body.len(), !replay).await.is_err() {
            return false;
        }
        if self.closed.load(Ordering::Acquire) {
            self.lane.release(body.len());
            return false;
        }

        let now = tokio::time::Instant::now();
        let request_cancel = self.cancel.child_token();
        let receiving = Arc::new(AtomicBool::new(false));
        let seq = if let Some(sequence) = replay_sequence {
            let mut history = self.replay_history.lock();
            let Some(entry) = history
                .iter_mut()
                .find(|e| e.sequence == sequence && e.replay.is_none())
            else {
                self.lane.release(body.len());
                return false;
            };
            if !entry.original_done && entry.receiving.load(Ordering::Acquire) {
                self.lane.release(body.len());
                return false;
            }
            entry.attempts += 1;
            entry.last_attempt_at = Some(now);
            entry.replay = Some((request_cancel.clone(), receiving.clone()));
            self.replay_pending.fetch_add(1, Ordering::Relaxed);
            Some(sequence)
        } else {
            self.remember(body, now, receiving.clone())
        };
        STATS
            .bytes_up
            .fetch_add(body.len() as i64, Ordering::Relaxed);
        self.pending.fetch_add(1, Ordering::Relaxed);
        self.pending_bytes
            .fetch_add(body.len() as i64, Ordering::Relaxed);

        let channel = self.clone();
        let body_owned = body.to_vec();
        let len = body.len();
        self.lane.tasks.spawn(async move {
            let result = tokio::select! {
                biased;
                _ = request_cancel.cancelled() => None,
                response = channel.lane.post(&body_owned, channel.id, &receiving) => Some(response),
            };
            let reply_id = match result {
                Some(Ok(response)) if !response.body.is_empty() => {
                    let prefix = response.body[..response.body.len().min(24)].to_vec();
                    if !channel.closed.load(Ordering::Acquire) {
                        let queued = channel
                            .reply_budget
                            .clone()
                            .try_acquire_many_owned(response.body.len() as u32)
                            .ok()
                            .is_some_and(|permit| {
                                channel.reply_tx.try_send((response.body, permit)).is_ok()
                            });
                        if !queued {
                            channel.fail(CfH2Error::Buffer(
                                "H2 client response queue exceeded bound".to_string(),
                            ));
                        }
                    }
                    Some(prefix)
                }
                Some(Err(error)) => {
                    channel.fail(error);
                    None
                }
                _ => None,
            };
            channel.pending.fetch_sub(1, Ordering::Relaxed);
            channel
                .pending_bytes
                .fetch_sub(len as i64, Ordering::Relaxed);
            if replay {
                channel.replay_pending.fetch_sub(1, Ordering::Relaxed);
            }
            if let Some(s) = seq {
                let mut history = channel.replay_history.lock();
                if let Some(entry) = history.iter_mut().find(|e| e.sequence == s) {
                    if let Some(prefix) = reply_id {
                        if entry.reply_id.as_ref() != Some(&prefix) {
                            entry.reply_id = Some(prefix);
                            entry.attempts = 0;
                        }
                    }
                    if replay {
                        entry.replay = None;
                    } else {
                        entry.original_done = true;
                    }
                }
            }
            channel.lane.release(len);
            channel.notify.notify_waiters();
        });
        true
    }

    /// Периодический replay «зависших» запросов (упрощённый порт _recover).
    async fn recover(self: &Arc<Self>) {
        let mut ticker = tokio::time::interval(REPLAY_CHECK);
        ticker.tick().await;
        while !self.closed.load(Ordering::Acquire) {
            ticker.tick().await;
            if self.closed.load(Ordering::Acquire)
                || self.reply_budget.available_permits() < MAX_CHANNEL_BYTES
            {
                continue;
            }
            let now = tokio::time::Instant::now();
            let mut candidate: Option<(Vec<u8>, u64)> = None;
            {
                let mut history = self.replay_history.lock();
                let latest = history.back().map(|entry| entry.sequence);
                for entry in history.iter_mut() {
                    if let Some((cancel, receiving)) = &entry.replay {
                        if !receiving.load(Ordering::Acquire)
                            && entry
                                .last_attempt_at
                                .is_some_and(|last| now.duration_since(last) >= REPLAY_SLOT)
                        {
                            cancel.cancel();
                        }
                        continue;
                    }
                    if entry.attempts >= REPLAY_MAX_ATTEMPTS
                        || (!entry.original_done && entry.receiving.load(Ordering::Acquire))
                    {
                        continue;
                    }
                    if now.duration_since(entry.sent_at) > REPLAY_MAX_AGE {
                        continue;
                    }
                    if let Some(last) = entry.last_attempt_at {
                        if now.duration_since(last) < REPLAY_RETRY {
                            continue;
                        }
                    }
                    if !entry.original_done && now.duration_since(entry.sent_at) < REPLAY_REQUEST {
                        continue;
                    }
                    if entry.original_done
                        && (Some(entry.sequence) != latest
                            || self.pending.load(Ordering::Relaxed) > 0
                            || now.duration_since(entry.sent_at) < REPLAY_IDLE)
                    {
                        continue;
                    }
                    candidate = Some((entry.body.clone(), entry.sequence));
                    break;
                }
            }
            if let Some((body, seq)) = candidate {
                self.send(&body, Some(seq)).await;
            }
        }
    }

    fn fail(&self, error: CfH2Error) {
        let mut failure = self.failure.lock();
        if failure.is_none() {
            lwarn!("[{}] H2 channel={} failed: {}", self.label, self.id, error);
            *failure = Some(error);
            self.closed.store(true, Ordering::Release);
            self.cancel.cancel();
            STATS.h2_errors.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_waiters();
        }
    }
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

pub struct CfH2Pool {
    lanes: Mutex<HashMap<String, Arc<H2Lane>>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    failed_until: Mutex<HashMap<String, i64>>,
    setup_retry_after: Mutex<HashMap<i32, i64>>,
    next_lane: AtomicU64,
    next_channel: AtomicU64,
    closed: AtomicBool,
    tasks: TaskTracker,
}

impl CfH2Pool {
    pub fn new() -> Self {
        CfH2Pool {
            lanes: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            failed_until: Mutex::new(HashMap::new()),
            setup_retry_after: Mutex::new(HashMap::new()),
            next_lane: AtomicU64::new(0),
            next_channel: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            tasks: TaskTracker::new(),
        }
    }

    pub(crate) async fn open(
        self: &Arc<Self>,
        dc: i32,
        label: &str,
        cf_ws: &crate::cf_websocket::CfWebSocket,
    ) -> Option<Arc<H2Channel>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let now_ms = (now_monotonic() * 1000.0) as i64;
        if now_ms
            < self
                .setup_retry_after
                .lock()
                .await
                .get(&dc)
                .copied()
                .unwrap_or(0)
        {
            return None;
        }
        match tokio::time::timeout(SETUP_TIMEOUT, self.open_inner(dc, label, cf_ws)).await {
            Ok(v) => v,
            Err(_) => {
                self.setup_retry_after.lock().await.insert(
                    dc,
                    (now_monotonic() + DOMAIN_COOLDOWN.as_secs_f64()) as i64 * 1000,
                );
                STATS.h2_errors.fetch_add(1, Ordering::Relaxed);
                ldebug!("H2 DC{} setup timed out", dc);
                None
            }
        }
    }

    async fn open_inner(
        self: &Arc<Self>,
        dc: i32,
        label: &str,
        cf_ws: &crate::cf_websocket::CfWebSocket,
    ) -> Option<Arc<H2Channel>> {
        if !DC_DEFAULT_IPS.contains_key(&dc) {
            ldebug!("H2 unsupported DC{}", dc);
            return None;
        }

        let domains = crate::balancer::BALANCER.read().get_domains_for_dc(dc);
        for base_domain in domains {
            if cf_ws.tls_in_cooldown(dc, &base_domain) {
                continue;
            }
            let host = format!("kws{}.{}", dc, base_domain);
            let lock = {
                let mut locks = self.locks.lock().await;
                locks
                    .entry(host.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone()
            };
            let _guard = lock.lock().await;
            if self.closed.load(Ordering::Acquire) {
                return None;
            }

            let now_ms = (now_monotonic() * 1000.0) as i64;
            let failed = {
                let f = self.failed_until.lock().await;
                f.get(&host).copied().unwrap_or(0)
            };
            if now_ms < failed {
                continue;
            }

            let lane = {
                let mut lanes = self.lanes.lock().await;
                if lanes
                    .get(&host)
                    .is_some_and(|lane| lane.transport.is_broken())
                {
                    lanes.remove(&host);
                }
                lanes.get(&host).cloned()
            };
            let lane = match lane {
                Some(l) => l,
                None => {
                    let lane_id = self.next_lane.fetch_add(1, Ordering::Relaxed) + 1;
                    STATS.h2_tcp_connections.fetch_add(1, Ordering::Relaxed);
                    match H2Transport::connect(&host, SETUP_TIMEOUT, &self.tasks).await {
                        Ok(transport) => {
                            // _preflight: HEAD /api, 2xx/405/501 разрешены.
                            match transport
                                .request("HEAD", "/api", &[], &[], Duration::from_secs(8))
                                .await
                            {
                                Ok(resp)
                                    if (200..300).contains(&resp.status)
                                        || resp.status == 405
                                        || resp.status == 501 => {}
                                Ok(resp) => {
                                    STATS.h2_errors.fetch_add(1, Ordering::Relaxed);
                                    ldebug!(
                                        "[{}] H2 lane={} preflight HTTP {}",
                                        label,
                                        lane_id,
                                        resp.status
                                    );
                                    self.failed_until.lock().await.insert(
                                        host.clone(),
                                        (now_monotonic() + DOMAIN_COOLDOWN.as_secs_f64()) as i64
                                            * 1000,
                                    );
                                    transport.close().await;
                                    continue;
                                }
                                Err(e) => {
                                    STATS.h2_errors.fetch_add(1, Ordering::Relaxed);
                                    ldebug!(
                                        "[{}] H2 lane={} preflight failed: {}",
                                        label,
                                        lane_id,
                                        e
                                    );
                                    self.failed_until.lock().await.insert(
                                        host.clone(),
                                        (now_monotonic() + DOMAIN_COOLDOWN.as_secs_f64()) as i64
                                            * 1000,
                                    );
                                    transport.close().await;
                                    continue;
                                }
                            }
                            let l = Arc::new(H2Lane {
                                host: host.clone(),
                                lane_id,
                                transport,
                                capacity: SyncMutex::new((0, 0)),
                                reply_budget: Arc::new(Semaphore::new(MAX_LANE_REPLY_BYTES)),
                                tasks: self.tasks.clone(),
                                closed: AtomicBool::new(false),
                                notify: Arc::new(Notify::new()),
                            });
                            self.lanes.lock().await.insert(host.clone(), l.clone());
                            l
                        }
                        Err(e) => {
                            STATS.h2_errors.fetch_add(1, Ordering::Relaxed);
                            ldebug!("[{}] H2 lane={} connect failed: {}", label, lane_id, e);
                            self.failed_until.lock().await.insert(
                                host.clone(),
                                (now_monotonic() + DOMAIN_COOLDOWN.as_secs_f64()) as i64 * 1000,
                            );
                            continue;
                        }
                    }
                }
            };

            let channel_id = self.next_channel.fetch_add(1, Ordering::Relaxed) + 1;
            let channel = H2Channel::new(channel_id, label.to_string(), lane.clone());
            crate::balancer::BALANCER
                .write()
                .update_domain_for_dc(dc, &base_domain);
            ldebug!(
                "[{}] ROUTE DC{} media -> H2 lane={} channel={} host={}",
                label,
                dc,
                lane.lane_id,
                channel_id,
                host
            );
            return Some(channel);
        }
        ldebug!("[{}] H2 DC{} unavailable; using WS", label, dc);
        None
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.tasks.close();
        let lanes: Vec<_> = self.lanes.lock().await.values().cloned().collect();
        for lane in lanes {
            lane.closed.store(true, Ordering::Release);
            lane.notify.notify_waiters();
            lane.transport.close().await;
        }
        self.tasks.wait().await;
        self.lanes.lock().await.clear();
    }
}

// ---------------------------------------------------------------------------
// bridge_h2 — cf_h2.py::bridge_h2
// ---------------------------------------------------------------------------

pub async fn bridge_h2<R, W>(
    mut reader: R,
    mut writer: W,
    channel: Arc<H2Channel>,
    mut clt_dec: TrackedStream,
    mut clt_enc: TrackedStream,
    tag: u32,
    label: String,
    cancel: CancellationToken,
) -> bool
where
    R: AsyncReadExt + Unpin + Send + 'static,
    W: AsyncWriteExt + Unpin + Send + 'static,
{
    let mut rx = match channel.take_receiver() {
        Some(rx) => rx,
        None => return false,
    };

    let _cancel_requests = channel.cancel.clone().drop_guard();
    let upload = async {
        loop {
            let (body, _quick) = read_native_packet(&mut reader, &mut clt_dec, tag).await?;
            if !channel.send(&body, None).await {
                if channel.closed.load(Ordering::Acquire) {
                    // Let the download side deliver the transport code first.
                    std::future::pending::<()>().await;
                }
                return Err(CfH2Error::Closed);
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), CfH2Error>(())
    };

    let download = async {
        loop {
            let notified = channel.notify.notified();
            let failure = channel.failure.lock().clone();
            if let Some(error) = failure {
                let code = error.code();
                if code < 0 {
                    let mut error_reply = encode_reply(&code.to_le_bytes(), tag)?;
                    clt_enc.xor(&mut error_reply);
                    let _ = writer.write_all(&error_reply).await;
                    let _ = writer.flush().await;
                }
                return Err(error);
            }
            let (reply, _permit) = tokio::select! {
                biased;
                _ = notified => continue,
                reply = rx.recv() => reply.ok_or(CfH2Error::Closed)?,
            };
            let mut encrypted = encode_reply(&reply, tag)?;
            clt_enc.xor(&mut encrypted);
            if writer.write_all(&encrypted).await.is_err() {
                return Err(CfH2Error::Native("client write failed".to_string()));
            }
            writer
                .flush()
                .await
                .map_err(|e| CfH2Error::Native(e.to_string()))?;
            STATS
                .bytes_down
                .fetch_add(reply.len() as i64, Ordering::Relaxed);
            ldebug!(
                "[{}] H2 channel={} reply {} bytes",
                label,
                channel.id,
                reply.len()
            );
        }
        #[allow(unreachable_code)]
        Ok::<(), CfH2Error>(())
    };
    let recover = async {
        channel.recover().await;
        std::future::pending::<()>().await;
    };

    tokio::select! {
        _ = cancel.cancelled() => {}
        res = upload => { if let Err(e) = res { ldebug!("[{}] H2 upload ended: {}", label, e); } }
        res = download => { if let Err(e) = res { ldebug!("[{}] H2 download ended: {}", label, e); } }
        _ = recover => {}
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams() -> (TrackedStream, TrackedStream) {
        let key = [0x11u8; 32];
        let iv = [0x22u8; 16];
        (TrackedStream::new(&key, &iv), TrackedStream::new(&key, &iv))
    }

    #[tokio::test]
    async fn abridged_packet_roundtrip() {
        let (mut enc, mut dec) = streams();
        let body = vec![7u8; 24];
        let mut frame = vec![6u8]; // 24 / 4 words
        frame.extend_from_slice(&body);
        enc.xor(&mut frame);

        let mut reader = std::io::Cursor::new(frame);
        let (got, quick) = read_native_packet(&mut reader, &mut dec, PROTO_TAG_ABRIDGED)
            .await
            .unwrap();
        assert_eq!(got, body);
        assert!(!quick);
    }

    #[tokio::test]
    async fn intermediate_packet_roundtrip_quick_bit() {
        let (mut enc, mut dec) = streams();
        let body = vec![3u8; 28];
        let mut frame = ((28u32) | 0x8000_0000).to_le_bytes().to_vec();
        frame.extend_from_slice(&body);
        enc.xor(&mut frame);

        let mut reader = std::io::Cursor::new(frame);
        let (got, quick) = read_native_packet(&mut reader, &mut dec, PROTO_TAG_INTERMEDIATE)
            .await
            .unwrap();
        assert_eq!(got, body);
        assert!(quick);
    }

    #[test]
    fn reply_framing_matches_protocol() {
        let body = vec![1u8; 24];
        let abridged = encode_reply(&body, PROTO_TAG_ABRIDGED).unwrap();
        assert_eq!(abridged[0], 6);
        assert_eq!(&abridged[1..], &body[..]);

        let plain = encode_reply(&body, PROTO_TAG_INTERMEDIATE).unwrap();
        assert_eq!(plain.len(), 28);
        assert_eq!(&plain[..4], &24u32.to_le_bytes());
        assert_eq!(&plain[4..], &body[..]);

        let secure = encode_reply(&body, PROTO_TAG_SECURE).unwrap();
        assert!(secure.len() >= 28 && secure.len() <= 31);
        let declared = u32::from_le_bytes([secure[0], secure[1], secure[2], secure[3]]) as usize;
        assert_eq!(declared + 4, secure.len());
    }
}
