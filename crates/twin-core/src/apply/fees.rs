//! Soroban resource fees, computed the way stellar-core computes them.

use super::frame::Frame;
use crate::network::Settings;
use crate::XDR_LIMITS;
use anyhow::Result;
use soroban_env_host::fees::{compute_transaction_resource_fee, TransactionResources};
use soroban_env_host::xdr::{
    ContractDataDurability, LedgerKey, SorobanTransactionData, SorobanTransactionDataExt,
    TransactionEnvelope, TransactionV1Envelope, WriteXdr,
};

/// The largest resource fee a transaction may declare.
pub const MAX_RESOURCE_FEE: i64 = 1 << 50;

pub fn is_soroban_entry(key: &LedgerKey) -> bool {
    matches!(key, LedgerKey::ContractData(_) | LedgerKey::ContractCode(_))
}

pub fn is_persistent(key: &LedgerKey) -> bool {
    match key {
        LedgerKey::ContractCode(_) => true,
        LedgerKey::ContractData(d) => d.durability == ContractDataDurability::Persistent,
        _ => false,
    }
}

pub fn archived_indices(data: &SorobanTransactionData) -> &[u32] {
    match &data.ext {
        SorobanTransactionDataExt::V1(e) => &e.archived_soroban_entries,
        SorobanTransactionDataExt::V0 => &[],
    }
}

/// Entries read from disk: classic entries in the footprint, plus archived
/// entries marked for restoring. For RestoreFootprint, every entry.
pub fn disk_read_entries(data: &SorobanTransactionData, is_restore: bool) -> u32 {
    let fp = &data.resources.footprint;
    if is_restore {
        return fp.read_write.len() as u32;
    }
    let classic = fp
        .read_only
        .iter()
        .chain(fp.read_write.iter())
        .filter(|k| !is_soroban_entry(k))
        .count();
    (classic + archived_indices(data).len()) as u32
}

/// The size stellar-core charges for: the transaction envelope, or for a fee
/// bump, the inner transaction as a standalone envelope.
pub fn tx_size(frame: &Frame) -> Result<u32> {
    let bytes = match &frame.envelope {
        TransactionEnvelope::TxFeeBump(e) => {
            let soroban_env_host::xdr::FeeBumpTransactionInnerTx::Tx(inner) = &e.tx.inner_tx;
            TransactionEnvelope::Tx(TransactionV1Envelope {
                tx: inner.tx.clone(),
                signatures: inner.signatures.clone(),
            })
            .to_xdr(XDR_LIMITS)?
        }
        other => other.to_xdr(XDR_LIMITS)?,
    };
    Ok(bytes.len() as u32)
}

/// `(non_refundable, refundable)` resource fees for the declared resources,
/// with `events_size` bytes of contract events and return value.
pub fn resource_fee(
    settings: &Settings,
    data: &SorobanTransactionData,
    is_restore: bool,
    tx_size: u32,
    events_size: u32,
) -> (i64, i64) {
    let r = &data.resources;
    let resources = TransactionResources {
        instructions: r.instructions,
        disk_read_entries: disk_read_entries(data, is_restore),
        write_entries: r.footprint.read_write.len() as u32,
        disk_read_bytes: r.disk_read_bytes,
        write_bytes: r.write_bytes,
        contract_events_size_bytes: events_size,
        transaction_size_bytes: tx_size,
    };
    compute_transaction_resource_fee(&resources, settings.fee_configuration())
}
