//! The ledgers Twin closes after the fork, and the transactions in them.
//!
//! Twin closes one ledger per transaction it applies, plus empty ledgers
//! for twin_mine and twin_warp. Each ledger gets a header chained to the one
//! before it and a `LedgerCloseMeta`, so clients that read ledgers or
//! transactions get the same shapes mainnet serves. twin_warp can skip
//! sequence numbers, so the chain may have gaps.
//!
//! The chain is kept in persistent collections, so twin_snapshot can keep a
//! copy of it for almost nothing.

use anyhow::Result;
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    GeneralizedTransactionSet, Hash, LedgerCloseMeta, LedgerCloseMetaExt, LedgerCloseMetaV2,
    LedgerEntryChanges, LedgerHeader, LedgerHeaderHistoryEntry, LedgerHeaderHistoryEntryExt,
    ParallelTxsComponent, StellarValue, StellarValueExt, TimePoint, TransactionEnvelope,
    TransactionMeta, TransactionPhase, TransactionResultMetaV1, TransactionResultPair,
    TransactionResultSet, TransactionSetV1, TxSetComponent, TxSetComponentTxsMaybeDiscountedFee,
    WriteXdr,
};
use soroban_env_host::DEFAULT_XDR_RW_LIMITS;
use std::sync::Arc;

/// One transaction Twin applied, kept the way Stellar RPC keeps it.
#[derive(Clone, Debug)]
pub struct TxRecord {
    pub hash: [u8; 32],
    pub ledger: u32,
    pub close_time: u64,
    /// 1-based position in its ledger.
    pub application_order: u32,
    pub fee_bump: bool,
    pub successful: bool,
    /// TransactionEnvelope, XDR.
    pub envelope: Vec<u8>,
    /// TransactionResult, XDR.
    pub result: Vec<u8>,
    /// TransactionMeta, XDR.
    pub meta: Vec<u8>,
    /// DiagnosticEvent, XDR, one per event.
    pub diagnostic_events: Vec<Vec<u8>>,
    /// ContractEvent, XDR, grouped by operation.
    pub contract_events: Vec<Vec<Vec<u8>>>,
    /// TransactionEvent, XDR.
    pub transaction_events: Vec<Vec<u8>>,
    /// The host's call frames, for twin_trace.
    pub frames: Vec<crate::trace::FrameCost>,
}

/// One ledger Twin closed.
#[derive(Clone, Debug)]
pub struct ClosedLedger {
    pub sequence: u32,
    pub hash: [u8; 32],
    pub close_time: u64,
    pub header: LedgerHeader,
    /// LedgerCloseMeta, base64.
    pub close_meta: Arc<String>,
    pub txs: Vec<[u8; 32]>,
}

/// What one transaction contributes to the ledger that applies it.
pub struct AppliedTx {
    pub envelope: TransactionEnvelope,
    pub result: TransactionResultPair,
    pub fee_processing: LedgerEntryChanges,
    pub meta: TransactionMeta,
    pub post_apply_fee_processing: LedgerEntryChanges,
    pub is_soroban: bool,
}

/// Every ledger Twin closed after the fork, and their transactions, in
/// ledger order.
#[derive(Default, Clone)]
pub struct Chain {
    ledgers: imbl::Vector<ClosedLedger>,
    txs: imbl::HashMap<[u8; 32], Arc<TxRecord>>,
}

impl Chain {
    pub fn tx(&self, hash: &[u8; 32]) -> Option<&TxRecord> {
        self.txs.get(hash).map(Arc::as_ref)
    }

    pub fn ledger(&self, sequence: u32) -> Option<&ClosedLedger> {
        let at = self
            .ledgers
            .binary_search_by_key(&sequence, |l| l.sequence)
            .ok()?;
        self.ledgers.get(at)
    }

    pub fn ledgers(&self) -> &imbl::Vector<ClosedLedger> {
        &self.ledgers
    }

    pub fn push(&mut self, ledger: ClosedLedger, txs: Vec<TxRecord>) {
        for tx in txs {
            self.txs.insert(tx.hash, Arc::new(tx));
        }
        self.ledgers.push_back(ledger);
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn xdr_hash(value: &impl WriteXdr) -> Result<[u8; 32]> {
    Ok(sha256(&value.to_xdr(DEFAULT_XDR_RW_LIMITS)?))
}

/// stellar-core's skip list distances.
const SKIP_1: u32 = 50;
const SKIP_2: u32 = 5_000;
const SKIP_3: u32 = 50_000;
const SKIP_4: u32 = 500_000;

/// Keeps `header.skip_list` the way stellar-core does when it closes a
/// ledger: every 50 ledgers the bucket list hash is pushed in, and older
/// slots move along at coarser intervals.
// `%` rather than `is_multiple_of`, which needs a newer Rust than Twin's
// minimum.
#[allow(clippy::manual_is_multiple_of)]
fn update_skip_list(header: &mut LedgerHeader) {
    let seq = header.ledger_seq - 1;
    if seq % SKIP_1 == 0 {
        let v = seq.wrapping_sub(SKIP_1);
        if v > 0 && v % SKIP_2 == 0 {
            let w = v.wrapping_sub(SKIP_2);
            if w > 0 && w % SKIP_3 == 0 {
                let x = w.wrapping_sub(SKIP_3);
                if x > 0 && x % SKIP_4 == 0 {
                    header.skip_list[3] = header.skip_list[2].clone();
                }
                header.skip_list[2] = header.skip_list[1].clone();
            }
            header.skip_list[1] = header.skip_list[0].clone();
        }
        header.skip_list[0] = header.bucket_list_hash.clone();
    }
}

/// The transaction set of a ledger holding `txs` (envelope, is Soroban):
/// classic transactions in the first phase, Soroban ones in a single stage
/// and cluster of the parallel phase, all at the base fee.
pub fn tx_set(
    previous_hash: [u8; 32],
    base_fee: i64,
    txs: &[(TransactionEnvelope, bool)],
) -> Result<GeneralizedTransactionSet> {
    let mut classic = Vec::new();
    let mut soroban = Vec::new();
    for (envelope, is_soroban) in txs {
        if *is_soroban {
            soroban.push(envelope.clone());
        } else {
            classic.push(envelope.clone());
        }
    }
    let classic_phase = if classic.is_empty() {
        TransactionPhase::V0(Default::default())
    } else {
        TransactionPhase::V0(
            vec![TxSetComponent::TxsetCompTxsMaybeDiscountedFee(
                TxSetComponentTxsMaybeDiscountedFee {
                    base_fee: Some(base_fee),
                    txs: classic.try_into()?,
                },
            )]
            .try_into()?,
        )
    };
    let soroban_phase = TransactionPhase::V1(ParallelTxsComponent {
        base_fee: Some(base_fee),
        execution_stages: if soroban.is_empty() {
            Default::default()
        } else {
            vec![vec![soroban.try_into()?].try_into()?].try_into()?
        },
    });
    Ok(GeneralizedTransactionSet::V1(TransactionSetV1 {
        previous_ledger_hash: Hash(previous_hash),
        phases: vec![classic_phase, soroban_phase].try_into()?,
    }))
}

/// Closes a ledger on top of `previous` holding `txs`, and returns its
/// header entry and close meta.
///
/// Twin keeps no bucket list, so `bucket_list_hash` is carried over from
/// the fork ledger unchanged; nothing a client reads depends on it.
pub fn close_ledger(
    previous: &LedgerHeader,
    previous_hash: [u8; 32],
    close_time: u64,
    txs: Vec<AppliedTx>,
    fees_collected: i64,
    id_pool: u64,
    live_soroban_state_size: u64,
) -> Result<(LedgerHeaderHistoryEntry, LedgerCloseMeta)> {
    let after = LedgerHeader {
        fee_pool: previous.fee_pool.saturating_add(fees_collected),
        id_pool,
        ..previous.clone()
    };
    close_at(
        after,
        previous_hash,
        previous.ledger_seq + 1,
        close_time,
        txs,
        live_soroban_state_size,
    )
}

/// Closes an empty ledger with sequence number `sequence`, which may skip
/// ahead of `previous` (twin_warp).
pub fn close_empty(
    previous: &LedgerHeader,
    previous_hash: [u8; 32],
    sequence: u32,
    close_time: u64,
    live_soroban_state_size: u64,
) -> Result<(LedgerHeaderHistoryEntry, LedgerCloseMeta)> {
    close_at(
        previous.clone(),
        previous_hash,
        sequence,
        close_time,
        Vec::new(),
        live_soroban_state_size,
    )
}

/// Closes a ledger on top of the one whose header `header` was, which the
/// caller has given the totals it has now.
fn close_at(
    mut header: LedgerHeader,
    previous_hash: [u8; 32],
    sequence: u32,
    close_time: u64,
    txs: Vec<AppliedTx>,
    live_soroban_state_size: u64,
) -> Result<(LedgerHeaderHistoryEntry, LedgerCloseMeta)> {
    let envelopes: Vec<(TransactionEnvelope, bool)> = txs
        .iter()
        .map(|t| (t.envelope.clone(), t.is_soroban))
        .collect();
    let tx_set = tx_set(previous_hash, i64::from(header.base_fee), &envelopes)?;
    let results = TransactionResultSet {
        results: txs
            .iter()
            .map(|t| t.result.clone())
            .collect::<Vec<_>>()
            .try_into()?,
    };

    header.previous_ledger_hash = Hash(previous_hash);
    header.ledger_seq = sequence;
    header.scp_value = StellarValue {
        tx_set_hash: Hash(xdr_hash(&tx_set)?),
        close_time: TimePoint(close_time),
        upgrades: Default::default(),
        // Twin has no validators, so its ledgers carry no SCP signature.
        ext: StellarValueExt::Basic,
    };
    header.tx_set_result_hash = Hash(xdr_hash(&results)?);
    update_skip_list(&mut header);
    let entry = LedgerHeaderHistoryEntry {
        hash: Hash(xdr_hash(&header)?),
        header,
        ext: LedgerHeaderHistoryEntryExt::V0,
    };

    let tx_processing = txs
        .into_iter()
        .map(|t| TransactionResultMetaV1 {
            ext: Default::default(),
            result: t.result,
            fee_processing: t.fee_processing,
            tx_apply_processing: t.meta,
            post_tx_apply_fee_processing: t.post_apply_fee_processing,
        })
        .collect::<Vec<_>>();
    let meta = LedgerCloseMeta::V2(LedgerCloseMetaV2 {
        ext: LedgerCloseMetaExt::V0,
        ledger_header: entry.clone(),
        tx_set,
        tx_processing: tx_processing.try_into()?,
        upgrades_processing: Default::default(),
        scp_info: Default::default(),
        total_byte_size_of_live_soroban_state: live_soroban_state_size,
        evicted_keys: Default::default(),
    });
    Ok((entry, meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_at(seq: u32) -> LedgerHeader {
        LedgerHeader {
            ledger_seq: seq,
            bucket_list_hash: Hash([seq as u8; 32]),
            ..Default::default()
        }
    }

    #[test]
    fn skip_list_moves_every_fifty_ledgers() {
        let mut h = header_at(51);
        update_skip_list(&mut h);
        assert_eq!(h.skip_list[0], Hash([51; 32]));

        let mut h = header_at(52);
        update_skip_list(&mut h);
        assert_eq!(h.skip_list[0], Hash::default());
    }

    #[test]
    fn closing_chains_hashes_and_collects_fees() {
        let prev = LedgerHeader {
            ledger_seq: 100,
            base_fee: 100,
            fee_pool: 7,
            ..Default::default()
        };
        let prev_hash = xdr_hash(&prev).unwrap();
        let (entry, meta) = close_ledger(&prev, prev_hash, 1_000, vec![], 5, 9, 0).unwrap();
        assert_eq!(entry.header.ledger_seq, 101);
        assert_eq!(entry.header.previous_ledger_hash, Hash(prev_hash));
        assert_eq!((entry.header.fee_pool, entry.header.id_pool), (12, 9));
        assert_eq!(entry.header.scp_value.close_time, TimePoint(1_000));
        assert_eq!(entry.hash, Hash(xdr_hash(&entry.header).unwrap()));
        let LedgerCloseMeta::V2(v2) = meta else {
            panic!("expected v2 meta")
        };
        assert_eq!(v2.ledger_header, entry);
    }
}
