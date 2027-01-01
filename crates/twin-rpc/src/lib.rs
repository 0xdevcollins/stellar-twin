//! Twin's JSON-RPC server: the standard Stellar RPC methods, a friendbot,
//! and Twin's own twin_* methods.
//!
//! The methods are here, and `server.rs` serves them over HTTP. A web page
//! has no server: there `twin-wasm` calls [`answer`] directly.

mod cheats;
mod fee_stats;
mod history;
#[cfg(not(target_family = "wasm"))]
mod origins;
#[cfg(not(target_family = "wasm"))]
mod server;

use anyhow::Result;
#[cfg(not(target_family = "wasm"))]
pub use origins::Origins;
use serde::Deserialize;
use serde_json::{json, Value};
#[cfg(not(target_family = "wasm"))]
pub use server::{router, serve};
use std::sync::Arc;
use stellar_twin_core::simulate::{simulate, SimulateParams};
use stellar_twin_core::state::StoredEntry;
use stellar_twin_core::xdr::{LedgerKey, ReadXdr, TransactionEnvelope, WriteXdr};
use stellar_twin_core::XDR_LIMITS as DEFAULT_XDR_RW_LIMITS;
use stellar_twin_core::{host_protocol, SendOutcome, Twin};

/// Stellar RPC's limit on keys in one getLedgerEntries call.
const MAX_LEDGER_ENTRY_KEYS: usize = 200;

/// Answers the body of one JSON-RPC message, a request or a batch. Returns
/// `None` if there is nothing to answer. `host` is where clients reach this
/// Twin, or None if it has no address.
pub async fn answer(twin: &Arc<Twin>, host: Option<&str>, body: &[u8]) -> Option<Value> {
    let request: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return Some(error_reply(
                Value::Null,
                -32700,
                &format!("parse error: {e}"),
            ))
        }
    };
    match request {
        Value::Array(batch) if batch.is_empty() => {
            Some(error_reply(Value::Null, -32600, "empty batch"))
        }
        Value::Array(batch) => {
            let mut replies = Vec::with_capacity(batch.len());
            for one in batch {
                if let Some(reply) = handle(twin, host, one).await {
                    replies.push(reply);
                }
            }
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        one => handle(twin, host, one).await,
    }
}

/// Answers one request. Returns `None` for a notification (no id).
async fn handle(twin: &Arc<Twin>, host: Option<&str>, request: Value) -> Option<Value> {
    let Some(object) = request.as_object() else {
        return Some(error_reply(
            Value::Null,
            -32600,
            "a request must be an object",
        ));
    };
    let id = object.get("id").cloned();
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Some(error_reply(
            id.unwrap_or(Value::Null),
            -32600,
            "missing method",
        ));
    };
    let params = normalize_params(object.get("params"));
    let outcome = dispatch(twin, host, method, params).await;
    let id = id?;
    Some(match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(RpcError { code, message }) => error_reply(id, code, &message),
    })
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }
    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }
}

async fn dispatch(
    twin: &Arc<Twin>,
    host: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let twin = twin.clone();
    match method {
        "getHealth" => {
            let latest = twin.ledger();
            let fork = twin.fork_ledger();
            Ok(json!({
                "status": "healthy",
                "latestLedger": latest.sequence,
                "latestLedgerCloseTime": latest.close_time.to_string(),
                "oldestLedger": fork.sequence,
                "oldestLedgerCloseTime": fork.close_time.to_string(),
                "ledgerRetentionWindow": latest.sequence - fork.sequence + 1,
            }))
        }
        "getVersionInfo" => Ok(json!({
            "version": format!("twin-{}", env!("CARGO_PKG_VERSION")),
            "commitHash": option_env!("TWIN_COMMIT").unwrap_or(""),
            "buildTimestamp": "",
            "captiveCoreVersion": format!(
                "none: Twin runs soroban-env-host in process (protocol {})",
                host_protocol()
            ),
            "protocolVersion": twin.ledger().protocol_version,
        })),
        "getNetwork" => {
            let mut network = json!({
                "passphrase": twin.passphrase(),
                "protocolVersion": twin.ledger().protocol_version,
            });
            if let Some(host) = host {
                network["friendbotUrl"] = json!(format!("http://{host}/friendbot"));
            }
            Ok(network)
        }
        "getLatestLedger" => {
            let l = twin.ledger();
            Ok(json!({
                "id": l.hash,
                "protocolVersion": l.protocol_version,
                "sequence": l.sequence,
                "closeTime": l.close_time.to_string(),
                "headerXdr": l.header_xdr,
                "metadataXdr": l.metadata_xdr.as_str(),
            }))
        }
        "getLedgerEntries" => {
            let params: LedgerEntriesParams = parse(params)?;
            blocking(move || ledger_entries(&twin, params)).await
        }
        "simulateTransaction" => {
            let params: SimulateParams = parse(params)?;
            blocking(move || Ok(simulate(&twin, &params))).await
        }
        "getTransaction" => {
            let params = parse(params)?;
            blocking(move || history::get_transaction(&twin, params)).await
        }
        "getTransactions" => {
            let params = parse(params)?;
            blocking(move || history::get_transactions(&twin, params)).await
        }
        "getLedgers" => {
            let params = parse(params)?;
            blocking(move || history::get_ledgers(&twin, params)).await
        }
        "getEvents" => {
            let params = parse(params)?;
            blocking(move || history::get_events(&twin, params)).await
        }
        "sendTransaction" => {
            let params: SendParams = parse(params)?;
            blocking(move || send_transaction(&twin, params)).await
        }
        "getFeeStats" => blocking(move || fee_stats::get_fee_stats(&twin)).await,
        "twin_info" => {
            blocking(move || {
                twin.info()
                    .map_err(|e| RpcError::internal(format!("{e:#}")))
            })
            .await
        }
        m if m.starts_with("twin_") => {
            let method = m.to_string();
            blocking(move || {
                cheats::dispatch(&twin, &method, params).unwrap_or_else(|| {
                    Err(RpcError {
                        code: -32601,
                        message: format!("method not found: {method}"),
                    })
                })
            })
            .await
        }
        m => Err(RpcError {
            code: -32601,
            message: format!("method not found: {m}"),
        }),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendParams {
    transaction: String,
    #[serde(default)]
    xdr_format: Option<String>,
}

/// The error code for a transaction Twin refuses for a reason of its own,
/// such as a classic operation or a mainnet key.
const REFUSED: i64 = -32001;

fn send_transaction(twin: &Twin, params: SendParams) -> Result<Value, RpcError> {
    history::base64_only(&params.xdr_format)?;
    let envelope = TransactionEnvelope::from_xdr_base64(&params.transaction, DEFAULT_XDR_RW_LIMITS)
        .map_err(|_| RpcError::invalid_params("invalid_xdr"))?;
    let outcome = twin
        .send_transaction(envelope)
        .map_err(|e| RpcError::internal(format!("{e:#}")))?;
    let encode = |v: &dyn WriteXdrBase64| v.b64().map_err(|e| RpcError::internal(e.to_string()));
    match outcome {
        SendOutcome::Pending { hash, latest } => Ok(json!({
            "status": "PENDING",
            "hash": hex::encode(hash),
            "latestLedger": latest.sequence,
            "latestLedgerCloseTime": latest.close_time.to_string(),
        })),
        SendOutcome::Rejected {
            hash,
            result,
            diagnostics,
            latest,
        } => {
            let events = diagnostics
                .iter()
                .map(|e| encode(e))
                .collect::<Result<Vec<_>, _>>()?;
            let mut reply = json!({
                "status": "ERROR",
                "hash": hex::encode(hash),
                "errorResultXdr": encode(&result)?,
                "latestLedger": latest.sequence,
                "latestLedgerCloseTime": latest.close_time.to_string(),
            });
            if !events.is_empty() {
                reply["diagnosticEventsXdr"] = json!(events);
            }
            Ok(reply)
        }
        SendOutcome::Refused(message) => Err(RpcError {
            code: REFUSED,
            message,
        }),
    }
}

/// Base64 XDR for any XDR value, behind a trait object.
trait WriteXdrBase64 {
    fn b64(&self) -> Result<String, stellar_twin_core::xdr::Error>;
}

impl<T: WriteXdr> WriteXdrBase64 for T {
    fn b64(&self) -> Result<String, stellar_twin_core::xdr::Error> {
        self.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerEntriesParams {
    keys: Vec<String>,
    #[serde(default)]
    xdr_format: Option<String>,
}

fn ledger_entries(twin: &Twin, params: LedgerEntriesParams) -> Result<Value, RpcError> {
    match params.xdr_format.as_deref() {
        None | Some("") | Some("base64") => {}
        Some(f) => {
            return Err(RpcError::invalid_params(format!(
                "Twin does not support xdrFormat {f:?} yet; ask for base64"
            )))
        }
    }
    if params.keys.len() > MAX_LEDGER_ENTRY_KEYS {
        return Err(RpcError::invalid_params(format!(
            "key count ({}) exceeds maximum supported ({MAX_LEDGER_ENTRY_KEYS})",
            params.keys.len()
        )));
    }
    let mut keys = Vec::with_capacity(params.keys.len());
    for (i, k) in params.keys.iter().enumerate() {
        let key = LedgerKey::from_xdr_base64(k, DEFAULT_XDR_RW_LIMITS).map_err(|_| {
            RpcError::invalid_params(format!("cannot unmarshal key value {k} at index {i}"))
        })?;
        if matches!(key, LedgerKey::Ttl(_)) {
            return Err(RpcError::invalid_params(format!(
                "ledger key type TTL is not supported (index {i})"
            )));
        }
        keys.push(key);
    }
    let found = twin
        .ledger_entries(&keys)
        .map_err(|e| RpcError::internal(format!("{e:#}")))?;
    let mut entries = Vec::new();
    for (key, entry) in keys.iter().zip(found) {
        if let Some(e) = entry {
            entries.push(entry_json(key, &e).map_err(|e| RpcError::internal(e.to_string()))?);
        }
    }
    Ok(json!({"entries": entries, "latestLedger": twin.ledger().sequence}))
}

/// One entry as Stellar RPC returns it, plus `twinMark`, which says how far
/// Twin can vouch for the value at the fork ledger.
fn entry_json(key: &LedgerKey, e: &StoredEntry) -> Result<Value> {
    let mut v = json!({
        "key": key.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
        "xdr": e.entry.data.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
        "lastModifiedLedgerSeq": e.entry.last_modified_ledger_seq,
        "extXdr": e.entry.ext.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
        "twinMark": e.mark,
    });
    if let Some(live_until) = e.live_until {
        v["liveUntilLedgerSeq"] = json!(live_until);
    }
    Ok(v)
}

/// Runs a call that may take long on a thread of its own, so that it holds up
/// no other.
#[cfg(not(target_family = "wasm"))]
async fn blocking<F>(f: F) -> Result<Value, RpcError>
where
    F: FnOnce() -> Result<Value, RpcError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| RpcError::internal(format!("worker failed: {e}")))?
}

/// A web page has one thread, so the call runs on it.
#[cfg(target_family = "wasm")]
async fn blocking<F>(f: F) -> Result<Value, RpcError>
where
    F: FnOnce() -> Result<Value, RpcError>,
{
    f()
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|e| RpcError::invalid_params(format!("invalid parameters: {e}")))
}

/// Accepts params by name, a one-element array holding them, or none.
fn normalize_params(params: Option<&Value>) -> Value {
    match params {
        None | Some(Value::Null) => json!({}),
        Some(Value::Array(a)) if a.is_empty() => json!({}),
        Some(Value::Array(a)) if a.len() == 1 && a[0].is_object() => a[0].clone(),
        Some(v) => v.clone(),
    }
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_twin_core::state::SEQUENCE_OFFSET;
    use stellar_twin_core::TwinConfig;

    async fn ask(twin: &Arc<Twin>, host: Option<&str>, body: Value) -> Option<Value> {
        answer(twin, host, body.to_string().as_bytes()).await
    }

    #[tokio::test]
    async fn answers_messages_as_json_rpc_says() {
        let recording = include_bytes!("../../../demo/mainnet.json.gz");
        let config = TwinConfig {
            upstream_url: String::new(),
            strict: false,
            allow_real_keys: false,
            sequence_offset: SEQUENCE_OFFSET,
            follow: false,
            cache: None,
            state: None,
            horizon: None,
            offline: true,
        };
        let twin = Arc::new(Twin::from_cache(config, recording).unwrap());

        let network = json!({"jsonrpc": "2.0", "id": "a", "method": "getNetwork"});
        let reply = ask(&twin, Some("localhost:1"), network.clone())
            .await
            .unwrap();
        assert_eq!(reply["id"], "a");
        assert_eq!(
            reply["result"]["friendbotUrl"],
            "http://localhost:1/friendbot"
        );
        // A Twin in a web page has no address.
        let reply = ask(&twin, None, network.clone()).await.unwrap();
        assert_eq!(reply["result"]["passphrase"], twin.passphrase());
        assert!(reply["result"].get("friendbotUrl").is_none());

        // A request without an id gets no reply.
        let notification = json!({"jsonrpc": "2.0", "method": "getHealth"});
        assert!(ask(&twin, None, notification.clone()).await.is_none());
        let unknown = json!({"id": 2, "method": "twin_nothing"});
        let batch = json!([network, notification, unknown]);
        let replies = ask(&twin, None, batch).await.unwrap();
        assert_eq!(replies.as_array().unwrap().len(), 2);
        assert_eq!(replies[1]["error"]["code"], -32601);

        assert_eq!(
            ask(&twin, None, json!([])).await.unwrap()["error"]["code"],
            -32600
        );
        let not_json = answer(&twin, None, b"{").await.unwrap();
        assert_eq!(not_json["error"]["code"], -32700);
    }
}
