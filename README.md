# Prism

An open-source desktop trading platform for Indian markets (NSE equity, and
NIFTY and BANKNIFTY futures and options) where you trade from the chart. A
Rust engine talks to the brokers, and a GPU-drawn desktop app built with
[GPUI Kit](https://github.com/longbridge/gpui-kit) shows the chart. Inspired by
[OpenAlgo](https://github.com/marketcalls/openalgo).

**No real money moves in the MVP.** Live data comes from Nuvama; orders go to
the built-in paper broker or the Dhan sandbox. There is no code path to a live
order. See [docs/SPEC.md](docs/SPEC.md) for what is being built and
[docs/TICKETS.md](docs/TICKETS.md) for the order it is built in.

## How it fits together

The engine and the app both run on your laptop. The engine listens on
`127.0.0.1` only.

```
desktop app (GPUI Kit) ──REST/WS──▶ prism-engine ──▶ paper broker / Dhan sandbox
                                        ▲
                                  Nuvama (live data)
```

## Layout

| Path | What it is |
|---|---|
| `crates/core` (`prism-core`) | Instruments, orders, positions, ticks. Money is `Decimal`, never a float. |
| `crates/broker` (`prism-broker`) | Broker traits: order execution and market data. |
| `crates/broker-dhan` (`prism-broker-dhan`) | Dhan sandbox adapter (DhanHQ v2). |
| `crates/oms` (`prism-oms`) | Risk limits, kill switch, paper broker. |
| `crates/store` (`prism-store`) | SQLite storage: settings, symbol master, paper book, watchlists. |
| `crates/secrets` (`prism-secrets`) | OS keychain secrets and the local API key. |
| `crates/engine` (`prism-engine`) | The engine binary with an OpenAlgo-style `/api/v1`. |
| `apps/desktop` (`prism-desktop`) | The GPUI Kit app, binary `prism` (its own Cargo project). |
| `docs/` | Spec, tickets and decision records (`docs/adr/`). |

## Build and run

Needs the latest stable Rust. On Linux, install the packages listed in
`.github/workflows/ci.yml` first.

Run the engine. Orders go to the active broker, or to the paper broker in
paper mode, and the order book and positions are read back from that broker.
The choice is saved in the `broker` settings row; until the settings API
(P-19) can change it, orders go to paper:

```sh
cargo run -p prism-engine
```

The engine needs the OS keychain (macOS Keychain, Windows Credential
Manager, or a Secret Service keyring such as GNOME Keyring on Linux) and
refuses to start without one. On first run it creates a random local API key
there, under service `prism`, account `engine.api_key`; the desktop app
reads the same entry. To call the API by hand on Linux:

```sh
KEY=$(secret-tool lookup service prism username engine.api_key)
curl -X POST localhost:5005/api/v1/placeorder -H 'content-type: application/json' \
  -H "x-api-key: $KEY" -d '{
  "strategy":"test","symbol":"INFY","exchange":"NSE",
  "action":"BUY","pricetype":"LIMIT","product":"MIS","quantity":"10","price":"1500"}'
curl localhost:5005/api/v1/positionbook -H "x-api-key: $KEY"
```

On macOS, the keychain asks for your password again after every rebuild,
because each build looks like a new program. To stop that, sign the programs with
an Apple Development certificate. A free Apple Account is enough: in Xcode, open
Settings > Accounts > Manage Certificates and add one. Then use the script in
place of `cargo run -p prism-engine --`:

```sh
security find-identity -v -p codesigning     # lists the certificate's hash
export PRISM_SIGN_IDENTITY=<hash>
scripts/engine-macos.sh --port 5005          # the engine alone
scripts/prism-macos.sh                       # the app, which starts the engine
```

Click **Always Allow** for each entry the first time. macOS may ask again when
the certificate is renewed, after a year. If no valid identity is listed, install
the "Worldwide Developer Relations" certificate that yours was issued by, from
[Apple](https://www.apple.com/certificateauthority/). Without
`PRISM_SIGN_IDENTITY` the scripts run them unsigned.

Broker credentials go into the keychain with the `secrets` subcommand, which
reads the value from stdin with echo off and never takes it as an argument:

```sh
cargo run -p prism-engine -- secrets set dhan_sandbox.client_id
cargo run -p prism-engine -- secrets set dhan_sandbox.access_token
cargo run -p prism-engine -- secrets list      # names only, never values
cargo run -p prism-engine -- secrets delete dhan_sandbox.access_token
```

The engine keeps its state in `prism.db` in the OS data directory
(`~/.local/share/prism` on Linux, `~/Library/Application Support/prism` on
macOS, `%APPDATA%\prism\data` on Windows). `--data-dir <dir>` puts it
elsewhere and `--port <n>` changes the port (default 5005).

Endpoints so far: `GET /health`, `POST /api/v1/placeorder`,
`GET /api/v1/orderbook`, `GET /api/v1/positionbook`,
`POST /api/v1/killswitch` (`{"halt": true}`). The [Bruno](https://www.usebruno.com)
collection in `bruno/` has a request and checks for each; see
[bruno/README.md](bruno/README.md).

Run the desktop app:

```sh
cargo build -p prism-engine
cd apps/desktop
cargo run -- --engine ../../target/debug/prism-engine      # .exe on Windows
```

On Linux (x86-64), `scripts/prism-linux.sh` does all of this in one step and passes
its arguments on to the app.

It uses the engine that is running on port 5005, or starts the one given (without
`--engine`, the one next to the app) and stops it again when it closes. The bar
shows how the engine stands; the output of an engine the app started is in
`engine.log`, next to `prism.db`. `--port <n>` looks on another port.

Each time it opens, the app asks where orders go: **Paper trading**, or a broker
(the Dhan sandbox for now). That is what it shows until you press **Switch** in
the bar; if orders are open, it asks before it changes. Live prices come from
Nuvama either way. If you are not logged in there, the app offers **Log in**: it
opens your browser, waits, and asks first if the account is not the one you used
last time. Nuvama sends you back to port 5005, so log in with the engine on that
port. You can also go on without live prices and log in later from the bar.

**Kill switch** blocks new orders and changes; cancels still work. One click, or
Cmd-Shift-K (Ctrl-Shift-K on Windows and Linux) in any of the app's windows, turns
it on, and every window shows a red strip while it is. Only the button turns it off
again, after a question. An engine that starts again starts with it off; the app
tells you if it was on before.

It is a workspace of widgets: drag them by their titles, pop them out into their
own windows, add more from the menu at the top right. The arrangement is saved
in `layout.json`, next to `prism.db`; `--data-dir <dir>` puts it elsewhere. The
widgets are still placeholders.

Installers arrive with the first release.

## Checks

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd apps/desktop && cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test && cargo build)
```

## License

AGPL-3.0-only. Broker mappings are adapted from OpenAlgo (also AGPL-3.0);
see [NOTICE](NOTICE). Prism is not investment advice.
