//! Fake TLS (ee-secret) — порт proxy/fake_tls.py.
//!
//! Structural skeleton: client hello HMAC verify, ServerHello + CCS + one
//! ApplicationData record, record wrapping for the bidirectional tunnel and
//! masking relay for non-proxy probes.

use crate::config::{log_debug, log_warn, STATS};
use hmac::{Hmac, KeyInit, Mac};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use sha2::Sha256;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;

pub const TLS_RECORD_HANDSHAKE: u8 = 0x16;
pub const TLS_RECORD_CCS: u8 = 0x14;
pub const TLS_RECORD_APPDATA: u8 = 0x17;

const CLIENT_RANDOM_OFFSET: usize = 11;
const CLIENT_RANDOM_LEN: usize = 32;
const SESSION_ID_OFFSET: usize = 44;
const SESSION_ID_LEN: usize = 32;

const TIMESTAMP_TOLERANCE: i64 = 120;
const TLS_APPDATA_MAX: usize = 16384;

const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
const EXT_KEY_SHARE: u16 = 0x0033;
const GROUP_X25519: u16 = 0x001d;
const GROUP_X25519MLKEM768: u16 = 0x11ec;
const X25519MLKEM768_CLIENT_SHARE_LEN: u16 = 1216;
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
const X25519_KEY_LEN: usize = 32;
// TLS 1.3 suites in the order a typical server picks them from the client list.
const CIPHER_PREFERENCE: [u16; 3] = [0x1301, 0x1303, 0x1302];

// Without a site profile stay near the 64-byte record telemt passed DPI with,
// far from the 1900-2100 bytes of the classic MTProxy answer.
const APPDATA_MIN: usize = 64;
const FALLBACK_APPDATA_MIN: usize = 64;
const FALLBACK_APPDATA_MAX: usize = 160;
const SERVER_HELLO_DELAY_MIN: f64 = 0.008;
const SERVER_HELLO_DELAY_MAX: f64 = 0.024;
const PROFILE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

// replay_cache: a valid ClientHello stays valid for ±120 s, remember its
// random this long so a recorded hello cannot be replayed forever.
const REPLAY_WINDOW_SECS: u64 = 2 * 120 + 1;
const REPLAY_CACHE_SIZE: usize = 65536;

const READ_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const READ_RECORD_TIMEOUT: Duration = Duration::from_secs(10);
const MASKING_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const CCS_FRAME: [u8; 6] = [0x14, 0x03, 0x03, 0x00, 0x01, 0x01];

const SH_RANDOM_OFF: usize = 11;

type HmacSha256 = Hmac<Sha256>;

pub struct FakeTlsStream {
    pub read: Box<dyn AsyncRead + Send + Unpin>,
    pub write: Box<dyn AsyncWrite + Send + Unpin>,
}

// ---------------------------------------------------------------------------
// Profiled ApplicationData record length
// ---------------------------------------------------------------------------

// 0 означает None (профиль ещё не измерен).
static PROFILLED_APPDATA_LEN: AtomicI32 = AtomicI32::new(0);

/// Аналог set_profiled_appdata_len() из fake_tls.py: None сбрасывает профиль,
/// значение ограничивается [64, 16384].
pub fn set_profiled_appdata_len(length: Option<usize>) {
    let v = match length {
        None => 0,
        Some(n) => n.clamp(APPDATA_MIN, TLS_APPDATA_MAX) as i32,
    };
    PROFILLED_APPDATA_LEN.store(v, Ordering::Relaxed);
}

fn profiled_appdata_len() -> Option<usize> {
    let v = PROFILLED_APPDATA_LEN.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(v as usize)
    }
}

fn appdata_len() -> usize {
    match profiled_appdata_len() {
        Some(n) => n,
        None => rand::random_range(FALLBACK_APPDATA_MIN..=FALLBACK_APPDATA_MAX),
    }
}

/// Length of the first ApplicationData record in a server's first flight.
/// `None` — need more data, `Some(0)` — the flight cannot contain one.
fn first_appdata_record_len(data: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    while pos + 5 <= data.len() {
        let rtype = data[pos];
        let rec_len = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
        if rtype == TLS_RECORD_APPDATA {
            return Some(rec_len);
        }
        if rtype != TLS_RECORD_HANDSHAKE && rtype != TLS_RECORD_CCS {
            return Some(0);
        }
        pos += 5 + rec_len;
    }
    None
}

/// Measure the first encrypted record the masking site sends after ServerHello.
/// Only the raw first flight is read; the TLS handshake is never completed.
pub async fn probe_appdata_len(domain: &str) -> Option<usize> {
    // rustls build с TLS 1.3 и ALPN h2/http1.1 даёт реалистичный ClientHello,
    // как ssl.MemoryBIO в оригинале. Проверка сертификата не нужна — мы не
    // завершаем handshake, а читаем только первый flight.
    let server_name = rustls_pki_types::ServerName::try_from(domain.to_string()).ok()?;
    let mut cfg = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let mut client = rustls::client::ClientConnection::new(Arc::new(cfg), server_name).ok()?;
    let mut hello = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut hello).ok()?;
    }
    if hello.is_empty() {
        return None;
    }

    let mut stream = match tokio::time::timeout(
        PROFILE_PROBE_TIMEOUT,
        TcpStream::connect((domain, 443u16)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        _ => return None,
    };

    let deadline = Instant::now() + PROFILE_PROBE_TIMEOUT;
    if tokio::time::timeout(PROFILE_PROBE_TIMEOUT, stream.write_all(&hello))
        .await
        .ok()?
        .is_err()
    {
        return None;
    }

    let mut flight = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let mut chunk = [0u8; 16384];
        let n = match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            _ => return None,
        };
        if n == 0 {
            return None;
        }
        flight.extend_from_slice(&chunk[..n]);
        if let Some(len) = first_appdata_record_len(&flight) {
            return if len == 0 { None } else { Some(len) };
        }
    }
}

// ---------------------------------------------------------------------------
// Replay cache
// ---------------------------------------------------------------------------

struct ReplayCache {
    entries: HashMap<[u8; 32], Instant>,
    order: VecDeque<([u8; 32], Instant)>,
}

impl ReplayCache {
    fn new() -> Self {
        ReplayCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn first_seen(&mut self, client_random: [u8; 32]) -> bool {
        let now = Instant::now();
        let expiry = now + Duration::from_secs(REPLAY_WINDOW_SECS);

        // Insertion order is expiry order, so stale entries are at the front.
        while let Some((_, exp)) = self.order.front() {
            if *exp > now {
                break;
            }
            if let Some((key, _)) = self.order.pop_front() {
                self.entries.remove(&key);
            }
        }

        if self.entries.contains_key(&client_random) {
            return false;
        }
        if self.entries.len() >= REPLAY_CACHE_SIZE {
            if let Some((key, _)) = self.order.pop_front() {
                self.entries.remove(&key);
            }
        }
        self.entries.insert(client_random, expiry);
        self.order.push_back((client_random, expiry));
        true
    }
}

// One cache per process on purpose: it survives proxy restarts, so a hello
// accepted just before a restart cannot be replayed right after it.
static REPLAY_CACHE: Lazy<Mutex<ReplayCache>> = Lazy::new(|| Mutex::new(ReplayCache::new()));

// ---------------------------------------------------------------------------
// ClientHello parsing / ServerHello construction
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ClientHelloInfo {
    cipher_suites: HashSet<u16>,
    key_shares: HashMap<u16, u16>,
}

fn read_u16(data: &[u8], pos: usize) -> Option<u16> {
    let b = data.get(pos..pos + 2)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

/// Extract offered cipher suites and key_share groups from a ClientHello.
/// Malformed input yields empty info → plain X25519 / TLS_AES_128 answer.
fn parse_client_hello(data: &[u8]) -> ClientHelloInfo {
    let mut info = ClientHelloInfo::default();

    // pos = 5 (record) + 4 (hs type+len) + 2 (version) + 32 (random)
    let mut pos = 5 + 4 + 2 + CLIENT_RANDOM_LEN;
    let sid_len = match data.get(pos) {
        Some(&l) => l as usize,
        None => return info,
    };
    pos += 1 + sid_len;

    let suites_len = match read_u16(data, pos) {
        Some(n) => n as usize,
        None => return info,
    };
    pos += 2;
    if pos + suites_len > data.len() {
        return info;
    }
    let suites_end = pos + suites_len;
    let mut off = pos;
    while off + 2 <= suites_end {
        if let Some(suite) = read_u16(data, off) {
            info.cipher_suites.insert(suite);
        }
        off += 2;
    }
    pos = suites_end;

    let comp_len = match data.get(pos) {
        Some(&l) => l as usize,
        None => return info,
    };
    pos += 1 + comp_len;
    let ext_total = match read_u16(data, pos) {
        Some(n) => n as usize,
        None => return info,
    };
    pos += 2;
    let ext_end = std::cmp::min(pos + ext_total, data.len());

    while pos + 4 <= ext_end {
        let ext_type = match read_u16(data, pos) {
            Some(v) => v,
            None => break,
        };
        let ext_len = match read_u16(data, pos + 2) {
            Some(v) => v as usize,
            None => break,
        };
        pos += 4;

        if ext_type == EXT_KEY_SHARE && pos + 2 <= ext_end {
            if let Some(shares_len) = read_u16(data, pos) {
                let shares_end = std::cmp::min(pos + 2 + shares_len as usize, ext_end);
                let mut soff = pos + 2;
                while soff + 4 <= shares_end {
                    let group = match read_u16(data, soff) {
                        Some(v) => v,
                        None => break,
                    };
                    let key_len = match read_u16(data, soff + 2) {
                        Some(v) => v,
                        None => break,
                    };
                    soff += 4 + key_len as usize;
                    if soff <= shares_end {
                        info.key_shares.entry(group).or_insert(key_len);
                    }
                }
            }
        }
        pos += ext_len;
    }

    info
}

fn select_cipher_suite(info: &ClientHelloInfo) -> u16 {
    for suite in CIPHER_PREFERENCE {
        if info.cipher_suites.contains(&suite) {
            return suite;
        }
    }
    CIPHER_PREFERENCE[0]
}

/// Real public keys are field elements below 2^255; keep the top bit clear.
fn x25519_public_key() -> [u8; X25519_KEY_LEN] {
    let mut key = [0u8; X25519_KEY_LEN];
    rand::fill(&mut key);
    key[X25519_KEY_LEN - 1] &= 0x7f;
    key
}

/// Mirror the hybrid post-quantum group when the client offers it, as current
/// browsers and servers do; the client never derives keys from it.
fn server_key_share(info: &ClientHelloInfo) -> (u16, Vec<u8>) {
    if info.key_shares.get(&GROUP_X25519MLKEM768) == Some(&X25519MLKEM768_CLIENT_SHARE_LEN) {
        let mut ke = Vec::with_capacity(MLKEM768_CIPHERTEXT_LEN + X25519_KEY_LEN);
        ke.resize(MLKEM768_CIPHERTEXT_LEN, 0);
        rand::fill(&mut ke);
        ke.extend_from_slice(&x25519_public_key());
        (GROUP_X25519MLKEM768, ke)
    } else {
        (GROUP_X25519, x25519_public_key().to_vec())
    }
}

/// ServerHello + CCS + one ApplicationData record.
/// Telegram clients parse exactly these three records and check the HMAC over
/// all of them, so the shape must stay fixed while sizes may vary.
fn build_server_hello(
    secret: &[u8],
    client_random: &[u8; 32],
    session_id: &[u8; 32],
    info: &ClientHelloInfo,
) -> Vec<u8> {
    let (group, key_exchange) = server_key_share(info);

    // supported_versions FIRST, then key_share — как в fake_tls.py.
    let mut extensions = Vec::with_capacity(6 + 8 + key_exchange.len());
    extensions.extend_from_slice(&EXT_SUPPORTED_VERSIONS.to_be_bytes());
    extensions.extend_from_slice(&2u16.to_be_bytes());
    extensions.extend_from_slice(&[0x03, 0x04]); // TLS_VERSION_13
    extensions.extend_from_slice(&EXT_KEY_SHARE.to_be_bytes());
    extensions.extend_from_slice(&((4 + key_exchange.len()) as u16).to_be_bytes());
    extensions.extend_from_slice(&group.to_be_bytes());
    extensions.extend_from_slice(&(key_exchange.len() as u16).to_be_bytes());
    extensions.extend_from_slice(&key_exchange);

    let mut body = Vec::with_capacity(2 + 32 + 1 + 32 + 2 + 1 + 2 + extensions.len());
    body.extend_from_slice(&[0x03, 0x03]); // TLS_VERSION_12
    body.extend_from_slice(&[0u8; 32]);
    body.push(session_id.len() as u8);
    body.extend_from_slice(session_id);
    body.extend_from_slice(&select_cipher_suite(info).to_be_bytes());
    body.push(0);
    body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    body.extend_from_slice(&extensions);

    let mut message = Vec::with_capacity(4 + body.len());
    message.push(0x02);
    message.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    message.extend_from_slice(&body);

    let mut response = Vec::with_capacity(5 + message.len() + CCS_FRAME.len() + 5 + 2100);
    response.push(TLS_RECORD_HANDSHAKE);
    response.extend_from_slice(&[0x03, 0x03]);
    response.extend_from_slice(&(message.len() as u16).to_be_bytes());
    response.extend_from_slice(&message);

    response.extend_from_slice(&CCS_FRAME);

    let app_len = appdata_len();
    response.push(TLS_RECORD_APPDATA);
    response.extend_from_slice(&[0x03, 0x03]);
    response.extend_from_slice(&(app_len as u16).to_be_bytes());
    let start = response.len();
    response.resize(start + app_len, 0);
    rand::fill(&mut response[start..]);

    let mut mac = HmacSha256::new_from_slice(secret).unwrap();
    mac.update(client_random);
    mac.update(&response);
    let server_random = mac.finalize().into_bytes();
    response[SH_RANDOM_OFF..SH_RANDOM_OFF + 32].copy_from_slice(&server_random);
    response
}

/// Constant-time comparison of the first 28 bytes (hmac.compare_digest).
fn ct_eq_prefix(a: &[u8], b: &[u8], n: usize) -> bool {
    let mut diff = 0u8;
    for i in 0..n {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn verify_client_hello(data: &[u8], secret: &[u8]) -> Option<([u8; 32], [u8; 32], i64)> {
    if data.len() < 43 {
        return None;
    }
    if data[0] != TLS_RECORD_HANDSHAKE {
        return None;
    }
    if data[5] != 0x01 {
        return None;
    }

    let mut client_random = [0u8; 32];
    client_random
        .copy_from_slice(&data[CLIENT_RANDOM_OFFSET..CLIENT_RANDOM_OFFSET + CLIENT_RANDOM_LEN]);

    let mut zeroed = data.to_vec();
    for b in &mut zeroed[CLIENT_RANDOM_OFFSET..CLIENT_RANDOM_OFFSET + CLIENT_RANDOM_LEN] {
        *b = 0;
    }

    let mut mac = HmacSha256::new_from_slice(secret).ok()?;
    mac.update(&zeroed);
    let expected = mac.finalize().into_bytes();

    if !ct_eq_prefix(&expected, &client_random, 28) {
        return None;
    }

    let mut ts_bytes = [0u8; 4];
    for i in 0..4 {
        ts_bytes[i] = client_random[28 + i] ^ expected[28 + i];
    }
    let timestamp = u32::from_le_bytes(ts_bytes) as i64;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if (now - timestamp).abs() > TIMESTAMP_TOLERANCE {
        return None;
    }

    let mut session_id = [0u8; 32];
    if data.len() >= SESSION_ID_OFFSET + SESSION_ID_LEN && data[43] == 0x20 {
        session_id
            .copy_from_slice(&data[SESSION_ID_OFFSET..SESSION_ID_OFFSET + SESSION_ID_LEN]);
    }

    Some((client_random, session_id, timestamp))
}

fn wrap_tls_record(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 5 * (data.len() / TLS_APPDATA_MAX + 1));
    let mut offset = 0;
    while offset < data.len() {
        let end = std::cmp::min(offset + TLS_APPDATA_MAX, data.len());
        let chunk = &data[offset..end];
        out.push(TLS_RECORD_APPDATA);
        out.extend_from_slice(&[0x03, 0x03]);
        out.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        out.extend_from_slice(chunk);
        offset = end;
    }
    out
}

// ---------------------------------------------------------------------------
// Bidirectional TLS-record tunnel
// ---------------------------------------------------------------------------

/// Persisted across polls: an `async` future that does `read_exact` is NOT
/// cancel-safe, so partial header bytes must live in the struct.
struct TlsRecordReader {
    inner: ReadHalf<TcpStream>,
    buf: Vec<u8>,
    pos: usize,
    hdr: [u8; 5],
    hdr_filled: usize,
    read_left: usize,
    skip_left: usize,
}

impl TlsRecordReader {
    fn new(inner: ReadHalf<TcpStream>) -> Self {
        TlsRecordReader {
            inner,
            buf: Vec::new(),
            pos: 0,
            hdr: [0u8; 5],
            hdr_filled: 0,
            read_left: 0,
            skip_left: 0,
        }
    }
}

impl AsyncRead for TlsRecordReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();

        loop {
            let avail = this.buf.len() - this.pos;
            if avail > 0 {
                let n = std::cmp::min(avail, buf.remaining());
                let src = &this.buf[this.pos..this.pos + n];
                buf.put_slice(src);
                this.pos += n;
                if this.pos == this.buf.len() {
                    this.buf.clear();
                    this.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }

            // Rest of a partially read ApplicationData record.
            if this.read_left > 0 {
                let want = std::cmp::min(std::cmp::min(this.read_left, 16384), buf.remaining());
                if want == 0 {
                    return Poll::Ready(Ok(()));
                }
                let mut tmp = [0u8; 16384];
                let mut rb = ReadBuf::new(&mut tmp[..want]);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();
                        if n == 0 {
                            return Poll::Ready(Ok(()));
                        }
                        this.read_left -= n;
                        buf.put_slice(&tmp[..n]);
                        return Poll::Ready(Ok(()));
                    }
                }
            }

            // Skip CCS payload, preserving progress across polls.
            if this.skip_left > 0 {
                let want = std::cmp::min(this.skip_left, 16384);
                let mut tmp = [0u8; 16384];
                let mut rb = ReadBuf::new(&mut tmp[..want]);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();
                        if n == 0 {
                            return Poll::Ready(Ok(()));
                        }
                        this.skip_left -= n;
                        continue;
                    }
                }
            }

            // Read the 5-byte record header without dropping partial bytes.
            while this.hdr_filled < 5 {
                let mut one = [0u8; 1];
                let mut rb = ReadBuf::new(&mut one);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        if rb.filled().is_empty() {
                            return Poll::Ready(Ok(()));
                        }
                        this.hdr[this.hdr_filled] = one[0];
                        this.hdr_filled += 1;
                    }
                }
            }

            let rtype = this.hdr[0];
            let rec_len = u16::from_be_bytes([this.hdr[3], this.hdr[4]]) as usize;
            this.hdr_filled = 0;

            if rtype == TLS_RECORD_CCS {
                this.skip_left = rec_len;
                continue;
            }
            if rtype != TLS_RECORD_APPDATA {
                return Poll::Ready(Ok(()));
            }
            this.read_left = rec_len;
        }
    }
}

/// Keeps pending wrapped bytes across polls so the number returned to tokio
/// always maps to exactly `buf.len()` original bytes.
struct TlsRecordWriter {
    inner: WriteHalf<TcpStream>,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl TlsRecordWriter {
    fn new(inner: WriteHalf<TcpStream>) -> Self {
        TlsRecordWriter {
            inner,
            pending: Vec::new(),
            pending_pos: 0,
        }
    }
}

impl AsyncWrite for TlsRecordWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.pending_pos == this.pending.len() {
            this.pending = wrap_tls_record(buf);
            this.pending_pos = 0;
        }
        while this.pending_pos < this.pending.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.pending[this.pending_pos..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "faketls write: connection closed",
                    )))
                }
                Poll::Ready(Ok(n)) => this.pending_pos += n,
            }
        }
        this.pending.clear();
        this.pending_pos = 0;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// Handshake / masking
// ---------------------------------------------------------------------------

pub async fn server_handshake(
    mut conn: TcpStream,
    first: u8,
    secret: &[u8],
    masking: &str,
    label: &str,
) -> Option<FakeTlsStream> {
    let mut hdr_rest = [0u8; 4];
    match tokio::time::timeout(READ_HANDSHAKE_TIMEOUT, conn.read_exact(&mut hdr_rest)).await {
        Ok(Ok(_)) => {}
        _ => {
            log_debug(&format!("[{}] incomplete TLS record header", label));
            return None;
        }
    }

    let mut tls_header = [0u8; 5];
    tls_header[0] = first;
    tls_header[1..5].copy_from_slice(&hdr_rest);
    let record_len = u16::from_be_bytes([tls_header[3], tls_header[4]]) as usize;

    let mut body = vec![0u8; record_len];
    match tokio::time::timeout(READ_RECORD_TIMEOUT, conn.read_exact(&mut body)).await {
        Ok(Ok(_)) => {}
        _ => {
            log_debug(&format!("[{}] incomplete TLS record body", label));
            return None;
        }
    }

    let mut client_hello = Vec::with_capacity(5 + record_len);
    client_hello.extend_from_slice(&tls_header);
    client_hello.extend_from_slice(&body);

    let (client_random, session_id, ts) = match verify_client_hello(&client_hello, secret) {
        Some(v) => v,
        None => {
            log_debug(&format!(
                "[{}] Fake TLS verify failed (size={} rec={}) -> masking",
                label,
                client_hello.len(),
                record_len
            ));
            proxy_to_masking_domain(conn, client_hello, masking, label).await;
            return None;
        }
    };

    // A recorded hello stays valid for minutes; answering it again would tell
    // an active prober that this is a proxy, not the masking site.
    if !REPLAY_CACHE.lock().first_seen(client_random) {
        log_debug(&format!(
            "[{}] Fake TLS hello replayed (size={} rec={}) -> masking",
            label,
            client_hello.len(),
            record_len
        ));
        proxy_to_masking_domain(conn, client_hello, masking, label).await;
        return None;
    }

    log_debug(&format!("[{}] Fake TLS handshake ok (ts={})", label, ts));
    let info = parse_client_hello(&client_hello);
    let server_hello = build_server_hello(secret, &client_random, &session_id, &info);

    // SERVER_HELLO_DELAY = (0.008, 0.024)
    let delay = SERVER_HELLO_DELAY_MIN
        + rand::random::<f64>() * (SERVER_HELLO_DELAY_MAX - SERVER_HELLO_DELAY_MIN);
    tokio::time::sleep(Duration::from_secs_f64(delay)).await;

    if conn.write_all(&server_hello).await.is_err() {
        return None;
    }
    let _ = conn.flush().await;

    let (r, w) = tokio::io::split(conn);
    Some(FakeTlsStream {
        read: Box::new(TlsRecordReader::new(r)),
        write: Box::new(TlsRecordWriter::new(w)),
    })
}

async fn proxy_to_masking_domain(mut conn: TcpStream, initial: Vec<u8>, domain: &str, label: &str) {
    let upstream = match tokio::time::timeout(
        MASKING_CONNECT_TIMEOUT,
        TcpStream::connect((domain, 443u16)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Err(e) => {
            log_warn(&format!(
                "[{}] masking: cannot connect to {}:443: {}",
                label, domain, e
            ));
            return;
        }
        Ok(Err(e)) => {
            log_warn(&format!(
                "[{}] masking: cannot connect to {}:443: {}",
                label, domain, e
            ));
            return;
        }
    };

    log_debug(&format!("[{}] masking -> {}:443", label, domain));
    STATS.connections_masked.fetch_add(1, Ordering::Relaxed);

    let mut upstream = upstream;
    if upstream.write_all(&initial).await.is_err() {
        return;
    }

    let _ = tokio::io::copy_bidirectional(&mut conn, &mut upstream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_hello_shape_matches_reference() {
        let secret = [0x11u8; 32];
        let client_random = [0u8; 32];
        let session_id = [0x22u8; 32];
        let info = ClientHelloInfo::default();

        let response = build_server_hello(&secret, &client_random, &session_id, &info);

        // record: 16 03 03 00 7a; handshake: 02 00 00 76
        assert_eq!(&response[..9], &[0x16, 0x03, 0x03, 0x00, 0x7a, 0x02, 0x00, 0x00, 0x76]);
        assert_eq!(response[43], 0x20);
        assert_eq!(&response[44..76], &session_id);
        assert_eq!(&response[76..78], &[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        assert_eq!(&response[79..81], &[0x00, 0x2e]); // extensions length
        // supported_versions FIRST, then key_share — как в fake_tls.py
        assert_eq!(
            &response[81..95],
            &[0x00, 0x2b, 0x00, 0x02, 0x03, 0x04, 0x00, 0x33, 0x00, 0x24, 0x00, 0x1d, 0x00, 0x20]
        );
        // CCS + one ApplicationData record (64..160 без профиля)
        assert_eq!(&response[127..133], &CCS_FRAME);
        assert_eq!(&response[133..136], &[0x17, 0x03, 0x03]);
        let app_len = u16::from_be_bytes([response[136], response[137]]) as usize;
        assert!((APPDATA_MIN..=FALLBACK_APPDATA_MAX).contains(&app_len));
        assert_eq!(response.len(), 138 + app_len);

        // server random = HMAC(secret, client_random || response), где поле
        // random в response ещё нулевое (как в fake_tls.py до подстановки).
        let mut hmac_input = response.clone();
        hmac_input[SH_RANDOM_OFF..SH_RANDOM_OFF + 32].fill(0);
        let mut mac = HmacSha256::new_from_slice(&secret).unwrap();
        mac.update(&client_random);
        mac.update(&hmac_input);
        let expected = mac.finalize().into_bytes();
        assert_eq!(&response[SH_RANDOM_OFF..SH_RANDOM_OFF + 32], &expected[..]);
    }

    #[test]
    fn hybrid_key_share_mirrors_client() {
        let mut info = ClientHelloInfo::default();
        info.key_shares.insert(GROUP_X25519MLKEM768, X25519MLKEM768_CLIENT_SHARE_LEN);
        let response = build_server_hello(&[0u8; 32], &[0u8; 32], &[0u8; 32], &info);

        assert_eq!(&response[3..5], &[0x04, 0xba]); // record length 1210
        assert_eq!(&response[79..81], &[0x04, 0x6e]); // extensions 1134
        assert_eq!(&response[81..87], &[0x00, 0x2b, 0x00, 0x02, 0x03, 0x04]);
        assert_eq!(&response[87..91], &[0x00, 0x33, 0x04, 0x64]);
        assert_eq!(&response[91..95], &[0x11, 0xec, 0x04, 0x60]);
        let appdata_at = 5 + 1210 + CCS_FRAME.len();
        assert_eq!(&response[appdata_at..appdata_at + 3], &[0x17, 0x03, 0x03]);
    }

    #[test]
    fn parse_client_hello_extracts_suites_and_shares() {
        // handshake: type+len+version (6) + random (32) + sid (1+32)
        let mut hello = vec![0u8; 5 + 4 + 2 + 32 + 1 + 32];
        hello[0] = TLS_RECORD_HANDSHAKE;
        hello[5] = 0x01;
        hello[5 + 4 + 2 + 32] = 32; // session id length
        // cipher suites
        hello.extend_from_slice(&[0x00, 0x04, 0x13, 0x01, 0x13, 0x02]);
        // compression
        hello.extend_from_slice(&[0x01, 0x00]);
        // extensions
        let ext_start = hello.len();
        hello.extend_from_slice(&[0x00, 0x00]); // placeholder ext total
        hello.extend_from_slice(&[0x00, 0x33, 0x04, 0xc4]); // key_share, len 1220
        hello.extend_from_slice(&[0x04, 0xc4]); // client shares length: 4 + 1216
        hello.extend_from_slice(&[0x11, 0xec, 0x04, 0xc0]); // group + key len
        hello.extend(std::iter::repeat(0u8).take(1216));
        let ext_len = (hello.len() - ext_start - 2) as u16;
        hello[ext_start..ext_start + 2].copy_from_slice(&ext_len.to_be_bytes());

        let info = parse_client_hello(&hello);
        assert!(info.cipher_suites.contains(&0x1301));
        assert!(info.cipher_suites.contains(&0x1302));
        assert_eq!(info.key_shares.get(&GROUP_X25519MLKEM768), Some(&1216));
        assert_eq!(select_cipher_suite(&info), 0x1301);
    }

    #[test]
    fn replay_cache_rejects_second_seen() {
        let mut cache = ReplayCache::new();
        let random = [0x42u8; 32];
        assert!(cache.first_seen(random));
        assert!(!cache.first_seen(random));
        assert!(cache.first_seen([0x43u8; 32]));
    }

    #[test]
    fn first_appdata_record_length_walks_records() {
        let flight = [
            0x16, 0x03, 0x03, 0x00, 0x02, 0x01, 0x02, // handshake
            0x14, 0x03, 0x03, 0x00, 0x01, 0x01, // CCS
            0x17, 0x03, 0x03, 0x00, 0x0a, // ApplicationData len 10
        ];
        assert_eq!(first_appdata_record_len(&flight), Some(10));
        assert_eq!(first_appdata_record_len(&flight[..13]), None);
        assert_eq!(first_appdata_record_len(&[0x15, 0, 0, 0, 0]), Some(0));
    }
}
