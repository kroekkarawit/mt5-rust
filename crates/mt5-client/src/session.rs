//! WebSocket session: encryption state, request/reply matching by command id, push fan-out.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mt5_proto::{cmd, crypto::Cipher, frame, Frame};
use tokio::sync::{broadcast, oneshot, watch, Mutex};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};

use crate::{Error, Result};

type Sink = futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, Message>;

/// Replies carry no request id: the n-th reply of a command answers its n-th request. So a
/// request is queued and sent under one lock (order on the wire = order in the queue), and a
/// request that gets no reply closes the session rather than shift every later pairing.
struct Shared {
    cipher: StdMutex<Cipher>,
    waiters: StdMutex<HashMap<u16, VecDeque<(u64, oneshot::Sender<Frame>)>>>,
    pushes: broadcast::Sender<Frame>,
    closed: AtomicBool,
    /// flips to true once, when the socket is gone (lets push readers stop waiting)
    closed_tx: watch::Sender<bool>,
    next_id: AtomicU64,
}

impl Shared {
    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.waiters.lock().unwrap().clear(); // drop senders → waiting requests see Closed
        let _ = self.closed_tx.send(true);
    }
}

pub struct Session {
    pub host: String,
    /// `wt_dtoken=...` from the upgrade response; needed for token re-login on a new connection.
    #[allow(dead_code)] // kept for token re-login on reconnect
    pub cookie: Option<String>,
    sink: Mutex<Sink>,
    shared: Arc<Shared>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Session {
    pub async fn open(host: &str, cookie: Option<&str>) -> Result<Self> {
        let url = format!("wss://{host}/terminal");
        let mut req = url.into_client_request()?;
        let h = req.headers_mut();
        h.insert("Origin", HeaderValue::from_str(&format!("https://{host}")).map_err(|e| Error::Other(e.to_string()))?);
        h.insert("User-Agent", HeaderValue::from_static("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) mt5-rust"));
        if let Some(c) = cookie {
            h.insert("Cookie", HeaderValue::from_str(c).map_err(|e| Error::Other(e.to_string()))?);
        }
        let (ws, resp) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(req)).await.map_err(|_| Error::Timeout("websocket connect"))??;
        let new_cookie = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.contains("wt_dtoken="))
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_string())
            .or_else(|| cookie.map(str::to_string));
        let (sink, mut stream) = ws.split();
        let (pushes, _) = broadcast::channel(4096);
        let (closed_tx, _) = watch::channel(false);
        let shared = Arc::new(Shared { cipher: StdMutex::new(Cipher::bootstrap()), waiters: Default::default(), pushes, closed: AtomicBool::new(false), closed_tx, next_id: AtomicU64::new(1) });
        let sh = shared.clone();
        let reader = tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let data = match msg {
                    Ok(Message::Binary(b)) => b,
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                let cipher = sh.cipher.lock().unwrap().clone();
                let f = match frame::decode(&cipher, &data) {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!("undecodable frame ({} bytes): {e}", data.len());
                        continue;
                    }
                };
                tracing::trace!(cmd = cmd::name(f.cmd), status = f.status, len = f.payload.len(), "recv");
                let waiter = if cmd::is_push(f.cmd) { None } else { sh.waiters.lock().unwrap().get_mut(&f.cmd).and_then(VecDeque::pop_front) };
                match waiter {
                    Some((_, tx)) => {
                        if tx.send(f).is_err() {
                            tracing::warn!("reply for a request that is no longer waiting");
                        }
                    }
                    None => {
                        let _ = sh.pushes.send(f);
                    }
                }
            }
            sh.mark_closed();
        });
        let mut s = Session { host: host.to_string(), cookie: new_cookie, sink: Mutex::new(sink), shared, reader };
        s.hello().await?;
        Ok(s)
    }

    async fn hello(&mut self) -> Result<()> {
        let f = self.request(cmd::HELLO, &mt5_proto::request::HELLO_PAYLOAD, Duration::from_secs(10)).await?;
        let h = mt5_proto::records::hello(&f.payload)?;
        *self.shared.cipher.lock().unwrap() = Cipher::new(h.session_key);
        tracing::debug!(server_id = h.server_id, "hello ok, session key set");
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Becomes `true` when the connection is gone.
    pub fn closed_signal(&self) -> watch::Receiver<bool> {
        self.shared.closed_tx.subscribe()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.shared.pushes.subscribe()
    }

    pub async fn send(&self, cmd_id: u16, payload: &[u8]) -> Result<()> {
        let mut sink = self.sink.lock().await;
        self.send_locked(&mut sink, cmd_id, payload).await
    }

    async fn send_locked(&self, sink: &mut Sink, cmd_id: u16, payload: &[u8]) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let wire = frame::encode(&self.shared.cipher.lock().unwrap().clone(), cmd_id, payload);
        tracing::trace!(cmd = cmd::name(cmd_id), len = payload.len(), "send");
        sink.send(Message::Binary(wire)).await?;
        Ok(())
    }

    /// Send and wait for the next reply with the same command id. `timeout` covers the send too
    /// (a stalled socket can block it). No reply in time closes the session: a late reply would
    /// otherwise be taken by the next request of this command.
    pub async fn request(&self, cmd_id: u16, payload: &[u8], timeout: Duration) -> Result<Frame> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + timeout;
        let sent = tokio::time::timeout_at(deadline, async {
            let mut sink = self.sink.lock().await;
            self.shared.waiters.lock().unwrap().entry(cmd_id).or_default().push_back((id, tx));
            let r = self.send_locked(&mut sink, cmd_id, payload).await;
            if r.is_err() {
                self.remove_waiter(cmd_id, id);
            }
            r
        })
        .await;
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // may or may not be on the wire: pairing can no longer be trusted
                if self.remove_waiter(cmd_id, id) {
                    tracing::warn!("{} not sent within {timeout:?}; closing the session", cmd::name(cmd_id));
                    self.close().await;
                }
                return Err(Error::Timeout(cmd::name(cmd_id)));
            }
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(_)) => Err(Error::Closed),
            Err(_) => {
                if self.remove_waiter(cmd_id, id) {
                    tracing::warn!("no reply to {} within {timeout:?}; closing the session", cmd::name(cmd_id));
                    self.close().await;
                }
                Err(Error::Timeout(cmd::name(cmd_id)))
            }
        }
    }

    /// Drop our queued waiter; false if it was already answered or cleared.
    fn remove_waiter(&self, cmd_id: u16, id: u64) -> bool {
        let mut w = self.shared.waiters.lock().unwrap();
        let Some(q) = w.get_mut(&cmd_id) else { return false };
        let before = q.len();
        q.retain(|(i, _)| *i != id);
        q.len() != before
    }

    /// Close the socket and fail every pending request. Also used on a socket that stopped
    /// answering (half-open after sleep or a network change), where no close frame ever arrives.
    pub async fn close(&self) {
        self.reader.abort();
        self.shared.mark_closed();
        let _ = tokio::time::timeout(Duration::from_secs(2), async { self.sink.lock().await.close().await }).await;
    }
}
