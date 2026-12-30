# Prism engine — Bruno collection

Requests and checks for every `prism-engine` REST endpoint. Engine APIs are
tested through this collection: when an endpoint is added or changed, its
request and checks change in the same PR.

## Setup

1. Start the engine: `cargo run -p prism-engine` (add `--port` and
   `--data-dir` to keep a test run apart from your own).
2. Put the engine's API key in `bruno/.env`. It is gitignored; never commit
   the key or put it in an environment file.

   ```sh
   printf 'PRISM_API_KEY=%s\n' "$(secret-tool lookup service prism username engine.api_key)" > bruno/.env
   chmod 600 bruno/.env
   ```

   On macOS: `security find-generic-password -s prism -a engine.api_key -w`.
3. Open the `bruno/` folder in Bruno and pick the `local` environment. It
   reads the key as `{{process.env.PRISM_API_KEY}}`.

## Run

Run the whole collection, in order, from Bruno's runner, or with the CLI:

```sh
cd bruno && bru run --env local
# another port: bru run --env local --env-var baseUrl=http://127.0.0.1:5006
```

| Folder | What it checks |
|---|---|
| `01-health` | The engine is up. |
| `02-orders` | A paper order is taken, or refused with `422 market_closed` when the NSE session is over; a retry with the same tag returns the same order; the order book holds it once, `open` until INFY trades below its limit and `complete` after; the position book shows each position's P&L, or `null` without a price, and the day total; the order's price is changed with an OpenAlgo body, another price type is refused, and the order is cancelled (`order_not_open` if it has filled, `order_not_found` if it was never taken); the trade book's rows, if any, are newest first and their values add up (that no fill is missing is not checked). |
| `03-errors` | A wrong API key gets `401 invalid_api_key`; quantity and order value over the risk limits get `422 risk_limit`; with no live feed, MARKET and SL-M orders get `422 risk_limit` for want of a last price (an SL-M's trigger price does not count); a quantity of 10.5 and a body that cannot be read get `400 invalid_request`. |
| `04-kill-switch` | Halting refuses orders with `503 kill_switch`; resuming lifts it, and reading it says so. The run always ends resumed. |
| `05-symbols` | Search finds INFY joined to both brokers and lists the NIFTY index (data only) before its contracts; an empty query gets `400 invalid_request`; an order on an index gets `422 not_tradable`, and one on an unlisted symbol `400 unknown_symbol`. |
| `06-login` | Starting a Nuvama login answers with its login page; a callback without a request id gets `400` and leaves the pending login; a callback loaded as an image (`Sec-Fetch-Dest: image`) gets `403`; a broker without a browser login gets `404 unknown_broker`; the started login reads as `waiting`; confirming it before Nuvama answers gets `409 login_changed`; declining it ends it, after which it reads `409 login_ended`; the broker list names all three brokers, and only Nuvama has a browser login. Needs `nuvama.api_key` and `nuvama.api_secret` stored before the engine starts (`prism-engine secrets set`); restart it if you store them later. Nothing here reaches Nuvama. |
| `07-history` | INFY's 1m and daily candles come back oldest first with text prices (or, without a Nuvama session, the stored ones with the warning "History unavailable, showing stored data"); a start and end date limit them to those days; 75m candles count from 09:15; an unknown interval, or one longer than a session, gets `400 invalid_request`, an unlisted symbol `400 unknown_symbol`. |
| `08-replay` | INFY's newest stored session starts, steps one candle and pauses; a market order is taken by the replay's own paper broker and fills at the next candle's first price; its position book values that one position at the replayed price, and its trade book holds that one fill; another symbol gets `422 not_tradable`; 1m history ends at the replayed minute; an unknown speed gets `400 invalid_request`; it plays on and pauses again; stopping brings the usual order book back. Needs stored INFY candles, so run `07-history` with a Nuvama session first; without them it checks the refusals (`404 no_candles`, `409 no_replay`) and skips the orders, which would go to the usual broker. |
| `09-settings` | The risk limits, active broker and paper mode read back; writing the same limits changes nothing; a misspelled limit and a limit of zero get `400 invalid_request`, an unknown broker `404 unknown_broker`. Your settings stay as they were. |
| `10-live` | `/ws` refuses a wrong API key with `401 invalid_api_key` and a request that is not a WebSocket with `400 invalid_request`. What it sends is covered by unit tests; to watch it, connect any WebSocket client to `/ws` with the `x-api-key` header. |
| `11-watchlists` | The watchlists read back; writing the same ones saves them under the next revision; a save with an old revision gets `409 watchlists_changed`, one without `400 invalid_request`. Your lists stay as they were. The 50-symbol cap is covered by unit tests. |

On a fresh data directory the engine first downloads the symbol master
(both brokers' contract files, about 30 MB) before it serves requests;
orders are checked against it, so `02-orders` needs it loaded.

The order run places a real paper order: INFY MIS, saved in the data
directory. If it fills, the position lasts until paper squares it off at 15:15
IST, restarts included. From 15:15 to the close paper takes no new MIS
position, so `02-orders` fails then.
