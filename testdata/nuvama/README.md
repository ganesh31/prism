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

**Provisional:** all four files are shaped by hand from OpenAlgo's
`broker/nuvama/api/auth_api.py` (commit 701f303) until a real login is
recorded. `loginvendor.json` and `logindata.json` are then replaced by the
recording; the two refusals keep `errCd: PROVISIONAL` until one is seen live.

## Recording

Start the engine with `--record-dir testdata/nuvama` and log in with
`prism-engine login nuvama`. The engine writes `loginvendor.json` and
`logindata.json`, already redacted. Read both before committing them.
