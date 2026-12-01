//! WebSocket session: encryption state, request/reply matching by command id, push fan-out.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mt5_proto::{cmd, crypto::Cipher, frame, Frame};
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};

use crate::{Error, Result};

type Sink = futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, Message>;

struct Shared {
    cipher: StdMutex<Cipher>,
    waiters: StdMutex<HashMap<u16, VecDeque<oneshot::Sender<Frame>>>>,
    pushes: broadcast::Sender<Frame>,
    closed: StdMutex<bool>,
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
        let shared = Arc::new(Shared { cipher: StdMutex::new(Cipher::bootstrap()), waiters: Default::default(), pushes, closed: StdMutex::new(false) });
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
                    Some(tx) => {
                        let _ = tx.send(f);
                    }
                    None => {
                        let _ = sh.pushes.send(f);
                    }
                }
            }
            *sh.closed.lock().unwrap() = true;
            sh.waiters.lock().unwrap().clear(); // drop senders → waiting requests see Closed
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
        *self.shared.closed.lock().unwrap()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.shared.pushes.subscribe()
    }

    pub async fn send(&self, cmd_id: u16, payload: &[u8]) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let wire = frame::encode(&self.shared.cipher.lock().unwrap().clone(), cmd_id, payload);
        tracing::trace!(cmd = cmd::name(cmd_id), len = payload.len(), "send");
        self.sink.lock().await.send(Message::Binary(wire)).await?;
        Ok(())
    }

    /// Send and wait for the next reply with the same command id.
    pub async fn request(&self, cmd_id: u16, payload: &[u8], timeout: Duration) -> Result<Frame> {
        let (tx, rx) = oneshot::channel();
        self.shared.waiters.lock().unwrap().entry(cmd_id).or_default().push_back(tx);
        if let Err(e) = self.send(cmd_id, payload).await {
            self.shared.waiters.lock().unwrap().get_mut(&cmd_id).map(VecDeque::pop_back);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(_)) => Err(Error::Closed),
            Err(_) => Err(Error::Timeout(cmd::name(cmd_id))),
        }
    }

    /// Close the socket and fail every pending request. Also used on a socket that stopped
    /// answering (half-open after sleep or a network change), where no close frame ever arrives.
    pub async fn close(&self) {
        *self.shared.closed.lock().unwrap() = true;
        self.reader.abort();
        self.shared.waiters.lock().unwrap().clear();
        let _ = tokio::time::timeout(Duration::from_secs(2), async { self.sink.lock().await.close().await }).await;
    }
}
