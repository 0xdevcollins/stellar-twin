//! getEvents over the ledgers Twin closed, with Stellar RPC's filters,
//! event IDs and paging.
//!
//! Event IDs follow Stellar RPC: `<TOID>-<event index>`, where the TOID
//! packs ledger, transaction and operation. Transaction-level events use
//! RPC's sentinels: before all transactions is transaction 0, after one
//! transaction is operation 4095 of it, and after all transactions is
//! transaction 1048575.

use crate::chain::Chain;
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use soroban_env_host::xdr::{
    ContractEvent, ContractEventBody, ContractEventType, ContractId, Limits, ReadXdr, ScVal,
    TransactionEvent, TransactionEventStage, WriteXdr,
};
use soroban_env_host::DEFAULT_XDR_RW_LIMITS;
use std::str::FromStr;

const TRANSACTION_MASK: u32 = (1 << 20) - 1;
const OPERATION_MASK: u32 = (1 << 12) - 1;
/// Stellar RPC's default and maximum page sizes for getEvents.
pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 10_000;
/// How many ledgers one getEvents call scans at most.
pub const LEDGER_SCAN_LIMIT: u32 = 10_000;

/// The position of one event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    pub ledger: u32,
    pub tx: u32,
    pub op: u32,
    pub event: u32,
}

pub fn toid(ledger: u32, tx: u32, op: u32) -> i64 {
    (i64::from(ledger) << 32)
        | (i64::from(tx & TRANSACTION_MASK) << 12)
        | i64::from(op & OPERATION_MASK)
}

impl Cursor {
    pub const MAX: Cursor = Cursor {
        ledger: i32::MAX as u32,
        tx: TRANSACTION_MASK,
        op: OPERATION_MASK,
        event: u32::MAX,
    };

    pub fn id(&self) -> String {
        format!(
            "{:019}-{:010}",
            toid(self.ledger, self.tx, self.op),
            self.event
        )
    }

    pub fn parse(s: &str) -> Result<Self> {
        let (id, event) = s
            .split_once('-')
            .ok_or_else(|| anyhow!("invalid event id {s}"))?;
        let id: i64 = id
            .parse()
            .map_err(|e| anyhow!("invalid event id {s}: {e}"))?;
        let event: u32 = event
            .parse()
            .map_err(|e| anyhow!("invalid event id {s}: {e}"))?;
        Ok(Self {
            ledger: (id >> 32) as u32,
            tx: ((id >> 12) as u32) & TRANSACTION_MASK,
            op: (id as u32) & OPERATION_MASK,
            event,
        })
    }
}

/// One topic segment: an exact value or a wildcard.
#[derive(Clone, Debug)]
enum Segment {
    /// `*`: exactly one topic.
    One,
    /// `**`: any number of topics; only allowed last.
    Rest,
    Value(Vec<u8>),
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    types: Vec<ContractEventType>,
    contract_ids: Vec<[u8; 32]>,
    topics: Vec<Vec<Segment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFilter {
    #[serde(default, rename = "type")]
    event_type: Option<String>,
    #[serde(default)]
    contract_ids: Vec<String>,
    #[serde(default)]
    topics: Vec<Vec<String>>,
}

impl Filter {
    /// Parses one filter with Stellar RPC's rules and error messages.
    pub fn parse(raw: &Value) -> Result<Self> {
        let raw: RawFilter = serde_json::from_value(raw.clone())?;
        let mut filter = Filter::default();
        if let Some(types) = raw.event_type.filter(|t| !t.is_empty()) {
            for t in types.split(',') {
                filter.types.push(match t {
                    "system" => ContractEventType::System,
                    "contract" => ContractEventType::Contract,
                    _ => bail!(
                        "filter type invalid: if set, type must be either 'system' or 'contract'"
                    ),
                });
            }
        }
        if raw.contract_ids.len() > 5 {
            bail!("maximum 5 contract IDs per filter");
        }
        if raw.topics.len() > 5 {
            bail!("maximum 5 topics per filter");
        }
        for (i, id) in raw.contract_ids.iter().enumerate() {
            let id =
                ContractId::from_str(id).map_err(|_| anyhow!("contract ID {} invalid", i + 1))?;
            filter.contract_ids.push(id.0 .0);
        }
        for (i, topic) in raw.topics.iter().enumerate() {
            let segments =
                parse_topic(topic).map_err(|e| anyhow!("topic {} invalid: {e}", i + 1))?;
            filter.topics.push(segments);
        }
        Ok(filter)
    }

    fn matches(&self, event: &ContractEvent, topics: &[Vec<u8>]) -> bool {
        if !self.types.is_empty() && !self.types.contains(&event.type_) {
            return false;
        }
        if !self.contract_ids.is_empty() {
            match &event.contract_id {
                Some(id) if self.contract_ids.contains(&id.0 .0) => {}
                _ => return false,
            }
        }
        self.topics.is_empty() || self.topics.iter().any(|t| topic_matches(t, topics))
    }
}

fn parse_topic(topic: &[String]) -> Result<Vec<Segment>> {
    if topic.is_empty() {
        bail!("topic must have at least 1 segment");
    }
    let mut segments = Vec::with_capacity(topic.len());
    for (i, s) in topic.iter().enumerate() {
        segments.push(match s.as_str() {
            "*" => Segment::One,
            "**" => Segment::Rest,
            b64 => {
                let v = ScVal::from_xdr_base64(b64, DEFAULT_XDR_RW_LIMITS)
                    .map_err(|e| anyhow!("segment {} invalid: scval: {e}", i + 1))?;
                Segment::Value(v.to_xdr(Limits::none())?)
            }
        });
    }
    let fixed = match segments.last() {
        Some(Segment::Rest) => &segments[..segments.len() - 1],
        _ => &segments[..],
    };
    if let Some(i) = fixed.iter().position(|s| matches!(s, Segment::Rest)) {
        bail!(
            "segment {} invalid: wildcard '**' is only allowed as the last segment",
            i + 1
        );
    }
    if fixed.len() > 4 {
        bail!("topic cannot have more than 4 segments");
    }
    Ok(segments)
}

fn topic_matches(filter: &[Segment], topics: &[Vec<u8>]) -> bool {
    let fixed = match filter.last() {
        Some(Segment::Rest) => {
            if topics.len() < filter.len() - 1 {
                return false;
            }
            &filter[..filter.len() - 1]
        }
        _ => {
            if topics.len() != filter.len() {
                return false;
            }
            filter
        }
    };
    fixed.iter().zip(topics).all(|(s, t)| match s {
        Segment::Value(v) => v == t,
        _ => true,
    })
}

/// Every filter, any of which may match. No filters matches everything.
#[derive(Clone, Debug, Default)]
pub struct Matcher(Vec<Filter>);

impl Matcher {
    pub fn parse(filters: &[Value]) -> Result<Self> {
        if filters.len() > 5 {
            bail!("maximum 5 filters per request");
        }
        filters
            .iter()
            .enumerate()
            .map(|(i, f)| Filter::parse(f).map_err(|e| anyhow!("filter {} invalid: {e}", i + 1)))
            .collect::<Result<_>>()
            .map(Matcher)
    }

    pub fn matches(&self, event: &ContractEvent) -> bool {
        if self.0.is_empty() {
            return true;
        }
        let topics = topics_of(event);
        self.0.iter().any(|f| f.matches(event, &topics))
    }
}

fn topics_of(event: &ContractEvent) -> Vec<Vec<u8>> {
    let ContractEventBody::V0(v0) = &event.body;
    v0.topics
        .iter()
        .map(|t| t.to_xdr(Limits::none()).unwrap_or_default())
        .collect()
}

/// One event as getEvents returns it.
pub struct Found {
    pub cursor: Cursor,
    pub event: ContractEvent,
    pub tx_hash: [u8; 32],
    pub close_time: u64,
}

impl Found {
    pub fn to_json(&self) -> Result<Value> {
        let ContractEventBody::V0(v0) = &self.event.body;
        let kind = match self.event.type_ {
            ContractEventType::System => "system",
            ContractEventType::Contract => "contract",
            ContractEventType::Diagnostic => "diagnostic",
        };
        let closed_at = chrono_utc(self.close_time);
        Ok(json!({
            "type": kind,
            "ledger": self.cursor.ledger,
            "ledgerClosedAt": closed_at,
            "contractId": self
                .event
                .contract_id
                .as_ref()
                .map(|c| c.to_string())
                .unwrap_or_default(),
            "id": self.cursor.id(),
            "operationIndex": self.cursor.op,
            "transactionIndex": self.cursor.tx,
            "txHash": hex::encode(self.tx_hash),
            "topic": v0
                .topics
                .iter()
                .map(|t| t.to_xdr_base64(Limits::none()))
                .collect::<Result<Vec<_>, _>>()?,
            "value": v0.data.to_xdr_base64(Limits::none())?,
        }))
    }
}

/// Every event in `chain` from `start` (inclusive) to `end_ledger`
/// (exclusive) that `matcher` accepts, in ID order, at most `limit`.
pub fn scan(
    chain: &Chain,
    start: Cursor,
    end_ledger: u32,
    matcher: &Matcher,
    limit: usize,
) -> Result<Vec<Found>> {
    let mut out = Vec::new();
    for ledger in chain.ledgers() {
        if ledger.sequence < start.ledger || ledger.sequence >= end_ledger {
            continue;
        }
        let mut events = Vec::new();
        let mut before_all = 0;
        let mut after_all = 0;
        for hash in &ledger.txs {
            let Some(tx) = chain.tx(hash) else { continue };
            let mut after_tx = 0;
            for raw in &tx.transaction_events {
                let te = TransactionEvent::from_xdr(raw, DEFAULT_XDR_RW_LIMITS)?;
                let (t, o, i) = match te.stage {
                    TransactionEventStage::BeforeAllTxs => {
                        before_all += 1;
                        (0, 0, before_all - 1)
                    }
                    TransactionEventStage::AfterAllTxs => {
                        after_all += 1;
                        (TRANSACTION_MASK, 0, after_all - 1)
                    }
                    TransactionEventStage::AfterTx => {
                        after_tx += 1;
                        (tx.application_order, OPERATION_MASK, after_tx - 1)
                    }
                };
                events.push((
                    Cursor {
                        ledger: ledger.sequence,
                        tx: t,
                        op: o,
                        event: i,
                    },
                    te.event,
                    tx.hash,
                ));
            }
            for (op, op_events) in tx.contract_events.iter().enumerate() {
                for (i, raw) in op_events.iter().enumerate() {
                    let event = ContractEvent::from_xdr(raw, DEFAULT_XDR_RW_LIMITS)?;
                    let cursor = Cursor {
                        ledger: ledger.sequence,
                        tx: tx.application_order,
                        op: op as u32,
                        event: i as u32,
                    };
                    events.push((cursor, event, tx.hash));
                }
            }
        }
        events.sort_by_key(|(c, _, _)| *c);
        for (cursor, event, tx_hash) in events {
            if cursor < start || !matcher.matches(&event) {
                continue;
            }
            out.push(Found {
                cursor,
                event,
                tx_hash,
                close_time: ledger.close_time,
            });
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// Seconds since the epoch as RFC 3339 UTC, the way Stellar RPC writes
/// `ledgerClosedAt`.
pub fn chrono_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_ids_match_stellar_rpc() {
        // From a mainnet getEvents reply: the fee event before all
        // transactions in ledger 66002337.
        let c = Cursor::parse("0283477878874570752-0000000000").unwrap();
        assert_eq!(
            c,
            Cursor {
                ledger: 66002337,
                tx: 0,
                op: 0,
                event: 0
            }
        );
        assert_eq!(c.id(), "0283477878874570752-0000000000");
        let after_tx = Cursor {
            ledger: 5,
            tx: 1,
            op: OPERATION_MASK,
            event: 2,
        };
        assert_eq!(Cursor::parse(&after_tx.id()).unwrap(), after_tx);
    }

    #[test]
    fn dates_match_rfc3339() {
        assert_eq!(chrono_utc(1_797_302_983), "2026-12-15T02:49:43Z");
        assert_eq!(chrono_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn topic_wildcards_follow_rpc() {
        let sym = |s: &str| {
            ScVal::Symbol(s.try_into().unwrap())
                .to_xdr(Limits::none())
                .unwrap()
        };
        let transfer = sym("transfer");
        let one = parse_topic(&["*".into()]).unwrap();
        assert!(topic_matches(&one, std::slice::from_ref(&transfer)));
        assert!(!topic_matches(&one, &[transfer.clone(), transfer.clone()]));
        let rest = parse_topic(&[
            ScVal::Symbol("transfer".try_into().unwrap())
                .to_xdr_base64(Limits::none())
                .unwrap(),
            "**".into(),
        ])
        .unwrap();
        assert!(topic_matches(
            &rest,
            &[transfer.clone(), sym("a"), sym("b")]
        ));
        assert!(!topic_matches(&rest, &[sym("mint")]));
        assert!(parse_topic(&["**".into(), "*".into()]).is_err());
    }
}
