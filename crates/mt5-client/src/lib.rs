//! Async MetaTrader 5 client.
//!
//! ```no_run
//! # async fn demo() -> mt5_client::Result<()> {
//! let host = mt5_client::discovery::resolve_server("Exness-MT5Trial8").await?;
//! let c = mt5_client::Client::connect(&host.host).await?;
//! c.login(12345678, "password").await?;
//! println!("{:?}", c.account().await?);
//! # Ok(()) }
//! ```

pub mod client;
pub mod discovery;
pub mod error;
mod session;

pub use client::{Client, Event, Quote, TradeOutcome};
pub use error::{Error, Result};
pub use mt5_proto as proto;
pub use mt5_proto::records::{Account, Candle, Deal, Order, Position, Symbol, SymbolSpec, Transaction};
pub use mt5_proto::timeframe::Timeframe;
