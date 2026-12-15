//! History methods: getTransaction, getTransactions, getLedgers and
//! getEvents.
//!
//! Ledgers after the fork are Twin's own and come from its chain. Ledgers up
//! to and including the fork ledger are mainnet's, so those requests pass
//! through to upstream, with anything upstream returns from after the fork
//! dropped: that history happened on mainnet, not on this Twin.

use crate::RpcError;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use stellar_twin_core::chain::{ClosedLedger, TxRecord};
use stellar_twin_core::events::{self, Cursor, Matcher};
use stellar_twin_core::xdr::{
    Hash, LedgerHeaderHistoryEntry, LedgerHeaderHistoryEntryExt, WriteXdr,
};
use stellar_twin_core::{Twin, XDR_LIMITS};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn base64_only(format: &Option<String>) -> Result<(), RpcError> {
    match format.as_deref() {
        None | Some("") | Some("base64") => Ok(()),
        Some("json") => Err(RpcError::invalid_params(
            "Twin does not support xdrFormat \"json\" yet; ask for base64",
        )),
        Some(f) => Err(RpcError::invalid_params(format!(
            "expected xdrFormat to be 'base64' or 'json', got {f:?}"
        ))),
    }
}

fn upstream_error(e: impl std::fmt::Display) -> RpcError {
    RpcError::internal(format!("reading mainnet history: {e}"))
}

/// Forwards a call upstream, passing its JSON-RPC error through unchanged.
fn forward(twin: &Twin, method: &str, params: Value) -> Result<Value, RpcError> {
    match twin
        .upstream()
        .forward(method, params)
        .map_err(upstream_error)?
    {
        Ok(v) => Ok(v),
        Err(e) => Err(RpcError {
            code: e["code"].as_i64().unwrap_or(-32603),
            message: e["message"]
                .as_str()
                .unwrap_or("upstream error")
                .to_string(),
        }),
    }
}

/// The fields getTransaction and getTransactions share for one transaction.
fn tx_details(tx: &TxRecord) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "status".into(),
        json!(if tx.successful { "SUCCESS" } else { "FAILED" }),
    );
    m.insert("txHash".into(), json!(hex::encode(tx.hash)));
    m.insert("applicationOrder".into(), json!(tx.application_order));
    m.insert("feeBump".into(), json!(tx.fee_bump));
    m.insert("envelopeXdr".into(), json!(b64(&tx.envelope)));
    m.insert("resultXdr".into(), json!(b64(&tx.result)));
    m.insert("resultMetaXdr".into(), json!(b64(&tx.meta)));
    if !tx.diagnostic_events.is_empty() {
        m.insert(
            "diagnosticEventsXdr".into(),
            json!(tx
                .diagnostic_events
                .iter()
                .map(|e| b64(e))
                .collect::<Vec<_>>()),
        );
    }
    let mut events = Map::new();
    if !tx.transaction_events.is_empty() {
        events.insert(
            "transactionEventsXdr".into(),
            json!(tx
                .transaction_events
                .iter()
                .map(|e| b64(e))
                .collect::<Vec<_>>()),
        );
    }
    if !tx.contract_events.is_empty() {
        events.insert(
            "contractEventsXdr".into(),
            json!(tx
                .contract_events
                .iter()
                .map(|op| op.iter().map(|e| b64(e)).collect::<Vec<_>>())
                .collect::<Vec<_>>()),
        );
    }
    m.insert("events".into(), Value::Object(events));
    m.insert("ledger".into(), json!(tx.ledger));
    m
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTransactionParams {
    hash: String,
    #[serde(default)]
    xdr_format: Option<String>,
}

pub fn get_transaction(twin: &Twin, params: GetTransactionParams) -> Result<Value, RpcError> {
    base64_only(&params.xdr_format)?;
    if params.hash.len() != 64 {
        return Err(RpcError::invalid_params(format!(
            "unexpected hash length ({})",
            params.hash.len()
        )));
    }
    let mut hash = [0u8; 32];
    hex::decode_to_slice(&params.hash, &mut hash)
        .map_err(|e| RpcError::invalid_params(format!("incorrect hash: {e}")))?;
    let latest = twin.ledger();
    let fork = twin.fork_ledger().clone();
    let mut head = json!({
        "latestLedger": latest.sequence,
        "latestLedgerCloseTime": latest.close_time.to_string(),
        "oldestLedger": fork.sequence,
        "oldestLedgerCloseTime": fork.close_time.to_string(),
    });
    if let Some(tx) = twin.chain().tx(&hash) {
        let m = head.as_object_mut().unwrap();
        m.extend(tx_details(tx));
        m.insert("createdAt".into(), json!(tx.close_time.to_string()));
        return Ok(head);
    }
    // Not Twin's: it may be a mainnet transaction from before the fork.
    let reply = forward(
        twin,
        "getTransaction",
        json!({"hash": params.hash.to_lowercase()}),
    )?;
    let before_fork = reply["status"] != "NOT_FOUND"
        && reply["ledger"]
            .as_u64()
            .is_some_and(|l| l <= u64::from(fork.sequence));
    if before_fork {
        let mut reply = reply;
        reply["latestLedger"] = json!(latest.sequence);
        reply["latestLedgerCloseTime"] = json!(latest.close_time.to_string());
        return Ok(reply);
    }
    let m = head.as_object_mut().unwrap();
    if let (Some(o), Some(t)) = (
        reply.get("oldestLedger"),
        reply.get("oldestLedgerCloseTime"),
    ) {
        m.insert("oldestLedger".into(), o.clone());
        m.insert("oldestLedgerCloseTime".into(), t.clone());
    }
    m.insert("status".into(), json!("NOT_FOUND"));
    m.insert("txHash".into(), json!(params.hash));
    m.insert("applicationOrder".into(), json!(0));
    m.insert("feeBump".into(), json!(false));
    m.insert("events".into(), json!({}));
    m.insert("ledger".into(), json!(0));
    m.insert("createdAt".into(), json!("0"));
    Ok(head)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LedgerPagination {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PagedParams {
    #[serde(default)]
    start_ledger: u32,
    #[serde(default)]
    pagination: Option<LedgerPagination>,
    #[serde(default)]
    xdr_format: Option<String>,
}

/// Checks startLedger, cursor and limit the way Stellar RPC does, with the
/// range Twin can answer: mainnet's history up to the fork, then its own.
fn validate_paging(twin: &Twin, p: &PagedParams) -> Result<usize, RpcError> {
    base64_only(&p.xdr_format)?;
    let latest = twin.ledger().sequence;
    let bad_page = || {
        RpcError::invalid_params(format!(
            "start ledger ({}) must be between the oldest ledger: {} and the latest ledger: {latest} for this rpc instance",
            p.start_ledger,
            twin.fork_ledger().sequence,
        ))
    };
    let mut limit = DEFAULT_LIMIT;
    match &p.pagination {
        Some(page) => {
            match page.cursor.as_deref().filter(|c| !c.is_empty()) {
                Some(c) if p.start_ledger != 0 => {
                    return Err(RpcError::invalid_params(format!(
                        "startLedger ({}) and cursor ({c}) cannot both be set",
                        p.start_ledger
                    )))
                }
                Some(_) => {}
                None if p.start_ledger == 0 || p.start_ledger > latest => return Err(bad_page()),
                None => {}
            }
            if let Some(l) = page.limit {
                if l > MAX_LIMIT {
                    return Err(RpcError::invalid_params(format!(
                        "limit must not exceed {MAX_LIMIT}"
                    )));
                }
                if l > 0 {
                    limit = l;
                }
            }
        }
        None if p.start_ledger == 0 || p.start_ledger > latest => return Err(bad_page()),
        None => {}
    }
    Ok(limit)
}

fn ledger_json(l: &ClosedLedger) -> Result<Value, RpcError> {
    let entry = LedgerHeaderHistoryEntry {
        hash: Hash(l.hash),
        header: l.header.clone(),
        ext: LedgerHeaderHistoryEntryExt::V0,
    };
    Ok(json!({
        "hash": hex::encode(l.hash),
        "sequence": l.sequence,
        "ledgerCloseTime": l.close_time.to_string(),
        "headerXdr": entry
            .to_xdr_base64(XDR_LIMITS)
            .map_err(|e| RpcError::internal(e.to_string()))?,
        "metadataXdr": l.close_meta.as_str(),
    }))
}

pub fn get_ledgers(twin: &Twin, p: PagedParams) -> Result<Value, RpcError> {
    let limit = validate_paging(twin, &p)?;
    let fork = twin.fork_ledger().clone();
    let latest = twin.ledger();
    let start = match p.pagination.as_ref().and_then(|x| x.cursor.as_deref()) {
        Some(c) if !c.is_empty() => {
            c.parse::<u32>()
                .map_err(|e| RpcError::invalid_params(format!("invalid cursor: {e}")))?
                + 1
        }
        _ => p.start_ledger,
    };
    let mut ledgers = Vec::new();
    let (mut oldest, mut oldest_time) = (json!(fork.sequence), json!(fork.close_time));
    if start <= fork.sequence {
        let wanted = limit.min((fork.sequence - start + 1) as usize);
        let reply = forward(
            twin,
            "getLedgers",
            json!({"startLedger": start, "pagination": {"limit": wanted}}),
        )?;
        for l in reply["ledgers"].as_array().into_iter().flatten() {
            if l["sequence"]
                .as_u64()
                .is_some_and(|s| s <= u64::from(fork.sequence))
            {
                ledgers.push(l.clone());
            }
        }
        oldest = reply["oldestLedger"].clone();
        oldest_time = reply["oldestLedgerCloseTime"].clone();
    }
    let from = start.max(fork.sequence + 1);
    if ledgers.len() < limit
        && (start > fork.sequence
            || ledgers
                .last()
                .is_some_and(|l| l["sequence"] == fork.sequence))
    {
        let chain = twin.chain();
        for l in chain.ledgers().iter().filter(|l| l.sequence >= from) {
            if ledgers.len() >= limit {
                break;
            }
            ledgers.push(ledger_json(l)?);
        }
    }
    let cursor = ledgers
        .last()
        .and_then(|l| l["sequence"].as_u64())
        .map(|s| s.to_string())
        .unwrap_or_default();
    Ok(json!({
        "ledgers": ledgers,
        "latestLedger": latest.sequence,
        "latestLedgerCloseTime": latest.close_time,
        "oldestLedger": oldest,
        "oldestLedgerCloseTime": oldest_time,
        "cursor": cursor,
    }))
}

pub fn get_transactions(twin: &Twin, p: PagedParams) -> Result<Value, RpcError> {
    let limit = validate_paging(twin, &p)?;
    let fork = twin.fork_ledger().clone();
    let latest = twin.ledger();
    let request_cursor = match p.pagination.as_ref().and_then(|x| x.cursor.as_deref()) {
        Some(c) if !c.is_empty() => Some(
            c.parse::<i64>()
                .map_err(|e| RpcError::invalid_params(e.to_string()))?,
        ),
        _ => None,
    };
    // Where the page starts: the transaction after the cursor, or the first
    // transaction of startLedger.
    let (start_ledger, start_order) = match request_cursor {
        Some(c) => ((c >> 32) as u32, (((c >> 12) & 0xFFFFF) as u32) + 1),
        None => (p.start_ledger, 1),
    };
    let mut txs: Vec<Value> = Vec::new();
    let mut cursor: Option<i64> = None;
    let (mut oldest, mut oldest_time) = (json!(fork.sequence), json!(fork.close_time));
    let mut continue_into_twin = start_ledger > fork.sequence;
    if start_ledger <= fork.sequence {
        let mut params = json!({"pagination": {"limit": limit}});
        match &request_cursor {
            Some(c) => params["pagination"]["cursor"] = json!(c.to_string()),
            None => params["startLedger"] = json!(start_ledger),
        }
        let reply = forward(twin, "getTransactions", params)?;
        let mut clipped = false;
        for t in reply["transactions"].as_array().into_iter().flatten() {
            if t["ledger"]
                .as_u64()
                .is_some_and(|l| l <= u64::from(fork.sequence))
            {
                txs.push(t.clone());
            } else {
                clipped = true;
            }
        }
        let reply_cursor: Option<i64> = reply["cursor"].as_str().and_then(|c| c.parse().ok());
        cursor = reply_cursor;
        oldest = reply["oldestLedger"].clone();
        oldest_time = reply["oldestLedgerCloseTimestamp"].clone();
        let reached_fork = reply_cursor.is_some_and(|c| (c >> 32) as u32 >= fork.sequence);
        continue_into_twin = clipped || (txs.len() < limit && reached_fork);
        if clipped {
            cursor = txs.last().map(toid_of);
        }
    }
    if continue_into_twin {
        let chain = twin.chain();
        let from_ledger = start_ledger.max(fork.sequence + 1);
        'ledgers: for l in chain.ledgers().iter().filter(|l| l.sequence >= from_ledger) {
            cursor = Some(events::toid(l.sequence, 0, 1));
            for hash in &l.txs {
                let Some(tx) = chain.tx(hash) else { continue };
                if l.sequence == start_ledger && tx.application_order < start_order {
                    continue;
                }
                if txs.len() >= limit {
                    break 'ledgers;
                }
                let mut m = tx_details(tx);
                m.insert("createdAt".into(), json!(tx.close_time));
                txs.push(Value::Object(m));
                cursor = Some(events::toid(l.sequence, tx.application_order, 1));
            }
        }
    }
    let mut cursor = cursor.unwrap_or_else(|| events::toid(start_ledger, 0, 1));
    if let Some(c) = request_cursor {
        cursor = cursor.max(c);
    }
    Ok(json!({
        "transactions": txs,
        "latestLedger": latest.sequence,
        "latestLedgerCloseTimestamp": latest.close_time,
        "oldestLedger": oldest,
        "oldestLedgerCloseTimestamp": oldest_time,
        "cursor": cursor.to_string(),
    }))
}

fn toid_of(t: &Value) -> i64 {
    let ledger = t["ledger"].as_u64().unwrap_or(0) as u32;
    let order = t["applicationOrder"].as_u64().unwrap_or(0) as u32;
    events::toid(ledger, order, 1)
}

#[derive(Deserialize, Default)]
pub struct EventPagination {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetEventsParams {
    #[serde(default)]
    start_ledger: u32,
    #[serde(default)]
    end_ledger: u32,
    #[serde(default)]
    filters: Vec<Value>,
    #[serde(default)]
    pagination: Option<EventPagination>,
    #[serde(default)]
    xdr_format: Option<String>,
}

pub fn get_events(twin: &Twin, p: GetEventsParams) -> Result<Value, RpcError> {
    base64_only(&p.xdr_format)?;
    let cursor = match p.pagination.as_ref().and_then(|x| x.cursor.as_deref()) {
        Some(c) => Some(Cursor::parse(c).map_err(|e| RpcError::invalid_params(e.to_string()))?),
        None => None,
    };
    if cursor.is_some() {
        if p.start_ledger != 0 || p.end_ledger != 0 {
            return Err(RpcError::invalid_params(
                "ledger ranges and cursor cannot both be set",
            ));
        }
    } else if p.start_ledger == 0 {
        return Err(RpcError::invalid_params("startLedger must be positive"));
    }
    let mut limit = events::DEFAULT_LIMIT;
    if let Some(l) = p.pagination.as_ref().and_then(|x| x.limit) {
        if l > events::MAX_LIMIT {
            return Err(RpcError::invalid_params(format!(
                "limit must not exceed {}",
                events::MAX_LIMIT
            )));
        }
        if l > 0 {
            limit = l;
        }
    }
    let matcher =
        Matcher::parse(&p.filters).map_err(|e| RpcError::invalid_params(e.to_string()))?;

    let fork = twin.fork_ledger().clone();
    let latest = twin.ledger();
    let start = match cursor {
        Some(mut c) => {
            c.event = c.event.wrapping_add(1);
            c
        }
        None => Cursor {
            ledger: p.start_ledger,
            ..Default::default()
        },
    };
    let mut end_ledger = (start.ledger + events::LEDGER_SCAN_LIMIT).min(latest.sequence + 1);
    if p.end_ledger != 0 {
        end_ledger = end_ledger.min(p.end_ledger);
    }

    let mut found: Vec<Value> = Vec::new();
    let (mut oldest, mut oldest_time) = (json!(fork.sequence), json!(fork.close_time.to_string()));
    let mut into_twin = start.ledger > fork.sequence;
    if start.ledger <= fork.sequence {
        let mut params = json!({"filters": p.filters, "pagination": {"limit": limit}});
        match &cursor {
            Some(c) => params["pagination"]["cursor"] = json!(c.id()),
            None => {
                params["startLedger"] = json!(p.start_ledger);
                params["endLedger"] = json!(end_ledger.min(fork.sequence + 1));
            }
        }
        let reply = forward(twin, "getEvents", params)?;
        let mut clipped = false;
        for e in reply["events"].as_array().into_iter().flatten() {
            if e["ledger"]
                .as_u64()
                .is_some_and(|l| l <= u64::from(fork.sequence))
            {
                found.push(e.clone());
            } else {
                clipped = true;
            }
        }
        oldest = reply["oldestLedger"].clone();
        oldest_time = reply["oldestLedgerCloseTime"].clone();
        let reply_cursor = reply["cursor"].as_str().and_then(|c| Cursor::parse(c).ok());
        let reached_fork = reply_cursor.is_some_and(|c| c.ledger >= fork.sequence);
        into_twin =
            end_ledger > fork.sequence + 1 && (clipped || (found.len() < limit && reached_fork));
        if !into_twin {
            let next = if found.len() >= limit {
                found
                    .last()
                    .and_then(|e| e["id"].as_str())
                    .unwrap_or_default()
                    .to_string()
            } else {
                reply["cursor"].as_str().unwrap_or_default().to_string()
            };
            return Ok(events_reply(found, next, &latest, oldest, oldest_time));
        }
    } else if start.ledger > latest.sequence {
        return Err(RpcError {
            code: -32600,
            message: format!(
                "startLedger must be within the ledger range: {} - {}",
                fork.sequence, latest.sequence
            ),
        });
    }
    if into_twin {
        let from = if start.ledger > fork.sequence {
            start
        } else {
            Cursor {
                ledger: fork.sequence + 1,
                ..Default::default()
            }
        };
        let room = limit - found.len();
        let chain = twin.chain();
        for f in events::scan(&chain, from, end_ledger, &matcher, room)
            .map_err(|e| RpcError::internal(e.to_string()))?
        {
            found.push(f.to_json().map_err(|e| RpcError::internal(e.to_string()))?);
        }
    }
    let next = if found.len() >= limit {
        found
            .last()
            .and_then(|e| e["id"].as_str())
            .unwrap_or_default()
            .to_string()
    } else {
        Cursor {
            ledger: end_ledger - 1,
            ..Cursor::MAX
        }
        .id()
    };
    Ok(events_reply(found, next, &latest, oldest, oldest_time))
}

fn events_reply(
    events: Vec<Value>,
    cursor: String,
    latest: &stellar_twin_core::LedgerState,
    oldest: Value,
    oldest_time: Value,
) -> Value {
    json!({
        "events": events,
        "cursor": cursor,
        "latestLedger": latest.sequence,
        "oldestLedger": oldest,
        "latestLedgerCloseTime": latest.close_time.to_string(),
        "oldestLedgerCloseTime": oldest_time,
    })
}
