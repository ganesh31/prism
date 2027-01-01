//! The watchlist widget: one of the lists, with live prices (docs/SPEC.md,
//! Desktop app and watchlists). A symbol clicked here shows in the active
//! chart, as in OpenAlgo.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Div, Entity, EventEmitter,
    FocusHandle, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    WeakEntity, Window, div, px,
};
use prism_core::InstrumentKey;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bar::{Answer, ask, notify, notify_anywhere, said_plain};
use crate::charts;
use crate::engine::{self, Need};
use crate::link::TOO_MANY;
use crate::quotes;
use crate::watchlists::{self, Edit, List};

/// How long the typing must pause before the engine is asked.
const TYPING: Duration = Duration::from_millis(150);
/// The widths of the last price, the change and the change in percent.
const COLUMNS: [f32; 3] = [76., 68., 64.];

/// Another list was chosen; the widget saves that.
pub struct ListChosen;

pub struct Watchlist {
    /// The id of the list you chose. Until you do, or once that is gone, it
    /// is the first one.
    chosen: Option<i64>,
    /// The row clicked last, which Delete removes.
    selected: Option<InstrumentKey>,
    /// Of the rows, so that Delete in a text box removes nothing.
    focus: FocusHandle,
    /// The symbols asked of the engine: those of the list shown.
    needs: HashMap<InstrumentKey, Need>,
    /// Made as it is drawn, and again in another window: the kit ties a text
    /// box to its window, and in another one it draws without end.
    search: Option<Search>,
    found: Option<Found>,
    asking: Option<Task<()>>,
    naming: Option<Naming>,
    _subscriptions: Vec<Subscription>,
}

struct Search {
    window: AnyWindowHandle,
    input: Entity<InputState>,
    _typed: Subscription,
}

/// What a search gave.
enum Found {
    Rows(Vec<Row>),
    Failed,
}

#[derive(Clone, Deserialize)]
struct Row {
    #[serde(flatten)]
    symbol: InstrumentKey,
    name: String,
}

/// A name being typed, for a new list or for the one with this id.
struct Naming {
    list: Option<i64>,
    input: Entity<InputState>,
    _typed: Subscription,
}

/// A row being dragged.
#[derive(Clone)]
struct Dragged {
    list: i64,
    symbol: InstrumentKey,
}

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_sm()
            .text_sm()
            .bg(cx.theme().secondary)
            .text_color(cx.theme().secondary_foreground)
            .child(self.symbol.symbol.clone())
    }
}

impl EventEmitter<ListChosen> for Watchlist {}

impl Watchlist {
    pub fn new(settings: &Value, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            chosen: settings["list"].as_i64(),
            selected: None,
            focus: cx.focus_handle(),
            needs: HashMap::new(),
            search: None,
            found: None,
            asking: None,
            naming: None,
            _subscriptions: vec![
                cx.observe(&watchlists::the(cx), |this: &mut Self, _, cx| {
                    this.ask_engine(cx);
                    cx.notify();
                }),
                cx.observe(&quotes::the(cx), |_, _, cx| cx.notify()),
                cx.observe(&engine::the(cx), |_, _, cx| cx.notify()),
            ],
        };
        this.ask_engine(cx);
        this
    }

    /// What is saved in the layout.
    pub fn settings(&self) -> Value {
        json!({ "list": self.chosen })
    }

    fn list(&self, cx: &App) -> Option<List> {
        let lists = watchlists::the(cx);
        let lists = lists.read(cx).lists();
        let chosen = lists.iter().find(|list| list.id == self.chosen);
        chosen.or(lists.first()).cloned()
    }

    /// Keeps the engine sending the prices of the list shown.
    fn ask_engine(&mut self, cx: &App) {
        let symbols = self.list(cx).map(|list| list.symbols).unwrap_or_default();
        self.needs.retain(|symbol, _| symbols.contains(symbol));
        for symbol in symbols {
            let need = || engine::need(symbol.clone(), cx);
            self.needs.entry(symbol.clone()).or_insert_with(need);
        }
    }

    fn choose_list(&mut self, id: i64, cx: &mut Context<Self>) {
        self.chosen = Some(id);
        self.selected = None;
        self.ask_engine(cx);
        cx.emit(ListChosen);
        cx.notify();
    }

    /// Makes a change, and says why if that fails.
    fn edit(&self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let done = watchlists::edit(edit, cx);
        let window = window.window_handle();
        cx.spawn(async move |_, cx| {
            if let Err(why) = done.await {
                cx.update(|cx| notify_anywhere(window, cx, why));
            }
        })
        .detach();
    }

    fn click(&mut self, symbol: &InstrumentKey, cx: &mut Context<Self>) {
        self.selected = Some(symbol.clone());
        charts::choose(symbol, cx);
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A Mac's Delete key is called backspace. Held down, it would empty
        // the list.
        let delete = matches!(&*event.keystroke.key, "delete" | "backspace");
        if !delete || event.is_held || event.keystroke.modifiers.modified() {
            return;
        }
        // What was found covers the rows: the clicked one can't be seen.
        if self.found.is_some() {
            return;
        }
        let Some(List {
            id: Some(id),
            symbols,
            ..
        }) = self.list(cx)
        else {
            return;
        };
        let selected = self.selected.as_ref();
        let Some(at) = symbols.iter().position(|s| Some(s) == selected) else {
            return;
        };
        // Its neighbour is next.
        let next = symbols
            .get(at + 1)
            .or(at.checked_sub(1).map(|i| &symbols[i]));
        self.selected = next.cloned();
        let symbol = symbols[at].clone();
        self.edit(Edit::Remove { list: id, symbol }, window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        let here = window.window_handle();
        let before = self.search.as_ref();
        if let Some(search) = before.filter(|search| search.window == here) {
            return search.input.clone();
        }
        let text = before.map(|search| search.input.read(cx).value());
        // It was being typed in the other window.
        self.naming = None;
        let search = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("Add a symbol")
                .clean_on_escape();
            input.set_value(text.unwrap_or_default(), window, cx);
            input
        });
        let typed = cx.subscribe_in(&search, window, |this, _, event, window, cx| match event {
            InputEvent::Change => this.look_up(cx),
            InputEvent::PressEnter { .. } => {
                if let Some(Found::Rows(rows)) = &this.found
                    && let Some(first) = rows.first()
                {
                    let symbol = first.symbol.clone();
                    this.add(symbol, window, cx);
                }
            }
            _ => {}
        });
        self.search = Some(Search {
            window: here,
            input: search.clone(),
            _typed: typed,
        });
        search
    }

    fn look_up(&mut self, cx: &mut Context<Self>) {
        let typed = self.search.as_ref();
        let typed = typed.map(|search| search.input.read(cx).value());
        let typed = typed.unwrap_or_default().trim().to_owned();
        // Enter must not add what an earlier search found.
        self.found = None;
        cx.notify();
        if typed.is_empty() {
            self.asking = None;
            return;
        }
        // Replaces a search still under way.
        self.asking = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TYPING).await;
            let Ok(asked) = this.update(cx, |_, cx| {
                let wait = Duration::from_secs(5);
                engine::of(cx).ask(Method::GET, &search_path(&typed), None, wait)
            }) else {
                return;
            };
            let rows = asked.await.ok().filter(|reply| reply.status == 200);
            let rows = rows.and_then(|reply| Vec::deserialize(&reply.body["data"]).ok());
            this.update(cx, |this, cx| {
                this.found = Some(rows.map_or(Found::Failed, Found::Rows));
                cx.notify();
            })
            .ok();
        }));
    }

    /// Adds a symbol to the list shown, and goes back to that list.
    fn add(&mut self, symbol: InstrumentKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(list) = self.list(cx).and_then(|list| list.id) else {
            return notify(window, cx, "Make a watchlist first");
        };
        self.edit(Edit::Add { list, symbol }, window, cx);
        (self.found, self.asking) = (None, None);
        if let Some(search) = &self.search {
            let input = &search.input;
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Puts a text box in place of the list's name.
    fn name(&mut self, list: Option<&List>, window: &mut Window, cx: &mut Context<Self>) {
        let name = list.map(|list| list.name.clone()).unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Name of the list");
            input.set_value(name, window, cx);
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let typed = cx.subscribe_in(
            &input,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let name = input.read(cx).value().trim().to_owned();
                    this.named(name, window, cx);
                }
                InputEvent::Blur => {
                    this.naming = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        self.naming = Some(Naming {
            list: list.and_then(|list| list.id),
            input,
            _typed: typed,
        });
        cx.notify();
    }

    fn named(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(naming) = self.naming.take() else {
            return;
        };
        cx.notify();
        if name.is_empty() {
            return;
        }
        if let Some(list) = naming.list {
            return self.edit(Edit::Rename { list, name }, window, cx);
        }
        let made = watchlists::edit(Edit::Create { name: name.clone() }, cx);
        cx.spawn_in(window, async move |this, cx| {
            let made = made.await;
            this.update_in(cx, |this, window, cx| match made {
                Ok(()) => {
                    let lists = watchlists::the(cx);
                    let lists = lists.read(cx).lists();
                    let new = lists.iter().find(|list| list.name == name);
                    if let Some(id) = new.and_then(|list| list.id) {
                        this.choose_list(id, cx);
                    }
                }
                Err(why) => notify(window, cx, why),
            })
            .ok();
        })
        .detach();
    }

    fn delete(&self, list: &List, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = list.id else { return };
        let this = cx.weak_entity();
        let delete = move |window: &mut Window, cx: &mut App| {
            this.update(cx, |this, cx| {
                this.edit(Edit::Delete { list: id }, window, cx);
            })
            .ok();
        };
        ask(
            format!("Delete the watchlist {}?", list.name),
            Answer::new("Keep", |_, _| {}),
            Answer::new("Delete", delete),
            window,
            cx,
        );
    }

    /// The list's name, with a menu of all lists and what can be done.
    fn picker(&self, shown: Option<&List>, cx: &Context<Self>) -> AnyElement {
        if let Some(naming) = &self.naming {
            let cancel = cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.naming = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            });
            return div()
                .capture_key_down(cancel)
                .child(Input::new(&naming.input).small())
                .into_any_element();
        }
        let this = cx.weak_entity();
        let Some(shown) = shown.cloned() else {
            if !watchlists::the(cx).read(cx).known() {
                return said_plain("lists-unknown", "Waiting for the engine");
            }
            return Button::new("new-list")
                .label("New list")
                .small()
                .on_click(cx.listener(|this, _, window, cx| this.name(None, window, cx)))
                .into_any_element();
        };
        Button::new("list")
            .label(shown.name.clone())
            .accessibility_label(format!("Watchlist {}", shown.name))
            .dropdown_caret(true)
            .ghost()
            .small()
            .dropdown_menu(move |menu, _, cx| {
                let all = watchlists::the(cx).read(cx).lists().to_vec();
                let (first, last) = (all.first(), all.last());
                let (top, bottom) = [first, last]
                    .map(|end| end.is_some_and(|list| list.id == shown.id))
                    .into();
                let menu = all.into_iter().fold(menu, |menu, list| {
                    let item = PopupMenuItem::new(list.name).checked(list.id == shown.id);
                    menu.item(item.on_click(on(&this, move |this, _, cx| {
                        if let Some(id) = list.id {
                            this.choose_list(id, cx);
                        }
                    })))
                });
                let of = |then: fn(&mut Self, &List, &mut Window, &mut Context<Self>)| {
                    let list = shown.clone();
                    on(&this, move |this, window, cx| then(this, &list, window, cx))
                };
                menu.separator()
                    .item(
                        PopupMenuItem::new("New list")
                            .on_click(of(|this, _, window, cx| this.name(None, window, cx))),
                    )
                    .item(
                        PopupMenuItem::new("Rename").on_click(of(|this, list, window, cx| {
                            this.name(Some(list), window, cx)
                        })),
                    )
                    .item(PopupMenuItem::new("Move up").disabled(top).on_click(of(
                        |this, list, window, cx| this.shift(list, true, window, cx),
                    )))
                    .item(
                        PopupMenuItem::new("Move down")
                            .disabled(bottom)
                            .on_click(of(|this, list, window, cx| {
                                this.shift(list, false, window, cx)
                            })),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("Delete list")
                            .on_click(of(|this, list, window, cx| this.delete(list, window, cx))),
                    )
            })
            .into_any_element()
    }

    fn shift(&mut self, list: &List, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = list.id {
            // The first list may be shown only because it was the first.
            if self.chosen != Some(id) {
                self.choose_list(id, cx);
            }
            self.edit(Edit::Shift { list: id, up }, window, cx);
        }
    }

    fn results(&self, found: &Found, shown: Option<&List>, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let hover = theme.list_hover;
        let rows = match found {
            Found::Failed => return note("The engine did not answer the search", muted),
            Found::Rows(rows) if rows.is_empty() => return note("Nothing found", muted),
            Found::Rows(rows) => rows,
        };
        let row = |(i, row): (usize, &Row)| {
            let there = shown.is_some_and(|list| list.symbols.contains(&row.symbol));
            let symbol = row.symbol.clone();
            let line = h_flex().id(("found", i));
            #[cfg(test)]
            let line = gpui_kit::TestSupportExt::test_support(line);
            line.aria_label(format!("Add {symbol}"))
                .px_2()
                .py_1()
                .gap_2()
                .text_sm()
                .hover(|line| line.bg(hover))
                .child(name(&symbol, muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(muted)
                        .child(row.name.clone()),
                )
                .when(there, |line| {
                    line.child(div().flex_none().text_color(muted).child("In the list"))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.add(symbol.clone(), window, cx);
                }))
        };
        v_flex().children(rows.iter().enumerate().map(row))
    }

    fn rows(&self, list: &List, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (muted, line) = (theme.muted_foreground, theme.drag_border);
        let charted = charts::symbol(cx);
        let id = list.id.unwrap_or_default();
        let row = |(i, symbol): (usize, &InstrumentKey)| {
            let on_chart = charted.as_ref() == Some(symbol);
            let selected = self.selected.as_ref() == Some(symbol);
            let (clicked, target) = (symbol.clone(), symbol.clone());
            let dragged = Dragged {
                list: id,
                symbol: symbol.clone(),
            };
            let row = h_flex().id(("row", i));
            #[cfg(test)]
            let row = gpui_kit::TestSupportExt::test_support(row);
            row.aria_label(symbol.to_string())
                .aria_selected(on_chart)
                .px_2()
                .py_1()
                .gap_1()
                .text_sm()
                .border_1()
                .border_color(match selected {
                    true => theme.border,
                    false => theme.transparent,
                })
                .map(|row| match on_chart {
                    true => row.bg(theme.list_active),
                    false => row.hover(|row| row.bg(theme.list_hover)),
                })
                .child(div().flex_1().min_w_0().child(name(symbol, muted)))
                .children(numbers(i, symbol, cx))
                .on_click(cx.listener(move |this, _, _, cx| this.click(&clicked, cx)))
                .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                .can_drop(move |dragged, _, _| {
                    let dragged = dragged.downcast_ref::<Dragged>();
                    dragged.is_some_and(|dragged| dragged.list == id)
                })
                .drag_over::<Dragged>(move |row, _, _, _| row.border_color(line))
                .on_drop(cx.listener(move |this, dragged: &Dragged, window, cx| {
                    let (symbol, at) = (dragged.symbol.clone(), target.clone());
                    this.edit(
                        Edit::Place {
                            list: id,
                            symbol,
                            at,
                        },
                        window,
                        cx,
                    );
                }))
        };
        v_flex().children(list.symbols.iter().enumerate().map(row))
    }
}

/// A menu's click, for the watchlist that opened it.
fn on(
    this: &WeakEntity<Watchlist>,
    then: impl Fn(&mut Watchlist, &mut Window, &mut Context<Watchlist>) + 'static,
) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
    let this = this.clone();
    move |_, window, cx| {
        this.update(cx, |this, cx| then(this, window, cx)).ok();
    }
}

fn search_path(typed: &str) -> String {
    let url = reqwest::Url::parse_with_params(
        "http://localhost/api/v1/search",
        [("query", typed), ("limit", "20")],
    );
    let url = url.expect("a valid address");
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

fn note(text: impl Into<SharedString>, colour: Hsla) -> Div {
    let text = said_plain("watchlist-note", text);
    div().p_2().text_color(colour).child(text)
}

/// A symbol, and its exchange unless that is plain.
fn name(symbol: &InstrumentKey, muted: Hsla) -> Div {
    let exchange = symbol.to_string();
    let exchange = exchange.split(':').next().unwrap_or_default().to_owned();
    h_flex()
        .min_w_0()
        .gap_1()
        .child(div().min_w_0().truncate().child(symbol.symbol.clone()))
        .when(exchange != "NSE", |name| {
            name.child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child(exchange),
            )
        })
}

fn column(i: usize) -> Div {
    div().flex_none().w(px(COLUMNS[i])).text_right()
}

/// The last price and the change, or why there are none.
fn numbers(row: usize, symbol: &InstrumentKey, cx: &App) -> Vec<AnyElement> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let quotes = quotes::the(cx);
    let quotes = quotes.read(cx);
    let state = engine::of(cx).state();
    let last = quotes.last(symbol);
    let change = last.and_then(quotes::change);
    // Without a symbol list the engine refuses every symbol, and the widget
    // says that once.
    let refused = quotes
        .refused(symbol)
        .filter(|_| state.is_some_and(|state| state.symbols > 0));
    let tip = match refused {
        Some(TOO_MANY) => "The open widgets need more symbols than the engine takes",
        Some(_) => "Not in today’s symbol list: the contract may have expired",
        None => "",
    };
    if !tip.is_empty() {
        let part = div().id(("no-price", row));
        #[cfg(test)]
        let part = gpui_kit::TestSupportExt::test_support(part);
        return vec![
            part.flex_none()
                .text_color(muted)
                .aria_label(tip)
                .child("No prices")
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .into_any_element(),
        ];
    }
    let texts = [
        last.map(|tick| quotes::price(tick.ltp)),
        change.as_ref().map(|change| change.points.clone()),
        change.as_ref().map(|change| change.percent.clone()),
    ];
    // The last ones known, while the engine is not connected.
    let old = state.is_none();
    let colour = match change.and_then(|change| change.up) {
        _ if old => muted,
        Some(true) => theme.success,
        Some(false) => theme.danger,
        None => theme.foreground,
    };
    let part = |(i, text): (usize, Option<String>)| {
        let text = text.unwrap_or_else(|| "–".into());
        let part = column(i).id((["last", "change", "percent"][i], row));
        #[cfg(test)]
        let part = gpui_kit::TestSupportExt::test_support(part);
        part.aria_label(text.clone())
            .text_color(match i {
                0 if !old => theme.foreground,
                _ => colour,
            })
            .child(text)
            .into_any_element()
    };
    texts.into_iter().enumerate().map(part).collect()
}

impl Render for Watchlist {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search = self.search(window, cx);
        let shown = self.list(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let state = engine::of(cx).state();
        let problem = state.and_then(|state| state.symbols_error.clone());
        let titles = ["Last", "Change", "%"].into_iter().enumerate();
        let head = h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .text_xs()
            .text_color(muted)
            // As the border of a row.
            .border_1()
            .border_color(theme.transparent)
            .child(div().flex_1().min_w_0().child("Symbol"))
            .children(titles.map(|(i, title)| column(i).child(title)));
        let body = match (&self.found, &shown) {
            (Some(found), shown) => self.results(found, shown.as_ref(), cx),
            (None, Some(list)) if list.symbols.is_empty() => {
                note("This list is empty: add a symbol above", muted)
            }
            (None, Some(list)) => v_flex().child(head).child(self.rows(list, cx)),
            (None, None) => v_flex(),
        };
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_1()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.picker(shown.as_ref(), cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&search).small().cleanable(true)),
                    ),
            )
            .children(problem.map(|why| {
                note(
                    format!("The symbol list could not be downloaded: {why}"),
                    cx.theme().warning,
                )
            }))
            .child(
                div()
                    .id("rows")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(body),
            )
    }
}
