//! The active broker and paper mode (docs/adr/0005). The behaviour follows
//! OpenAlgo's (one broker per login, and analyze mode for paper), but no
//! OpenAlgo code is ported here: Prism is logged in to one broker for orders
//! at a time, and paper mode sends orders to the paper broker instead. Data comes from the data
//! source (Nuvama in the MVP), whichever broker is active.
//!
//! The choice is saved as the `broker` settings row. A saved broker that is
//! logged out at startup stays saved, and the engine runs in paper mode
//! until you log in.

use crate::Oms;
use crate::paper::PAPER_ID;
use prism_broker::{BrokerPlugin, ExecutionBroker, Registry, SessionStatus};
use prism_core::SettingsSection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::watch;

/// The `broker` settings row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrokerSettings {
    /// The broker orders go to when paper mode is off. `None` until you
    /// pick one; with none, Prism is in paper mode.
    pub active: Option<String>,
    pub paper_mode: bool,
}

impl SettingsSection for BrokerSettings {
    const KEY: &'static str = "broker";
}

/// A change to [`BrokerSettings`]; what is `None` stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerChange {
    pub active: Option<String>,
    pub paper_mode: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActiveError {
    #[error("no broker called {0}")]
    UnknownBroker(String),
    #[error("paper is a mode, not a broker: turn on paper mode instead")]
    PaperIsAMode,
    #[error("{0} cannot take orders")]
    NoOrders(String),
    #[error("{id} is {status:?}; log in first")]
    NotLoggedIn { id: String, status: SessionStatus },
    #[error("cannot read the current broker's orders: {0}")]
    Orders(String),
    #[error("choice applied for this run but not saved: {0}")]
    Save(String),
}

/// Where orders went before a change, and where they go now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switch {
    pub previous: &'static str,
    pub current: &'static str,
}

/// Writes the choice to the `broker` settings row.
pub type SaveFn = Box<dyn Fn(&BrokerSettings) -> Result<(), String> + Send + Sync>;

pub struct ActiveBroker {
    registry: Registry,
    /// The choice as saved. What is in effect can differ while the saved
    /// broker is logged out; that fallback is never saved.
    saved: BrokerSettings,
    save: Option<SaveFn>,
    /// `saved`, for those that cannot wait while a switch is made.
    choices: watch::Sender<BrokerSettings>,
}

impl ActiveBroker {
    /// Points the OMS at the saved choice, or at paper while the saved
    /// broker cannot take orders. Never saves.
    pub fn restore(registry: Registry, saved: BrokerSettings, oms: &Oms) -> Self {
        let me = Self {
            registry,
            choices: watch::Sender::new(saved.clone()),
            saved,
            save: None,
        };
        me.apply(oms);
        me
    }

    /// Saves every choice made from now on.
    pub fn with_saver(
        mut self,
        save: impl Fn(&BrokerSettings) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.save = Some(Box::new(save));
        self
    }

    /// The choice now and from now on, also one that could not be saved.
    pub fn choices(&self) -> watch::Receiver<BrokerSettings> {
        self.choices.subscribe()
    }

    /// The choice as saved.
    pub fn settings(&self) -> &BrokerSettings {
        &self.saved
    }

    /// Points the OMS at the saved choice again, for example after a login
    /// or a logout changes what is usable.
    pub fn apply(&self, oms: &Oms) -> Switch {
        if let (false, Some(id)) = (self.saved.paper_mode, &self.saved.active)
            && let Err(e) = self.usable(id)
        {
            tracing::warn!(broker = %id, error = %e, "active broker unusable; using paper");
        }
        match self.target(&self.saved) {
            Some(broker) => {
                let current = broker.id();
                Switch {
                    previous: oms.set_route(broker),
                    current,
                }
            }
            None => {
                tracing::warn!("the registry has no paper broker; keeping the current route");
                let id = oms.usual_broker().id();
                Switch {
                    previous: id,
                    current: id,
                }
            }
        }
    }

    /// The choice after `change`, for [`Self::preview`] and [`Self::set`].
    /// Changes nothing. Its active broker must be logged in, except to turn
    /// paper mode on beside the broker already saved.
    pub fn check(&self, change: &BrokerChange) -> Result<BrokerSettings, ActiveError> {
        let mut next = self.saved.clone();
        if let Some(on) = change.paper_mode {
            next.paper_mode = on;
        }
        if let Some(id) = &change.active {
            if !(next.paper_mode && self.saved.active.as_ref() == Some(id)) {
                self.usable(id)?;
            }
            next.active = Some(id.clone());
        }
        Ok(next)
    }

    /// How many orders at the current broker would leave Prism's view with
    /// `next`; the app warns while that is not 0. Changes nothing.
    pub async fn preview(&self, next: &BrokerSettings, oms: &Oms) -> Result<usize, ActiveError> {
        let current = oms.usual_broker().id();
        let next = self.target(next).map_or(current, |b| b.id());
        if next == current {
            return Ok(0);
        }
        oms.open_orders()
            .await
            .map_err(|e| ActiveError::Orders(e.to_string()))
    }

    /// Applies and saves a choice that [`Self::check`] allowed. If its
    /// broker has logged out since, orders go to paper until you log in, as
    /// for any saved broker. In paper mode they go to paper too.
    pub fn set(&mut self, next: BrokerSettings, oms: &Oms) -> Result<Switch, ActiveError> {
        self.saved = next;
        let switch = self.apply(oms);
        self.choices.send_replace(self.saved.clone());
        self.persist()?;
        Ok(switch)
    }

    fn persist(&self) -> Result<(), ActiveError> {
        match &self.save {
            Some(save) => save(&self.saved).map_err(ActiveError::Save),
            None => Ok(()),
        }
    }

    /// Where orders go under `s`: the active broker if it is usable and
    /// paper mode is off, else paper.
    fn target(&self, s: &BrokerSettings) -> Option<Arc<dyn ExecutionBroker>> {
        if !s.paper_mode
            && let Some(broker) = s.active.as_deref().and_then(|id| self.usable(id).ok())
        {
            return Some(broker);
        }
        self.registry.get(PAPER_ID).and_then(|p| p.execution())
    }

    /// The execution adapter of `id`, if it can be the active broker now.
    fn usable(&self, id: &str) -> Result<Arc<dyn ExecutionBroker>, ActiveError> {
        if id == PAPER_ID {
            return Err(ActiveError::PaperIsAMode);
        }
        let plugin: &Arc<dyn BrokerPlugin> = self
            .registry
            .get(id)
            .ok_or_else(|| ActiveError::UnknownBroker(id.to_owned()))?;
        if !plugin.capabilities().orders {
            return Err(ActiveError::NoOrders(id.to_owned()));
        }
        match plugin.session_status() {
            SessionStatus::LoggedIn => {}
            status => {
                return Err(ActiveError::NotLoggedIn {
                    id: id.to_owned(),
                    status,
                });
            }
        }
        plugin
            .execution()
            .ok_or_else(|| ActiveError::NoOrders(id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::testing::paper;
    use crate::testing::{Resting, limit_buy};
    use crate::{PaperPlugin, RiskLimits};
    use prism_broker::{Capabilities, SessionFlag};
    use rust_decimal_macros::dec;
    use std::sync::Mutex;

    struct Fake {
        id: &'static str,
        caps: Capabilities,
        session: SessionFlag,
        broker: Option<Arc<Resting>>,
    }

    impl BrokerPlugin for Fake {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &'static str {
            self.id
        }
        fn capabilities(&self) -> Capabilities {
            self.caps
        }
        fn session_status(&self) -> SessionStatus {
            self.session.get()
        }
        fn execution(&self) -> Option<Arc<dyn ExecutionBroker>> {
            self.broker.clone().map(|b| b as Arc<dyn ExecutionBroker>)
        }
    }

    const ORDERS: Capabilities = Capabilities {
        live_data: false,
        history: false,
        orders: true,
        sandbox: true,
        order_updates: false,
    };
    const DATA: Capabilities = Capabilities {
        live_data: true,
        history: true,
        orders: false,
        sandbox: false,
        order_updates: false,
    };

    struct World {
        oms: Oms,
        registry: Registry,
        sandbox: Arc<Resting>,
        sandbox_session: SessionFlag,
        other: Arc<Resting>,
    }

    fn world() -> World {
        let paper = paper();
        let sandbox = Resting::new("sandbox");
        let other = Resting::new("other");
        let sandbox_session = SessionFlag::new(SessionStatus::LoggedIn);
        let fake = |id, caps, session, broker| -> Arc<dyn BrokerPlugin> {
            Arc::new(Fake {
                id,
                caps,
                session,
                broker,
            })
        };
        let registry = Registry::new(vec![
            Arc::new(PaperPlugin::new(paper.clone())),
            fake(
                "feed",
                DATA,
                SessionFlag::new(SessionStatus::LoggedIn),
                None,
            ),
            fake(
                "sandbox",
                ORDERS,
                sandbox_session.clone(),
                Some(sandbox.clone()),
            ),
            fake(
                "other",
                ORDERS,
                SessionFlag::new(SessionStatus::LoggedIn),
                Some(other.clone()),
            ),
            fake(
                "expired",
                ORDERS,
                SessionFlag::new(SessionStatus::Expired),
                Some(Resting::new("expired")),
            ),
        ]);
        World {
            oms: Oms::new(paper, RiskLimits::default()),
            registry,
            sandbox,
            sandbox_session,
            other,
        }
    }

    fn to(id: &str) -> BrokerChange {
        BrokerChange {
            active: Some(id.into()),
            paper_mode: None,
        }
    }

    fn paper_mode(on: bool) -> BrokerChange {
        BrokerChange {
            active: None,
            paper_mode: Some(on),
        }
    }

    fn set(
        active: &mut ActiveBroker,
        change: &BrokerChange,
        oms: &Oms,
    ) -> Result<Switch, ActiveError> {
        let next = active.check(change)?;
        active.set(next, oms)
    }

    async fn preview(
        active: &ActiveBroker,
        change: &BrokerChange,
        oms: &Oms,
    ) -> Result<usize, ActiveError> {
        let next = active.check(change)?;
        active.preview(&next, oms).await
    }

    type Row = Arc<Mutex<Option<BrokerSettings>>>;

    /// A stand-in for the settings row, and a saver that writes to it.
    fn saved_row() -> (Row, impl Fn(&BrokerSettings) -> Result<(), String>) {
        let row: Row = Arc::default();
        let sink = row.clone();
        (row, move |s: &BrokerSettings| {
            *sink.lock().unwrap() = Some(s.clone());
            Ok(())
        })
    }

    #[test]
    fn only_a_logged_in_broker_with_orders_can_be_active() {
        let w = world();
        let mut active = ActiveBroker::restore(w.registry, BrokerSettings::default(), &w.oms);
        assert_eq!(w.oms.broker().id(), "paper", "no active broker means paper");
        assert_eq!(
            set(&mut active, &to("feed"), &w.oms),
            Err(ActiveError::NoOrders("feed".into()))
        );
        assert_eq!(
            set(&mut active, &to("paper"), &w.oms),
            Err(ActiveError::PaperIsAMode)
        );
        assert_eq!(
            set(&mut active, &to("gone"), &w.oms),
            Err(ActiveError::UnknownBroker("gone".into()))
        );
        assert!(matches!(
            set(&mut active, &to("expired"), &w.oms),
            Err(ActiveError::NotLoggedIn {
                status: SessionStatus::Expired,
                ..
            })
        ));
        assert_eq!(
            active.settings(),
            &BrokerSettings::default(),
            "refusals change nothing"
        );

        let switch = set(&mut active, &to("sandbox"), &w.oms).unwrap();
        assert_eq!(
            switch,
            Switch {
                previous: "paper",
                current: "sandbox"
            }
        );
        assert_eq!(w.oms.broker().id(), "sandbox");
    }

    #[tokio::test]
    async fn switching_warns_then_shows_only_the_new_brokers_books() {
        let w = world();
        let saved = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        let mut active = ActiveBroker::restore(w.registry, saved, &w.oms);
        w.oms.submit(&limit_buy(1, dec!(10)), None).await.unwrap();
        w.sandbox.add_outside_order(limit_buy(2, dec!(10)));

        // The warning comes before the switch, and changes nothing.
        assert_eq!(preview(&active, &to("other"), &w.oms).await.unwrap(), 2);
        assert_eq!(preview(&active, &to("sandbox"), &w.oms).await.unwrap(), 0);
        assert_eq!(
            preview(&active, &paper_mode(true), &w.oms).await.unwrap(),
            2
        );
        assert!(preview(&active, &to("feed"), &w.oms).await.is_err());
        assert_eq!(w.oms.broker().id(), "sandbox");

        set(&mut active, &to("other"), &w.oms).unwrap();
        assert!(
            w.oms.orders().await.unwrap().rows.is_empty(),
            "sandbox orders leave the view"
        );
        assert_eq!(
            w.sandbox.orders.lock().unwrap().len(),
            2,
            "and keep running there"
        );
        assert!(w.other.orders.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn paper_mode_sends_orders_to_paper() {
        let w = world();
        let (row, save) = saved_row();
        let saved = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        let mut active = ActiveBroker::restore(w.registry, saved, &w.oms).with_saver(save);
        let switch = set(&mut active, &paper_mode(true), &w.oms).unwrap();
        assert_eq!(
            switch,
            Switch {
                previous: "sandbox",
                current: "paper"
            }
        );
        w.oms.submit(&limit_buy(1, dec!(10)), None).await.unwrap();
        assert!(w.sandbox.orders.lock().unwrap().is_empty());
        assert_eq!(w.oms.orders().await.unwrap().rows[0].broker, "paper");

        // Picking another broker in paper mode saves it but keeps paper.
        set(&mut active, &to("other"), &w.oms).unwrap();
        assert_eq!(w.oms.broker().id(), "paper");
        let written = row.lock().unwrap().clone().unwrap();
        assert_eq!(
            written,
            BrokerSettings {
                active: Some("other".into()),
                paper_mode: true
            }
        );

        set(&mut active, &paper_mode(false), &w.oms).unwrap();
        assert_eq!(w.oms.broker().id(), "other");
    }

    #[test]
    fn a_choice_is_announced() {
        let w = world();
        let saved = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        let mut active = ActiveBroker::restore(w.registry.clone(), saved.clone(), &w.oms)
            .with_saver(|_| Err("the disk is full".into()));
        let choices = active.choices();
        assert_eq!(*choices.borrow(), saved);

        // In force although it is not saved.
        let next = active.check(&paper_mode(true)).unwrap();
        assert!(matches!(
            active.set(next, &w.oms),
            Err(ActiveError::Save(_))
        ));
        assert!(choices.borrow().paper_mode);
        assert_eq!(choices.borrow().active.as_deref(), Some("sandbox"));
    }

    #[test]
    fn active_and_paper_mode_change_together() {
        let w = world();
        let saves = Arc::new(Mutex::new(vec![]));
        let sink = saves.clone();
        let saved = BrokerSettings {
            active: None,
            paper_mode: true,
        };
        let mut active = ActiveBroker::restore(w.registry, saved, &w.oms).with_saver(move |s| {
            sink.lock().unwrap().push(s.clone());
            Ok(())
        });
        let both = BrokerChange {
            active: Some("sandbox".into()),
            paper_mode: Some(false),
        };
        let switch = set(&mut active, &both, &w.oms).unwrap();
        assert_eq!((switch.previous, switch.current), ("paper", "sandbox"));
        let once = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        assert_eq!(*saves.lock().unwrap(), [once]);
    }

    #[test]
    fn paper_mode_can_be_turned_on_with_the_logged_out_broker_named() {
        let w = world();
        w.sandbox_session.set(SessionStatus::Expired);
        let saved = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        let active = ActiveBroker::restore(w.registry, saved, &w.oms);
        let change = |id: &str, paper_mode| BrokerChange {
            active: Some(id.into()),
            paper_mode: Some(paper_mode),
        };
        assert!(active.check(&change("sandbox", true)).is_ok());
        assert!(active.check(&change("sandbox", false)).is_err());
        assert!(active.check(&change("expired", true)).is_err());
    }

    #[test]
    fn a_logged_out_saved_broker_stays_saved() {
        let w = world();
        w.sandbox_session.set(SessionStatus::Expired);
        let (row, save) = saved_row();
        let saved = BrokerSettings {
            active: Some("sandbox".into()),
            paper_mode: false,
        };
        let mut active = ActiveBroker::restore(w.registry, saved.clone(), &w.oms).with_saver(save);
        assert_eq!(w.oms.broker().id(), "paper", "paper until you log in");
        assert_eq!(active.settings(), &saved);
        assert_eq!(*row.lock().unwrap(), None, "restore never saves");

        // Another change keeps the logged-out broker in the saved row.
        set(&mut active, &paper_mode(true), &w.oms).unwrap();
        set(&mut active, &paper_mode(false), &w.oms).unwrap();
        assert_eq!(
            row.lock().unwrap().as_ref().unwrap().active.as_deref(),
            Some("sandbox")
        );

        // Logging in again puts it back in effect.
        w.sandbox_session.set(SessionStatus::LoggedIn);
        assert_eq!(active.apply(&w.oms).current, "sandbox");
    }

    #[test]
    fn the_choice_survives_a_reload() {
        let w = world();
        let (row, save) = saved_row();
        let mut active =
            ActiveBroker::restore(w.registry.clone(), BrokerSettings::default(), &w.oms)
                .with_saver(save);
        set(&mut active, &to("sandbox"), &w.oms).unwrap();
        let json = serde_json::to_string(row.lock().unwrap().as_ref().unwrap()).unwrap();
        let loaded: BrokerSettings = serde_json::from_str(&json).unwrap();
        let fresh = Oms::new(paper(), RiskLimits::default());
        ActiveBroker::restore(w.registry, loaded, &fresh);
        assert_eq!(fresh.broker().id(), "sandbox");
        // An old or partial row loads with defaults.
        let partial: BrokerSettings = serde_json::from_str(r#"{"paper_mode":true}"#).unwrap();
        assert_eq!(partial.active, None);
    }

    #[test]
    fn a_failed_save_is_reported() {
        let w = world();
        let mut active = ActiveBroker::restore(w.registry, BrokerSettings::default(), &w.oms)
            .with_saver(|_| Err("disk full".into()));
        assert_eq!(
            set(&mut active, &to("sandbox"), &w.oms),
            Err(ActiveError::Save("disk full".into()))
        );
        assert_eq!(
            w.oms.broker().id(),
            "sandbox",
            "the switch still applies this run"
        );
    }
}
