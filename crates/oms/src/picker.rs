//! The broker picker: which broker supplies data and which receives orders.
//!
//! Two slots, the data slot and the order slot, or one broker for both. A
//! slot only offers brokers with the capabilities it needs, and choosing one
//! needs that broker logged in. Choosing an order broker swaps the OMS route
//! without a restart; orders already at the old broker stay there and stay
//! visible. The choice is saved as the `picker` settings row.

use crate::{Oms, PAPER_ID};
use prism_broker::{BrokerPlugin, Capabilities, Registry, SessionStatus};
use prism_core::SettingsSection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Live ticks and history.
    Data,
    /// Where orders go.
    Order,
}

impl Slot {
    fn accepts(self, caps: &Capabilities) -> bool {
        match self {
            Slot::Data => caps.live_data && caps.history,
            Slot::Order => caps.orders,
        }
    }
}

/// The saved choice. Paper is the order broker until you pick another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PickerSettings {
    /// Empty until a data broker (Nuvama, M2) exists.
    pub data_broker: Option<String>,
    pub order_broker: String,
    pub one_broker_for_both: bool,
}

impl Default for PickerSettings {
    fn default() -> Self {
        Self {
            data_broker: None,
            order_broker: PAPER_ID.to_owned(),
            one_broker_for_both: false,
        }
    }
}

impl SettingsSection for PickerSettings {
    const KEY: &'static str = "picker";
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PickerError {
    #[error("no broker called {0:?}")]
    UnknownBroker(String),
    #[error("{id} cannot fill the {slot:?} slot")]
    NotCapable { id: String, slot: Slot },
    #[error("{0} cannot supply both data and orders")]
    NotBothCapable(String),
    #[error("{id} is {status:?}; log in first")]
    NotLoggedIn { id: String, status: SessionStatus },
    #[error("one broker runs both slots; turn that off to pick slots separately")]
    OneBrokerForBoth,
    #[error("cannot route orders to {0}: {1}")]
    Route(String, String),
    #[error("choice applied for this run but not saved: {0}")]
    Save(String),
}

/// Writes the choice to the `picker` settings row.
pub type SaveFn = Box<dyn Fn(&PickerSettings) -> Result<(), String> + Send + Sync>;

/// What a switch of the order broker left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub previous: &'static str,
    pub current: &'static str,
    /// Orders still pending or open at `previous`; they stay there and stay
    /// visible.
    pub live_orders_left: usize,
}

pub struct Picker {
    registry: Registry,
    /// The choice in effect this run.
    settings: PickerSettings,
    /// The choice as saved. It differs from `settings` while a saved broker
    /// is logged out; a change to one slot never writes the other slot's
    /// fallback over it.
    saved: PickerSettings,
    save: Option<SaveFn>,
}

impl Picker {
    /// Restores a saved choice and points the OMS at its order broker. A
    /// saved broker that is unknown, unable or not logged in falls back to
    /// paper (orders) or nothing (data) for this run, with a warning;
    /// `settings()` returns the choice in effect. Callers must not save that
    /// fallback over the saved row: the broker may only be logged out.
    pub fn restore(registry: Registry, saved: PickerSettings, oms: &Oms) -> Self {
        let mut picker = Self {
            registry,
            settings: PickerSettings::default(),
            saved: saved.clone(),
            save: None,
        };
        let order = picker
            .check(&saved.order_broker, Slot::Order)
            .cloned()
            .and_then(|p| picker.route(&p, oms));
        if let Err(e) = order {
            tracing::warn!(error = %e, broker = %saved.order_broker, "saved order broker unusable; using paper");
            let fallback = picker
                .registry
                .get(PAPER_ID)
                .cloned()
                .ok_or_else(|| PickerError::UnknownBroker(PAPER_ID.to_owned()))
                .and_then(|paper| picker.route(&paper, oms));
            if let Err(e) = fallback {
                // Keep whatever the OMS already routes to.
                tracing::warn!(error = %e, "cannot route to paper from the registry");
                picker.settings.order_broker = oms.broker().id().to_owned();
            }
        }
        if let Some(id) = &saved.data_broker {
            match picker.check(id, Slot::Data) {
                Ok(_) => picker.settings.data_broker = Some(id.clone()),
                Err(e) => tracing::warn!(error = %e, broker = %id, "saved data broker unusable"),
            }
        }
        picker.settings.one_broker_for_both = saved.one_broker_for_both
            && picker.settings.data_broker.as_deref()
                == Some(picker.settings.order_broker.as_str());
        picker
    }

    /// Saves every choice made from now on (not the restore fallback).
    pub fn with_saver(
        mut self,
        save: impl Fn(&PickerSettings) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.save = Some(Box::new(save));
        self
    }

    /// The choice in effect.
    pub fn settings(&self) -> &PickerSettings {
        &self.settings
    }

    fn persist(&self) -> Result<(), PickerError> {
        match &self.save {
            Some(save) => save(&self.saved).map_err(PickerError::Save),
            None => Ok(()),
        }
    }

    /// Brokers that can fill `slot`, logged in or not, in registry order.
    pub fn offered(&self, slot: Slot) -> Vec<Arc<dyn BrokerPlugin>> {
        self.registry.with(|c| slot.accepts(c))
    }

    /// Brokers that can fill both slots at once.
    pub fn offered_for_both(&self) -> Vec<Arc<dyn BrokerPlugin>> {
        self.registry
            .with(|c| Slot::Data.accepts(c) && Slot::Order.accepts(c))
    }

    /// Checks that `id` can take the order slot, without switching, and
    /// returns how many orders are still pending or open at the current
    /// order broker; the app warns before switching while that is not 0.
    pub fn preview_order_switch(&self, id: &str, oms: &Oms) -> Result<usize, PickerError> {
        if self.settings.one_broker_for_both {
            return Err(PickerError::OneBrokerForBoth);
        }
        let plugin = self.check(id, Slot::Order)?;
        let broker = plugin.execution().ok_or_else(|| PickerError::NotCapable {
            id: id.to_owned(),
            slot: Slot::Order,
        })?;
        oms.check_route(&broker)
            .map_err(|e| PickerError::Route(id.to_owned(), e.to_string()))?;
        let current = oms.broker().id();
        Ok(if current == id {
            0
        } else {
            oms.live_orders_at(current)
        })
    }

    /// Sends new orders to `id` from now on.
    pub fn set_order_broker(&mut self, id: &str, oms: &Oms) -> Result<Switch, PickerError> {
        if self.settings.one_broker_for_both {
            return Err(PickerError::OneBrokerForBoth);
        }
        let plugin = self.check(id, Slot::Order)?.clone();
        let switch = self.route(&plugin, oms)?;
        self.saved.order_broker = self.settings.order_broker.clone();
        self.persist()?;
        Ok(switch)
    }

    /// Picks the data broker, or none. The feed is rebuilt from it once the
    /// feed bus exists (P-10).
    pub fn set_data_broker(&mut self, id: Option<&str>) -> Result<(), PickerError> {
        if self.settings.one_broker_for_both {
            return Err(PickerError::OneBrokerForBoth);
        }
        if let Some(id) = id {
            self.check(id, Slot::Data)?;
        }
        self.settings.data_broker = id.map(str::to_owned);
        self.saved.data_broker = self.settings.data_broker.clone();
        self.persist()
    }

    /// Runs data and orders through one broker.
    pub fn use_one_broker_for_both(&mut self, id: &str, oms: &Oms) -> Result<Switch, PickerError> {
        let plugin = self.plugin(id)?.clone();
        let caps = plugin.capabilities();
        if !(Slot::Data.accepts(&caps) && Slot::Order.accepts(&caps)) {
            return Err(PickerError::NotBothCapable(id.to_owned()));
        }
        Self::logged_in(&plugin)?;
        let switch = self.route(&plugin, oms)?;
        self.settings.data_broker = Some(id.to_owned());
        self.settings.one_broker_for_both = true;
        self.saved = self.settings.clone();
        self.persist()?;
        Ok(switch)
    }

    /// Goes back to choosing each slot; both keep their current broker.
    pub fn use_separate_brokers(&mut self) -> Result<(), PickerError> {
        self.settings.one_broker_for_both = false;
        self.saved.one_broker_for_both = false;
        self.persist()
    }

    fn plugin(&self, id: &str) -> Result<&Arc<dyn BrokerPlugin>, PickerError> {
        self.registry
            .get(id)
            .ok_or_else(|| PickerError::UnknownBroker(id.to_owned()))
    }

    fn logged_in(plugin: &Arc<dyn BrokerPlugin>) -> Result<(), PickerError> {
        match plugin.session_status() {
            SessionStatus::LoggedIn => Ok(()),
            status => Err(PickerError::NotLoggedIn {
                id: plugin.id().to_owned(),
                status,
            }),
        }
    }

    fn check(&self, id: &str, slot: Slot) -> Result<&Arc<dyn BrokerPlugin>, PickerError> {
        let plugin = self.plugin(id)?;
        if !slot.accepts(&plugin.capabilities()) {
            return Err(PickerError::NotCapable {
                id: id.to_owned(),
                slot,
            });
        }
        Self::logged_in(plugin)?;
        Ok(plugin)
    }

    fn route(&mut self, plugin: &Arc<dyn BrokerPlugin>, oms: &Oms) -> Result<Switch, PickerError> {
        let broker = plugin.execution().ok_or_else(|| PickerError::NotCapable {
            id: plugin.id().to_owned(),
            slot: Slot::Order,
        })?;
        let current = broker.id();
        let previous = oms
            .set_broker(broker)
            .map_err(|e| PickerError::Route(current.to_owned(), e.to_string()))?;
        self.settings.order_broker = current.to_owned();
        Ok(Switch {
            previous,
            current,
            live_orders_left: if previous == current {
                0
            } else {
                oms.live_orders_at(previous)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PaperBroker, PaperPlugin, RiskLimits};
    use async_trait::async_trait;
    use prism_broker::{BrokerError, BrokerResult, ExecutionBroker, SessionFlag};
    use prism_core::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;
    use tokio::sync::broadcast;

    /// A broker that leaves orders open and records cancels.
    struct Resting {
        id: &'static str,
        cancelled: Mutex<Vec<BrokerOrderId>>,
        updates: broadcast::Sender<OrderUpdate>,
    }

    impl Resting {
        fn new(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                cancelled: Mutex::default(),
                updates: broadcast::channel(16).0,
            })
        }
    }

    #[async_trait]
    impl ExecutionBroker for Resting {
        fn id(&self) -> &'static str {
            self.id
        }
        async fn place_order(
            &self,
            id: &ClientOrderId,
            _req: &OrderRequest,
        ) -> BrokerResult<BrokerOrderId> {
            Ok(BrokerOrderId(format!("{}-{id}", self.id)))
        }
        async fn modify_order(&self, _id: &BrokerOrderId, _u: &OrderRequest) -> BrokerResult<()> {
            Ok(())
        }
        async fn cancel_order(&self, id: &BrokerOrderId) -> BrokerResult<()> {
            self.cancelled.lock().unwrap().push(id.clone());
            Ok(())
        }
        async fn orders(&self) -> BrokerResult<Vec<BrokerOrder>> {
            Ok(vec![])
        }
        async fn positions(&self) -> BrokerResult<Vec<Position>> {
            Err(BrokerError::Rejected("not needed".into()))
        }
        fn order_updates(&self) -> broadcast::Receiver<OrderUpdate> {
            self.updates.subscribe()
        }
    }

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

    const DATA: Capabilities = Capabilities {
        live_data: true,
        history: true,
        orders: false,
        sandbox: false,
        order_updates: false,
    };
    const ORDERS: Capabilities = Capabilities {
        live_data: false,
        history: false,
        orders: true,
        sandbox: true,
        order_updates: false,
    };
    const BOTH: Capabilities = Capabilities {
        live_data: true,
        history: true,
        orders: true,
        sandbox: true,
        order_updates: true,
    };

    struct World {
        oms: Oms,
        registry: Registry,
        sandbox: Arc<Resting>,
        sandbox_session: SessionFlag,
        both: Arc<Resting>,
    }

    fn world() -> World {
        let paper = Arc::new(PaperBroker::default());
        let sandbox = Resting::new("sandbox");
        let both = Resting::new("both");
        let sandbox_session = SessionFlag::new(SessionStatus::LoggedIn);
        let fake = |id, caps, session: SessionFlag, broker| -> Arc<dyn BrokerPlugin> {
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
                "feed_expired",
                DATA,
                SessionFlag::new(SessionStatus::Expired),
                None,
            ),
            fake(
                "sandbox",
                ORDERS,
                sandbox_session.clone(),
                Some(sandbox.clone()),
            ),
            fake(
                "both",
                BOTH,
                SessionFlag::new(SessionStatus::LoggedIn),
                Some(both.clone()),
            ),
        ]);
        World {
            oms: Oms::new(paper, RiskLimits::default()),
            registry,
            sandbox,
            sandbox_session,
            both,
        }
    }

    fn ids(v: Vec<Arc<dyn BrokerPlugin>>) -> Vec<&'static str> {
        v.iter().map(|p| p.id()).collect()
    }

    fn buy() -> OrderRequest {
        OrderRequest {
            instrument: InstrumentKey::new(Exchange::Nse, "INFY"),
            side: Side::Buy,
            quantity: 1,
            order_type: OrderType::Limit,
            product: Product::Mis,
            price: Some(dec!(1500)),
            trigger_price: None,
            validity: Validity::Day,
            tag: None,
        }
    }

    #[test]
    fn only_capable_brokers_are_offered() {
        let w = world();
        let picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms);
        assert_eq!(
            ids(picker.offered(Slot::Order)),
            ["paper", "sandbox", "both"]
        );
        assert_eq!(
            ids(picker.offered(Slot::Data)),
            ["feed", "feed_expired", "both"]
        );
        assert_eq!(ids(picker.offered_for_both()), ["both"]);
    }

    #[test]
    fn choosing_checks_capability_and_login() {
        let w = world();
        let mut picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms);
        assert_eq!(
            picker.set_order_broker("feed", &w.oms).unwrap_err(),
            PickerError::NotCapable {
                id: "feed".into(),
                slot: Slot::Order
            }
        );
        assert_eq!(
            picker.set_data_broker(Some("paper")).unwrap_err(),
            PickerError::NotCapable {
                id: "paper".into(),
                slot: Slot::Data
            }
        );
        assert!(matches!(
            picker.set_data_broker(Some("feed_expired")),
            Err(PickerError::NotLoggedIn {
                status: SessionStatus::Expired,
                ..
            })
        ));
        assert!(matches!(
            picker.set_order_broker("kite", &w.oms),
            Err(PickerError::UnknownBroker(_))
        ));
        assert_eq!(
            picker
                .use_one_broker_for_both("sandbox", &w.oms)
                .unwrap_err(),
            PickerError::NotBothCapable("sandbox".into())
        );

        w.sandbox_session.set(SessionStatus::NotSetUp);
        assert!(matches!(
            picker.set_order_broker("sandbox", &w.oms),
            Err(PickerError::NotLoggedIn { .. })
        ));
        // A refused choice changes nothing.
        assert_eq!(picker.settings(), &PickerSettings::default());
        assert_eq!(w.oms.broker().id(), "paper");
    }

    #[tokio::test]
    async fn switching_keeps_old_orders_visible_and_at_their_broker() {
        let w = world();
        let mut picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms);

        let at_sandbox = {
            let s = picker.set_order_broker("sandbox", &w.oms).unwrap();
            assert_eq!(
                (s.previous, s.current, s.live_orders_left),
                ("paper", "sandbox", 0)
            );
            w.oms.submit(&buy(), None, None).await.unwrap()
        };
        assert_eq!(at_sandbox.broker_id, "sandbox");
        assert_eq!(at_sandbox.status, OrderStatus::Open);

        // The warning comes before the switch.
        assert_eq!(picker.preview_order_switch("paper", &w.oms).unwrap(), 1);
        assert_eq!(w.oms.broker().id(), "sandbox");
        assert_eq!(picker.preview_order_switch("sandbox", &w.oms).unwrap(), 0);
        assert!(picker.preview_order_switch("feed", &w.oms).is_err());
        let back = picker.set_order_broker("paper", &w.oms).unwrap();
        assert_eq!(back.live_orders_left, 1, "the app warns about this order");
        let at_paper = w.oms.submit(&buy(), None, None).await.unwrap();
        assert_eq!(at_paper.broker_id, "paper");

        // Both orders stay in the book.
        let book: Vec<_> = w.oms.orders().into_iter().map(|o| o.broker_id).collect();
        assert_eq!(book, ["sandbox", "paper"]);

        // Cancelling the old order goes to the broker that has it.
        w.oms.cancel(&at_sandbox.client_order_id).await.unwrap();
        assert_eq!(
            w.sandbox.cancelled.lock().unwrap().clone(),
            vec![at_sandbox.broker_order_id.clone().unwrap()]
        );

        // Updates from the old broker still reach its orders.
        w.sandbox
            .updates
            .send(OrderUpdate {
                client_order_id: at_sandbox.client_order_id,
                broker_order_id: at_sandbox.broker_order_id.clone(),
                status: OrderStatus::Cancelled,
                filled_quantity: 0,
                average_price: None,
                reason: None,
                time: chrono::Utc::now(),
            })
            .unwrap();
        assert_eq!(
            w.oms.order(&at_sandbox.client_order_id).unwrap().status,
            OrderStatus::Cancelled
        );
        assert_eq!(w.oms.live_orders_at("sandbox"), 0);
    }

    #[tokio::test]
    async fn paper_works_with_a_data_broker() {
        let w = world();
        let mut picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms);
        picker.set_data_broker(Some("feed")).unwrap();
        assert_eq!(picker.settings().data_broker.as_deref(), Some("feed"));
        assert_eq!(picker.settings().order_broker, "paper");
        let order = w.oms.submit(&buy(), None, None).await.unwrap();
        assert_eq!(order.broker_id, "paper");
        assert_eq!(order.status, OrderStatus::Complete);
        picker.set_data_broker(None).unwrap();
        assert_eq!(picker.settings().data_broker, None);
    }

    #[test]
    fn one_broker_for_both() {
        let w = world();
        let mut picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms);
        picker.use_one_broker_for_both("both", &w.oms).unwrap();
        assert_eq!(
            picker.settings(),
            &PickerSettings {
                data_broker: Some("both".into()),
                order_broker: "both".into(),
                one_broker_for_both: true,
            }
        );
        assert_eq!(w.oms.broker().id(), "both");
        assert_eq!(
            picker.set_order_broker("paper", &w.oms).unwrap_err(),
            PickerError::OneBrokerForBoth
        );
        picker.use_separate_brokers().unwrap();
        picker.set_order_broker("paper", &w.oms).unwrap();
        assert_eq!(picker.settings().data_broker.as_deref(), Some("both"));
        assert_eq!(w.both.cancelled.lock().unwrap().len(), 0);
    }

    #[test]
    fn choice_survives_a_reload_from_settings() {
        let w = world();
        let mut picker = Picker::restore(w.registry.clone(), PickerSettings::default(), &w.oms);
        picker.set_order_broker("sandbox", &w.oms).unwrap();
        picker.set_data_broker(Some("feed")).unwrap();
        let saved = serde_json::to_string(picker.settings()).unwrap();

        let fresh = Oms::new(Arc::new(PaperBroker::default()), RiskLimits::default());
        let loaded: PickerSettings = serde_json::from_str(&saved).unwrap();
        let restored = Picker::restore(w.registry, loaded, &fresh);
        assert_eq!(restored.settings(), picker.settings());
        assert_eq!(fresh.broker().id(), "sandbox");
        assert_eq!(PickerSettings::KEY, "picker");
    }

    #[test]
    fn every_choice_is_saved_but_the_fallback_is_not() {
        let w = world();
        let row: Arc<Mutex<Option<PickerSettings>>> = Arc::default();
        let sink = row.clone();
        let saved = PickerSettings {
            order_broker: "gone".into(),
            ..PickerSettings::default()
        };
        let mut picker = Picker::restore(w.registry, saved, &w.oms).with_saver(move |s| {
            *sink.lock().unwrap() = Some(s.clone());
            Ok(())
        });
        assert_eq!(*row.lock().unwrap(), None, "restore never saves");

        picker.set_order_broker("sandbox", &w.oms).unwrap();
        assert_eq!(
            row.lock().unwrap().as_ref().unwrap().order_broker,
            "sandbox"
        );
        picker.set_data_broker(Some("feed")).unwrap();
        assert_eq!(
            row.lock().unwrap().as_ref().unwrap().data_broker.as_deref(),
            Some("feed")
        );
        picker.use_one_broker_for_both("both", &w.oms).unwrap();
        assert!(row.lock().unwrap().as_ref().unwrap().one_broker_for_both);
        picker.use_separate_brokers().unwrap();
        assert!(!row.lock().unwrap().as_ref().unwrap().one_broker_for_both);

        // A refused choice saves nothing.
        let before = row.lock().unwrap().clone();
        picker.use_separate_brokers().unwrap();
        let _ = picker.set_order_broker("feed", &w.oms);
        assert_eq!(*row.lock().unwrap(), before);
    }

    #[test]
    fn changing_one_slot_keeps_the_other_slots_saved_choice() {
        let w = world();
        w.sandbox_session.set(SessionStatus::Expired);
        let row: Arc<Mutex<Option<PickerSettings>>> = Arc::default();
        let sink = row.clone();
        let saved = PickerSettings {
            data_broker: Some("feed_expired".into()),
            order_broker: "sandbox".into(),
            one_broker_for_both: false,
        };
        let mut picker = Picker::restore(w.registry, saved, &w.oms).with_saver(move |s| {
            *sink.lock().unwrap() = Some(s.clone());
            Ok(())
        });
        assert_eq!(picker.settings().order_broker, "paper");
        assert_eq!(picker.settings().data_broker, None);

        // A new data broker is saved; the logged-out order broker stays saved.
        picker.set_data_broker(Some("feed")).unwrap();
        let written = row.lock().unwrap().clone().unwrap();
        assert_eq!(written.order_broker, "sandbox");
        assert_eq!(written.data_broker.as_deref(), Some("feed"));

        // And the other way round: a new order broker keeps the saved data broker.
        let w = world();
        let row: Arc<Mutex<Option<PickerSettings>>> = Arc::default();
        let sink = row.clone();
        let saved = PickerSettings {
            data_broker: Some("feed_expired".into()),
            ..PickerSettings::default()
        };
        let mut picker = Picker::restore(w.registry, saved, &w.oms).with_saver(move |s| {
            *sink.lock().unwrap() = Some(s.clone());
            Ok(())
        });
        picker.set_order_broker("sandbox", &w.oms).unwrap();
        let written = row.lock().unwrap().clone().unwrap();
        assert_eq!(written.order_broker, "sandbox");
        assert_eq!(written.data_broker.as_deref(), Some("feed_expired"));
    }

    #[test]
    fn a_failed_save_is_reported() {
        let w = world();
        let mut picker = Picker::restore(w.registry, PickerSettings::default(), &w.oms)
            .with_saver(|_| Err("disk full".into()));
        let err = picker.set_order_broker("sandbox", &w.oms).unwrap_err();
        assert_eq!(err, PickerError::Save("disk full".into()));
        assert_eq!(
            w.oms.broker().id(),
            "sandbox",
            "the switch still applies this run"
        );
    }

    #[test]
    fn preview_refuses_what_the_switch_would_refuse() {
        let w = world();
        let impostor = Arc::new(PaperBroker::default());
        let registry = Registry::new(vec![Arc::new(PaperPlugin::new(impostor))]);
        let picker = Picker::restore(registry, PickerSettings::default(), &w.oms);
        assert!(matches!(
            picker.preview_order_switch("paper", &w.oms),
            Err(PickerError::Route(..))
        ));
    }

    #[test]
    fn unusable_saved_choice_falls_back_to_paper() {
        let w = world();
        w.sandbox_session.set(SessionStatus::Expired);
        let saved = PickerSettings {
            data_broker: Some("gone".into()),
            order_broker: "sandbox".into(),
            one_broker_for_both: true,
        };
        let picker = Picker::restore(w.registry, saved, &w.oms);
        assert_eq!(picker.settings(), &PickerSettings::default());
        assert_eq!(w.oms.broker().id(), "paper");
    }
}
