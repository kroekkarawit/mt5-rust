# mt5-rust

MetaTrader 5 without the terminal: a Rust client for the MT5 **Web Terminal** protocol
(`wss://<broker-host>/terminal`), with a JSON-first CLI meant for scripts and AI agents.
No Windows, no Wine, no EA bridge. Runs on macOS, Linux and a Raspberry Pi.

![mt5 trading screen: XAUUSD H1 with MA overlays, market watch, positions and TP line](docs/screenshots/main.png)

> **Not an official MetaQuotes product.** It speaks the MT5 Web Terminal protocol without
> MetaQuotes' involvement, and using it **may be against some brokers' terms of service**: check
> yours first. Orders on a real account are refused unless you pass `--live` / `MT5_ALLOW_LIVE=1`.

## Crates

| crate | what |
|---|---|
| `mt5-proto` | Pure codec: AES-256-CBC framing, request builders, record parsers. No I/O, unit-tested. |
| `mt5-client` | Async (tokio) session: handshake, login, request/reply matching, push events, trading. |
| `mt5-ea` | Expert advisors without I/O: ThreeCandle strategy and an M1-path backtester. |
| `mt5-cli` | `mt5` binary. One JSON document per command, NDJSON for streams, `{"error":..}` + exit 1 on failure, exit 2 when a trade is rejected. |

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/kroekkarawit/mt5-rust/main/install.sh | sh
```

One static binary, no Rust needed: macOS (Apple silicon, Intel) and Linux (x86_64, arm64, armv7),
which includes a Raspberry Pi 3/4/5. It goes to `~/.local/bin/mt5` (`MT5_INSTALL_DIR` changes
that; `MT5_VERSION=v0.2.0` pins a release) and is checked against the release's SHA256SUMS first.

From source instead (Rust 1.89+): `cargo install --path crates/mt5-cli`.

## Quick start

```sh
mt5                                   # first time: add-account wizard; then: the trading screen
mt5 update                            # later: the newest release (or, built from a clone: pull + rebuild); restarts running sessions
```

When you close the trading screen, `mt5` says if a newer version is on GitHub (checked in the
background at most every 6 hours; `MT5_NO_UPDATE_CHECK=1` turns it off). `mt5 update --check`
only asks; `mt5 update --github` installs from GitHub instead of the clone you built from.

Inside the screen, `a` lists your accounts with their session status, Enter switches, `n` adds one.
Everything is also a plain command:

```sh

mt5 login xm --server "XMGlobal-MT5 8" --login 12345678   # asks the password, checks it, saves it
mt5 login demo --server Exness-MT5Trial8 --login 1234567
mt5 accounts                     # saved accounts and live sessions
mt5 use demo                     # default account (or -a xm on any command)
mt5 accounts rename demo exness-demo
mt5 accounts relogin xm          # new password: check it, save it, restart the session
mt5 accounts delete xm           # asks first; scripts pass --yes

mt5 balance                      # balance, equity, floating P/L, positions, orders
mt5 quote XAUUSD                 # prefix match → XAUUSDm on Exness
mt5 bars XAUUSD --tf H1 --from 2026-11-01 --to 2026-11-15
mt5 ticks XAUUSD --seconds 30

mt5 buy XAUUSD 0.01 --sl 3600 --tp 3800
mt5 sell XAUUSD 0.01 --sl-points 500 --tp-points 1000      # SL/TP as a distance from entry
mt5 buy-limit XAUUSD 0.01 3600 --sl 3580 --tp 3650          # also sell-limit, buy-stop, sell-stop
mt5 positions | mt5 position <ticket> | mt5 orders
mt5 modify <ticket> --sl 3650 --tp 3720   # a level left out stays as it is; 0 removes it
mt5 close <ticket> [--lots 0.01]
mt5 close --all                  # or combine: --symbol XAUUSD --side buy --profit / --loss
mt5 cancel <ticket> | mt5 cancel --all [--symbol XAUUSD]
mt5 history --from 2026-11-01 --to 2026-11-30              # deals + trades/won/lost/profit totals
```

In a terminal the output is tables; piped, or with `--json`, it is JSON (one document per command,
NDJSON for streams), so scripts and AI agents need no flag. Errors: `{"error": ...}`, exit 1; a
rejected order: exit 2. Passwords live in the macOS Keychain (on Linux in
`~/.config/mt5-rust/accounts/<name>.env`, 0600).

Logs go to stderr (`MT5_LOG=mt5_client=debug`), data to stdout.

## For scripts and AI agents

`mt5 reference` prints every command on one page: give it to an agent instead of `--help`.
In scripts, always name the account (`-a <name>` or `MT5_ACCOUNT`): the default one can be
changed by anyone with `mt5 use`. Closing or cancelling several at once from a script refuses to
run without it. `account`, `summary` and `snapshot` carry the `login`, so a reply can be checked
against the account you meant.

```sh
mt5 -a demo snapshot XAUUSD                # account, positions (R, distance to SL/TP), orders, quote,
                                           # last bars, indicators, sessions, high-impact news, at once
mt5 -a demo analyze XAUUSD --tf M5,M15,H1  # per timeframe: close ema9/21/50/200 rsi14 atr14 hi20 lo20 trend
mt5 -a demo bars XAUUSD --tf M5 --format compact --iso   # {cols, rows}: no key repeated per bar
mt5 -a demo symbol XAUUSD                  # tick_size, tick_value, point_value in the account currency
mt5 -a demo time                           # UTC, server clock and offset, open sessions
mt5 calendar --impact high --hours 8 --currency USD     # economic calendar (ForexFactory feed)

mt5 -a demo calc XAUUSD --side buy --sl 3648 --risk 1%  # lots for a risk; sends nothing
mt5 -a demo buy XAUUSD --risk 1% --sl 3648 --tp 3700 --note "pullback to EMA50, H1 up" --client-id a7f3
mt5 -a demo buy-limit XAUUSD 3712 --risk 50 --sl 3702 --tp 3732 --check   # validate only
mt5 -a demo modify-order <ticket> --price 3715       # move a pending order in one request
mt5 -a demo close <ticket> --lots 0.04               # partial close

mt5 -a demo wait XAUUSD --until candle:M5 --until "price>3722" --until position-closed --timeout 300
mt5 -a demo history --trades                 # entry → exit, P/L, R, reason, note
mt5 -a demo stats --days 30                  # win rate, expectancy, profit factor, avg R, drawdown, by comment
```

- `--risk` takes a percent of equity or an amount in the account currency, and needs a stop
  loss; the lot size is rounded down to the volume step.
- `--check` answers `ok` and `problems` (volume limits, stop on the wrong side, pending price on
  the wrong side, margin, a stop that loses more than half the equity) and sends nothing.
- `--client-id`: sending the same id again returns the first result. If the first answer was
  lost, the retry looks for the order by a tag in its comment instead of sending a second one.
- Orders, `modify` and `modify-order` answer with the position or order as it now is.
- `--note` is kept on this computer with the ticket; it shows in `positions`, `history
  --trades`, `stats` and the "opened" alert.
- `wait` blocks until the first condition, then prints one line. Conditions: `candle:M5`,
  `price>X`, `price<X`, `position-opened`, `position-closed[:ticket]`, `order-gone[:ticket]`,
  `equity<X`, `equity>X`. After `--timeout` it answers `{"event":"timeout"}`.

### Guards

Rules the background session enforces on its own, so they keep working after the agent (or
your script) has stopped. They only cancel, move a stop or close; they never open trades. On a
real account they need `--live` when you set them.

```sh
mt5 -a demo guard oco <order1> <order2>               # one fills or goes → cancel the other
mt5 -a demo guard breakeven <ticket> --at-r 1 --offset 0.5
mt5 -a demo guard trail <ticket> --distance 5 --start-r 1
mt5 -a demo guard equity-floor 508                    # equity ≤ 508: cancel all orders, close all
mt5 -a demo guard list | mt5 -a demo guard remove g3
```

They are saved in `~/.config/mt5-rust/guards/` and go on after a restart. Alerts report what
they did (event `guard`).

### MCP server

```sh
mt5 -a demo mcp            # Model Context Protocol on stdin/stdout; add --live for a real account
```

It offers typed tools: snapshot, account, quote, symbol_info, bars, analyze, calc_lots,
place_order, modify_position, modify_order, close_position, cancel_order, guard_add, guard_list,
guard_remove, wait, history_trades, stats, calendar, server_time and note. The server is bound to
the account it was started with. Close-all is not a tool; use an equity-floor guard for that.

## Trading screen

```sh
mt5                        # the last account and chart you used (first run: add-account wizard)
mt5 -a xm tui GOLD --tf M15 --watch GOLD,EURUSD,BTCUSD
```

Candlestick chart with your entries, SL / TP (with their $ result) and pending orders as lines,
MA / EMA / Bollinger overlays, RSI / MACD / ATR pane, market watch with live ticks, positions /
orders / 30-day history. It remembers symbol, timeframe, zoom, indicators and lots per account.

| | |
|---|---|
| ![New order ticket](docs/screenshots/order.png) | ![Stop loss / take profit editor with estimated P/L](docs/screenshots/sltp.png) |
| **`b` / `s`** order ticket: type the lots or ↑↓, Enter | **`e`** SL / TP of a position, with ≈ profit / loss before you save |
| ![Measuring a move with the crosshair ruler](docs/screenshots/ruler.png) | ![Account switcher with session status](docs/screenshots/accounts.png) |
| **`x`** crosshair; click, click again (or drag) to measure price, %, points, bars, time | **`a`** accounts and their sessions; Enter switches, `n` adds one |

| key | action |
|---|---|
| `b` / `s` | buy / sell at market: order ticket with lots |
| `e`, click a selected position again | SL / TP of the selected position (`p` pastes the price locked with the crosshair) |
| `c` | close the selected position (Orders tab: cancel the selected order) |
| `C` / `P` / `L` | close all / all winners / all losers (always asks) |
| `1`–`9`, click the timeframe | M1 M5 M15 M30 H1 H4 D1 W1 MN1 |
| `Shift+←` `Shift+→`, `+` `-`, mouse wheel | more / fewer candles (thinner / wider) |
| `↑` `↓` | stretch / squeeze the price axis |
| `←` `→` `PgUp` `PgDn`, horizontal wheel / trackpad swipe, drag the chart | scroll back in time (older bars load on demand) |
| `End` / `Home` | back to now / reset zoom and scale |
| `x`, mouse | crosshair and ruler |
| `d`, click **✎ Draw** (chart title) | draw: horizontal / vertical line (one point), trend line, arrow (two points), circle, triangle (centre, then a point that sets the size; the centre again: standard size). Click the chart, or move the dot with `←→↑↓` (`Shift` ×5) and press `Enter`; `Esc` cancels. **Move** (`d` → `m`): the drawing under the mouse turns yellow; click to pick it up and click to put it down, or drag it (keys: `←→` pick, `Enter`, arrows, `Enter`). **Alert** (`d` → `a`): click a horizontal or trend line to arm a price alert on it (orange 🔔); the background session watches the price, even with the screen closed, and notifies once on Telegram / Discord / macOS when it crosses the line. **Eraser** (`d` → `e`): the drawing under the mouse turns red, click removes it; right-click also removes one. **Undo** (`u`) takes back the last draw, move, erase or remove-all |
| `i` / `o`, or ⚙ Settings → Chart | cycle overlay MA → EMA → BB / oscillator RSI → MACD → ATR |
| ⚙ Settings → Chart → Chart type | candles, Heikin Ashi, bars (OHLC), line, candle volume (body width = tick volume; zoom in with + for more widths) |
| ⚙ Settings → Chart → Show | bid and ask lines, your trades of the last 30 days (▲ buy, ▼ sell), time left on the candle under the price, tick volume |
| drag a position's SL / TP line | move it; drag the entry line to pull out a new SL or TP. Letting go opens the SL/TP dialog with the new price, sent only on Enter |
| `a`, click the account name | accounts: switch, add (click a row to switch) |
| `,`, click **⚙ Settings** (top right) | settings: chart indicators, start / stop EAs, alert channels and events (`n` opens the alerts tab) |
| `Tab`, `Enter`, click a symbol or row | focus chart / watchlist / bottom panel, open symbol, select a row |
| `h`, click a tab | Positions / Orders / History / EA (status and log of the account's EAs) |
| `r` / `q` | reload / quit |

Orders go out at once (only `C` / `P` / `L` ask), and every result is checked against the server:
fill vs quote, the position and its SL/TP, or the close; a mismatch stays on screen in red. If the
connection drops the screen reconnects and fills in the missed bars. It runs through the same background session as the CLI
(about 25 MB RAM in total). Screenshots are rendered from the app itself
(`MT5_TUI_SNAPSHOT`, `MT5_TUI_SNAPSHOT_HTML`, `MT5_TUI_MASK`).

Drawings are pinned to bar time and price, so they stay on their candles through scrolling,
zooming and timeframe changes. They are kept per symbol in `~/.config/mt5-rust/drawings.json`.

## Expert advisors

EAs run inside the account's background session, so they keep trading after the terminal closes
and pick up again after a reconnect or a restart of the session.

```sh
mt5 ea backtest threecandle --symbol XAUUSD --days 120 --trades   # on the broker's own M1 + H1 history
mt5 ea start threecandle --symbol XAUUSD --lots 0.01 --dry-run   # every decision logged, no orders
mt5 ea start threecandle --symbol XAUUSD --lots 0.01 --live      # real account: real orders
mt5 ea list                       # status, open trade, trades / wins / profit, last decision
mt5 ea logs -n 50
mt5 ea stop [id] [--close]        # the open trade keeps its SL unless --close
mt5 ea resume <id>                # start a stopped EA again with its settings (or ⚙ Settings → EAs)
mt5 ea inputs <id>                # what can be changed, with current values and limits
mt5 ea set <id> sl_atr=2 trail_start_atr=2.5 lots=0.02   # a running EA restarts on the new values
```

### Your own EAs (EAS scripts)

MT5 EAs (`.mq5`) cannot run here as they are. Convert one with any AI chat: attach the `.mq5`
file and [docs/eas.md](docs/eas.md) and ask *"convert this MQL5 EA to EAS"*. The result is an
`.eas` script (example: [examples/threecandle.eas](examples/threecandle.eas)).

```sh
mt5 ea check my-ea.eas            # the safety checklist; nothing is imported
mt5 ea import my-ea.eas           # check, then keep it (~/.config/mt5-rust/scripts, private)
mt5 ea backtest my-ea --symbol XAUUSD --days 90 --trades
mt5 ea start my-ea --symbol XAUUSD --lots 0.01 --dry-run --set fast=12
mt5 ea scripts                    # imported scripts and their inputs
```

A script runs in a sandbox and can only compute: no files, network, programs, clock or
imports, with limits on time, memory and size for every call. It never picks the lot size;
the session enforces `--lots`, `--max-lots`, the daily loss stop, the spread limit and `--live`
exactly as for built-in EAs, and checks every stop and price before an order is sent. The
check refuses hidden characters, endless loops and oversized code, and runs the script on
synthetic data before import. Only the file that passed the check runs: an EA remembers its
script's SHA-256, and a file edited afterwards is refused. Still, a script decides when to
trade: backtest it and run it with `--dry-run` before giving it real money.

In the trading screen: ⚙ Settings → EAs, Space starts / stops, Enter opens the EA's settings
(type a value, Space flips on / off, Enter applies). Turning `dry_run` off on a real account asks
first and needs `--live`.

`threecandle` is ThreeCandle v3.10–3.12 (gold, H1): three same-colour H1 bars that break the
last swing or 20-bar range, with EMA50, the 30-day EMA and its slope, and ≥ 1 ATR of movement;
SL at the middle bar (at least 1.5 ATR), trailing 3 ATR once 3 ATR in profit, no TP. One
signal per direction, one trade at a time, three losses in a row pause entries for an hour.

Guards that the session enforces: fixed `--lots` with a `--max-lots` cap, `--daily-loss 5`
(% of the day's starting equity: close the EA's trade, no new trades until the next server
day), `--max-spread 0.5`, and `--live` to start on a real account. State and log:
`~/.config/mt5-rust/ea/<login>@<server>/`.

The strategy code (`crates/mt5-ea`) has no I/O and is shared by the live runner and the
backtester. On the research data it reproduces the original JavaScript backtest trade for
trade (Binance XAUUSDT: 91 trades, PAXG 2020–2026: 549 trades, both M1 paths).
Backtests are not a promise: the edge comes from strongly trending gold years.

## Alerts

The background session sends alerts to **Telegram**, **Discord** and/or **macOS notifications**
(`notify-send` on Linux), so they arrive with the trading screen closed.

```sh
mt5 alert setup telegram    # paste the bot token from @BotFather, press Start in the bot's chat
mt5 alert setup discord     # paste a channel webhook URL
mt5 alert setup mac         # desktop notifications, no setup
mt5 alert                   # what is on
mt5 alert off open mac      # switch channels and/or events off (or on)
mt5 alert on trail
mt5 alert set disconnect 5m # how long offline before "connection lost"
mt5 alert set device "Pi at home"   # this computer's name in every message (default: host name)
mt5 alert test
```

| event | when | default |
|---|---|---|
| `open` | a position opened | on |
| `close` | a position closed by hand, by an EA or a rule | on |
| `sl` / `tp` | stop loss / take profit hit | on |
| `stopout` | the broker closed it for margin | on |
| `ea` | an EA sent an order (or would have, in dry run) | on |
| `trail` | an EA moved a trailing stop | off |
| `ea_error` | an EA order was rejected or failed, the EA paused or hit its daily loss lock | on |
| `disconnect` | offline longer than 3 min (setting), then back online | on |

Settings live in `~/.config/mt5-rust/alerts.json` (mode 0600: it holds the token and webhook)
and apply to every account at once, without a restart; each message names its account.
Positions closed while the session was offline are reported when it reconnects. Nothing is
sent while the computer sleeps: for alerts around the clock, run the session on a machine that
stays on.

## Benchmark

**mt5-rust is measured**: Apple M4 MacBook Air, 16 GB, macOS 27, Exness real account, 30–40 runs
each, wall time of the whole `mt5` process including startup. **The other rows are estimates**
from published requirements and user reports (sources below); they were not measured here.

| | mt5-rust | MT5 terminal (Windows) | MT5 for Mac (official Wine bundle) | Python `MetaTrader5` package | Node.js |
|---|---|---|---|---|---|
| Runs on | macOS, Linux, Raspberry Pi | Windows | macOS through Wine | Windows only | — |
| Must also run | nothing | — | Wine + the Windows terminal | the Windows terminal | no official package: a bridge to a running terminal, or a cloud API |
| Install | **9.3 MB**, one binary | ~200 MB+ | Windows terminal + Wine runtime | terminal + Python | terminal or cloud account |
| RAM | **~18 MB** session, **~9 MB** chart screen | ~110–135 MB with indicators (user report); 2–8 GB recommended for the machine | terminal + Wine, more than on Windows | terminal + Python runtime | terminal + Node runtime (~50 MB) |
| CPU when idle | **~0 %** | low | reports of 70–100 %+ on Apple Silicon and Intel | terminal's | terminal's |
| Quote | **4 ms** | — | — | IPC to the terminal | bridge / network round trip |
| Positions | **5 ms** | — | — | IPC to the terminal | bridge / network round trip |
| 500 H1 bars | **102 ms** | — | — | — | — |
| Log in (new session) | **~1–1.5 s** | — | — | starts the terminal | — |
| Several accounts | one 18 MB session each | one terminal (copy) each | one Wine terminal each | one terminal each | — |
| For scripts / AI agents | JSON on stdout, exit codes | MQL5 inside the terminal | MQL5 inside the terminal | Python API | depends on the bridge |

Measure it yourself:

```sh
time mt5 quote XAUUSD                      # through the running session
ps -o rss,%cpu,command -p $(pgrep -f "mt5 daemon run")
```

Sources for the estimates: user-reported terminal RAM
([MQL5 forum](https://mql5.com/en/forum/5314/665646)); system requirements
([hw.online](https://hw.online/faq/metatrader-5-pc-installation-setup-guide/),
[TMGM](https://www.tmgm.com/en/academy/trading-academy/how-to-use-mt5-pc)); MT5 on Mac CPU load
([MQL5 forum](https://www.mql5.com/en/forum/392379/28662015), [MQL5 forum](https://mql5.com/en/forum/461479));
the Python package needs a running Windows terminal
([MQL5 docs](https://www.mql5.com/en/docs/python_metatrader5/mt5initialize_py),
[MQL5 forum](https://www.mql5.com/en/forum/519788)).

## Session: log in once

Like the MT5 terminal, `mt5` keeps the account logged in. The first account command starts a
background session (`mt5 daemon`) that logs in, sends keepalives and reconnects on its own; every
later command goes through it over a Unix socket. A command then takes 5–100 ms instead of ~1.5 s,
and the password is only needed to start the session.

```sh
mt5 quote XAUUSD          # starts the session if needed (one login)
mt5 positions             # reuses it
mt5 daemon status         # connected?, reconnects, account
mt5 daemon list           # every running session (one per account)
mt5 daemon stop           # log out
mt5 daemon restart        # start again on the installed program, keeping the login (no password)
mt5 --no-daemon account   # one-off login, no session
```

- Passwords: in the macOS Keychain (item `mt5-rust`); on Linux, where there is usually no
  keychain on a server or a Pi, in `~/.config/mt5-rust/accounts/<name>.env` (dir 0700, file 0600).
  Accounts saved by older versions move into the Keychain the next time they are used.
- One session per account: `~/.config/mt5-rust/run/<login>@<server>.sock` (dir 0700, socket 0600)
  and `.log` next to it. Several programs and streams can share it at once.
- `--live` is decided per command, never stored in the session.
- If the server rejects the password, the session stops trying (no lockout from retries) and
  reports the error until `mt5 daemon stop`.
- Times (ticks, bars, deals) are the broker's server clock, as in MT5: Exness = UTC, XM = UTC+2/+3.

On a Raspberry Pi, run it under systemd so it survives reboots:

```ini
# ~/.config/systemd/user/mt5@.service   →  systemctl --user enable --now mt5@xm
[Service]
EnvironmentFile=%h/.config/mt5-rust/%i.env
ExecStart=%h/.cargo/bin/mt5 daemon run
Restart=on-failure
RestartSec=30
[Install]
WantedBy=default.target
```

## Brokers

Any broker that offers the MT5 **WebTerminal** works; the wire protocol is the same everywhere.
What differs is the host: since 2023 each broker serves its own terminal on its own domain, and
MetaQuotes publishes server names but not hosts. `mt5` finds them through the built-in broker list
([`crates/mt5-client/brokers.json`](crates/mt5-client/brokers.json): Exness, HFM, XM, the MetaQuotes
demo) and a registry of every host it has verified (`~/.config/mt5-rust/hosts.json`). For any
other broker, copy the "Web Terminal" link from the broker's site once: `mt5 probe <link>`.

**Add your broker for everyone:** when `mt5 probe` verifies a host that is not in the list yet, it
prints a link to a prefilled "Add a broker" issue. A host is only added after checking it is on the
broker's own domain and linked from the broker's website: a login page elsewhere could collect
passwords.

Handshake verified live on: Exness (build 6230), HF Markets (build 6140), MetaQuotes-Demo (build 6361),
XM (build 5660; `XMGlobal-MT5 N` → `mt5-N.xm-bz.com`, found via the server picker on `mt5.xm.com`).

## Status

| area | state |
|---|---|
| host discovery, hello handshake | verified live (Exness, HFM, MetaQuotes; builds 6140–6361) |
| login, account, symbols, quote, bars, ticks, positions, history | verified live (Exness and XM real accounts, read-only) |
| market/pending orders, SL/TP, modify, close, close-all, cancel | verified live (Exness real account, 0.01 lots) |
| positions / orders kept current from server trade events | verified live |
| persistent session (daemon), shared by many commands | verified live (Exness + XM side by side) |
| auto-reconnect after a dropped connection | verified live (network outage: sessions and EAs resumed on their own) |
| prebuilt binaries (macOS, Linux x86_64/arm64/armv7) | release workflow + `install.sh` |
| price alerts on drawn lines | verified live (crossings fire once, then disarm) |
| EAS scripts: check, import, backtest, dry run | verified live (script ThreeCandle = built-in, trade for trade) |
| EAS scripts sending real orders | not yet run on a real account |
| agent commands: snapshot, analyze, calc, --check, wait, stats, calendar, MCP | verified live (XM real account, read-only) |
| --risk, --client-id, modify-order, guards acting | built and unit-tested; not yet run with real orders |

## Credits

All code here is original (MIT, see LICENSE). While working out the protocol, message layouts were
cross-checked against these MIT-licensed projects (no code taken from them): [cloudQuant/pymt5](https://github.com/cloudQuant/pymt5),
[rhamaxv/mt5direct](https://github.com/rhamaxv/mt5direct),
[neverlock/rustmt5](https://github.com/neverlock/rustmt5).
Libraries it is built on (Rhai for EAS scripts, ratatui, tokio, rustls and others) are listed in
the `Cargo.toml` files with their own licenses.
`mt5 calendar` reads the public weekly feed of [ForexFactory](https://www.forexfactory.com/calendar)
(cached for an hour); the MT5 web terminal has no economic calendar.
