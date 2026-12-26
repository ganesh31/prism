# Prism — notes for Claude Code

Prism is an open-source (AGPL-3.0-only) desktop trading platform for Indian
markets: a Rust engine plus a GPUI Kit desktop app. Read `docs/SPEC.md` (what
to build) and `docs/TICKETS.md` (in what order) before changing anything.

## Ground rules

- **Spec is the source of truth.** If a ticket needs a decision the spec doesn't
  make, stop and ask rather than guessing; then update `docs/SPEC.md`.
- **One ticket per branch/PR**, named `p-XX-short-name`. Update the ticket's
  Status in `docs/TICKETS.md` when done.
- **No live orders in the MVP.** Order brokers are the paper broker and the Dhan
  sandbox only. Never add code that places orders on a live broker URL.
- **Secrets only in the OS keychain** (service name `prism`). Never in config
  files, logs, SQLite, tests or fixtures. Redact tokens in logs.
- **No automated broker login.** No stored passwords or TOTP secrets; login is
  the guided browser flow in the spec.
- **Money is `rust_decimal::Decimal`.** Never `f32`/`f64` for prices, quantities
  of money, charges or P&L.
- **Times are IST** for market logic (sessions start 09:15); store UTC.

## Layout

- `crates/*` — engine workspace (`cargo test --workspace` from the repo root).
- `apps/desktop` — GPUI Kit app, its own Cargo project (excluded from the
  workspace so the engine builds headless). Needs the latest stable Rust.
- `docs/` — spec and tickets.

## Checks before every commit

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd apps/desktop && cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test && cargo build)
```

Tests are unit tests only (per the spec). Broker adapters are tested against
recorded JSON in `testdata/`, never against live APIs.

Engine REST APIs are tried out through the Bruno collection in `bruno/` (see
`bruno/README.md`). A PR that adds or changes an endpoint updates its request
and checks there. The API key comes from the gitignored `bruno/.env`, never
from a committed file.

## OpenAlgo reference

Broker mappings, login flows and API shapes are ported from OpenAlgo
(<https://github.com/marketcalls/openalgo>, AGPL-3.0). Clone it alongside this
repo for reference. When you port logic, keep the attribution comment at the top
of the file and list the file in `NOTICE` with the OpenAlgo commit used.
Useful paths: `broker/nuvama`, `broker/dhan`, `broker/dhan_sandbox`,
`broker/zerodha`, `services/history_service.py`, `restx_api/`.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `ganesh31/prism` (use the `gh` CLI); `docs/TICKETS.md` remains the MVP roadmap. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default triage labels are used as-is (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
