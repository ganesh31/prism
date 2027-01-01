# Nuvama answers

Answers from Nuvama's API, without secrets or account data, for the
`prism-broker-nuvama` unit tests.

Each login file is `{"status", "app_id_key", "body"}`: the HTTP status, the
`AppIdKey` response header and the JSON body. Every string and number in the
body is replaced except `accTyp`, `errCd`, `errMsg` and `success`, and the
header is replaced too (`login::redact_for_fixture`). Market data has its own
rules, below: its prices and volumes are real.

| File | What |
|---|---|
| `loginvendor.json` | `POST accounts/loginvendor/{api_key}/` with the right secret |
| `loginvendor_bad_secret.json` | the same with a wrong secret |
| `logindata.json` | `POST accounts/logindata/` with a fresh request id |
| `logindata_expired.json` | the same request id sent a second time |

`loginvendor.json` and `logindata.json` were recorded from a real login on
21 Dec 2026. The two refusals (`loginvendor_bad_secret.json`,
`logindata_expired.json`) are still shaped by hand from OpenAlgo's
`broker/nuvama/api/auth_api.py` (commit 701f303) and keep
`errCd: PROVISIONAL` until one is seen live.

The real `logindata` answer also carries the account's TOTP and app-code
secret keys (`accs.totpCode`, `accs.appCode`). Prism reads only `auth`, the
account id and `accTyp` from it; the rest is never stored or logged, and the
recording replaces them like every other value.

## Recording

Start the engine with `--record-dir testdata/nuvama` and log in with
`prism-engine login nuvama`. The engine writes `loginvendor.json` and
`logindata.json`, already redacted. Read both before committing them.

### Live ticks

`ticks.jsonl` holds 396 real quote lines from 24 Dec 2026, unchanged: every
INFY quote from 11:12:00 to 11:18:10 IST, and the NIFTY index's for a few
seconds each side of a break. Wi-Fi was off from 11:13:14 to 11:16:14; the
engine reconnected and quotes came again at 11:16:27.

To record more, while the market is open and with a Nuvama session from today:

```sh
mkdir -p /tmp/nuvama
cargo run -p prism-engine -- --record-dir /tmp/nuvama \
  --watch NSE_INDEX:NIFTY --watch NSE:INFY
```

Every quote line is added to `ticks.jsonl`: only `streaming_type` and the
listed fields of `data`, never the request or its app id key. New lines go after the ones already there,
and the index alone sends about 500 a minute, so record to another directory
and copy a short stretch. Read it before committing it.

### Index groups

`GET accounts/groups/symbols`, recorded on 30 Dec 2026 and cut down to a few
fields of `data` (no account data):

| File | What |
|---|---|
| `group_nifty50.json` | The "Nifty 50" group, asked for by its id `-29` |
| `group_by_name.json` | The same asked for by name: HTTP 200 without symbols |

### History

Recorded from a real session on 23 Dec 2026, after the close, unless it says
otherwise:

| File | What |
|---|---|
| `history_INFY_M1_2026-11-02.json` | 1m, 28 to 30 Oct; some minutes missing, some sent as two bars |
| `history_NIFTY29DEC26FUT_M1_2026-10-30.json` | 1m, 27 to 29 Oct; the last minute sent as two bars |
| `history_INFY_M5_2026-11-10.json` | 5m, 13 Oct to 9 Nov, recorded on 1 Jan 2027; Muhurat trading on 8 Nov |
| `history_INFY_M15_2026-11-10.json` | 15m, 14 Aug to 9 Nov, recorded on 1 Jan 2027; the first bar of 8 Nov starts at 14:15, before the 14:20 open |
| `history_INFY_D1_latest.json` | daily, 2021 to 23 Dec 2026; two days sent twice |
| `history_NIFTY29DEC26FUT_D1_2026-01-01.json` | "No data available", HTTP 222 |

To record more, at any time of day, start the engine with `--record-dir` and
an empty `--data-dir`, with a Nuvama session from today, then open an
instrument in each timeframe (Bruno's `07-history`, or
`GET /api/v1/history?symbol=INFY&exchange=NSE&interval=1m`, then `5m`, `15m`
and `D`; `end_date` asks for an older page).

Each page becomes `history_{symbol}_{M1|M5|M15|D1}_{latest|date}.json`, holding the
HTTP status, the candles and any error text, nothing else of the answer.
Keep one or two pages of each timeframe, and read them before committing.
