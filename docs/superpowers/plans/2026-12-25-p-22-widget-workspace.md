# P-22 Widget Workspace Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The app opens as a workspace of placeholder widgets that can be moved, popped out, linked by colour and found again after a restart.

**Architecture:** GPUI Kit's `DockArea` holds every widget. One Rust type, `Widget`, is the dock's panel for all kinds and wraps the kind's own content, so later tickets only write content. Popping out hides the widget in the dock (`Panel::visible` is false) and draws the same entity in a second window; closing that window shows it in the dock again. The dock's own dump, with each widget's colour, settings and window inside, is the saved layout.

**Tech Stack:** Rust 2024, `gpui-kit` 1.x (`test-support` for tests), serde_json, `directories`.

**Spec:** `docs/SPEC.md`, "Desktop app and watchlists"; `docs/adr/0006-workspace-of-widgets.md`.

**Approaches:** GPUI Kit's dock, not our own or floating tiles (ADR-0006). Pop out by hiding in place, not by removing and adding: both worked in a throwaway test, and only hiding keeps the place without extra bookkeeping.

## Global Constraints

- Branch `p-22-app-shell`, on top of P-21 (#48) and `main`. Push only when the user asks.
- No engine connection, no keychain read and no kill switch or status shown yet: those are P-43 and P-23. The app must not show a control that does nothing.
- The saved names `watchlist`, `chart`, `orders`, `positions`, `trades` and `blue`, `orange`, `green`, `purple` never change.
- Tests never touch the real data directory; they pass a temporary one.
- Checks before every commit: fmt and clippy `-D warnings` for both projects, `cargo test --workspace`, and `cargo build` and `cargo test` in `apps/desktop`.
- Test files import names from `gpui_kit` one by one: a glob import also brings its `test` macro and hides Rust's.

## Review Focus

1. **A widget popped out when the app closes:** it comes back popped out, at its place and size, and still returns to its dock place. (Task 3)
2. **A screen unplugged since the last run:** its window opens on the main screen, not out of sight. (Task 3)
3. **A damaged or newer `layout.json`:** the app opens with the default layout and the old file is kept. (Task 1)
4. **Every widget closed or popped out:** the workspace is empty, and adding a widget still works. (Tasks 2 and 3)
5. **Reset or close while a widget is popped out:** no window is left without its widget. (Task 3)

---

### Task 1: Widget kinds and the layout file

**Files:** create `apps/desktop/src/kind.rs`, `layout.rs`; modify `Cargo.toml`, `main.rs` (modules).

**Produces:**
- `WidgetKind { Watchlist, Chart, Orders, Positions, Trades }` with `ALL`, `name() -> &'static str`, `from_name(&str) -> Option<Self>`, `title()`, `many() -> bool`, `linked() -> bool`.
- `LinkColour { Blue, Orange, Green, Purple }` (serde lowercase).
- `Frame { x, y, width, height: f32 }` (serde); `WidgetState { link: Option<LinkColour>, window: Option<Frame>, settings: serde_json::Value }`, every field with a default.
- `Layout { version: u32, window: Option<Frame>, dock: DockAreaState }`, `VERSION = 1`; `load(dir: &Path) -> Option<Layout>`; `save(dir: &Path, &Layout) -> io::Result<()>` (temporary file, then rename); `fit(Frame, screens: &[Frame]) -> Option<Frame>`: the frame if at least 100 × 40 points of it are on a screen, else `None`.

- [ ] **Step 1: Write the failing tests**
  - `every_kind_has_its_saved_name`: the five names, both ways, and an unknown name is `None`.
  - `only_watchlists_and_charts_open_twice` (and only they are `linked`).
  - `a_layout_survives_a_save`; `a_first_run_has_no_layout` (no file: `None`, nothing written).
  - `a_damaged_layout_is_kept_aside` and `a_newer_layout_is_kept_aside`: `None`, and `layout.old.json` holds the old bytes.
  - `a_widget_state_without_fields_gets_defaults`.
  - `a_window_off_every_screen_does_not_fit`: on a second screen it fits, with that screen gone it doesn't, and a 20-point sliver doesn't.
- [ ] **Step 2:** Run `cargo test` in `apps/desktop`. Expected: FAIL.
- [ ] **Step 3: Implement**, then run again. Expected: PASS.
- [ ] **Step 4:** Commit: `P-22: widget kinds and the layout file`.

### Task 2: The workspace

**Files:** create `apps/desktop/src/widget.rs`, `workspace.rs`, `placeholder.rs`; modify `main.rs`.

**Consumes:** Task 1.

**Produces:**
- `Widget::new(kind, WidgetState, cx)`, implementing both dock `Panel` traits: `panel_name` is the kind's name, `dump` writes its `WidgetState`, `visible` is false while `state.window` is set. Its content comes from `placeholder::content(kind)`, which later tickets replace kind by kind.
- `main.rs` takes `--data-dir` (default: the OS data directory). `Workspace::new(dir: PathBuf, window, cx)`, `add(kind)`, `reset()`, `widgets() -> Vec<Entity<Widget>>`; it draws the bar ("Prism", the Add widget menu, Reset layout) above the dock, and shows close buttons on titles.
- `register(cx)`: a dock builder per kind, reading `WidgetState`.

A new widget goes in at the right edge (`InsertTarget::Split`, right of the root). Changes are saved half a second after the last one, and once more when the app closes. The theme follows the system.

- [ ] **Step 1: Write the failing tests** (windows without a screen)
  - `the_default_layout_opens`: the five kinds once each, a watchlist left, a chart right, and orders, positions and trades as tabs with orders in front.
  - `a_second_chart_opens_and_a_second_orders_does_not`: orders behind another tab comes to the front.
  - `every_widget_can_be_closed_and_added_again`, from an empty workspace.
  - `dragging_a_title_onto_another_makes_tabs`: a real pointer drag.
  - `a_layout_comes_back_after_a_restart`: change, close, open again on the same directory: the same dump.
  - `an_unknown_widget_keeps_its_place`: a layout with `depth` in it still has it, settings included, after a save.
  - `reset_restores_the_default`.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3: Implement**, then run again. Expected: PASS.
- [ ] **Step 4:** Commit: `P-22: a workspace of widgets that is saved`.

### Task 3: Pop out

**Files:** create `apps/desktop/src/popout.rs`; modify `widget.rs` (the title's button), `workspace.rs`, `layout.rs` (only if `fit` needs it).

**Produces:** `Workspace::pop_out(&Entity<Widget>)`, `put_back(&Entity<Widget>)`; a window titled "Chart · Prism" that draws the widget.

Moving or resizing the window updates `state.window`. Closing it puts the widget back; closing the main window saves and quits, leaving popped-out widgets saved as popped out. A widget removed while popped out closes its window. Linux on Wayland doesn't tell apps where windows are, so there only the size is restored.

- [ ] **Step 1: Write the failing tests**
  - `a_popped_out_widget_keeps_its_state_and_returns_to_its_place`: click a counter in the test content in the dock, in its window and back in the dock: 3; the dock's dump apart from `window` is the same before and after.
  - `popped_out_windows_come_back_after_a_restart`, and `a_window_from_a_missing_screen_opens_on_the_main_one`.
  - `reset_closes_popped_out_windows`; `closing_the_main_window_quits_and_keeps_them_popped_out`.
  - `adding_an_open_orders_widget_raises_its_window`.
  - `everything_popped_out_leaves_a_working_workspace`: add a chart, it is drawn.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3: Implement**, then run again. Expected: PASS.
- [ ] **Step 4:** Commit: `P-22: widgets pop out into their own windows`.

### Task 4: Link colours

**Files:** create `apps/desktop/src/links.rs`; modify `widget.rs` (a colour dot with a menu on linked kinds), `placeholder.rs`.

**Produces:** `Links` (a GPUI global) with `symbol(LinkColour) -> Option<InstrumentKey>` and `choose(LinkColour, InstrumentKey, cx)`, which redraws observers; `Widget::symbol(cx)` and `Widget::choose(InstrumentKey, cx)`, which use the colour's symbol, or the widget's own in `settings.symbol` without a colour.

Until P-24 and P-25 the placeholder watchlist lists today's five sample symbols and the placeholder chart names its symbol, so linking can be tried. A colour's symbol is saved with each widget of that colour. A widget that joins a colour takes its symbol; one that leaves keeps the symbol it had.

- [ ] **Step 1: Write the failing tests**
  - `a_symbol_reaches_its_own_colour_only`: blue watchlist, blue and orange charts.
  - `a_link_crosses_windows`: the blue chart is popped out.
  - `a_widget_without_a_colour_keeps_its_symbol`, `joining_a_colour_takes_its_symbol`, `leaving_a_colour_keeps_the_symbol`.
  - `linked_symbols_come_back_after_a_restart`; `orders_have_no_colour`.
- [ ] **Step 2:** Run. Expected: FAIL.
- [ ] **Step 3: Implement**, then run again. Expected: PASS.
- [ ] **Step 4:** Commit: `P-22: link widgets by colour`.

### Task 5: CI, docs and a look at the real app

**Files:** modify `.github/workflows/ci.yml`, `CLAUDE.md` (the checks), `README.md`, `docs/TICKETS.md`.

- [ ] **Step 1:** CI's desktop job also runs `cargo test`, and fmt and clippy on Linux; `CLAUDE.md` lists the same checks.
- [ ] **Step 2:** Run the app with a temporary data directory (`--data-dir`, as the engine has). Check by eye: drag, split, resize, pop out to a second window and back, colours, quit and reopen, light and dark. Say which of these a person looked at and which only a test covers.
- [ ] **Step 3:** Run all checks. Set P-22 to Done. Commit: `P-22: test the app in CI`.
