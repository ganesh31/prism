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
