//! Applying transactions: Twin checks a transaction, closes a new ledger
//! holding it, and records the result and meta as stellar-core 30 would.
//!
//! The steps follow stellar-core's ledger close for one transaction: charge
//! the fee, bump the sequence number, run the operations, refund the unused
//! part of a Soroban transaction's resource fee, then close the ledger.

pub mod classic;
#[cfg(test)]
mod classic_tests;
pub mod fees;
pub mod frame;
pub mod modules;
pub mod realkeys;
pub mod signatures;
pub mod soroban;
pub mod validate;
pub mod working;

use crate::chain::{self, sha256, AppliedTx, ClosedLedger, TxRecord};
use crate::network::Settings;
use crate::state::{StoredEntry, View};
use crate::XDR_LIMITS;
use anyhow::{anyhow, Result};
use frame::Frame;
use soroban::{OpContext, OpOutcome, Refundable};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1, AccountEntryExtensionV1Ext,
    AccountEntryExtensionV2, AccountEntryExtensionV2Ext, AccountEntryExtensionV3, AccountId, Asset,
    ContractEvent, ContractEventBody, ContractEventType, ContractEventV0, ContractId,
    ExtensionPoint, Hash, InnerTransactionResult, InnerTransactionResultExt,
    InnerTransactionResultPair, InnerTransactionResultResult, Int128Parts, LedgerEntry,
    LedgerEntryChange, LedgerEntryChanges, LedgerEntryData, LedgerHeader, LedgerKey, Liabilities,
    OperationBody, OperationMetaV2, ScAddress, ScSymbol, ScVal, SignerKey,
    SorobanTransactionMetaExt, SorobanTransactionMetaExtV1, SorobanTransactionMetaV2,
    SponsorshipDescriptor, TimePoint, TransactionEvent, TransactionEventStage, TransactionMeta,
    TransactionMetaV4, TransactionResult, TransactionResultExt, TransactionResultPair,
    TransactionResultResult, Uint256, WriteXdr,
};
use soroban_env_host::LedgerInfo;
use validate::{account_key, Checked};
use working::{changes, Working};

/// The ledger a transaction is applied in: what it closes on top of, and
/// what it runs with.
pub struct Closing<'a> {
    /// The ledger before it.
    pub parent: &'a LedgerHeader,
    pub parent_hash: [u8; 32],
    pub close_time: u64,
    pub network_id: [u8; 32],
    pub modules: &'a modules::Modules,
    /// Accounts acting without their keys (crate::impersonate).
    pub impersonation: Option<&'a crate::impersonate::Impersonation>,
    /// Where the transaction sat in the ledger it is replayed from; None for
    /// a transaction Twin applies in a ledger of its own.
    pub placement: Option<Placement>,
}

/// What a transaction's place in its original ledger decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The inclusion fee per operation its part of the transaction set paid.
    pub base_fee: i64,
    /// The seed of the host's random number generator.
    pub prng_seed: [u8; 32],
}

/// stellar-core seeds each transaction's random numbers from the hash of the
/// transaction set and the transaction's index in the ledger.
pub fn prng_seed(tx_set_hash: [u8; 32], index: u64) -> [u8; 32] {
    let mut input = tx_set_hash.to_vec();
    input.extend_from_slice(&index.to_be_bytes());
    sha256(&input)
}

/// A ledger Twin closed, with everything to store.
pub struct Closed {
    pub ledger: ClosedLedger,
    pub record: TxRecord,
    /// The seed of the host's random number generator; None for a classic
    /// transaction.
    pub prng_seed: Option<[u8; 32]>,
    /// The entries the ledger wrote, to commit to the overlay.
    pub writes: Vec<(LedgerKey, Option<StoredEntry>)>,
}

/// What running a transaction's operations produced.
struct OpsApplied {
    code: InnerTransactionResultResult,
    /// One per operation, and only if the transaction succeeded.
    op_metas: Vec<OperationMetaV2>,
    soroban_meta: Option<SorobanTransactionMetaV2>,
    diagnostics: Vec<soroban_env_host::xdr::DiagnosticEvent>,
    post_apply: Vec<LedgerEntryChange>,
    refunded: i64,
}

/// Applies a checked transaction in a new ledger.
pub fn apply(
    frame: &Frame,
    checked: &Checked,
    view: &View,
    settings: &Settings,
    ledger: Closing,
) -> Result<Closed> {
    let Closing {
        parent: prev,
        parent_hash,
        close_time,
        network_id,
        modules,
        impersonation,
        placement,
    } = ledger;
    let seq = prev.ledger_seq + 1;
    let mut w = Working::new(view, seq);
    let fee_source = frame.fee_source();
    let fee_key = account_key(&fee_source);
    let native = native_contract(network_id)?;
    let mut tx_events = Vec::new();
    let is_classic = frame.is_classic();

    // Fee processing: charge the declared resource fee in full plus the
    // inclusion fee at the base fee per operation, capped by the balance.
    let base_fee = placement.map_or(i64::from(prev.base_fee), |p| p.base_fee);
    let full_fee = frame
        .fee_bump
        .as_ref()
        .map_or(i64::from(frame.tx.fee), |fb| fb.fee);
    let inclusion = full_fee - checked.resource_fee;
    let fee = checked
        .resource_fee
        .saturating_add(inclusion.min(base_fee.saturating_mul(validate::fee_ops(frame))));
    let before = load(&w, &fee_key)?;
    let mut account = account_of(&before)?;
    let charged = fee.min(account.balance).max(0);
    account.balance -= charged;
    let after = put_account(&mut w, &fee_key, &before, account)?;
    let fee_processing = changes(&fee_key, Some(&before), Some(&after));
    if charged != 0 {
        tx_events.push(fee_event(
            &native,
            &fee_source,
            charged,
            TransactionEventStage::BeforeAllTxs,
        ));
    }

    // Before the operations: the sequence number, and one-time signers
    // matching this transaction are removed.
    let mut changes_before: Vec<LedgerEntryChange> = Vec::new();
    if frame.fee_bump.is_some() {
        let before = load(&w, &fee_key)?;
        let mut account = account_of(&before)?;
        remove_pre_auth_signer(&mut account, &frame.hash);
        let after = put_account(&mut w, &fee_key, &before, account)?;
        changes_before.extend(changes(&fee_key, Some(&before), Some(&after)));
    }
    let source_key = account_key(&frame.source());
    let before = load(&w, &source_key)?;
    let mut account = account_of(&before)?;
    account.seq_num = frame.tx.seq_num.clone();
    set_seq_ext(&mut account, seq, close_time);
    remove_pre_auth_signer(&mut account, &frame.inner_hash);
    let after = put_account(&mut w, &source_key, &before, account)?;
    changes_before.extend(changes(&source_key, Some(&before), Some(&after)));
    if is_classic {
        // stellar-core also removes the signer from every operation's
        // source, recording only the accounts that had it.
        let mut seen = vec![frame.source()];
        for op in frame.operations() {
            let id = frame.op_source(op);
            if seen.contains(&id) {
                continue;
            }
            seen.push(id.clone());
            let key = account_key(&id);
            let Some(before) = w.get(&key)?.map(|e| (*e.entry).clone()) else {
                continue;
            };
            let mut account = account_of(&before)?;
            if remove_pre_auth_signer(&mut account, &frame.inner_hash) {
                let after = put_account(&mut w, &key, &before, account)?;
                changes_before.extend(changes(&key, Some(&before), Some(&after)));
            }
        }
    }

    // The host's call frames, for twin_trace; none for classic operations.
    let recorder = crate::trace::Recorder::default();
    let mut seed = None;
    let applied = if is_classic {
        let env = classic::Env {
            network_id,
            base_reserve: prev.base_reserve,
            memo: &frame.tx.memo,
        };
        let ops = classic::apply_ops(frame, &mut w, &env)?;
        OpsApplied {
            code: ops.code,
            op_metas: ops.op_metas,
            soroban_meta: None,
            diagnostics: Vec::new(),
            post_apply: Vec::new(),
            refunded: 0,
        }
    } else {
        // The operation, on a copy kept only if it succeeds.
        let data = frame
            .soroban_data()
            .ok_or_else(|| anyhow!("not a Soroban transaction"))?;
        let op = &frame.operations()[0];
        let mut ledger_info = LedgerInfo {
            protocol_version: prev.ledger_version,
            sequence_number: seq,
            timestamp: close_time,
            network_id,
            base_reserve: prev.base_reserve,
            ..Default::default()
        };
        settings.fill_ledger_info(&mut ledger_info);
        let prng_seed = match placement {
            Some(p) => p.prng_seed,
            None => {
                let tx_set =
                    chain::tx_set(parent_hash, base_fee, &[(frame.envelope.clone(), true)])?;
                prng_seed(chain::xdr_hash(&tx_set)?, 0)
            }
        };
        seed = Some(prng_seed);
        let cx = OpContext {
            settings,
            ledger_info,
            data,
            tx_size: checked.tx_size,
            is_restore: matches!(op.body, OperationBody::RestoreFootprint(_)),
            prng_seed,
            modules,
            impersonation,
            recorder: &recorder,
        };
        let mut refundable = Refundable::new(checked.resource_fee - checked.non_refundable_fee);
        let mut diagnostics = Vec::new();
        let mut attempt = w.fork();
        let outcome = match &op.body {
            OperationBody::InvokeHostFunction(f) => soroban::invoke(
                &cx,
                f,
                &frame.op_source(op),
                &mut attempt,
                &mut refundable,
                &mut diagnostics,
            )?,
            OperationBody::ExtendFootprintTtl(e) => {
                soroban::extend(&cx, e, &mut attempt, &mut refundable, &mut diagnostics)?
            }
            OperationBody::RestoreFootprint(_) => {
                soroban::restore(&cx, &mut attempt, &mut refundable, &mut diagnostics)?
            }
            other => return Err(anyhow!("{} is not a Soroban operation", other.name())),
        };
        let (code, op_meta, return_value) = match outcome {
            OpOutcome::Success {
                result,
                changes,
                events,
                return_value,
            } => {
                w = attempt;
                let meta = OperationMetaV2 {
                    ext: ExtensionPoint::V0,
                    changes: LedgerEntryChanges(changes.try_into()?),
                    events: events.try_into()?,
                };
                (
                    InnerTransactionResultResult::TxSuccess(vec![result].try_into()?),
                    Some(meta),
                    return_value,
                )
            }
            OpOutcome::Failed(result) => {
                refundable.reset();
                (
                    InnerTransactionResultResult::TxFailed(vec![result].try_into()?),
                    None,
                    None,
                )
            }
            OpOutcome::InternalError => {
                refundable.reset();
                (InnerTransactionResultResult::TxInternalError, None, None)
            }
        };

        // After the operation: refund what the transaction did not use.
        let refund = refundable.refund();
        let mut post_apply = Vec::new();
        let mut refunded = 0;
        if refund != 0 {
            let before = load(&w, &fee_key)?;
            let mut account = account_of(&before)?;
            if let Some(balance) = account.balance.checked_add(refund) {
                account.balance = balance;
                let after = put_account(&mut w, &fee_key, &before, account)?;
                post_apply = changes(&fee_key, Some(&before), Some(&after));
                refunded = refund;
                tx_events.push(fee_event(
                    &native,
                    &fee_source,
                    -refund,
                    TransactionEventStage::AfterAllTxs,
                ));
            }
        }
        OpsApplied {
            code,
            op_metas: op_meta.into_iter().collect(),
            soroban_meta: Some(SorobanTransactionMetaV2 {
                ext: SorobanTransactionMetaExt::V1(SorobanTransactionMetaExtV1 {
                    ext: ExtensionPoint::V0,
                    total_non_refundable_resource_fee_charged: checked.non_refundable_fee,
                    total_refundable_resource_fee_charged: refundable.consumed,
                    rent_fee_charged: refundable.rent,
                }),
                return_value,
            }),
            diagnostics,
            post_apply,
            refunded,
        }
    };
    let OpsApplied {
        code,
        op_metas,
        soroban_meta,
        diagnostics,
        post_apply,
        refunded,
    } = applied;
    let successful = matches!(code, InnerTransactionResultResult::TxSuccess(_));
    let fee_charged = charged - refunded;

    let result = match &frame.fee_bump {
        Some(_) => TransactionResult {
            fee_charged,
            result: {
                let pair = InnerTransactionResultPair {
                    transaction_hash: Hash(frame.inner_hash),
                    result: InnerTransactionResult {
                        fee_charged: 0,
                        result: code,
                        ext: InnerTransactionResultExt::V0,
                    },
                };
                if successful {
                    TransactionResultResult::TxFeeBumpInnerSuccess(pair)
                } else {
                    TransactionResultResult::TxFeeBumpInnerFailed(pair)
                }
            },
            ext: TransactionResultExt::V0,
        },
        None => TransactionResult {
            fee_charged,
            result: validate::outer(code),
            ext: TransactionResultExt::V0,
        },
    };

    let meta = TransactionMeta::V4(TransactionMetaV4 {
        ext: ExtensionPoint::V0,
        tx_changes_before: LedgerEntryChanges(changes_before.try_into()?),
        operations: op_metas.clone().try_into()?,
        tx_changes_after: LedgerEntryChanges::default(),
        soroban_meta,
        events: tx_events.clone().try_into()?,
        diagnostic_events: diagnostics.clone().try_into()?,
    });

    let pair = TransactionResultPair {
        transaction_hash: Hash(frame.hash),
        result: result.clone(),
    };
    let (header, close_meta) = chain::close_ledger(
        prev,
        parent_hash,
        close_time,
        vec![AppliedTx {
            envelope: frame.envelope.clone(),
            result: pair,
            fee_processing: LedgerEntryChanges(fee_processing.try_into()?),
            meta: meta.clone(),
            post_apply_fee_processing: LedgerEntryChanges(post_apply.try_into()?),
            is_soroban: !is_classic,
        }],
        fee_charged,
        settings.live_state_size,
    )?;

    let encode_all = |items: &[_]| -> Result<Vec<Vec<u8>>> {
        items
            .iter()
            .map(|e: &ContractEvent| Ok(e.to_xdr(XDR_LIMITS)?))
            .collect()
    };
    let record = TxRecord {
        hash: frame.hash,
        ledger: seq,
        close_time,
        application_order: 1,
        fee_bump: frame.fee_bump.is_some(),
        successful,
        envelope: frame.envelope.to_xdr(XDR_LIMITS)?,
        result: result.to_xdr(XDR_LIMITS)?,
        meta: meta.to_xdr(XDR_LIMITS)?,
        diagnostic_events: diagnostics
            .iter()
            .map(|e| e.to_xdr(XDR_LIMITS))
            .collect::<Result<_, _>>()?,
        // One list per operation; none if the transaction failed.
        contract_events: op_metas
            .iter()
            .map(|m| encode_all(&m.events))
            .collect::<Result<_>>()?,
        transaction_events: tx_events
            .iter()
            .map(|e| e.to_xdr(XDR_LIMITS))
            .collect::<Result<_, _>>()?,
        frames: recorder.take(),
    };
    let ledger = ClosedLedger {
        sequence: seq,
        hash: header.hash.0,
        close_time,
        header: header.header,
        close_meta: std::sync::Arc::new(close_meta.to_xdr_base64(XDR_LIMITS)?),
        txs: vec![frame.hash],
    };
    Ok(Closed {
        ledger,
        record,
        prng_seed: seed,
        writes: w.into_writes(),
    })
}

fn load(w: &Working, key: &LedgerKey) -> Result<LedgerEntry> {
    w.get(key)?
        .map(|e| (*e.entry).clone())
        .ok_or_else(|| anyhow!("internal error: account missing after validation"))
}

fn account_of(entry: &LedgerEntry) -> Result<AccountEntry> {
    match &entry.data {
        LedgerEntryData::Account(a) => Ok(a.clone()),
        _ => Err(anyhow!("internal error: not an account entry")),
    }
}

fn put_account(
    w: &mut Working,
    key: &LedgerKey,
    before: &LedgerEntry,
    account: AccountEntry,
) -> Result<LedgerEntry> {
    w.put(
        key.clone(),
        LedgerEntryData::Account(account),
        before.ext.clone(),
        None,
    );
    load(w, key)
}

/// Records the sequence number's ledger and time in the account's v3
/// extension, creating the extensions below it if needed, as stellar-core
/// does from protocol 19.
fn set_seq_ext(account: &mut AccountEntry, ledger: u32, time: u64) {
    if matches!(account.ext, AccountEntryExt::V0) {
        account.ext = AccountEntryExt::V1(AccountEntryExtensionV1 {
            liabilities: Liabilities {
                buying: 0,
                selling: 0,
            },
            ext: AccountEntryExtensionV1Ext::V0,
        });
    }
    let AccountEntryExt::V1(v1) = &mut account.ext else {
        unreachable!()
    };
    if matches!(v1.ext, AccountEntryExtensionV1Ext::V0) {
        v1.ext = AccountEntryExtensionV1Ext::V2(AccountEntryExtensionV2 {
            num_sponsored: 0,
            num_sponsoring: 0,
            signer_sponsoring_i_ds: vec![SponsorshipDescriptor(None); account.signers.len()]
                .try_into()
                .unwrap_or_default(),
            ext: AccountEntryExtensionV2Ext::V0,
        });
    }
    let AccountEntryExtensionV1Ext::V2(v2) = &mut v1.ext else {
        unreachable!()
    };
    v2.ext = AccountEntryExtensionV2Ext::V3(AccountEntryExtensionV3 {
        ext: ExtensionPoint::V0,
        seq_ledger: ledger,
        seq_time: TimePoint(time),
    });
}

/// Removes a pre-authorized-transaction signer for `hash`, if the account
/// has one. Whether it had one.
fn remove_pre_auth_signer(account: &mut AccountEntry, hash: &[u8; 32]) -> bool {
    let Some(at) = account
        .signers
        .iter()
        .position(|s| s.key == SignerKey::PreAuthTx(Uint256(*hash)))
    else {
        return false;
    };
    let mut signers = account.signers.to_vec();
    signers.remove(at);
    account.signers = signers.try_into().unwrap_or_default();
    account.num_sub_entries = account.num_sub_entries.saturating_sub(1);
    if let AccountEntryExt::V1(v1) = &mut account.ext {
        if let AccountEntryExtensionV1Ext::V2(v2) = &mut v1.ext {
            let mut ids = v2.signer_sponsoring_i_ds.to_vec();
            if at < ids.len() {
                ids.remove(at);
            }
            v2.signer_sponsoring_i_ds = ids.try_into().unwrap_or_default();
        }
    }
    true
}

/// The native asset's contract, which fee events are attributed to.
pub fn native_contract(network_id: [u8; 32]) -> Result<ContractId> {
    classic::asset_contract(network_id, &Asset::Native)
}

/// A CAP-67 fee event: `["fee", account]` with the amount charged, or a
/// refund as a negative amount.
fn fee_event(
    native: &ContractId,
    account: &AccountId,
    amount: i64,
    stage: TransactionEventStage,
) -> TransactionEvent {
    TransactionEvent {
        stage,
        event: ContractEvent {
            ext: ExtensionPoint::V0,
            contract_id: Some(native.clone()),
            type_: ContractEventType::Contract,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: vec![
                    ScVal::Symbol(ScSymbol("fee".try_into().unwrap())),
                    ScVal::Address(ScAddress::Account(account.clone())),
                ]
                .try_into()
                .unwrap(),
                data: ScVal::I128(Int128Parts {
                    hi: if amount < 0 { -1 } else { 0 },
                    lo: amount as u64,
                }),
            }),
        },
    }
}
