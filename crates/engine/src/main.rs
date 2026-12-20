//! prism-engine: runs on your laptop next to the desktop app, holds the
//! broker sessions and exposes a small OpenAlgo-style REST API
//! (`/api/v1/...`) on 127.0.0.1.
//!
//! Orders go to the broker in the picker's order slot (paper by default).
//! Risk limits come from the `risk` settings row in SQLite; the API key and
//! broker credentials come from the OS keychain.

mod secrets_cmd;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use prism_broker::{BrokerPlugin, Registry};
use prism_broker_dhan::{DhanConfig, DhanPlugin};
use prism_core::*;
use prism_oms::{Oms, OmsError, PaperBroker, PaperPlugin, Picker, PickerSettings, RiskLimits};
use prism_secrets::{ExposeSecret, KeychainStore, SecretName, SecretStore, SecretString, names};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

struct AppState {
    oms: Oms,
    /// Read and changed through the settings API (P-19).
    #[allow(dead_code)]
    picker: std::sync::Mutex<Picker>,
    api_key: SecretString,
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
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Store, list or delete secrets in the OS keychain.
    Secrets {
        #[command(subcommand)]
        action: secrets_cmd::SecretsCmd,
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

    // Dhan has no security ids until the symbol master (P-06): it can be
    // picked, but its orders are rejected as unknown instruments until then.
    let dhan = DhanPlugin::new(
        dhan_config(secrets.as_ref())?,
        Arc::new(std::collections::HashMap::new()),
    );
    tracing::info!(session = ?dhan.session_status(), "dhan sandbox");
    let registry = Registry::new(vec![
        Arc::new(PaperPlugin::new(Arc::new(PaperBroker::default()))),
        Arc::new(dhan),
    ]);
    let paper = registry
        .get(prism_oms::PAPER_ID)
        .and_then(|p| p.execution())
        .expect("paper always has an execution broker");
    let oms = Oms::new(paper, limits);
    let saved: PickerSettings = store.load_settings()?;
    // A broker that is only logged out falls back for this run; the saved
    // row keeps your choice until you change it.
    let picker_store = store.clone();
    let picker = Picker::restore(registry, saved, &oms)
        .with_saver(move |s| picker_store.save_settings(s).map_err(|e| e.to_string()));
    tracing::info!(
        order_broker = %picker.settings().order_broker,
        data_broker = ?picker.settings().data_broker,
        "broker picker ready"
    );

    let state = Arc::new(AppState {
        oms,
        picker: std::sync::Mutex::new(picker),
        api_key,
    });

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/v1/placeorder", post(place_order))
        .route("/api/v1/orderbook", get(order_book))
        .route("/api/v1/positionbook", get(position_book))
        .route("/api/v1/killswitch", post(kill_switch))
        .with_state(state);

    tracing::info!("listening on {bind}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    Ok(())
}

fn authorized(state: &AppState, headers: &HeaderMap, body_key: Option<&str>) -> bool {
    let header_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    header_key
        .or(body_key)
        .is_some_and(|k| prism_secrets::keys_match(k, &state.api_key))
}

fn error(code: StatusCode, msg: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    (
        code,
        Json(json!({ "status": "error", "message": msg.to_string() })),
    )
}

/// Request body in OpenAlgo's `/api/v1/placeorder` shape, so existing
/// webhook templates work unchanged.
#[derive(Deserialize)]
struct PlaceOrderBody {
    apikey: Option<String>,
    #[serde(default)]
    strategy: Option<String>,
    symbol: String,
    exchange: Exchange,
    action: Side,
    pricetype: OrderType,
    product: Product,
    #[serde(with = "rust_decimal::serde::str")]
    quantity: rust_decimal::Decimal,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    price: Option<rust_decimal::Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    trigger_price: Option<rust_decimal::Decimal>,
    /// Prism's addition to the OpenAlgo body: send the same id again and you
    /// get the same order back instead of a second one.
    #[serde(default)]
    client_order_id: Option<ClientOrderId>,
}

async fn place_order(
    State(st): State<Shared>,
    headers: HeaderMap,
    Json(b): Json<PlaceOrderBody>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, b.apikey.as_deref()) {
        return error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let Ok(quantity) = u32::try_from(b.quantity.trunc().mantissa()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "quantity must be a positive whole number",
        );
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
        tag: b.strategy,
    };
    match st.oms.submit(&req, b.client_order_id, None).await {
        Ok(order) => (
            StatusCode::OK,
            Json(json!({ "status": "success", "orderid": order.client_order_id })),
        ),
        Err(OmsError::Halted) => error(StatusCode::SERVICE_UNAVAILABLE, OmsError::Halted),
        Err(e @ OmsError::Risk(_)) => error(StatusCode::UNPROCESSABLE_ENTITY, e),
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

async fn order_book(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    (
        StatusCode::OK,
        Json(json!({ "status": "success", "data": st.oms.orders() })),
    )
}

async fn position_book(State(st): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let book = st.oms.positions().await;
    (
        StatusCode::OK,
        Json(json!({
            "status": "success",
            "data": book.positions,
            "unavailable": book.unavailable,
        })),
    )
}

#[derive(Deserialize)]
struct KillBody {
    halt: bool,
}

async fn kill_switch(
    State(st): State<Shared>,
    headers: HeaderMap,
    Json(b): Json<KillBody>,
) -> impl IntoResponse {
    if !authorized(&st, &headers, None) {
        return error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    if b.halt {
        st.oms.halt()
    } else {
        st.oms.resume()
    }
    (
        StatusCode::OK,
        Json(json!({ "status": "success", "halted": st.oms.is_halted() })),
    )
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

    fn state(key: &str) -> AppState {
        let paper = Arc::new(PaperBroker::default());
        let oms = Oms::new(paper.clone(), RiskLimits::default());
        let registry = Registry::new(vec![Arc::new(PaperPlugin::new(paper))]);
        let picker =
            std::sync::Mutex::new(Picker::restore(registry, PickerSettings::default(), &oms));
        AppState {
            oms,
            picker,
            api_key: SecretString::from(key),
        }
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
