//! HTTP/2-транспорт — порт proxy/h2_transport.py.
//!
//! Одно HTTPS-соединение с ALPN `h2` на origin, до 64 мультиплексированных
//! потоков. Управление flow control и SETTINGS берёт на себя crate `h2`.

use crate::config::BUFFER_SIZE;
use crate::ldebug;
use bytes::Bytes;
use std::collections::HashMap;
use std::fmt;
use std::future::poll_fn;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsConnector;
use tokio_util::task::TaskTracker;

pub const IO_BATCH_SIZE: usize = 64 * 1024;
pub const MAX_PACKET: usize = 4 * 1024 * 1024;
pub const MAX_PLAIN_PADDING: usize = 256;

#[derive(Debug, Clone)]
pub enum H2Error {
    Connect(String),
    Timeout(String),
    Protocol(String),
    Http(u16, String),
    Io(String),
}

impl fmt::Display for H2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            H2Error::Connect(s) => write!(f, "connect: {}", s),
            H2Error::Timeout(s) => write!(f, "timeout: {}", s),
            H2Error::Protocol(s) => write!(f, "protocol: {}", s),
            H2Error::Http(c, s) => write!(f, "HTTP {}: {}", c, s),
            H2Error::Io(s) => write!(f, "io: {}", s),
        }
    }
}

impl std::error::Error for H2Error {}

impl From<std::io::Error> for H2Error {
    fn from(e: std::io::Error) -> Self {
        H2Error::Io(e.to_string())
    }
}

impl From<h2::Error> for H2Error {
    fn from(e: h2::Error) -> Self {
        H2Error::Protocol(e.to_string())
    }
}

#[derive(Debug)]
pub struct H2Response {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    _buffer_permits: Vec<OwnedSemaphorePermit>,
}

struct H2ConnInner {
    send: h2::client::SendRequest<Bytes>,
    host: String,
    driver: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn head_and_posts_work_across_http2_flow_control_windows() {
        let (client_io, server_io) = tokio::io::duplex(32 * 1024);
        let server = tokio::spawn(async move {
            let mut connection = h2::server::Builder::new()
                .initial_window_size(8 * 1024)
                .handshake::<_, Bytes>(server_io)
                .await
                .unwrap();
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    request = connection.accept() => {
                        let Some(Ok((request, mut responder))) = request else { break };
                        requests.spawn(async move {
                            let head = request.method() == http::Method::HEAD;
                            let mut incoming = request.into_body();
                            if head {
                                assert!(incoming.is_end_stream());
                                responder.send_response(http::Response::new(()), true).unwrap();
                                return;
                            }
                            let mut body = Vec::new();
                            while let Some(chunk) = incoming.data().await {
                                let chunk = chunk.unwrap();
                                body.extend_from_slice(&chunk);
                                incoming.flow_control().release_capacity(chunk.len()).unwrap();
                            }
                            let mut body = Bytes::from(body);
                            let mut outgoing = responder.send_response(http::Response::new(()), false).unwrap();
                            while !body.is_empty() {
                                outgoing.reserve_capacity(body.len().min(IO_BATCH_SIZE));
                                let capacity = poll_fn(|cx| outgoing.poll_capacity(cx)).await.unwrap().unwrap();
                                let chunk = body.split_to(capacity.min(body.len()));
                                outgoing.send_data(chunk, body.is_empty()).unwrap();
                            }
                        });
                    }
                    Some(result) = requests.join_next(), if !requests.is_empty() => result.unwrap(),
                }
            }
            while let Some(result) = requests.join_next().await {
                result.unwrap();
            }
        });
        let tasks = TaskTracker::new();
        let timeout = Duration::from_secs(5);
        let transport = H2Transport::handshake("localhost", client_io, &tasks)
            .await
            .unwrap();
        let response = transport
            .request("HEAD", "/api", &[], &[], timeout)
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert!(response.body.is_empty());

        // The uploads exceed the server stream window. The responses together
        // exceed the client connection window, so both windows must be returned.
        let first = vec![0x55; 3 * 1024 * 1024];
        let second = vec![0xaa; 3 * 1024 * 1024];
        let (a, b) = tokio::try_join!(
            transport.request("POST", "/api", &first, &[], timeout),
            transport.request("POST", "/api", &second, &[], timeout),
        )
        .unwrap();
        assert_eq!(a.body, first);
        assert_eq!(b.body, second);
        transport.close().await;
        tasks.close();
        tokio::time::timeout(timeout, tasks.wait()).await.unwrap();
        tokio::time::timeout(timeout, server)
            .await
            .unwrap()
            .unwrap();
    }
}

impl Drop for H2ConnInner {
    fn drop(&mut self) {
        if let Some(driver) = self.driver.get_mut() {
            driver.abort();
        }
    }
}

/// Одно соединение к CF origin. Клонируемый хендл; реальный коннект живёт,
/// пока жив последний клон.
#[derive(Clone)]
pub struct H2Transport {
    inner: Arc<H2ConnInner>,
}

impl H2Transport {
    pub(crate) async fn connect(
        host: &str,
        connect_timeout: Duration,
        tasks: &TaskTracker,
    ) -> Result<Self, H2Error> {
        let addr = format!("{}:443", host);
        let tcp = tokio::time::timeout(connect_timeout, crate::ws::connect_tcp(host, 443))
            .await
            .map_err(|_| H2Error::Timeout(format!("H2 TCP connect to {}", addr)))?
            .map_err(|e| H2Error::Connect(e.compact()))?;
        let _ = tcp.set_nodelay(true);
        let buf = BUFFER_SIZE
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(4 * 1024) as i32;
        let sock = socket2::SockRef::from(&tcp);
        let _ = sock.set_recv_buffer_size(buf as usize);
        let _ = sock.set_send_buffer_size(buf as usize);

        let server_name = rustls_pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| H2Error::Connect(format!("invalid host {}: {}", host, e)))?;
        let connector = TlsConnector::from(crate::tls::client_config(true, &["h2"]));
        let tls = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| H2Error::Timeout("H2 TLS handshake".to_string()))?
            .map_err(|e| H2Error::Connect(e.to_string()))?;

        // Оригинал требует согласованный ALPN h2.
        if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
            return Err(H2Error::Protocol(
                "CF origin did not negotiate h2".to_string(),
            ));
        }

        Self::handshake(host, tls, tasks).await
    }

    async fn handshake<T>(host: &str, stream: T, tasks: &TaskTracker) -> Result<Self, H2Error>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (send, conn) = h2::client::Builder::new()
            .initial_window_size(256 * 1024)
            .initial_connection_window_size(4 * 1024 * 1024)
            .handshake(stream)
            .await
            .map_err(|e| H2Error::Connect(e.to_string()))?;

        let driver = tasks.spawn(async move {
            if let Err(e) = conn.await {
                ldebug!(" h2 connection closed: {}", e);
            }
        });

        Ok(Self {
            inner: Arc::new(H2ConnInner {
                send,
                host: host.to_string(),
                driver: Mutex::new(Some(driver)),
            }),
        })
    }

    pub fn is_broken(&self) -> bool {
        self.inner.driver.try_lock().map_or(true, |driver| {
            driver
                .as_ref()
                .is_none_or(tokio::task::JoinHandle::is_finished)
        })
    }

    pub fn host(&self) -> &str {
        &self.inner.host
    }

    /// Один HTTP/2-запрос (HEAD или POST) с полным чтением body.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<H2Response, H2Error> {
        self.request_tracked(method, path, body, headers, timeout, None)
            .await
    }

    pub(crate) async fn request_tracked(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        headers: &[(&str, &str)],
        timeout: Duration,
        tracking: Option<(&Arc<Semaphore>, &AtomicBool)>,
    ) -> Result<H2Response, H2Error> {
        tokio::time::timeout(
            timeout,
            self.request_inner(method, path, body, headers, tracking),
        )
        .await
        .map_err(|_| H2Error::Timeout(format!("{method} {path}")))?
    }

    async fn request_inner(
        &self,
        method: &str,
        path: &str,
        mut body: &[u8],
        headers: &[(&str, &str)],
        tracking: Option<(&Arc<Semaphore>, &AtomicBool)>,
    ) -> Result<H2Response, H2Error> {
        if self.is_broken() {
            return Err(H2Error::Connect("H2 connection closed".to_string()));
        }

        let uri = format!("https://{}{}", self.inner.host, path);
        let mut builder = http::Request::builder().method(method).uri(&uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = builder
            .body(())
            .map_err(|e| H2Error::Protocol(e.to_string()))?;

        let mut send = self.inner.send.clone().ready().await?;
        let (resp_future, mut stream) = send.send_request(req, body.is_empty())?;
        let upload = async {
            while !body.is_empty() {
                stream.reserve_capacity(body.len().min(IO_BATCH_SIZE));
                let capacity = poll_fn(|cx| stream.poll_capacity(cx))
                    .await
                    .ok_or_else(|| H2Error::Protocol("H2 upload stream closed".to_string()))??;
                let (chunk, rest) = body.split_at(capacity.min(body.len()));
                stream.send_data(Bytes::copy_from_slice(chunk), rest.is_empty())?;
                body = rest;
            }
            Ok::<(), H2Error>(())
        };
        let download = async {
            let response = resp_future.await?;
            if let Some((_, receiving)) = tracking {
                receiving.store(true, Ordering::Release);
            }

            let status = response.status().as_u16();
            let mut resp_headers = HashMap::new();
            for (k, v) in response.headers() {
                if let Ok(s) = v.to_str() {
                    resp_headers.insert(k.as_str().to_string(), s.to_string());
                }
            }

            let mut body_out = Vec::new();
            let mut buffer_permits = Vec::new();
            if method == "HEAD" || status != 200 {
                return Ok(H2Response {
                    status,
                    headers: resp_headers,
                    body: body_out,
                    _buffer_permits: buffer_permits,
                });
            }
            let mut body_stream = response.into_body();
            loop {
                match body_stream.data().await {
                    Some(Ok(bytes)) => {
                        if body_out.len() + bytes.len() > MAX_PACKET {
                            return Err(H2Error::Protocol(
                                "H2 response exceeds native packet bound".to_string(),
                            ));
                        }
                        if let Some((budget, _)) = tracking {
                            let permit = budget
                                .clone()
                                .try_acquire_many_owned(bytes.len() as u32)
                                .map_err(|_| {
                                    H2Error::Protocol(
                                        "H2 lane response buffers exceeded bound".into(),
                                    )
                                })?;
                            buffer_permits.push(permit);
                        }
                        body_out.extend_from_slice(&bytes);
                        body_stream.flow_control().release_capacity(bytes.len())?;
                    }
                    Some(Err(e)) => return Err(H2Error::Protocol(e.to_string())),
                    None => break,
                }
            }

            Ok(H2Response {
                status,
                headers: resp_headers,
                body: body_out,
                _buffer_permits: buffer_permits,
            })
        };
        tokio::pin!(upload, download);
        tokio::select! {
            response = &mut download => {
                let response = response?;
                if response.status == 200 {
                    upload.await?;
                }
                Ok(response)
            }
            sent = &mut upload => {
                sent?;
                download.await
            }
        }
    }

    /// Закрытие соединения: останавливаем драйвер, что дропит TLS/TCP-сокет.
    pub async fn close(&self) {
        let mut driver = self.inner.driver.lock().await;
        if let Some(handle) = driver.as_mut() {
            handle.abort();
            let _ = handle.await;
            *driver = None;
        }
    }
}
