# Nuvama answers

Answers from Nuvama's API, redacted, for the `prism-broker-nuvama` unit
tests. Each file is `{"status", "app_id_key", "body"}`: the HTTP status, the
`AppIdKey` response header and the JSON body. Every string and number in the
body is replaced except `accTyp`, `errCd`, `errMsg` and `success`, and the
header is replaced too (`login::redact_for_fixture`).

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

No live quote is recorded yet: the feed's unit tests use lines shaped by hand
from the field names in OpenAlgo's `broker/nuvama/streaming`. To record, while
the market is open and with a Nuvama session from today:

```sh
cargo run -p prism-engine -- --record-dir testdata/nuvama \
  --watch NSE_INDEX:NIFTY --watch NSE:INFY
```

Every quote line is added to `ticks.jsonl`: only `streaming_type` and `data`,
never the request or its app id key. A few minutes is enough. Read the file
before committing it.
