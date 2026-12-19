//! Engine config. Secrets never live in the file: they come from
//! environment variables (or a secrets manager on the VPS).

use anyhow::{Context, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use td_broker::ExecutionBroker;
use td_broker_dhan::{Dhan, DhanConfig};
use td_broker_kite::{Kite, KiteConfig};
use td_core::{Exchange, InstrumentKey};
use td_oms::{PaperBroker, RiskLimits};

#[derive(Deserialize)]
pub struct Config {
    pub server: Server,
    pub broker: BrokerChoice,
    #[serde(default)]
    pub risk: RiskLimits,
    #[serde(default)]
    pub dhan: DhanSection,
}

#[derive(Deserialize)]
pub struct Server {
    pub bind: String,
}

#[derive(Deserialize)]
pub struct BrokerChoice {
    /// "paper", "dhan", "dhan_sandbox" or "kite"
    pub execution: String,
}

#[derive(Deserialize, Default)]
pub struct DhanSection {
    /// Temporary until the scrip-master loader lands: "NSE:INFY" = "1594"
    #[serde(default)]
    pub symbols: HashMap<String, String>,
}

pub fn load(path: &str) -> anyhow::Result<Config> {
    Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
}

pub fn secret(name: &str) -> anyhow::Result<String> {
    std::env::var(name).with_context(|| format!("environment variable {name} is not set"))
}

fn parse_key(s: &str) -> anyhow::Result<InstrumentKey> {
    let (ex, sym) = s
        .split_once(':')
        .context("symbol keys look like NSE:INFY")?;
    let exchange: Exchange = serde_json::from_value(serde_json::Value::String(ex.to_owned()))
        .with_context(|| format!("unknown exchange {ex}"))?;
    Ok(InstrumentKey::new(exchange, sym))
}

impl Config {
    pub fn build_broker(&self) -> anyhow::Result<Arc<dyn ExecutionBroker>> {
        Ok(match self.broker.execution.as_str() {
            "paper" => Arc::new(PaperBroker::default()),
            "dhan" | "dhan_sandbox" => {
                let mut map = HashMap::new();
                for (k, v) in &self.dhan.symbols {
                    map.insert(parse_key(k)?, v.clone());
                }
                Arc::new(Dhan::new(
                    DhanConfig {
                        client_id: secret("DHAN_CLIENT_ID")?,
                        access_token: secret("DHAN_ACCESS_TOKEN")?,
                        sandbox: self.broker.execution == "dhan_sandbox",
                    },
                    Arc::new(map),
                ))
            }
            "kite" => Arc::new(Kite::new(KiteConfig {
                api_key: secret("KITE_API_KEY")?,
                access_token: secret("KITE_ACCESS_TOKEN")?,
            })),
            other => bail!("unknown broker.execution {other:?}"),
        })
    }
}
