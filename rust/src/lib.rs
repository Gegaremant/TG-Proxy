pub mod balancer;
pub mod cf_h2;
mod cf_websocket;
pub mod cfproxy;
pub mod config;
pub mod crypto;
pub mod faketls;
pub mod h2_transport;
pub mod proxy;
pub mod tls;
pub mod ws;

use config::*;
use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use proxy::{parse_cidr_pool, run_proxy};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

// Глобальный рантайм — никогда не дропается
static RUNTIME: OnceCell<Runtime> = OnceCell::new();

struct ProxyState {
    handle: tokio::task::JoinHandle<()>,
    cancel_tasks: CancellationToken,
    network_changed: Arc<Notify>,
}

static STATE: OnceCell<Mutex<Option<ProxyState>>> = OnceCell::new();

fn state_cell() -> &'static Mutex<Option<ProxyState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        // Многопоточный рантайм, кол-во воркеров адекватно мобиле
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("tgwsproxy-rt")
            .enable_all()
            .build()
            .expect("failed to build global tokio runtime")
    })
}

fn cstr_to_string(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() }
}

// ---------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------

/// Registers a logging callback. The message is valid only for the duration of the call.
/// The callback must remain callable while registered and until any in-flight calls return.
#[unsafe(no_mangle)]
pub extern "C" fn SetLogCallback(callback: Option<LogCallback>) {
    *LOG_CALLBACK.write() = callback;
}

#[unsafe(no_mangle)]
pub extern "C" fn SetLogVerbose(verbose: c_int) {
    init_logging(verbose != 0);
}

/// # Safety
/// Указатели должны быть валидными C-строками (или null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn StartProxy(
    c_host: *const c_char,
    port: c_int,
    c_dc_ips: *const c_char,
    c_secret: *const c_char,
    verbose: c_int,
) -> c_int {
    let cell = state_cell();
    let mut guard = cell.lock();

    if guard.is_some() {
        return -1;
    }

    let host = cstr_to_string(c_host);
    let Ok(port) = u16::try_from(port) else {
        return -3;
    };
    if port == 0 {
        return -3;
    }
    let dc_ips_str = cstr_to_string(c_dc_ips);
    let secret_str = cstr_to_string(c_secret);
    let is_verbose = verbose != 0;

    let rt = runtime();
    let listener = match rt.block_on(tokio::net::TcpListener::bind((host.as_str(), port))) {
        Ok(listener) => listener,
        Err(error) => {
            lerror!("listen on {}:{}: {}", host, port, error);
            return -3;
        }
    };

    init_logging(is_verbose);
    cfproxy::clear_cfproxy_429_cooldowns();

    if secret_str.len() == 32 {
        if hex::decode(&secret_str).is_ok() {
            *PROXY_SECRET.write() = secret_str.clone();
        }
    }

    cfproxy::init_cfproxy_domains();
    let dc_opt_map: HashMap<i32, String> = parse_cidr_pool(&dc_ips_str);
    let cancel_tasks = CancellationToken::new();
    let network_changed = Arc::new(Notify::new());
    let cancel_root = cancel_tasks.clone();
    let handle = rt.spawn(run_proxy(
        host,
        port,
        dc_opt_map,
        cancel_root,
        listener,
        network_changed.clone(),
    ));

    *guard = Some(ProxyState {
        handle,
        cancel_tasks,
        network_changed,
    });

    0
}

#[unsafe(no_mangle)]
pub extern "C" fn NotifyNetworkChanged() {
    if let Some(state) = state_cell().lock().as_ref() {
        state.network_changed.notify_one();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn StopProxy() -> c_int {
    let cell = state_cell();
    let mut guard = cell.lock();

    let state = match guard.take() {
        Some(s) => s,
        None => return -1,
    };

    // graceful shutdown — НЕ дропаем рантайм
    linfo!("StopProxy: cancelling all tasks");
    state.cancel_tasks.cancel();

    if let Err(error) = runtime().block_on(state.handle) {
        lerror!("proxy task stopped: {}", error);
    }

    STATS.reset();
    proxy::clear_route_state();

    linfo!("StopProxy: exit");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn SetPoolSize(size: c_int) {
    // Оригинал: pool_size = max(0, N); 0 отключает преконнект пула.
    let mut n = size;
    if n < 0 {
        n = 0;
    }
    if n > 16 {
        n = 16;
    }
    POOL_SIZE.store(n, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn SetBufferSizeKb(kb: c_int) {
    // proxy --buf-kb: размер SO_RECVBUF/SO_SNDBUF, минимум 4KB.
    let mut n = kb;
    if n < 4 {
        n = 4;
    }
    if n > 4096 {
        n = 4096;
    }
    BUFFER_SIZE.store(n * 1024, Ordering::Relaxed);
    RECV_BUF.store(n * 1024, Ordering::Relaxed);
    SEND_BUF.store(n * 1024, Ordering::Relaxed);
}

/// # Safety
/// `c_cache_dir` — валидная C-строка или null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SetCfProxyCacheDir(c_cache_dir: *const c_char) {
    let dir = cstr_to_string(c_cache_dir);
    CFPROXY.write().cache_dir = dir.trim().to_string();
}

/// # Safety
/// `c_user_domain` — валидная C-строка или null (можно списком через , ; пробел).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SetCfProxyConfig(
    enabled: c_int,
    _priority: c_int,
    c_user_domain: *const c_char,
) {
    CFPROXY_ENABLED.store(enabled != 0, Ordering::Relaxed);
    let user_domain = cstr_to_string(c_user_domain);
    // Поддержка нескольких доменов как --cfproxy-domain (repeatable).
    let list = cfproxy::parse_cfproxy_domains(&user_domain);
    let mut cfg = CFPROXY.write();
    cfg.user_domain = list.join(",");
    if !list.is_empty() {
        cfg.domains = list.clone();
        cfg.active = list[0].clone();
        crate::balancer::BALANCER
            .write()
            .update_domains_list(&cfg.domains);
    }
}

/// # Safety
/// `c_domains` — валидная C-строка или null (--cfproxy-worker-domain, repeatable).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SetCfWorkerDomains(c_domains: *const c_char) {
    let raw = cstr_to_string(c_domains);
    *CF_WORKER_DOMAINS.write() = coerce_domain_list_str(&raw);
}

/// # Safety
/// `c_domain` — валидная C-строка или null (--fake-tls-domain, ee-secret).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SetFakeTlsDomain(c_domain: *const c_char) {
    let d = cstr_to_string(c_domain);
    *FAKE_TLS_DOMAIN.write() = d.trim().to_string();
}

#[unsafe(no_mangle)]
pub extern "C" fn SetDisableSecure(v: c_int) {
    // --no-secure: порт 80 для CF proxy/worker.
    DISABLE_SECURE.store(v != 0, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn SetForceTestDc(v: c_int) {
    // --force-test-dc: весь трафик на тестовые DC.
    FORCE_TEST_DC.store(v != 0, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn SetProxyProtocol(v: c_int) {
    // --proxy-protocol: принимать PROXY protocol v1.
    PROXY_PROTOCOL.store(v != 0, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn SetH2Enabled(v: c_int) {
    // --no-h2: выключает HTTP/2 media fallback.
    H2_ENABLED.store(v != 0, Ordering::Relaxed);
}

/// # Safety
/// `c_secret` — валидная C-строка или null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SetSecret(c_secret: *const c_char) {
    let s = cstr_to_string(c_secret);
    if s.len() != 32 {
        return;
    }
    if hex::decode(&s).is_err() {
        return;
    }
    *PROXY_SECRET.write() = s;
}

#[unsafe(no_mangle)]
pub extern "C" fn GetStats() -> *mut c_char {
    let s = STATS.summary();
    CString::new(s).unwrap_or_default().into_raw()
}

#[unsafe(no_mangle)]
pub extern "C" fn GetSecretWithPrefix() -> *mut c_char {
    // ee-secret при включённом FakeTLS: ee{secret}{domain_hex} — как в оригинале.
    let sec = PROXY_SECRET.read().clone();
    let ftls = FAKE_TLS_DOMAIN.read().clone();
    let full = if ftls.is_empty() {
        format!("dd{}", sec)
    } else {
        format!(
            "ee{}{}",
            sec,
            ftls.as_bytes()
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>()
        )
    };
    CString::new(full).unwrap_or_default().into_raw()
}

/// # Safety
/// `p` должен быть указателем, ранее возвращённым из этой библиотеки.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn FreeString(p: *mut c_char) {
    if p.is_null() {
        return;
    }
    unsafe {
        let _ = CString::from_raw(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Read};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[test]
    fn network_switch_keeps_listener_and_stop_allows_rebind() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = occupied.local_addr().unwrap();
        let host = CString::new("127.0.0.1").unwrap();
        let start_on = |port| unsafe {
            StartProxy(host.as_ptr(), port, std::ptr::null(), std::ptr::null(), 0)
        };
        let start = || start_on(i32::from(address.port()));
        assert_eq!(start_on(0), -3);
        assert_eq!(start(), -3);
        drop(occupied);
        let cf_enabled = CFPROXY_ENABLED.swap(false, Ordering::Relaxed);
        for cycle in 0..2 {
            assert_eq!(start(), 0);
            assert_eq!(start(), -1);
            let mut client = TcpStream::connect(address).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while STATS.connections_active.load(Ordering::Relaxed) == 0 {
                assert!(Instant::now() < deadline, "proxy did not accept client");
                std::thread::sleep(Duration::from_millis(5));
            }

            if cycle == 0 {
                NotifyNetworkChanged();
            } else {
                assert_eq!(StopProxy(), 0);
            }
            match client.read(&mut [0]) {
                Ok(0) => {}
                Err(err) if err.kind() == ErrorKind::ConnectionReset => {}
                result => panic!("client socket still open: {result:?}"),
            }
            if cycle == 0 {
                assert!(TcpStream::connect(address).is_ok());
                assert_eq!(StopProxy(), 0);
            }
            assert_eq!(STATS.connections_active.load(Ordering::Relaxed), 0);
        }
        assert_eq!(StopProxy(), -1);
        CFPROXY_ENABLED.store(cf_enabled, Ordering::Relaxed);
    }
}
