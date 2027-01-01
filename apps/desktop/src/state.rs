//! What the engine says of itself, as plain types (docs/SPEC.md, Engine API).

use prism_core::InstrumentKey;
use serde::Deserialize;
use serde_json::Value;

/// Whether you are logged in to a broker.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Session {
    LoggedIn,
    Expired,
    NotSetUp,
}

/// The parts of the `/ws` `status` that the app uses.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineState {
    /// The broker orders go to now.
    pub orders_to: String,
    /// The broker you chose, though it may be logged out.
    pub active: Option<String>,
    pub paper_mode: bool,
    /// The kill switch is on.
    pub halted: bool,
    /// How often it was turned on. Turning it off names the time you saw.
    pub halts: u64,
    pub replaying: bool,
    /// The symbol being replayed.
    pub replayed: Option<InstrumentKey>,
    /// By broker id, in display order.
    pub sessions: Vec<(String, Session)>,
    /// How many instruments the engine knows, 0 without a symbol list,
    pub symbols: u64,
    /// when that list was downloaded,
    pub symbols_at: Option<String>,
    /// and why the last download failed.
    pub symbols_error: Option<String>,
    /// Goes up when the watchlists change.
    pub watchlists: u64,
}

impl EngineState {
    /// `None` if a part is missing or unknown: half a state could show the
    /// kill switch or the mode wrongly.
    pub fn read(status: &Value) -> Option<Self> {
        let sessions = status["brokers"].as_array()?.iter().map(|broker| {
            let session = Session::deserialize(&broker["session"]).ok()?;
            Some((broker["broker"].as_str()?.to_owned(), session))
        });
        Some(Self {
            orders_to: status["orders_to"].as_str()?.to_owned(),
            active: Option::deserialize(status.get("active")?).ok()?,
            paper_mode: status["paper_mode"].as_bool()?,
            halted: status["halted"].as_bool()?,
            halts: status["halts"].as_u64()?,
            replaying: status["replay"]["state"].as_str()? != "off",
            replayed: InstrumentKey::deserialize(&status["replay"]["instrument"]).ok(),
            sessions: sessions.collect::<Option<_>>()?,
            symbols: status["symbols"]["count"].as_u64()?,
            symbols_at: Option::deserialize(status["symbols"].get("downloaded_at")?).ok()?,
            symbols_error: Option::deserialize(status["symbols"].get("error")?).ok()?,
            watchlists: status["watchlists"].as_u64()?,
        })
    }

    /// What you chose last: paper, or a broker that may be logged out by now.
    pub fn choice(&self) -> Option<&str> {
        match self.paper_mode {
            true => Some(PAPER),
            false => self.active.as_deref(),
        }
    }

    /// Whether you chose this broker or paper, and orders go there. A replay
    /// takes them only while it runs.
    pub fn uses(&self, id: &str) -> bool {
        self.choice() == Some(id) && (self.replaying || self.orders_to == id)
    }

    pub fn session(&self, broker: &str) -> Option<Session> {
        let of = |(id, session): &(String, Session)| (id == broker).then_some(*session);
        self.sessions.iter().find_map(of)
    }
}

/// The paper broker's id.
pub const PAPER: &str = "paper";

impl Session {
    pub fn said(self) -> &'static str {
        match self {
            Self::LoggedIn => "logged in",
            Self::Expired => "expired",
            Self::NotSetUp => "not set up",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Normal,
    Warning,
    Danger,
    Unknown,
}

/// Where orders go, as the bar says it.
#[derive(Debug, PartialEq)]
pub struct Mode {
    pub text: String,
    pub tone: Tone,
    /// It can't be changed now.
    pub locked: bool,
}

pub fn mode(state: Option<&EngineState>, brokers: &[BrokerRow]) -> Mode {
    let mode = |text: String, tone, locked| Mode { text, tone, locked };
    let Some(state) = state else {
        return mode("Orders unknown".into(), Tone::Unknown, true);
    };
    if state.replaying {
        return mode("Replay".into(), Tone::Normal, true);
    }
    let out = |id: &str| {
        let session = state.session(id);
        session.filter(|&session| session != Session::LoggedIn)
    };
    let to = title(&state.orders_to, brokers);
    if state.orders_to != PAPER {
        return match out(&state.orders_to) {
            Some(session) => mode(format!("{to}: {}", session.said()), Tone::Danger, false),
            None => mode(to, Tone::Normal, false),
        };
    }
    // At paper, though you chose another broker.
    if let (false, Some(active)) = (state.paper_mode, &state.active)
        && let Some(session) = out(active)
    {
        let why = format!("{to}: {} {}", name(active, brokers), session.said());
        return mode(why, Tone::Warning, false);
    }
    mode(to, Tone::Normal, false)
}

/// A choice of where orders go, as the app says it.
pub fn title(id: &str, brokers: &[BrokerRow]) -> String {
    match id {
        PAPER => "Paper trading".into(),
        _ => name(id, brokers).to_owned(),
    }
}

/// A broker's name, or its id until the engine has named it.
pub fn name<'a>(id: &'a str, brokers: &'a [BrokerRow]) -> &'a str {
    let row = brokers.iter().find(|row| row.id == id);
    row.map_or(id, |row| &row.name)
}

/// What does not change about a broker, from `GET /api/v1/brokers`.
#[derive(Clone, Debug, PartialEq)]
pub struct BrokerRow {
    pub id: String,
    pub name: String,
    /// You log in to it in the browser.
    pub browser_login: bool,
    /// It takes orders.
    pub orders: bool,
    /// Its orders are not real ones.
    pub sandbox: bool,
}

/// The broker that prices come from. It takes no orders yet.
pub fn source(brokers: &[BrokerRow]) -> Option<&BrokerRow> {
    brokers.iter().find(|row| row.browser_login && !row.orders)
}

impl BrokerRow {
    pub fn read_all(body: &Value) -> Option<Vec<Self>> {
        let rows = body["data"].as_array()?.iter().map(|row| {
            Some(Self {
                id: row["broker"].as_str()?.to_owned(),
                name: row["name"].as_str()?.to_owned(),
                browser_login: row["browser_login"].as_bool()?,
                orders: row["capabilities"]["orders"].as_bool()?,
                sandbox: row["capabilities"]["sandbox"].as_bool()?,
            })
        });
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status() -> serde_json::Value {
        json!({
            "type": "status",
            "feed": "idle",
            "orders_to": "paper",
            "active": "dhan_sandbox",
            "paper_mode": true,
            "books": 3,
            "halted": true,
            "halts": 2,
            "replay": {
                "state": "paused",
                "instrument": { "exchange": "NSE", "symbol": "INFY" },
                "date": "2026-12-23",
            },
            "brokers": [
                { "broker": "paper", "session": "logged_in" },
                { "broker": "dhan_sandbox", "session": "not_set_up" },
                { "broker": "nuvama", "session": "expired" },
            ],
            "symbols": { "count": 0, "downloaded_at": null, "error": "no network" },
            "watchlists": 4,
        })
    }

    #[test]
    fn a_status_is_read() {
        let expected = EngineState {
            orders_to: "paper".into(),
            active: Some("dhan_sandbox".into()),
            paper_mode: true,
            halted: true,
            halts: 2,
            replaying: true,
            replayed: Some(InstrumentKey::new(prism_core::Exchange::Nse, "INFY")),
            sessions: vec![
                ("paper".into(), Session::LoggedIn),
                ("dhan_sandbox".into(), Session::NotSetUp),
                ("nuvama".into(), Session::Expired),
            ],
            symbols: 0,
            symbols_at: None,
            symbols_error: Some("no network".into()),
            watchlists: 4,
        };
        assert_eq!(EngineState::read(&status()), Some(expected));

        let mut none = status();
        none["active"] = json!(null);
        none["replay"] = json!({ "state": "off" });
        let none = EngineState::read(&none).unwrap();
        assert_eq!((none.active, none.replaying), (None, false));
        assert_eq!(none.replayed, None);
    }

    #[test]
    fn the_choice_is_what_was_saved() {
        let state = |active: Option<&str>, paper_mode| EngineState {
            active: active.map(str::to_owned),
            paper_mode,
            // Dhan is not set up here, so orders go to paper either way.
            ..EngineState::read(&status()).unwrap()
        };
        let dhan = Some("dhan_sandbox");
        assert_eq!(state(dhan, true).choice(), Some(PAPER));
        assert_eq!(state(dhan, false).choice(), dhan);
        assert_eq!(state(None, true).choice(), Some(PAPER));
        assert_eq!(state(None, false).choice(), None);
    }

    #[test]
    fn a_status_that_cannot_be_trusted_is_not_read() {
        // An engine older than the app.
        for missing in [
            "active",
            "paper_mode",
            "halted",
            "halts",
            "symbols",
            "watchlists",
        ] {
            let mut old = status();
            old.as_object_mut().unwrap().remove(missing);
            assert_eq!(EngineState::read(&old), None, "{missing}");
        }
        let mut new = status();
        new["brokers"][0]["session"] = json!("half_logged_in");
        assert_eq!(EngineState::read(&new), None);
    }

    fn rows() -> Vec<BrokerRow> {
        let row = |id: &str, name: &str| BrokerRow {
            id: id.into(),
            name: name.into(),
            browser_login: false,
            orders: true,
            sandbox: id != "paper",
        };
        vec![row("paper", "Paper"), row("dhan_sandbox", "Dhan sandbox")]
    }

    #[test]
    fn the_mode_says_where_orders_go_and_why() {
        let state = |orders_to: &str, active: Option<&str>, paper_mode, dhan| EngineState {
            orders_to: orders_to.into(),
            active: active.map(str::to_owned),
            paper_mode,
            halted: false,
            halts: 0,
            replaying: false,
            replayed: None,
            sessions: vec![
                ("paper".into(), Session::LoggedIn),
                ("dhan_sandbox".into(), dhan),
            ],
            symbols: 1,
            symbols_at: None,
            symbols_error: None,
            watchlists: 0,
        };
        let (dhan, on) = (Some("dhan_sandbox"), Session::LoggedIn);
        let replay = EngineState {
            replaying: true,
            ..state("replay", dhan, false, on)
        };
        use Session::{Expired, NotSetUp};
        for (state, text, tone, locked) in [
            (None, "Orders unknown", Tone::Unknown, true),
            (Some(replay), "Replay", Tone::Normal, true),
            (
                Some(state("dhan_sandbox", dhan, false, on)),
                "Dhan sandbox",
                Tone::Normal,
                false,
            ),
            (
                Some(state("dhan_sandbox", dhan, false, Expired)),
                "Dhan sandbox: expired",
                Tone::Danger,
                false,
            ),
            (
                Some(state("paper", dhan, false, NotSetUp)),
                "Paper trading: Dhan sandbox not set up",
                Tone::Warning,
                false,
            ),
            (
                Some(state("paper", dhan, false, Expired)),
                "Paper trading: Dhan sandbox expired",
                Tone::Warning,
                false,
            ),
            (
                Some(state("paper", dhan, true, Expired)),
                "Paper trading",
                Tone::Normal,
                false,
            ),
            (
                Some(state("paper", None, false, on)),
                "Paper trading",
                Tone::Normal,
                false,
            ),
        ] {
            let text = text.to_owned();
            assert_eq!(mode(state.as_ref(), &rows()), Mode { text, tone, locked });
        }
    }

    #[test]
    fn brokers_are_read() {
        let body = json!({ "status": "success", "data": [{
            "broker": "nuvama",
            "name": "Nuvama",
            "session": "expired",
            "browser_login": true,
            "capabilities": { "live_data": true, "orders": false, "sandbox": false },
        }] });
        let nuvama = BrokerRow {
            id: "nuvama".into(),
            name: "Nuvama".into(),
            browser_login: true,
            orders: false,
            sandbox: false,
        };
        assert_eq!(BrokerRow::read_all(&body), Some(vec![nuvama]));
        assert_eq!(BrokerRow::read_all(&json!({ "data": [{}] })), None);
    }
}
