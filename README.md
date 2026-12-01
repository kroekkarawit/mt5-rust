# mt5-rust

MetaTrader 5 without the terminal: a Rust client for the MT5 **Web Terminal** protocol
(`wss://<broker-host>/terminal`), with a JSON-first CLI meant for scripts and AI agents.
No Windows, no Wine, no EA bridge. Runs on macOS, Linux and a Raspberry Pi.

![mt5 trading screen: XAUUSD H1 with MA overlays, market watch, positions and TP line](docs/screenshots/main.png)

> Unofficial. MetaQuotes does not document or endorse this protocol, and it can change with any
> server build. Use a demo account first. Orders on a real account are refused unless you pass
> `--live` / `MT5_ALLOW_LIVE=1`.

## Crates

| crate | what |
|---|---|
| `mt5-proto` | Pure codec: AES-256-CBC framing, request builders, record parsers. No I/O, unit-tested. |
| `mt5-client` | Async (tokio) session: handshake, login, request/reply matching, push events, trading. |
| `mt5-ea` | Expert advisors without I/O: ThreeCandle strategy and an M1-path backtester. |
| `mt5-cli` | `mt5` binary. One JSON document per command, NDJSON for streams, `{"error":..}` + exit 1 on failure, exit 2 when a trade is rejected. |

## Quick start

```sh
cargo install --path crates/mt5-cli   # puts `mt5` on your PATH (~/.cargo/bin)
mt5                                   # first time: add-account wizard; then: the trading screen
mt5 update                            # later: pull the latest, rebuild, restart running sessions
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
rejected order: exit 2. Passwords live in `~/.config/mt5-rust/accounts/<name>.env` (0600).

Logs go to stderr (`MT5_LOG=mt5_client=debug`), data to stdout.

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
| `i` / `o`, or ⚙ Settings → Chart | cycle overlay MA → EMA → BB / oscillator RSI → MACD → ATR |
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
```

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
mt5 --no-daemon account   # one-off login, no session
```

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
MetaQuotes publishes server names but not hosts. `mt5` finds them by built-in patterns (Exness,
HFM), the MetaQuotes demo (`MetaQuotes-Demo`), and a registry of every host it has verified
(`~/.config/mt5-rust/hosts.json`). For any other broker, copy the "Web Terminal" link from the
broker's site once: `mt5 probe <link>`.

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
| auto-reconnect after a dropped connection | implemented, not yet seen happen live |

## Credits

Protocol layouts were cross-checked against these MIT-licensed projects, which did the original
reverse engineering: [cloudQuant/pymt5](https://github.com/cloudQuant/pymt5),
[rhamaxv/mt5direct](https://github.com/rhamaxv/mt5direct),
[neverlock/rustmt5](https://github.com/neverlock/rustmt5).
