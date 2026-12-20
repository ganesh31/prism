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
| `crates/store` (`prism-store`) | SQLite storage: migrations, candles, settings. |
| `crates/engine` (`prism-engine`) | The engine binary with an OpenAlgo-style `/api/v1`. |
| `apps/desktop` (`prism-desktop`) | The GPUI Kit app, binary `prism` (its own Cargo project). |
| `docs/` | Spec, tickets and decision records (`docs/adr/`). |

## Build and run

Needs the latest stable Rust. On Linux, install the packages listed in
`.github/workflows/ci.yml` first.

Run the engine. Until the keychain work (P-04) lands, it reads a local API
key from `PRISM_API_KEY` and sends every order to the paper broker:

```sh
PRISM_API_KEY=devkey cargo run -p prism-engine

curl -X POST localhost:5005/api/v1/placeorder -H 'content-type: application/json' \
  -H 'x-api-key: devkey' -d '{
  "strategy":"test","symbol":"INFY","exchange":"NSE",
  "action":"BUY","pricetype":"LIMIT","product":"MIS","quantity":"10","price":"1500"}'
curl localhost:5005/api/v1/positionbook -H 'x-api-key: devkey'
```

The engine keeps its state in `prism.db` in the OS data directory
(`~/.local/share/prism` on Linux, `~/Library/Application Support/prism` on
macOS, `%APPDATA%\prism\data` on Windows). `--data-dir <dir>` puts it
elsewhere and `--port <n>` changes the port (default 5005).

Endpoints so far: `GET /health`, `POST /api/v1/placeorder`,
`GET /api/v1/orderbook`, `GET /api/v1/positionbook`,
`POST /api/v1/killswitch` (`{"halt": true}`).

Run the desktop app:

```sh
cd apps/desktop
cargo run
```

It connects to `http://127.0.0.1:5005`; set `PRISM_ENGINE_URL` to change that.

Installers arrive with the first release.

## Checks

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd apps/desktop && cargo build)
```

## License

AGPL-3.0-only. Broker mappings are adapted from OpenAlgo (also AGPL-3.0);
see [NOTICE](NOTICE). Prism is not investment advice.
