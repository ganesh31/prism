# P-43 Engine Connection Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The app finds or starts the engine, shows how it stands in the bar, keeps one live connection for all widgets, and stops the engine it started.

**Architecture:** `link.rs` is a plain async loop on a thread of its own (tokio): it looks for the engine, starts it, reads the key, connects to `/ws` and reports each `Status` on a channel. `engine.rs` is the GPUI side: a global entity with the current status, the symbols widgets need, and `start`/`stop`. The engine gets a `--with-app` flag: it stops when its stdin closes, which the system does whenever the app ends, on every OS.

**Tech Stack:** tokio, tokio-tungstenite 0.29 and reqwest 0.12 (no TLS, no proxy: only 127.0.0.1), `prism-secrets`; axum for the stand-in engine in tests.

**Spec:** `docs/SPEC.md`, "Desktop app and watchlists" (Engine connection), "Broker login and secrets", "Engine API".

**Approaches:** a closing pipe, not a kill on exit (a crashed app can't kill, and a kill loses the paper book's last save) and not a watched process id (different on each OS, and ids are reused). `/health` names the program, so the key is never sent to a stranger; trying `/ws` first would send it.

## Global Constraints

- Branch `p-43-engine-connection`, on top of P-22 (#49). Push only when the user asks.
- The app reads only `engine.api_key`, once per start, and never prints it. Tests never touch the real keychain, data directory or port 5005.
- The signing script signs only `prism-engine` and `prism`, never test programs; no certificate name or key in the repo.
- The app must not show a control that does nothing. Broker status and the kill switch are P-23; prices in widgets are P-24 and P-25.
- Messages other than the answer to connecting are read and dropped until a widget uses them.
- Checks before every commit: those in `CLAUDE.md`.

## Review Focus

1. **The app is killed:** the engine it started saves and stops; no engine is left holding the port. (Tasks 1 and 3)
2. **The port belongs to another program:** the key is never sent and no engine is started. (Task 2)
3. **The first start downloads the symbol master for a while before the engine answers:** the bar says starting, no second engine is started, and closing the app then still stops it. (Tasks 1 and 3)
4. **The keychain refuses:** one question, a clear reason, and no more questions until Start is pressed. (Task 3)
5. **The engine is restarted by hand while the app is open:** the app connects again and subscribes to the same symbols. (Task 2)

---

### Task 1: The engine says who it is and stops with the app

**Files:** modify `crates/engine/src/main.rs`, `bruno/01-health/health.yml`; create `crates/engine/src/stop.rs`.

**Produces:** `GET /health` answers `{"status":"success","name":"prism-engine","version":"<crate version>"}`. `prism-engine --with-app` stops when stdin ends. `stop::Stop` (`new(with_app: bool)`, `async fn wait(&self)`), clonable, done after Ctrl-C or the end of stdin.

- [ ] **Step 1: Write the failing tests:** `health_names_the_program` (no key needed); `it_stops_when_the_app_is_gone` (a reader that ends: `wait` returns; one that stays open: it doesn't within 50 ms); `the_flag_is_hidden` (help doesn't list `--with-app`).
- [ ] **Step 2:** Run `cargo test -p prism-engine`. Expected: FAIL.
- [ ] **Step 3: Implement.** Stdin is read on a plain thread, so a waiting read never holds up the exit. The first symbol download is dropped when `wait` returns; serving uses the same `wait` for its graceful shutdown.
- [ ] **Step 4:** Run again: PASS. Then by hand: start it with `--with-app`, a temporary data directory and another port, close the pipe, and see it exit with 0.
- [ ] **Step 5:** Commit: `P-43: the engine names itself and stops with the app`.

### Task 2: The link to a running engine

**Files:** create `apps/desktop/src/link.rs`, `apps/desktop/src/link/tests.rs`; modify `apps/desktop/Cargo.toml`.

**Produces:**
- `Status { Starting, Connected, Reconnecting, NotRunning(String) }`.
- `Config { port: u16, key: Arc<dyn Fn() -> Result<SecretString, String> + Send + Sync>, launch: Arc<dyn Fn() -> Result<std::process::Command, String> + Send + Sync>, log: PathBuf }`.
- `Command { Start, Stop(std::sync::mpsc::Sender<()>) }`; `Wanted = tokio::sync::watch::Receiver<HashMap<InstrumentKey, usize>>`.
- `async fn run(Config, UnboundedReceiver<Command>, Wanted, UnboundedSender<Status>)`.

- [ ] **Step 1: Write the failing tests**, with a stand-in engine (axum on a free port that records keys and messages):
  - `a_running_engine_is_used`: `Starting`, `Connected`; nothing launched; the key arrived in `x-api-key`.
  - `another_program_on_the_port_gets_no_key`: `NotRunning` naming the port; no key read, nothing launched, no `/ws` request.
  - `symbols_are_asked_for_together_and_again_after_a_drop`; `a_symbol_nobody_needs_is_dropped`.
  - `a_dropped_connection_comes_back`: `Reconnecting`, then `Connected`; the key was read once.
  - `an_engine_that_went_away_is_not_running` (limits shortened for the test), and one that appears later is found.
  - `a_refused_key_is_not_tried_for_ever`: `NotRunning`, and no second try before `Start`.
- [ ] **Step 2:** Run the app's tests. Expected: FAIL.
- [ ] **Step 3: Implement**, then run again. Expected: PASS.
- [ ] **Step 4:** Commit with Task 3 (alone it is dead code).

### Task 3: Starting and stopping the engine

**Files:** `apps/desktop/src/link.rs`, `link/tests.rs`.

**Consumes:** Task 1's flag, Task 2's loop.

**Produces:** `launch(engine: Option<PathBuf>, dir: PathBuf, port: u16)`: the command for the given program, or `prism-engine` next to the app, with `--with-app --port --data-dir`; an error naming the missing file.

- [ ] **Step 1: Write the failing tests.** The stand-in process is this test program run again on one ignored test, told its port by an environment variable.
  - `no_engine_starts_one`, `stop_waits_for_the_engine_to_finish` (it writes a file after its stdin ends; the file is there when `Stop` is answered), `stop_leaves_a_running_engine_alone`.
  - `a_slow_start_is_still_one_start` (it holds the port without answering first).
  - `an_engine_that_fails_says_why`: the text after `Error: ` in `engine.log`; `Start` tries again; the earlier log is kept as `engine.old.log`.
  - `a_missing_program_is_named`; `the_engine_gets_the_apps_directory_and_port`.
  - `a_refused_keychain_is_asked_once`.
- [ ] **Step 2:** Run. Expected: FAIL. **Step 3: Implement**, run: PASS.
- [ ] **Step 4:** Commit: `P-43: find, start and stop the engine`.

### Task 4: Status in the bar

**Files:** create `apps/desktop/src/engine.rs`; modify `workspace.rs`, `widget.rs`, `main.rs`, `workspace/tests.rs`.

**Produces:** `Engine` (global entity): `status()`, `start()`, `stop()`, `need(keys) -> Need` (dropping it gives the symbols up). A chart needs its symbol.

- [ ] **Step 1: Write the failing tests:** `the_bar_shows_the_engine` (each status, by its text); `start_is_offered_only_when_it_is_not_running` (a click sends `Start`); `charts_need_their_symbols` (two charts on one symbol are one subscription, which lasts until the second one closes); `the_app_connects_to_a_stand_in_engine`.
- [ ] **Step 2:** Run. Expected: FAIL. **Step 3: Implement**; quitting calls `stop` and waits at most 5 s. Run: PASS.
- [ ] **Step 4:** Commit: `P-43: the engine in the bar`.

### Task 5: Signing, docs and a real run

**Files:** create `scripts/prism-macos.sh`, `scripts/build-macos.sh` (shared); modify `scripts/engine-macos.sh`, `README.md`, `docs/TICKETS.md`.

- [ ] **Step 1:** Move building and signing one program into the shared file. `engine-macos.sh` behaves as before; `prism-macos.sh` builds and signs both (`dev.prism.engine`, `dev.prism.app`) and runs the app with `--engine`.
- [ ] **Step 2:** On the real thing, with a temporary data directory and another port: the app starts the engine and connects; killing the app stops the engine; closing it does too; a second program on the port is reported.
- [ ] **Step 3:** All checks; commit: `P-43: sign the app and describe running it`.
