//! A small, blocking client for the upstream Stellar RPC that Twin forks from.
//!
//! Twin only asks upstream for what it cannot answer itself: the network it
//! forks, the fork ledger's header, ledger entries it has not seen yet,
//! history from before the fork, and the ledgers that close after it
//! (crate::follow).

use anyhow::{anyhow, bail, Context, Result};
#[cfg(not(target_family = "wasm"))]
use reqwest::blocking::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_family = "wasm"))]
use std::time::Duration;

/// Stellar RPC accepts at most this many keys in one getLedgerEntries call.
pub const MAX_KEYS_PER_CALL: usize = 200;

#[cfg(not(target_family = "wasm"))]
const ATTEMPTS: u32 = 4;

/// A web page has no blocking HTTP client, so a Twin in one is offline: there
/// can be no value of this type.
#[cfg(target_family = "wasm")]
enum Client {}

pub struct Upstream {
    url: String,
    /// None for a Twin that is offline: every call is then an error.
    client: Option<Client>,
    next_id: AtomicU64,
    calls: AtomicU64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInfo {
    pub passphrase: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerRecord {
    pub hash: String,
    pub sequence: u32,
    /// LedgerHeaderHistoryEntry, base64.
    pub header_xdr: String,
    /// LedgerCloseMeta, base64.
    pub metadata_xdr: String,
}

/// The ledgers upstream can serve.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub latest_ledger: u32,
    pub oldest_ledger: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct LedgersPage {
    ledgers: Vec<LedgerRecord>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEntry {
    pub key: String,
    /// LedgerEntryData, base64.
    pub xdr: String,
    pub last_modified_ledger_seq: u32,
    #[serde(default)]
    pub live_until_ledger_seq: Option<u32>,
    /// LedgerEntryExt, base64.
    #[serde(default)]
    pub ext_xdr: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEntries {
    #[serde(default)]
    pub entries: Option<Vec<RawEntry>>,
    /// The ledger the entries were read at.
    pub latest_ledger: u32,
}

impl Upstream {
    #[cfg(target_family = "wasm")]
    pub fn new(_url: &str) -> Result<Self> {
        bail!("a Twin in a web page can only be offline")
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn new(url: &str) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("stellar-twin/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            url: url.trim_end_matches('/').to_string(),
            client: Some(client),
            next_id: AtomicU64::new(1),
            calls: AtomicU64::new(0),
        })
    }

    /// For a Twin that must not use the network.
    pub fn offline() -> Self {
        Self {
            url: String::new(),
            client: None,
            next_id: AtomicU64::new(1),
            calls: AtomicU64::new(0),
        }
    }

    pub fn is_offline(&self) -> bool {
        self.client.is_none()
    }

    /// Empty when offline.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// How many calls Twin has made upstream.
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        match self.forward(method, params)? {
            Ok(result) => serde_json::from_value(result)
                .with_context(|| format!("{method} to {} returned an unexpected result", self.url)),
            Err(error) => bail!("{method} to {} failed: {error}", self.url),
        }
    }

    /// Sends one call and returns upstream's `result`, or its JSON-RPC
    /// `error` object unchanged, so Twin can pass history it does not hold
    /// straight through to the client.
    pub fn forward(&self, method: &str, params: Value) -> Result<Result<Value, Value>> {
        let Some(client) = &self.client else {
            bail!("Twin is offline, so it cannot ask the network for {method}");
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.post(client, method, &body)
    }

    #[cfg(target_family = "wasm")]
    fn post(&self, client: &Client, _: &str, _: &Value) -> Result<Result<Value, Value>> {
        match *client {}
    }

    /// Posts a call, trying again if upstream is busy.
    #[cfg(not(target_family = "wasm"))]
    fn post(&self, client: &Client, method: &str, body: &Value) -> Result<Result<Value, Value>> {
        let mut last_error = anyhow!("no attempt made");
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250 * 2u64.pow(attempt)));
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            let response = match client.post(&self.url).json(body).send() {
                Ok(r) => r,
                Err(e) => {
                    last_error = anyhow!(e).context(format!("{method} to {}", self.url));
                    continue;
                }
            };
            let status = response.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_error = anyhow!("{method} to {} returned HTTP {status}", self.url);
                continue;
            }
            let reply: Value = response.json().with_context(|| {
                format!("{method} to {} returned a body that is not JSON", self.url)
            })?;
            if let Some(error) = reply.get("error") {
                return Ok(Err(error.clone()));
            }
            let result = reply
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow!("{method} to {} returned no result", self.url))?;
            return Ok(Ok(result));
        }
        Err(last_error)
    }

    pub fn network(&self) -> Result<NetworkInfo> {
        self.call("getNetwork", json!({}))
    }

    pub fn health(&self) -> Result<Health> {
        self.call("getHealth", json!({}))
    }

    /// Up to `limit` closed ledgers from `start` on, with their meta.
    pub fn ledgers(&self, start: u32, limit: u32) -> Result<Vec<LedgerRecord>> {
        let page: LedgersPage = self.call(
            "getLedgers",
            json!({"startLedger": start, "pagination": {"limit": limit}}),
        )?;
        Ok(page.ledgers)
    }

    /// One closed ledger, with its header and meta.
    pub fn ledger(&self, sequence: u32) -> Result<LedgerRecord> {
        self.ledgers(sequence, 1)?
            .into_iter()
            .find(|l| l.sequence == sequence)
            .ok_or_else(|| anyhow!("upstream has no record of ledger {sequence}"))
    }

    /// One getLedgerEntries call. `keys` must hold at most [`MAX_KEYS_PER_CALL`].
    pub fn ledger_entries(&self, keys: &[String]) -> Result<RawEntries> {
        if keys.len() > MAX_KEYS_PER_CALL {
            bail!(
                "{} keys in one call; the limit is {MAX_KEYS_PER_CALL}",
                keys.len()
            );
        }
        self.call("getLedgerEntries", json!({"keys": keys}))
    }
}
