//! Command ids (u16).

pub const HELLO: u16 = 0;
pub const LOGOUT: u16 = 2;
pub const ACCOUNT: u16 = 3;
pub const INIT_TRADING: u16 = 4;
pub const HISTORY: u16 = 5;
pub const SUBSCRIBE: u16 = 7;
/// Push: ticks.
pub const TICK: u16 = 8;
pub const SYMBOL_TYPES: u16 = 9;
/// Push: order/deal/position changes.
pub const TRADE_TRANSACTION: u16 = 10;
pub const CANDLES: u16 = 11;
pub const TRADE: u16 = 12;
pub const RESOLVE: u16 = 18;
/// Push: final execution report of a trade request.
pub const TRADE_RESULT: u16 = 19;
pub const LOGIN: u16 = 28;
pub const SYMBOLS: u16 = 34;
pub const PING: u16 = 51;

/// Commands the server sends unprompted.
pub fn is_push(cmd: u16) -> bool {
    matches!(cmd, TICK | TRADE_TRANSACTION | TRADE_RESULT)
}

pub fn name(cmd: u16) -> &'static str {
    match cmd {
        HELLO => "hello",
        LOGOUT => "logout",
        ACCOUNT => "account",
        INIT_TRADING => "init_trading",
        HISTORY => "history",
        SUBSCRIBE => "subscribe",
        TICK => "tick",
        SYMBOL_TYPES => "symbol_types",
        TRADE_TRANSACTION => "trade_transaction",
        CANDLES => "candles",
        TRADE => "trade",
        RESOLVE => "resolve",
        TRADE_RESULT => "trade_result",
        LOGIN => "login",
        SYMBOLS => "symbols",
        PING => "ping",
        _ => "unknown",
    }
}
