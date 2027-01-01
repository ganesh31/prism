//! prism-engine: runs on your laptop next to the desktop app, holds the
//! broker sessions and exposes a small OpenAlgo-style REST API
//! (`/api/v1/...`) on 127.0.0.1.
//!
//! Orders go to the active broker, or to paper in paper mode; the order
//! book and positions are read from that broker (docs/adr/0004, 0005).
//! Risk limits come from the `risk` settings row in SQLite; the API key and
//! broker credentials come from the OS keychain.

mod brokers;
mod feed;
mod follow;
mod history;
mod live;
mod login;
mod opening;
mod orders;
mod replay;
mod secrets_cmd;
mod settings;
mod stop;
mod symbol_master;
mod watchlists;
mod ws;

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use prism_broker::{BrokerPlugin, PendingLogins, Registry, SymbolMap};
use prism_broker_dhan::{DhanConfig, DhanPlugin};
use prism_broker_nuvama::{NIFTY_500, NuvamaPlugin};
use prism_core::*;
use prism_oms::{
    ActiveBroker, BrokerSettings, Oms, OmsError, PaperBroker, PaperHours, PaperPlugin, Placed,
    RiskError, RiskLimits,
};
use prism_secrets::{ExposeSecret, KeychainStore, SecretName, SecretStore, SecretString, names};
use prism_symbols::Symbols;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

struct AppState {
    oms: Oms,
    symbols: Symbols,
    /// Read and changed through the settings API; async because a switch
    /// first counts the orders it would leave behind.
    active: tokio::sync::Mutex<ActiveBroker>,
    /// The choice in `active`, without waiting for a switch.
    choice: tokio::sync::watch::Receiver<BrokerSettings>,
    /// Saves the risk limits.
    store: prism_store::Store,
    api_key: SecretString,
    /// The keychain: the Nuvama callback stores the new session in it.
    secrets: Arc<dyn SecretStore>,
    /// The data source in the MVP; logged in through `/nuvama/callback`.
    nuvama: Arc<NuvamaPlugin>,
    /// One-time pending logins, in memory only (docs/adr/0005).
    pending: PendingLogins<prism_broker_nuvama::NuvamaSession>,
    /// Set by `--record-dir`: login answers are written there, redacted.
    record_dir: Option<std::path::PathBuf>,
    history: history::History,
    replay: replay::Replay,
    /// What the app hears at `/ws`.
    live: live::Live,
    /// Every broker, to report its session.
    brokers: Registry,
    symbol_health: symbol_master::Health,
    /// The watchlists' revision, for the app to hear of a change.
    watchlists: watchlists::Revision,
}

type Shared = Arc<AppState>;

/// Prism's engine: serves the desktop app on 127.0.0.1.
#[derive(clap::Parser, Debug)]
#[command(name = "prism-engine", version)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Port on 127.0.0.1. Keep it fixed: broker login redirects point at it.
    #[arg(long, default_value_t = 5005)]
    port: u16,
    /// Where prism.db lives. Defaults to the OS data directory.
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    /// Stop when stdin closes. The app starts its engine with this.
    #[arg(long, hide = true)]
    with_app: bool,
    /// Write each Nuvama login answer, redacted, every live quote and every
    /// page of history to this directory (to record `testdata/nuvama/`).
    #[arg(long, hide = true)]
    record_dir: Option<std::path::PathBuf>,
    /// Get live ticks for this instrument too, e.g. `NSE_INDEX:NIFTY`; give
    /// it once per instrument. For recording and trying out the feed.
    #[arg(long, hide = true, value_parser = feed::parse_instrument)]
    watch: Vec<InstrumentKey>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Store, list or delete secrets in the OS keychain.
    Secrets {
        #[command(subcommand)]
        action: secrets_cmd::SecretsCmd,
    },
    /// Log in to a broker in your browser. The engine must be running.
    Login {
        #[arg(value_enum)]
        broker: login::LoginBroker,
    },
}

/// Opens the keychain. Without one the app could never learn the API key,
/// so the engine refuses to start (docs/adr/0003).
fn open_keychain(
    opened: prism_secrets::SecretResult<KeychainStore>,
) -> anyhow::Result<Arc<dyn SecretStore>> {
    match opened {
        Ok(store) => Ok(Arc::new(store)),
        Err(e) => anyhow::bail!("prism-engine needs the OS keychain and cannot start. {e}"),
    }
}

/// Dhan sandbox credentials, if both are stored.
fn dhan_config(store: &dyn SecretStore) -> anyhow::Result<Option<DhanConfig>> {
    // A blank stored value counts as not set up.
    let get = |n: &str| {
        Ok::<_, prism_secrets::SecretError>(
            store
                .get(SecretName::parse(n)?)?
                .filter(|v| !v.expose_secret().trim().is_empty()),
        )
    };
    Ok(
        match (
            get(names::DHAN_SANDBOX_CLIENT_ID)?,
            get(names::DHAN_SANDBOX_ACCESS_TOKEN)?,
        ) {
            (Some(client_id), Some(access_token)) => Some(DhanConfig {
                client_id,
                access_token,
            }),
            _ => None,
        },
    )
}

/// Nuvama's API key and secret, if both are stored, and the stored session.
fn nuvama_config(
    store: &dyn SecretStore,
) -> anyhow::Result<(Option<prism_broker_nuvama::Credentials>, Option<String>)> {
    let get = |n: &str| {
        Ok::<_, prism_secrets::SecretError>(
            store
                .get(SecretName::parse(n)?)?
                .filter(|v| !v.expose_secret().trim().is_empty()),
        )
    };
    let creds = match (get(names::NUVAMA_API_KEY)?, get(names::NUVAMA_API_SECRET)?) {
        (Some(api_key), Some(api_secret)) => Some(prism_broker_nuvama::Credentials {
            api_key,
            api_secret,
        }),
        _ => None,
    };
    let session = get(names::NUVAMA_SESSION_TOKEN)?.map(|s| s.expose_secret().to_owned());
    Ok((creds, session))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive("info".parse()?),
        )
        .init();

    let args = <Args as clap::Parser>::parse();
    let secrets = open_keychain(KeychainStore::open())?;
    if let Some(Command::Secrets { action }) = &args.command {
        return secrets_cmd::run(
            secrets.as_ref(),
            action,
            secrets_cmd::read_value,
            &mut std::io::stdout(),
        );
    }
    if let Some(Command::Login { broker }) = &args.command {
        return login::run(
            secrets.as_ref(),
            args.port,
            *broker,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )
        .await;
    }
    let stop = stop::Stop::new(args.with_app);
    // Bind before touching the API key: only one engine can hold the port,
    // so a second engine started alongside exits here instead of writing a
    // different key to the shared keychain entry.
    let bind = std::net::SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {bind}: {e}"))?;
    let api_key = prism_secrets::load_or_create_api_key(secrets.as_ref())?;
    let data_dir = match args.data_dir {
        Some(d) => d,
        None => prism_store::default_data_dir()?,
    };
    let store = prism_store::Store::open_in(&data_dir)?;
    tracing::info!(db = %data_dir.join(prism_store::DB_FILE).display(), "database ready");
    let limits: RiskLimits = store.load_settings()?;

    // The symbol master: the stored copy now, a fresh one after 08:00 IST.
    // With nothing stored yet (first run), wait for the first download, so
    // orders and search work from the start.
    let (symbols, mut downloaded_at) = symbol_master::load(&store)?;
    let http = reqwest::Client::new();
    let symbol_health = symbol_master::Health::new(downloaded_at);
    let mut startup_failed = false;
    if downloaded_at.is_none() {
        let download = symbol_master::download(&store, &symbols, &http, &symbol_health);
        let done = tokio::select! {
            done = download => done,
            // Nothing is open yet, so nothing needs saving.
            () = stop.clone().wait() => return Ok(()),
        };
        match done {
            Ok(at) => downloaded_at = Some(at),
            Err(e) => {
                startup_failed = true;
                tracing::warn!(
                    error = %e,
                    "no symbol master yet: every order is refused until a download succeeds (next try in 15 minutes)"
                )
            }
        }
    }
    tokio::spawn(symbol_master::keep_fresh(
        store.clone(),
        symbols.clone(),
        http,
        symbol_health.clone(),
        downloaded_at,
        symbol_master::first_wait(startup_failed),
    ));

    // Dhan takes its security ids from the symbol master and gets only its
    // own credentials (docs/adr/0005).
    let dhan = DhanPlugin::new(dhan_config(secrets.as_ref())?, Arc::new(symbols.clone()));
    tracing::info!(session = ?dhan.session_status(), "dhan sandbox");
    // Nuvama gets only its own entries too.
    let (nuvama_creds, nuvama_session) = nuvama_config(secrets.as_ref())?;
    let hours = Arc::new(prism_feed::MarketHours::new(prism_calendar::Calendar::nse()));
    let feed_hours = hours.clone();
    let recorder = match &args.record_dir {
        Some(dir) => Some(Box::new(feed::recorder(dir)?) as prism_broker_nuvama::QuoteRecorder),
        None => None,
    };
    let listed = symbols.clone();
    let nuvama = Arc::new(
        NuvamaPlugin::new(nuvama_creds, nuvama_session.as_deref())
            .with_feed(
                Arc::new(symbols.nuvama_tokens()),
                move |key, now| feed_hours.in_session(key, now),
                recorder,
            )
            .with_history(
                move |key| listed.current().get(key).cloned(),
                args.record_dir.clone().map(history::recorder),
            ),
    );
    tracing::info!(session = ?nuvama.session_status(), "nuvama");
    // The live ticks' feed bus; a replay has one of its own.
    let bus = Arc::new(prism_feed::FeedBus::default());
    let hub = live::Live::new(bus.clone());
    let history = history::History::new(
        nuvama.history().expect("Nuvama was given history"),
        Arc::new(store.clone()),
        hours.clone(),
        hub.clone(),
    );
    let paper_hours = PaperHours::new(hours.clone(), |key| {
        prism_symbols::expiry_in_symbol(&key.symbol)
    });
    let replay = replay::Replay::new(
        Arc::new(store.clone()),
        hours.clone(),
        paper_hours.clone(),
        hub.clone(),
    );
    let live = nuvama.market_data().expect("Nuvama was given a feed");
    tokio::spawn(feed::publish(live.ticks(), bus.clone(), hub.clone()));
    tokio::spawn(history.clone().build(bus.subscribe("candle builder")));
    let paper = PaperBroker::open(bus.clone(), paper_hours, Arc::new(store.clone())).await?;
    let prices = Arc::new(prism_feed::OrderPrices::new(bus, move |key, now| {
        hours.in_session(key, now)
    }));
    let registry = Registry::new(vec![
        Arc::new(PaperPlugin::new(paper.clone())),
        Arc::new(dhan),
        nuvama.clone(),
    ]);
    let oms = Oms::new(paper.clone(), limits)
        .with_prices(prices)
        .with_tradability(Arc::new(symbols.clone()));
    // A saved broker that is only logged out runs as paper mode; the saved
    // row keeps your choice until you change it.
    let saved: BrokerSettings = store.load_settings()?;
    let saver = store.clone();
    let active = ActiveBroker::restore(registry.clone(), saved, &oms)
        .with_saver(move |s| saver.save_settings(s).map_err(|e| e.to_string()));
    tracing::info!(
        orders_to = oms.broker().id(),
        saved_active = ?active.settings().active,
        paper_mode = active.settings().paper_mode,
        "active broker ready"
    );

    let revision = watchlists::Revision::new(store.watchlists()?.revision);
    let state = Arc::new(AppState {
        oms,
        symbols,
        choice: active.choices(),
        active: tokio::sync::Mutex::new(active),
        store,
        api_key,
        secrets,
        nuvama,
        pending: PendingLogins::default(),
        record_dir: args.record_dir,
        history,
        replay,
        live: hub.clone(),
        brokers: registry.clone(),
        symbol_health,
        watchlists: revision,
    });
    let st = state.clone();
    let paper_book = paper.clone();
    tokio::spawn(feed::keep_subscribed(live, args.watch, hub, move || {
        (
            st.nuvama.session_status(),
            // Live prices go on for these while a replay runs.
            feed::order_brokers(st.oms.usual_broker(), paper_book.clone()),
        )
    }));

    let (login, st) = (state.clone(), state.clone());
    tokio::spawn(opening::run(
        state.live.clone(),
        move || login.nuvama.session_id(),
        move |keys| {
            let st = st.clone();
            async move {
                st.history.wait_for_slot().await;
                let tokens = st.symbols.nuvama_tokens();
                let wanted = keys.into_iter();
                let wanted = wanted.filter_map(|key| Some((tokens.broker_symbol(&key)?, key)));
                st.nuvama.index_quotes(NIFTY_500, &wanted.collect()).await
            }
        },
    ));

    tokio::spawn(follow::run(state.clone()));
    tokio::spawn(watchlists::add_starters(state.clone()));

    let app = Router::new()
        .route("/ws", get(ws::upgrade))
        .route("/health", get(health))
        .route("/api/v1/placeorder", post(place_order))
        .route("/api/v1/modifyorder", post(orders::modify))
        .route("/api/v1/cancelorder", post(orders::cancel))
        .route("/api/v1/tradebook", get(orders::trade_book))
        .route("/api/v1/orderbook", get(order_book))
        .route("/api/v1/positionbook", get(position_book))
        .route("/api/v1/search", get(search))
        .route("/api/v1/history", get(history::get_history))
        .route(
            "/api/v1/replay",
            post(replay::control).get(replay::progress),
        )
        .route(
            "/api/v1/killswitch",
            post(kill_switch).get(kill_switch_state),
        )
        .route(
            "/api/v1/settings",
            get(settings::read).put(settings::change),
        )
        .route(
            "/api/v1/watchlists",
            get(watchlists::read).put(watchlists::change),
        )
        .route("/api/v1/brokers", get(brokers::list))
        .route(
            "/api/v1/login/{broker}",
            post(login::start).get(login::progress),
        )
        .route("/api/v1/login/{broker}/confirm", post(login::confirm))
        .route("/nuvama/callback", get(login::nuvama_callback))
        .with_state(state);

    tracing::info!("listening on {bind}");
    // The app waits 10 s: after this come up to 2 s for the last ticks, and
    // the save.
    stop::serve(listener, app, stop, std::time::Duration::from_secs(3)).await?;
    if !paper.shut_down().await {
        anyhow::bail!("the paper book may be missing its last fills and prices: see the log");
    }
    Ok(())
}

/// Says who is on the port, so the app sends its key to nothing else.
async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "success",
        "name": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

fn authorized(state: &AppState, headers: &HeaderMap, body_key: Option<&str>) -> bool {
    let header_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    header_key
        .or(body_key)
        .is_some_and(|k| prism_secrets::keys_match(k, &state.api_key))
}

/// An error in the spec's shape: `{"status":"error","code":…,"message":…}`.
fn error(
    status: StatusCode,
    code: &'static str,
    msg: impl ToString,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(json!({ "status": "error", "code": code, "message": msg.to_string() })),
    )
}

fn unauthorized() -> (StatusCode, Json<serde_json::Value>) {
    error(
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "invalid api key",
    )
}

/// The HTTP status and error code for an OMS error (docs/SPEC.md, Engine API).
fn oms_error(e: OmsError) -> (StatusCode, Json<serde_json::Value>) {
    use prism_broker::BrokerError as B;
    let (status, code) = match &e {
        OmsError::Halted => (StatusCode::SERVICE_UNAVAILABLE, "kill_switch"),
        OmsError::Risk(RiskError::PartLot { .. } | RiskError::Invalid(_)) => {
            (StatusCode::BAD_REQUEST, "invalid_request")
        }
        OmsError::Risk(_) => (StatusCode::UNPROCESSABLE_ENTITY, "risk_limit"),
        OmsError::NotActive { .. } => (StatusCode::CONFLICT, "broker_not_active"),
        OmsError::NotFound(_) => (StatusCode::NOT_FOUND, "order_not_found"),
        OmsError::NotOpen(_) => (StatusCode::CONFLICT, "order_not_open"),
        OmsError::NotTradable {
            reason: NotTradable::Unknown,
            ..
        } => (StatusCode::BAD_REQUEST, "unknown_symbol"),
        OmsError::NotTradable { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "not_tradable"),
        OmsError::NotReplayed(_) => (StatusCode::UNPROCESSABLE_ENTITY, "not_tradable"),
        OmsError::Broker(B::Unauthorized) => (StatusCode::BAD_GATEWAY, "broker_expired"),
        OmsError::Broker(B::UnknownInstrument(_)) => (StatusCode::BAD_REQUEST, "unknown_symbol"),
        OmsError::Broker(B::MarketClosed(_)) => (StatusCode::UNPROCESSABLE_ENTITY, "market_closed"),
        OmsError::Broker(B::Rejected(_)) => (StatusCode::BAD_GATEWAY, "broker_rejected"),
        OmsError::HeldBack | OmsError::Broker(B::RateLimited | B::Network(_) | B::Decode(_)) => {
            (StatusCode::BAD_GATEWAY, "broker_unavailable")
        }
    };
    let exceeded = match &e {
        OmsError::Risk(risk) => risk.exceeded(),
        _ => None,
    };
    let (status, Json(mut body)) = error(status, code, e);
    if let Some(over) = exceeded {
        body["limit"] = json!(over.limit);
        body["value"] = json!(over.value.normalize().to_string());
        body["cap"] = json!(over.cap.normalize().to_string());
    }
    (status, Json(body))
}

/// Request body in OpenAlgo's `/api/v1/placeorder` shape, so existing
/// webhook templates work unchanged.
#[derive(Deserialize)]
struct PlaceOrderBody {
    #[serde(default)]
    strategy: Option<String>,
    symbol: String,
    exchange: Exchange,
    action: Side,
    pricetype: OrderType,
    product: Product,
    /// This and the prices may be JSON numbers, as OpenAlgo sends them, or
    /// strings.
    #[serde(deserialize_with = "orders::number")]
    quantity: rust_decimal::Decimal,
    #[serde(default, deserialize_with = "orders::number_or_empty")]
    price: Option<rust_decimal::Decimal>,
    #[serde(default, deserialize_with = "orders::number_or_empty")]
    trigger_price: Option<rust_decimal::Decimal>,
    /// Prism's addition to the OpenAlgo body: an order tag. Send the same
    /// tag again and the broker returns the same order instead of placing a
    /// second one.
    #[serde(default)]
    tag: Option<OrderTag>,
}

async fn place_order(
    State(st): State<Shared>,
    headers: HeaderMap,
    body: orders::Body,
) -> impl IntoResponse {
    let b: PlaceOrderBody = match orders::read_body(&st, &headers, body) {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    let Some(quantity) = orders::whole(b.quantity) else {
        return orders::part_quantity();
    };
    let zero_to_none = |p: Option<rust_decimal::Decimal>| p.filter(|v| !v.is_zero());
    let req = OrderRequest {
        instrument: InstrumentKey::new(b.exchange, b.symbol),
        side: b.action,
        quantity,
        order_type: b.pricetype,
        product: b.product,
        price: zero_to_none(b.price),
        trigger_price: zero_to_none(b.trigger_price),
        validity: Validity::Day,
        strategy: b.strategy,
    };
    match st.oms.submit(&req, b.tag).await {
        Ok(Placed::Accepted { broker, orderid }) => (
            StatusCode::OK,
            Json(json!({ "status": "success", "broker": broker, "orderid": orderid })),
        ),
        // Not retried: the order shows in the order book if it was placed.
        Ok(Placed::Unknown {
            broker,
            tag,
            reason,
        }) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "unknown",
                "broker": broker,
                "tag": tag,
                "message": format!("{reason}; check the order book before placing it again"),
            })),
        ),
        Err(e) => oms_error(e),
    }
}

async fn order_book(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    match st.oms.orders().await {
        Ok(book) => (
            StatusCode::OK,
            Json(json!({ "status": "success", "broker": book.broker, "data": book.rows })),
        ),
        Err(e) => oms_error(e),
    }
}

async fn position_book(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    match st.oms.positions().await {
        Ok(book) => (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "broker": book.broker,
                "data": book.rows,
                "total": book.total,
            })),
        ),
        Err(e) => oms_error(e),
    }
}

/// `GET /api/v1/search?query=…&exchange=…&limit=…`.
#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    query: String,
    exchange: Option<String>,
    limit: Option<usize>,
}

const SEARCH_LIMIT: usize = 20;
const SEARCH_LIMIT_MAX: usize = 100;

/// One search result, in OpenAlgo's field names where it has them.
fn search_row(i: &Instrument) -> serde_json::Value {
    let instrumenttype = match (i.kind, i.option_type) {
        (InstrumentKind::Equity, _) => "EQ",
        (InstrumentKind::Index, _) => "INDEX",
        (InstrumentKind::Future, _) => "FUT",
        (InstrumentKind::Option, Some(o)) => o.code(),
        (InstrumentKind::Option, None) => "OPT",
    };
    json!({
        "symbol": i.key.symbol,
        "exchange": i.key.exchange,
        "name": i.name,
        "token": i.exchange_token,
        "isin": i.isin,
        "instrumenttype": instrumenttype,
        // OpenAlgo writes expiry as 29-DEC-26.
        "expiry": i.expiry.map(|d| d.format("%d-%b-%y").to_string().to_uppercase()),
        "strike": i.strike,
        "lotsize": i.lot_size,
        "tick_size": i.tick_size,
        "availability": i.availability(),
    })
}

async fn search(
    State(st): State<Shared>,
    headers: HeaderMap,
    q: Result<Query<SearchQuery>, QueryRejection>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => return error(StatusCode::BAD_REQUEST, "invalid_request", e.body_text()),
    };
    if q.query.trim().is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "query is required",
        );
    }
    let exchange = match q
        .exchange
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        None => None,
        Some(e) => match serde_json::from_value::<Exchange>(json!(e.to_uppercase())) {
            Ok(x) => Some(x),
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("unknown exchange {e:?}"),
                );
            }
        },
    };
    let limit = q.limit.unwrap_or(SEARCH_LIMIT).clamp(1, SEARCH_LIMIT_MAX);
    let master = st.symbols.current();
    let today = ist_date(chrono::Utc::now());
    let rows: Vec<_> = master
        .search(&q.query, exchange, limit, today)
        .into_iter()
        .map(search_row)
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "status": "success", "data": rows })),
    )
}

async fn kill_switch_state(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return unauthorized();
    }
    halted(&st)
}

fn halted(st: &AppState) -> orders::Answer {
    let switch = st.oms.kill_switch();
    let body = json!({ "status": "success", "halted": switch.halted, "halts": switch.halts });
    (StatusCode::OK, Json(body))
}

#[derive(Deserialize)]
struct KillBody {
    halt: bool,
    /// With `halt` false: the `halts` of the status that was looked at.
    halts: Option<u64>,
}

async fn kill_switch(
    State(st): State<Shared>,
    headers: HeaderMap,
    body: orders::Body,
) -> impl IntoResponse {
    let b: KillBody = match orders::read_body(&st, &headers, body) {
        Ok(b) => b,
        Err(refused) => return refused,
    };
    match (b.halt, b.halts) {
        (true, _) => st.oms.halt(),
        (false, None) => st.oms.resume(),
        (false, Some(seen)) => {
            if !st.oms.resume_after(seen) {
                return error(
                    StatusCode::CONFLICT,
                    "halted_again",
                    "it was turned on again since",
                );
            }
        }
    }
    halted(&st)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_secrets::MemoryStore;

    #[test]
    fn refuses_to_start_without_a_keychain() {
        let missing = Err(prism_secrets::SecretError::Unavailable {
            reason: "no Secret Service on the session bus".into(),
            fix: "Start and unlock a keyring.",
        });
        let msg = open_keychain(missing).err().unwrap().to_string();
        assert!(msg.contains("cannot start"));
        assert!(msg.contains("Start and unlock a keyring."));
    }

    #[test]
    fn dhan_needs_both_credentials() {
        let store = MemoryStore::default();
        assert!(dhan_config(&store).unwrap().is_none());
        let id = SecretName::parse(names::DHAN_SANDBOX_CLIENT_ID).unwrap();
        store.set(id, &SecretString::from("1000000001")).unwrap();
        assert!(dhan_config(&store).unwrap().is_none());
        let tok = SecretName::parse(names::DHAN_SANDBOX_ACCESS_TOKEN).unwrap();
        store
            .set(tok, &SecretString::from("not-a-real-token"))
            .unwrap();
        let cfg = dhan_config(&store).unwrap().unwrap();
        assert_eq!(cfg.client_id.expose_secret(), "1000000001");

        store.set(tok, &SecretString::from("   ")).unwrap();
        assert!(dhan_config(&store).unwrap().is_none());
    }

    pub(crate) fn state(key: &str) -> AppState {
        let paper = replay::tests::paper();
        let oms = Oms::new(paper.clone(), RiskLimits::default());
        let registry = Registry::new(vec![Arc::new(PaperPlugin::new(paper))]);
        let active = ActiveBroker::restore(registry.clone(), BrokerSettings::default(), &oms);
        AppState {
            oms,
            symbols: Symbols::default(),
            choice: active.choices(),
            active: tokio::sync::Mutex::new(active),
            store: prism_store::Store::open_in_memory().unwrap(),
            api_key: SecretString::from(key),
            secrets: Arc::new(MemoryStore::default()),
            nuvama: Arc::new(NuvamaPlugin::new(None, None)),
            pending: PendingLogins::default(),
            record_dir: None,
            history: history::tests::nothing(),
            replay: replay::tests::nothing(),
            live: live::Live::new(Arc::default()),
            brokers: registry,
            symbol_health: Default::default(),
            watchlists: watchlists::Revision::new(0),
        }
    }

    #[tokio::test]
    async fn health_names_the_program() {
        let Json(body) = health().await;
        assert_eq!(body["status"], "success");
        assert_eq!(body["name"], "prism-engine");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn the_apps_flag_is_hidden() {
        use clap::{CommandFactory, Parser};
        assert!(Args::parse_from(["prism-engine", "--with-app"]).with_app);
        assert!(!Args::parse_from(["prism-engine"]).with_app);
        let help = Args::command().render_long_help().to_string();
        assert!(help.contains("--port") && !help.contains("--with-app"));
    }

    #[test]
    fn nuvama_needs_both_credentials() {
        let store = MemoryStore::default();
        let set = |n: &str, v: &str| {
            store
                .set(SecretName::parse(n).unwrap(), &SecretString::from(v))
                .unwrap()
        };
        assert!(nuvama_config(&store).unwrap().0.is_none());
        set(names::NUVAMA_API_KEY, "key");
        assert!(nuvama_config(&store).unwrap().0.is_none());
        set(names::NUVAMA_API_SECRET, "secret");
        set(names::NUVAMA_SESSION_TOKEN, "{}");
        let (creds, session) = nuvama_config(&store).unwrap();
        assert_eq!(creds.unwrap().api_key.expose_secret(), "key");
        assert_eq!(session.as_deref(), Some("{}"));
    }

    #[test]
    fn errors_carry_a_code() {
        use prism_broker::BrokerError as B;
        let code = |e: OmsError| {
            let (status, Json(body)) = oms_error(e);
            assert_eq!(body["status"], "error");
            assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
            (status, body["code"].as_str().unwrap().to_owned())
        };
        assert_eq!(
            code(OmsError::Halted),
            (StatusCode::SERVICE_UNAVAILABLE, "kill_switch".into())
        );
        let not_active = OmsError::NotActive {
            requested: "dhan_sandbox".into(),
            active: "paper",
        };
        assert_eq!(code(not_active).1, "broker_not_active");
        assert_eq!(code(OmsError::Broker(B::Unauthorized)).1, "broker_expired");
        assert_eq!(
            code(OmsError::Broker(B::Network("x".into()))).1,
            "broker_unavailable"
        );
        assert_eq!(
            code(OmsError::Broker(B::Rejected("x".into()))).1,
            "broker_rejected"
        );
        let closed = B::MarketClosed(InstrumentKey::new(Exchange::Nse, "INFY"));
        assert_eq!(
            code(OmsError::Broker(closed)),
            (StatusCode::UNPROCESSABLE_ENTITY, "market_closed".into())
        );
        let refused = |reason| OmsError::NotTradable {
            instrument: InstrumentKey::new(Exchange::NseIndex, "NIFTY"),
            reason,
        };
        assert_eq!(
            code(refused(NotTradable::Unknown)),
            (StatusCode::BAD_REQUEST, "unknown_symbol".into())
        );
        assert_eq!(
            code(refused(NotTradable::DataOnly)),
            (StatusCode::UNPROCESSABLE_ENTITY, "not_tradable".into())
        );
        let replaying = InstrumentKey::new(Exchange::Nse, "INFY");
        assert_eq!(code(OmsError::NotReplayed(replaying)).1, "not_tradable");
        let expired = NotTradable::Expired(chrono::NaiveDate::from_ymd_opt(2026, 12, 29).unwrap());
        assert_eq!(code(refused(expired)).1, "not_tradable");

        use rust_decimal_macros::dec;
        let (value, max) = (dec!(300000), dec!(200000));
        let (status, Json(body)) = oms_error(RiskError::OrderValue { value, max }.into());
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["code"], "risk_limit");
        assert_eq!(body["limit"], "max_order_value");
        assert_eq!(body["value"], "300000");
        assert_eq!(body["cap"], "200000");
        let part = RiskError::PartLot {
            qty: 66,
            lot_size: 65,
        };
        let (status, Json(body)) = oms_error(part.into());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_request");
        assert!(body.get("limit").is_none());
        let (status, Json(body)) = oms_error(RiskError::Invalid("x".into()).into());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_request");
        let (_, Json(body)) = oms_error(RiskError::NoPrice.into());
        assert_eq!(body["code"], "risk_limit");
        assert!(body.get("limit").is_none());

        let (status, Json(body)) = unauthorized();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "invalid_api_key");
    }

    #[test]
    fn search_rows_use_openalgo_names() {
        use rust_decimal_macros::dec;
        let ce = Instrument {
            key: InstrumentKey::new(Exchange::Nfo, "NIFTY29DEC2624000CE"),
            name: "NIFTY".into(),
            exchange_token: "71501".into(),
            isin: None,
            kind: InstrumentKind::Option,
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 12, 29),
            strike: Some(dec!(24000)),
            option_type: Some(OptionType::Call),
            lot_size: 65,
            tick_size: dec!(0.05),
            nuvama_token: Some("71501_NFO".into()),
            dhan_security_id: Some("71501".into()),
        };
        let row = search_row(&ce);
        assert_eq!(row["symbol"], "NIFTY29DEC2624000CE");
        assert_eq!(row["exchange"], "NFO");
        assert_eq!(row["instrumenttype"], "CE");
        assert_eq!(row["expiry"], "29-DEC-26");
        assert_eq!(row["strike"], "24000");
        assert_eq!(row["lotsize"], 65);
        assert_eq!(row["tick_size"], "0.05");
        assert_eq!(row["availability"], "both");
        assert!(row.get("dhan_security_id").is_none());
    }

    #[test]
    fn api_key_check() {
        let st = state("right-key");
        let mut headers = HeaderMap::new();
        assert!(!authorized(&st, &headers, None));
        assert!(authorized(&st, &headers, Some("right-key")));
        headers.insert("x-api-key", "wrong".parse().unwrap());
        assert!(!authorized(&st, &headers, None));
        headers.insert("x-api-key", "right-key".parse().unwrap());
        assert!(authorized(&st, &headers, None));
        headers.insert("x-api-key", "".parse().unwrap());
        assert!(!authorized(&st, &headers, None));
    }
}
