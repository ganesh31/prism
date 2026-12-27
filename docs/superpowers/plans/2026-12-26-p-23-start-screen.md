# P-23 Start Screen Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** You choose where orders go when the app opens, and see only that; the bar no longer lists brokers or has a mode menu.

**Architecture:** The app changes, the engine does not: it already saves the choice, refuses a change while orders are open and reports the choice in `/ws` `status`. `start.rs` is a new view that the workspace draws in place of the dock until you have chosen, and again after Switch. `prices.rs` takes the Nuvama login out of `bar.rs`, so the start screen and the bar can each draw it. `state.rs` decides words and what is chosen, without GPUI.

**Tech Stack:** as before. No new dependency.

**Spec:** `docs/SPEC.md`: "Desktop app and watchlists" (The start screen, The bar), "Broker login and secrets" (Guided login), "Broker plugins and active broker"; `docs/adr/0005-one-active-broker-and-paper-mode.md`.

**Before this:** `2026-12-26-p-23-bar.md` is built on this branch. Its engine part, requests, Nuvama login and kill switch stay. Its broker list and mode menu (Task 3) are replaced here. Its final review was not finished: the one at the end of this plan covers the whole branch.

## Global Constraints

- Branch `p-23-bar`, on top of P-43 (#50). Push only when the user asks.
- The app shows only what the engine reported. You go in when the engine reports the choice, never on the click.
- A request made while not connected is refused at once and never sent later.
- Nuvama is never shown as a broker you can choose. Its name appears in the login step, tooltips, the login menu, the account question and notifications.
- Account ids are shown in the login question only: never logged, never in an error text.
- App tests use stand-ins only: no keychain, no port 5005, no real browser.
- Review agents run on Opus, never on Fable.
- Copy, exactly:
  - Title: `Where should orders go?`
  - Choices: `Paper trading`, `Simulated orders, no broker involved`; for a broker with the `sandbox` capability its name and `The broker's test system, no real money`
  - Marks: `Last time` when the app opens, `Now` after Switch
  - Step for prices: `Live prices come from Nuvama`, `Log in`, `Continue without live prices`; when Nuvama is not set up, the two `prism-engine secrets set` commands instead of Log in
  - Bar: `Live prices`, `No live prices`, `Live prices unknown`, `Orders unknown`, `Switch`; start screen after Switch: `Back`
  - Open orders: the questions in `bar.rs` `open_orders()`, unchanged
  - Failures: `Not changed: <the engine's message>`, `Not changed: the engine is not connected`, `No answer from the engine: choose again`

## Review Focus

1. **The engine goes away between the click and its report:** the app stays on the start screen and can be used again when the engine is back; it never goes in on a choice the engine did not report. (Task 2)
2. **The app is closed on the start screen:** the saved layout, pop-out windows included, is the same at the next start. (Task 2)
3. **The last choice can't be used any more** (Dhan's token expired overnight, so the engine fell back to paper): the app does not go in to paper by itself; Dhan is disabled with its reason, and choosing paper is saved. (Task 2)
4. **The Nuvama login ends in another way than the step expects** (it expires, is cancelled, another account is declined, or was already valid): the step always has a way forward. (Task 3)
5. **Orders are open when you switch:** you are asked before anything changes, and after No you are still where you were. (Task 2)

---

### Task 1: Live prices in place of the broker list

**Files:** create `apps/desktop/src/prices.rs`, `apps/desktop/src/workspace/tests/prices.rs` (from `tests/login.rs`); modify `state.rs`, `bar.rs`, `main.rs`, `workspace.rs`, `workspace/tests.rs`.

**Consumes:** `Login`, `LoginState`, `LoginEvent`, `Engine::{state, brokers}`, `bar::{ask, notify, Answer}`.

**Produces:**
- `prices.rs`: view `Prices::new(window, cx)`, which owns the `Login`, asks the account question and draws the text with its controls. The workspace creates it; `Bar::new(workspace, prices, window, cx)`.
- `state.rs`: `EngineState::choice(&self) -> Option<&str>`: `PAPER` in paper mode, else `active`; `None` when nothing was ever chosen.
- `state.rs`: `BrokerRow` gains `sandbox: bool` (used in Task 2; add it there if clippy refuses it here).

| Nuvama's session | Text | Controls |
| --- | --- | --- |
| not known | `Live prices unknown`, grey | none |
| logged in | `Live prices`, green | menu `Log in to Nuvama again` |
| expired | `No live prices`, red | `Log in`, accessibility label `Log in to Nuvama` |
| not set up | `No live prices`, grey | none; the tooltip has the commands |
| a login under way | as above | as today: `Waiting for login`, `Open page again`, `Cancel`, or `Confirm account` |

- [ ] **Step 1: Write the failing tests:**
  - `state.rs`, `the_choice_is_what_was_saved`: paper mode with an active broker gives paper; without paper mode the active broker, also when it is logged out and `orders_to` is paper; neither gives `None`.
  - `live_prices_follow_the_login`: one check per row of the table. Neither `Dhan sandbox: …` nor `Nuvama: …` is in the bar.
  - `only_a_session_you_use_is_reported`: with paper chosen, Dhan's session ending brings no notification; with Dhan chosen it brings today's text; Nuvama's always does.
  - Every test in `tests/login.rs` moves along and still passes; `brokers_show_their_login` goes.
- [ ] **Step 2:** Run `(cd apps/desktop && cargo test)`. Expected: FAIL, the new tests only.
- [ ] **Step 3: Implement.** The data source is the row with `browser_login` and no `orders`. Run: PASS.
- [ ] **Step 4:** Checks from `CLAUDE.md`. Commit: `P-23: live prices in the bar instead of a list of brokers`.

### Task 2: The start screen and Switch

**Files:** create `apps/desktop/src/start.rs`, `apps/desktop/src/workspace/tests/start.rs`; modify `state.rs`, `bar.rs`, `workspace.rs`, `main.rs`, `workspace/tests.rs`.

**Consumes:** `EngineState::choice`, `Engine::{state, brokers, ask}`, `bar::{ask, notify, Answer}`.

**Produces:**
- `start.rs`: view `Start::new(cx)`, `Start::again(&mut self, cx)` for Switch, event `StartEvent::GoIn`.
- `workspace.rs`: `Workspace::go_in(&mut self, cx)` and `Workspace::switch(&mut self, cx)`. The workspace draws `Start` or the dock below the bar and the strip.
- `state.rs`: `fn title(id: &str, brokers: &[BrokerRow]) -> String` (`Paper trading` for paper, else the name); `EngineState::uses(&self, id: &str) -> bool`: it is the choice, and orders go there or a replay runs.
- `state.rs` `mode()`: `Orders unknown` for `Mode unknown`, `Paper trading` for `Paper`; the rest of its table stays. `locked` now disables Switch.

**Rules:**
- Choosing one the engine already `uses` sends nothing and goes in. Any other sends `PUT /api/v1/settings` with `{"broker":{"active":"<id>","paper_mode":false}}`, or `{"broker":{"paper_mode":true}}` for paper, and goes in when a `status` shows that the engine `uses` it. Requests wait 20 s, as today.
- While one is under way every choice is disabled. A failure, or a connection that is lost, ends it and enables them again.
- Only rows with `orders` are choices. One that is not logged in is disabled, with its reason and the `secrets set` commands.
- Saved pop-out windows open at the first `go_in`. `switch` leaves open windows alone.
- On the start screen the bar has only the engine status and the kill switch, and `SessionEnded` brings no notification.

- [ ] **Step 1: Change the test harness:** `open_app` opens the app and calls `go_in`, so the existing tests stay as they are; `open_at_start` stops at the start screen.
- [ ] **Step 2: Write the failing tests** in `tests/start.rs`, and the new `mode` and `title` rows in `state.rs`:
  - `the_app_opens_with_a_choice`: title, both choices with their second lines, no Nuvama, no dock; nothing can be chosen before the engine is connected.
  - `the_last_choice_is_marked`: `Last time` on the saved one, on none at a first start; Enter chooses nothing.
  - `choosing_the_last_one_goes_straight_in`: no request.
  - `another_choice_goes_in_when_the_engine_says_so`: the exact body for each; still on the start screen after the 200, in after the `status`.
  - `a_broker_that_is_not_logged_in_cannot_be_chosen`: expired and not set up, with the saved choice at that broker and `orders_to` paper; the app stays on the start screen, and Paper sends `paper_mode: true`.
  - `open_orders_are_asked_about`: moved from `tests.rs`; yes sends the same body plus `"confirm": true`, no leaves you on the start screen with the old choice in use.
  - `a_choice_that_failed_says_why`: the three texts; then choosing again works.
  - `a_lost_connection_ends_the_choice`: click, `Reconnecting`, connected again with the old choice: still on the start screen, no request sent again, choices enabled.
  - `popped_out_windows_wait_for_the_choice`: none before, all after `go_in`; quitting on the start screen and opening again gives the same layout.
  - `switch_goes_back_to_the_choice`: `Now` on the current one; `Back` and choosing the current one return without a request; a popped-out window stays open throughout.
  - `a_replay_locks_switch`: the label is `Replay`, Switch is disabled with `Stop the replay to change this`. At the start a choice can be made during a replay.
  - `the_kill_switch_works_on_the_start_screen`: button, keys and strip.
  - `a_narrow_window_hides_no_control`: the bar's parts in full (`mode`, `switch`, `kill-switch`, `start-engine` or `log-in`, `add-widget`), and on the start screen every choice, at 480 by 320.
  - The mode menu's tests in `tests.rs` go: `the_menu_switches_the_mode`, `the_choice_already_made_sends_nothing`, `a_broker_that_is_not_logged_in_cannot_be_chosen`, `a_replay_locks_the_mode`, `open_orders_are_asked_about`, `a_refused_switch_says_why`.
- [ ] **Step 3:** Run. Expected: FAIL.
- [ ] **Step 4: Implement.** `Bar::switch` and `open_orders` move to `start.rs`. Run: PASS.
- [ ] **Step 5:** Checks from `CLAUDE.md`. Commit: `P-23: choose where orders go on a start screen`.

### Task 3: The step for live prices

**Files:** modify `start.rs`, `workspace.rs`, `workspace/tests/start.rs`.

**Consumes:** `Prices` (drawn by the start screen in this step, as the bar does not show it there), `StartEvent::GoIn`.

**Produces:** `Start::new(prices: Entity<Prices>, cx)`; after a choice, `Start` shows the step instead of going in when Nuvama is not logged in and the app has not been in before.

- [ ] **Step 1: Write the failing tests:**
  - `a_valid_login_skips_the_step`; `the_step_offers_the_login`: exact texts; `Continue without live prices` goes in.
  - `a_finished_login_goes_in`: `done`, then a `status` with Nuvama logged in, goes in without a click.
  - `a_login_that_fails_leaves_the_step`: for `login_ended`, `Cancel` and `Don't use`, both buttons are there again.
  - `continuing_during_a_login_keeps_it`: the bar then shows `Waiting for login`, and polling goes on.
  - `not_set_up_shows_the_commands`: no Log in, only Continue.
  - `switch_skips_the_step`.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3: Implement.** Run: PASS.
- [ ] **Step 4:** Checks from `CLAUDE.md`. Commit: `P-23: offer the Nuvama login before you go in`.

### Task 4: A real run

**Files:** modify `README.md` (the bar's paragraph), `docs/TICKETS.md` (P-23 Done).

- [ ] **Step 1:** Build with `--features gpui-kit/driver`, sign it, and run it with a temporary data directory and another port, driven through `GPUI_KIT_DRIVER=stdin`. Look at screenshots of: the start screen, dark and light, at 1280 and 480 px; the step for prices; the workspace on paper and on the Dhan sandbox; Switch and Back; the kill switch on the start screen; the engine ended during a choice. Place no order.
- [ ] **Step 2:** Ask the user to start the app with `scripts/prism-macos.sh` once, log in to Nuvama and press Cmd-Shift-K. If they don't, say it was not tested.
- [ ] **Step 3:** Checks from `CLAUDE.md`. Commit: `P-23: describe the start screen`.

Then one fresh reviewer, on Opus, checks the whole branch from `58cebf9`, with the Review Focus of both plans and the rulings of both ledgers.
