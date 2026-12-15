//! getFeeStats, computed from Twin's own ledgers the way Stellar RPC 30
//! computes it from mainnet's: inclusion fees of Soroban transactions over
//! the last 50 ledgers, and fees per operation of other transactions over
//! the last 10. Ledgers before the fork are mainnet's and do not count.

use crate::RpcError;
use serde_json::{json, Value};
use stellar_twin_core::chain::TxRecord;
use stellar_twin_core::xdr::{
    ReadXdr, SorobanTransactionMetaExt, TransactionMeta, TransactionResult, TransactionResultResult,
};
use stellar_twin_core::{Twin, XDR_LIMITS};

/// Stellar RPC's default retention windows for fee stats, in ledgers.
const SOROBAN_WINDOW: usize = 50;
const CLASSIC_WINDOW: usize = 10;

pub fn get_fee_stats(twin: &Twin) -> Result<Value, RpcError> {
    let latest = twin.ledger().sequence;
    let chain = twin.chain();
    let ledgers = chain.ledgers();
    let mut soroban = Vec::new();
    let mut classic = Vec::new();
    for (age, ledger) in ledgers.iter().rev().enumerate() {
        for hash in &ledger.txs {
            let Some(tx) = chain.tx(hash) else { continue };
            match classify(tx).map_err(|e| RpcError::internal(e.to_string()))? {
                Some((fee, true)) if age < SOROBAN_WINDOW => soroban.push(fee),
                Some((fee, false)) if age < CLASSIC_WINDOW => classic.push(fee),
                _ => {}
            }
        }
    }
    Ok(json!({
        "sorobanInclusionFee": distribution(soroban, ledgers.len().min(SOROBAN_WINDOW)),
        "inclusionFee": distribution(classic, ledgers.len().min(CLASSIC_WINDOW)),
        "latestLedger": latest,
    }))
}

/// A transaction's fee observation: for a Soroban transaction, the fee
/// charged less the resource fees charged; for any other, the fee charged
/// per operation. As in Stellar RPC, a transaction whose operations never
/// ran contributes nothing.
fn classify(tx: &TxRecord) -> Result<Option<(u64, bool)>, stellar_twin_core::xdr::Error> {
    let result = TransactionResult::from_xdr(&tx.result, XDR_LIMITS)?;
    let charged = u64::try_from(result.fee_charged).unwrap_or(0);
    let meta = TransactionMeta::from_xdr(&tx.meta, XDR_LIMITS)?;
    let soroban_ext = match &meta {
        TransactionMeta::V4(v4) => v4.soroban_meta.as_ref().map(|m| &m.ext),
        _ => None,
    };
    if let Some(ext) = soroban_ext {
        return Ok(match ext {
            SorobanTransactionMetaExt::V1(v1) => {
                let resource = v1
                    .total_non_refundable_resource_fee_charged
                    .saturating_add(v1.total_refundable_resource_fee_charged);
                Some((
                    charged.saturating_sub(u64::try_from(resource).unwrap_or(0)),
                    true,
                ))
            }
            SorobanTransactionMetaExt::V0 => None,
        });
    }
    let ops = match &result.result {
        TransactionResultResult::TxSuccess(r) | TransactionResultResult::TxFailed(r) => r.len(),
        TransactionResultResult::TxFeeBumpInnerSuccess(p)
        | TransactionResultResult::TxFeeBumpInnerFailed(p) => match &p.result.result {
            stellar_twin_core::xdr::InnerTransactionResultResult::TxSuccess(r)
            | stellar_twin_core::xdr::InnerTransactionResultResult::TxFailed(r) => r.len(),
            _ => 0,
        },
        _ => 0,
    };
    Ok((ops > 0).then(|| (charged / ops as u64, false)))
}

/// Stellar RPC's fee distribution: nearest-rank percentiles, and the most
/// frequent fee (the smallest, on a tie). All zero when there are no fees.
fn distribution(mut fees: Vec<u64>, ledger_count: usize) -> Value {
    if fees.is_empty() {
        let zero = "0";
        return json!({
            "max": zero, "min": zero, "mode": zero,
            "p10": zero, "p20": zero, "p30": zero, "p40": zero, "p50": zero,
            "p60": zero, "p70": zero, "p80": zero, "p90": zero, "p95": zero, "p99": zero,
            "transactionCount": zero,
            "ledgerCount": 0,
        });
    }
    fees.sort_unstable();
    let mut mode = fees[0];
    let (mut last, mut best, mut run) = (fees[0], 0, 0);
    for &fee in &fees[1..] {
        if fee == last {
            run += 1;
            continue;
        }
        if run > best {
            best = run;
            mode = last;
        }
        last = fee;
        run = 0;
    }
    if run > best {
        mode = *fees.last().unwrap();
    }
    let n = fees.len() as u64;
    let p = |pct: u64| fees[((pct * n).div_ceil(100) - 1) as usize].to_string();
    json!({
        "max": fees[fees.len() - 1].to_string(),
        "min": fees[0].to_string(),
        "mode": mode.to_string(),
        "p10": p(10), "p20": p(20), "p30": p(30), "p40": p(40), "p50": p(50),
        "p60": p(60), "p70": p(70), "p80": p(80), "p90": p(90), "p95": p(95), "p99": p(99),
        "transactionCount": fees.len().to_string(),
        "ledgerCount": ledger_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_stellar_rpc_percentiles_and_mode() {
        let d = distribution(vec![100, 300, 100, 200, 300, 300, 1000], 3);
        assert_eq!(d["min"], "100");
        assert_eq!(d["max"], "1000");
        assert_eq!(d["mode"], "300");
        // Nearest rank: ceil(p * n / 100), 1-based.
        assert_eq!(d["p10"], "100");
        assert_eq!(d["p50"], "300");
        assert_eq!(d["p99"], "1000");
        assert_eq!(d["transactionCount"], "7");
        assert_eq!(d["ledgerCount"], 3);
    }

    #[test]
    fn a_tie_keeps_the_smaller_fee() {
        assert_eq!(distribution(vec![200, 100, 200, 100], 1)["mode"], "100");
    }

    #[test]
    fn no_fees_are_all_zero() {
        let d = distribution(vec![], 4);
        assert_eq!(d["p50"], "0");
        assert_eq!(d["ledgerCount"], 0);
    }
}
