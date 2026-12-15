//! Twin's JSON-RPC server: the standard Stellar RPC methods, a friendbot,
//! and Twin's own twin_* methods.

mod cheats;
mod fee_stats;
mod history;
mod origins;

use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
pub use origins::Origins;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use stellar_twin_core::simulate::{simulate, SimulateParams};
use stellar_twin_core::state::StoredEntry;
use stellar_twin_core::xdr::{LedgerKey, ReadXdr, TransactionEnvelope, WriteXdr};
use stellar_twin_core::XDR_LIMITS as DEFAULT_XDR_RW_LIMITS;
use stellar_twin_core::{host_protocol, FriendbotOutcome, SendOutcome, Twin};

/// Stellar RPC's limit on keys in one getLedgerEntries call.
const MAX_LEDGER_ENTRY_KEYS: usize = 200;

#[derive(Clone)]
struct App {
    twin: Arc<Twin>,
}

pub fn router(twin: Arc<Twin>, origins: Origins) -> Router {
    Router::new()
        .route("/", post(rpc).get(index))
        .route("/trace", get(trace_page))
        .route("/friendbot", get(friendbot).post(friendbot))
        .route("/friendbot/", get(friendbot).post(friendbot))
        .with_state(App { twin })
        .layer(axum::middleware::from_fn_with_state(
            origins,
            origins::check,
        ))
}

pub async fn serve(twin: Arc<Twin>, addr: SocketAddr, origins: Origins) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(twin, origins))
        .with_graceful_shutdown(stopped())
        .await?;
    Ok(())
}

/// Returns on Ctrl-C, or when asked to stop, as `kill` and `docker stop` do.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn index(State(app): State<App>) -> Json<Value> {
    Json(json!({
        "twin": env!("CARGO_PKG_VERSION"),
        "about": "A writable copy of a Stellar network. POST JSON-RPC here.",
        "traces": "/trace",
        "info": app.twin.info().unwrap_or_default(),
    }))
}

/// The trace viewer: a page that reads this Twin's transactions over its own
/// JSON-RPC. The policy lets it talk to nothing else.
async fn trace_page() -> impl IntoResponse {
    let policy = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                  connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, policy),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("trace.html"),
    )
}

async fn rpc(State(app): State<App>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let host = host_of(&headers);
    let request: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return Json(error_reply(
                Value::Null,
                -32700,
                &format!("parse error: {e}"),
            ))
            .into_response()
        }
    };
    match request {
        Value::Array(batch) if batch.is_empty() => {
            Json(error_reply(Value::Null, -32600, "empty batch")).into_response()
        }
        Value::Array(batch) => {
            let mut replies = Vec::with_capacity(batch.len());
            for one in batch {
                if let Some(reply) = handle(&app, &host, one).await {
                    replies.push(reply);
                }
            }
            if replies.is_empty() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                Json(Value::Array(replies)).into_response()
            }
        }
        one => match handle(&app, &host, one).await {
            Some(reply) => Json(reply).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
    }
}

/// Answers one request. Returns `None` for a notification (no id).
async fn handle(app: &App, host: &str, request: Value) -> Option<Value> {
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
    let outcome = dispatch(app, host, method, params).await;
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

async fn dispatch(app: &App, host: &str, method: &str, params: Value) -> Result<Value, RpcError> {
    let twin = app.twin.clone();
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
        "getNetwork" => Ok(json!({
            "friendbotUrl": format!("http://{host}/friendbot"),
            "passphrase": twin.passphrase(),
            "protocolVersion": twin.ledger().protocol_version,
        })),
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

#[derive(Deserialize)]
struct FriendbotQuery {
    addr: Option<String>,
}

async fn friendbot(State(app): State<App>, Query(q): Query<FriendbotQuery>) -> Response {
    let Some(addr) = q.addr else {
        return problem(StatusCode::BAD_REQUEST, "missing ?addr= parameter");
    };
    let twin = app.twin.clone();
    let address = addr.clone();
    let outcome = tokio::task::spawn_blocking(move || twin.friendbot(&address)).await;
    match outcome {
        Ok(Ok(FriendbotOutcome::Funded(hash))) => {
            let chain = app.twin.chain();
            let Some(tx) = chain.tx(&hash) else {
                return problem(StatusCode::INTERNAL_SERVER_ERROR, "transaction not found");
            };
            // Field names as Horizon's, which testnet's friendbot answers with.
            let base64 = base64::engine::general_purpose::STANDARD;
            Json(json!({
                "successful": true,
                "hash": hex::encode(hash),
                "ledger": tx.ledger,
                "envelope_xdr": base64.encode(&tx.envelope),
                "result_xdr": base64.encode(&tx.result),
                "result_meta_xdr": base64.encode(&tx.meta),
            }))
            .into_response()
        }
        // The wording matches testnet's friendbot, which the Stellar CLI
        // treats as success.
        Ok(Ok(FriendbotOutcome::AlreadyFunded)) => problem(
            StatusCode::BAD_REQUEST,
            "account already funded to starting balance",
        ),
        Ok(Err(e)) => problem(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn problem(status: StatusCode, detail: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"status": status.as_u16(), "detail": detail}).to_string(),
    )
        .into_response()
}

async fn blocking<F>(f: F) -> Result<Value, RpcError>
where
    F: FnOnce() -> Result<Value, RpcError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| RpcError::internal(format!("worker failed: {e}")))?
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

fn host_of(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1:8000")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the page shows comes from contracts, so it must never be read as
    /// HTML, and the page must work without the internet.
    #[tokio::test]
    async fn the_trace_page_is_self_contained_and_sets_only_text() {
        let response = trace_page().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(policy.starts_with("default-src 'none'"), "{policy}");

        let page = include_str!("trace.html");
        for unsafe_or_remote in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "http://",
            "https://",
            " src=",
        ] {
            assert!(!page.contains(unsafe_or_remote), "{unsafe_or_remote}");
        }
    }
}
