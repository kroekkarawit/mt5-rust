#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("protocol: {0}")]
    Proto(#[from] mt5_proto::Error),
    #[error("websocket: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("timeout waiting for {0}")]
    Timeout(&'static str),
    #[error("connection closed")]
    Closed,
    #[error("server returned status {status} for {cmd}")]
    Status { cmd: &'static str, status: u8 },
    #[error("login rejected by the server (status {0}): wrong account number, password, or server")]
    LoginFailed(u8),
    #[error("not logged in")]
    NotLoggedIn,
    #[error("unknown symbol {0}")]
    UnknownSymbol(String),
    #[error("refusing to trade on a REAL account; enable live trading explicitly")]
    LiveTradingDisabled,
    #[error("trade rejected: {name} ({code})")]
    TradeRejected { code: u32, name: &'static str },
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;
