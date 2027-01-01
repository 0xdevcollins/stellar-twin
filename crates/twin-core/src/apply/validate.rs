//! Checks a transaction before Twin applies it, in the order stellar-core 30
//! checks one it is handed (TransactionFrame::checkValid and
//! FeeBumpTransactionFrame::checkValid), with the same result codes.
//!
//! One difference: stellar-core checks against the last closed ledger and
//! then again when it applies the transaction. Twin applies at once, so it
//! checks once, against the ledger the transaction will land in.
//!
//! Impersonation is Twin's own: a signature check against an impersonated
//! account's signers passes without a signature.

use super::classic;
use super::fees::{self, archived_indices, is_persistent, MAX_RESOURCE_FEE};
use super::frame::{account_of, Frame};
use super::signatures::{account_signers, SignatureChecker};
use crate::network::Settings;
use crate::state::View;
use crate::XDR_LIMITS;
use anyhow::Result;
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1Ext, AccountEntryExtensionV2Ext,
    AccountId, Asset, ContractEvent, ContractEventBody, ContractEventType, ContractEventV0,
    ContractIdPreimage, DiagnosticEvent, ExtensionPoint, HostFunction, InnerTransactionResult,
    InnerTransactionResultExt, InnerTransactionResultPair, InnerTransactionResultResult,
    InvokeHostFunctionResult, LedgerKey, LedgerKeyAccount, Memo, MuxedAccount, Operation,
    OperationBody, OperationResult, OperationResultTr, Preconditions, ReadXdr, ScError,
    ScErrorCode, ScErrorType, ScString, ScSymbol, ScVal, Signer, SignerKey, TransactionExt,
    TransactionResult, TransactionResultExt, TransactionResultResult, TrustLineAsset, WriteXdr,
};
use soroban_env_host::xdr::{ExtendFootprintTtlResult, Hash, RestoreFootprintResult};
use std::collections::{BTreeSet, HashSet};

/// The ledger a transaction is checked against: the one it will land in.
pub struct Context<'a> {
    pub view: &'a View,
    pub settings: &'a Settings,
    pub ledger_seq: u32,
    pub close_time: u64,
    pub base_fee: u32,
    pub base_reserve: u32,
    /// What the network has disabled about liquidity pools.
    pub pool_flags: u32,
    /// Accounts Twin signs for: a check against their signers passes
    /// without using any of the transaction's signatures.
    pub impersonating: &'a BTreeSet<AccountId>,
}

/// A transaction that passed every check.
pub struct Checked {
    /// The resource fee the transaction declared; 0 for a classic one.
    pub resource_fee: i64,
    /// The part of it the network keeps whatever happens.
    pub non_refundable_fee: i64,
    /// The size stellar-core charges for.
    pub tx_size: u32,
    /// The ed25519 keys whose signatures were checked, for the real-key check.
    pub signer_keys: Vec<[u8; 32]>,
}

/// A transaction refused before reaching a ledger, as stellar-core reports
/// it: nothing is charged, and the result explains why.
pub struct Rejection {
    pub result: TransactionResult,
    pub diagnostics: Vec<DiagnosticEvent>,
}

type Code = InnerTransactionResultResult;

/// Checks `frame`. The outer error is a failure to read state; the inner one
/// is the transaction's own fault.
pub fn check(frame: &Frame, cx: &Context) -> Result<Result<Checked, Rejection>> {
    let mut diag = Vec::new();
    let outcome = check_envelope(frame, cx, &mut diag)?;
    Ok(outcome.map_err(|result| Rejection {
        result,
        diagnostics: diag,
    }))
}

fn rejected(fee_charged: i64, result: TransactionResultResult) -> TransactionResult {
    TransactionResult {
        fee_charged,
        result,
        ext: TransactionResultExt::V0,
    }
}

fn check_envelope(
    frame: &Frame,
    cx: &Context,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<Result<Checked, TransactionResult>> {
    // Only a Soroban transaction has a resource fee, even if a classic one
    // carries Soroban data.
    let resource_fee = if frame.is_classic() {
        0
    } else {
        frame.soroban_data().map_or(0, |d| d.resource_fee)
    };
    if !provides_valid_fee(frame) {
        return Ok(Err(rejected(0, TransactionResultResult::TxMalformed)));
    }
    let inner_fee = i64::from(frame.tx.fee);
    let full_fee = frame.fee_bump.as_ref().map_or(inner_fee, |fb| fb.fee);
    let inclusion_fee = full_fee - resource_fee;
    if full_fee < 0 || inclusion_fee < 0 {
        return Ok(Err(rejected(0, TransactionResultResult::TxMalformed)));
    }
    let base_fee = i64::from(cx.base_fee);
    let tx_size = frame.size;
    let ops = inner_ops(frame);

    let Some(fee_bump) = &frame.fee_bump else {
        let fee_charged = resource_fee.saturating_add(base_fee.saturating_mul(ops.max(1)));
        let mut checker = SignatureChecker::new(frame.hash, &frame.signatures);
        return Ok(
            match check_tx(frame, cx, true, frame.hash, tx_size, &mut checker, diag)? {
                Ok(non_refundable_fee) => Ok(Checked {
                    resource_fee,
                    non_refundable_fee,
                    tx_size,
                    signer_keys: checker.matched_keys().to_vec(),
                }),
                Err(code) => Err(rejected(fee_charged, outer(code))),
            },
        );
    };

    // A fee bump counts as one operation more than its inner transaction.
    let min_outer = base_fee.saturating_mul(ops + 1);
    let min_inner = base_fee.saturating_mul(ops.max(1));
    let fee_charged = resource_fee.saturating_add(min_outer);
    let fail =
        |r| -> Result<Result<Checked, TransactionResult>> { Ok(Err(rejected(fee_charged, r))) };
    if inclusion_fee < min_outer {
        return fail(TransactionResultResult::TxInsufficientFee);
    }
    let inner_inclusion = inner_fee - resource_fee;
    let needed = i128::from(inner_inclusion) * i128::from(min_outer);
    if inner_inclusion >= 0
        && base_fee > 0
        && i128::from(inclusion_fee) * i128::from(min_inner) < needed
    {
        // The fee bump must pay at least the inner transaction's rate per
        // operation; the result says what would have been enough.
        let enough = (needed + i128::from(min_inner) - 1) / i128::from(min_inner);
        return Ok(Err(rejected(
            i64::try_from(enough).unwrap_or(i64::MAX),
            TransactionResultResult::TxInsufficientFee,
        )));
    }
    let Some(fee_source) = load_account(cx.view, &fee_bump.fee_source)? else {
        return fail(TransactionResultResult::TxNoAccount);
    };
    let mut outer_checker = SignatureChecker::new(frame.hash, &fee_bump.signatures);
    if !signed(
        &mut outer_checker,
        cx,
        &fee_source,
        u32::from(fee_source.thresholds.0[1]),
    ) {
        return fail(TransactionResultResult::TxBadAuth);
    }
    if available_balance(&fee_source, cx.base_reserve) < fee_bump.fee {
        return fail(TransactionResultResult::TxInsufficientBalance);
    }
    let frozen = frozen_keys(cx.settings);
    if !frozen.is_empty()
        && !bypasses_freeze(cx.settings, &frame.hash)
        && frozen.contains(&account_key(&fee_bump.fee_source))
    {
        return fail(TransactionResultResult::TxFrozenKeyAccessed);
    }
    if !outer_checker.all_used() {
        return fail(TransactionResultResult::TxBadAuthExtra);
    }
    let mut inner_checker = SignatureChecker::new(frame.inner_hash, &frame.signatures);
    match check_tx(
        frame,
        cx,
        false,
        frame.hash,
        tx_size,
        &mut inner_checker,
        diag,
    )? {
        Ok(non_refundable_fee) => {
            let mut signer_keys = outer_checker.matched_keys().to_vec();
            signer_keys.extend_from_slice(inner_checker.matched_keys());
            Ok(Ok(Checked {
                resource_fee,
                non_refundable_fee,
                tx_size,
                signer_keys,
            }))
        }
        Err(code) => fail(TransactionResultResult::TxFeeBumpInnerFailed(
            InnerTransactionResultPair {
                transaction_hash: Hash(frame.inner_hash),
                result: InnerTransactionResult {
                    fee_charged: 0,
                    result: code,
                    ext: InnerTransactionResultExt::V0,
                },
            },
        )),
    }
}

/// The inner transaction's checks. Without `charge_fee` (the inner
/// transaction of a fee bump) the fee and balance checks are skipped, since
/// the fee bump pays. Returns the non-refundable resource fee.
fn check_tx(
    frame: &Frame,
    cx: &Context,
    charge_fee: bool,
    envelope_hash: [u8; 32],
    tx_size: u32,
    checker: &mut SignatureChecker,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<Result<i64, Code>> {
    let tx = &frame.tx;
    let v2 = match &tx.cond {
        Preconditions::V2(v2) => Some(v2),
        _ => None,
    };
    if let Some(v2) = v2 {
        let extra = &v2.extra_signers;
        let duplicated = extra.len() == 2 && extra[0] == extra[1];
        let empty_payload = extra
            .iter()
            .any(|s| matches!(s, SignerKey::Ed25519SignedPayload(p) if p.payload.is_empty()));
        if duplicated || empty_payload {
            return Ok(Err(Code::TxMalformed));
        }
    }
    let ops = frame.operations();
    if ops.is_empty() {
        return Ok(Err(Code::TxMissingOperation));
    }
    let first_is_soroban = super::frame::is_soroban_op(&ops[0].body);
    let consistent = ops
        .iter()
        .all(|op| super::frame::is_soroban_op(&op.body) == first_is_soroban);
    if !consistent || (first_is_soroban && ops.len() != 1) {
        return Ok(Err(Code::TxMalformed));
    }

    // A Soroban transaction's resources and fee; a classic one must not
    // carry Soroban data.
    let soroban = if first_is_soroban {
        let op = &ops[0];
        let data = frame
            .soroban_data()
            .expect("provides_valid_fee requires Soroban data");
        let muxed = |m: &MuxedAccount| matches!(m, MuxedAccount::MuxedEd25519(_));
        if matches!(op.body, OperationBody::InvokeHostFunction(_))
            && (!matches!(tx.memo, Memo::None)
                || muxed(&tx.source_account)
                || op.source_account.as_ref().is_some_and(muxed))
        {
            diag.push(diag_error(
                ScErrorType::Value,
                ScErrorCode::InvalidInput,
                "Soroban transactions are not allowed to use memo or muxed source account",
                &[],
            ));
            return Ok(Err(Code::TxSorobanInvalid));
        }
        let is_restore = matches!(op.body, OperationBody::RestoreFootprint(_));
        if !resources_valid(frame, cx.settings, tx_size, is_restore, diag)? {
            return Ok(Err(Code::TxSorobanInvalid));
        }
        if charge_fee && data.resource_fee > i64::from(tx.fee) {
            diag.push(diag_error(
                ScErrorType::Value,
                ScErrorCode::ExceededLimit,
                "transaction `sorobanData.resourceFee` is higher than the full transaction fee",
                &[data.resource_fee as u64, u64::from(tx.fee)],
            ));
            return Ok(Err(Code::TxSorobanInvalid));
        }
        let (non_refundable, refundable) =
            fees::resource_fee(cx.settings, data, is_restore, tx_size, 0);
        let required = non_refundable.saturating_add(refundable);
        if data.resource_fee < required {
            diag.push(diag_error(
                ScErrorType::Value,
                ScErrorCode::ExceededLimit,
                "transaction `sorobanData.resourceFee` is lower than the actual Soroban resource fee",
                &[data.resource_fee as u64, required as u64],
            ));
            return Ok(Err(Code::TxSorobanInvalid));
        }
        let fp = &data.resources.footprint;
        let mut seen = HashSet::new();
        if !fp
            .read_only
            .iter()
            .chain(fp.read_write.iter())
            .all(|k| seen.insert(k))
        {
            diag.push(diag_error(
                ScErrorType::Storage,
                ScErrorCode::InvalidInput,
                "Found duplicate key in the Soroban footprint; every key across read-only and \
                 read-write footprints has to be unique.",
                &[],
            ));
            return Ok(Err(Code::TxSorobanInvalid));
        }
        Some((data, non_refundable))
    } else {
        if !matches!(tx.ext, TransactionExt::V0) {
            return Ok(Err(Code::TxMalformed));
        }
        None
    };
    let resource_fee = soroban.map_or(0, |(data, _)| data.resource_fee);

    let (time_bounds, ledger_bounds) = match &tx.cond {
        Preconditions::None => (None, None),
        Preconditions::Time(tb) => (Some(tb), None),
        Preconditions::V2(v2) => (v2.time_bounds.as_ref(), v2.ledger_bounds.as_ref()),
    };
    let too_early = time_bounds.is_some_and(|t| t.min_time.0 != 0 && t.min_time.0 > cx.close_time)
        || ledger_bounds.is_some_and(|l| l.min_ledger > cx.ledger_seq);
    if too_early {
        return Ok(Err(Code::TxTooEarly));
    }
    let too_late = time_bounds.is_some_and(|t| t.max_time.0 != 0 && t.max_time.0 < cx.close_time)
        || ledger_bounds.is_some_and(|l| l.max_ledger != 0 && l.max_ledger <= cx.ledger_seq);
    if too_late {
        return Ok(Err(Code::TxTooLate));
    }
    if charge_fee {
        let min_inclusion = i64::from(cx.base_fee).saturating_mul(inner_ops(frame).max(1));
        if i64::from(tx.fee) - resource_fee < min_inclusion {
            return Ok(Err(Code::TxInsufficientFee));
        }
    }
    let source_id = frame.source();
    let Some(source) = load_account(cx.view, &source_id)? else {
        return Ok(Err(Code::TxNoAccount));
    };
    let frozen = frozen_keys(cx.settings);
    if !frozen.is_empty() && !bypasses_freeze(cx.settings, &envelope_hash) {
        let mut touched: Vec<LedgerKey> = vec![account_key(&source_id)];
        if let Some((data, _)) = soroban {
            let fp = &data.resources.footprint;
            touched.extend(fp.read_only.iter().cloned());
            touched.extend(fp.read_write.iter().cloned());
        }
        for op in ops {
            if let Some(s) = &op.source_account {
                touched.push(account_key(&account_of(s)));
            }
            touched.extend(classic::frozen_keys(op, &frame.op_source(op)));
        }
        if touched.iter().any(|k| frozen.contains(k)) {
            return Ok(Err(Code::TxFrozenKeyAccessed));
        }
    }

    // The sequence number, then signatures, then the balance.
    let current = source.seq_num.0;
    let starting = i64::from(cx.ledger_seq) << 32;
    let bad_seq = tx.seq_num.0 == starting
        || match v2.and_then(|v| v.min_seq_num.as_ref()) {
            Some(min) => current < min.0 || current >= tx.seq_num.0,
            None => current == i64::MAX || current + 1 != tx.seq_num.0,
        };
    if bad_seq {
        return Ok(Err(Code::TxBadSeq));
    }
    if let Some(v2) = v2 {
        let (seq_ledger, seq_time) = seq_ext(&source);
        let age = v2.min_seq_age.0;
        let gap = v2.min_seq_ledger_gap;
        let too_soon = age > cx.close_time
            || cx.close_time - age < seq_time
            || gap > cx.ledger_seq
            || cx.ledger_seq - gap < seq_ledger;
        if too_soon {
            return Ok(Err(Code::TxBadMinSeqAgeOrGap));
        }
    }
    if !signed(checker, cx, &source, u32::from(source.thresholds.0[1])) {
        return Ok(Err(Code::TxBadAuth));
    }
    if let Some(v2) = v2.filter(|v| !v.extra_signers.is_empty()) {
        let signers: Vec<Signer> = v2
            .extra_signers
            .iter()
            .map(|key| Signer {
                key: key.clone(),
                weight: 1,
            })
            .collect();
        if !checker.check(&signers, signers.len() as u32) {
            return Ok(Err(Code::TxBadAuth));
        }
    }
    if charge_fee && available_balance(&source, cx.base_reserve) < i64::from(tx.fee) {
        return Ok(Err(Code::TxInsufficientBalance));
    }

    // Each operation in turn: its source's signature, then its own rules.
    // The first to fail fails the transaction; the others keep the result
    // every operation starts with.
    for (i, op) in ops.iter().enumerate() {
        if let Some(r) = check_op(frame, cx, op, checker, soroban.map(|(d, _)| d), diag)? {
            let mut results: Vec<OperationResult> =
                ops.iter().map(|op| initial_result(&op.body)).collect();
            results[i] = r;
            return Ok(Err(Code::TxFailed(results.try_into()?)));
        }
    }
    if !checker.all_used() {
        return Ok(Err(Code::TxBadAuthExtra));
    }
    Ok(Ok(soroban.map_or(0, |(_, non_refundable)| non_refundable)))
}

/// One operation's checks (OperationFrame::checkValid): its source's
/// signature, then its own rules. The result to fail with, if one fails.
fn check_op(
    frame: &Frame,
    cx: &Context,
    op: &Operation,
    checker: &mut SignatureChecker,
    data: Option<&soroban_env_host::xdr::SorobanTransactionData>,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<Option<OperationResult>> {
    let op_source_id = frame.op_source(op);
    match load_account(cx.view, &op_source_id)? {
        Some(op_source) => {
            let needed = u32::from(op_source.thresholds.0[threshold_level(&op.body)]);
            if !signed(checker, cx, &op_source, needed) {
                return Ok(Some(OperationResult::OpBadAuth));
            }
        }
        None if op.source_account.is_none() => return Ok(Some(OperationResult::OpNoAccount)),
        None => {
            // An operation source that does not exist yet must still have
            // signed.
            let AccountId(soroban_env_host::xdr::PublicKey::PublicKeyTypeEd25519(k)) =
                &op_source_id;
            let signer = Signer {
                key: SignerKey::Ed25519(k.clone()),
                weight: 1,
            };
            if !cx.impersonating.contains(&op_source_id) && !checker.check(&[signer], 0) {
                return Ok(Some(OperationResult::OpBadAuth));
            }
        }
    }
    Ok(match data {
        Some(data) => op_rules(op, cx.settings, data, diag),
        None => classic::check_op(op, &op_source_id, cx.pool_flags),
    })
}

/// Whether `account`'s signers reach `needed`. An impersonated account
/// needs no signature, and none of the transaction's is used up for it.
fn signed(
    checker: &mut SignatureChecker,
    cx: &Context,
    account: &AccountEntry,
    needed: u32,
) -> bool {
    cx.impersonating.contains(&account.account_id)
        || checker.check(&account_signers(account), needed)
}

/// The threshold an operation's source must meet, as an index into its
/// thresholds: 1 low, 2 medium, 3 high (getThresholdLevel).
fn threshold_level(body: &OperationBody) -> usize {
    use OperationBody as B;
    match body {
        B::AllowTrust(_)
        | B::SetTrustLineFlags(_)
        | B::BumpSequence(_)
        | B::ClaimClaimableBalance(_)
        | B::Inflation
        | B::ExtendFootprintTtl(_)
        | B::RestoreFootprint(_) => 1,
        B::AccountMerge(_) => 3,
        // Changing who controls an account takes those who control it.
        B::SetOptions(o)
            if o.master_weight.is_some()
                || o.low_threshold.is_some()
                || o.med_threshold.is_some()
                || o.high_threshold.is_some()
                || o.signer.is_some() =>
        {
            3
        }
        _ => 2,
    }
}

/// How many operations the inclusion fee is counted for, before a fee bump
/// adds its own. stellar-core counts every operation; Twin counts a Soroban
/// transaction as one, as it always has, which differs only for a Soroban
/// transaction malformed by having several.
fn inner_ops(frame: &Frame) -> i64 {
    if frame.is_classic() {
        frame.operations().len() as i64
    } else {
        1
    }
}

/// The operations the fee is charged for at the base fee: the inner
/// transaction's, and one more for a fee bump.
pub fn fee_ops(frame: &Frame) -> i64 {
    let ops = inner_ops(frame);
    if frame.fee_bump.is_some() {
        ops + 1
    } else {
        ops.max(1)
    }
}

/// The result an operation starts with, before it is checked or applied:
/// its type's success code (stellar-core's initializeOperationResults).
pub fn initial_result(body: &OperationBody) -> OperationResult {
    use OperationBody as B;
    use OperationResultTr as R;
    OperationResult::OpInner(match body {
        B::CreateAccount(_) => R::CreateAccount(Default::default()),
        B::Payment(_) => R::Payment(Default::default()),
        B::PathPaymentStrictReceive(_) => R::PathPaymentStrictReceive(Default::default()),
        B::ManageSellOffer(_) => R::ManageSellOffer(Default::default()),
        B::CreatePassiveSellOffer(_) => R::CreatePassiveSellOffer(Default::default()),
        B::SetOptions(_) => R::SetOptions(Default::default()),
        B::ChangeTrust(_) => R::ChangeTrust(Default::default()),
        B::AllowTrust(_) => R::AllowTrust(Default::default()),
        B::AccountMerge(_) => R::AccountMerge(Default::default()),
        B::Inflation => R::Inflation(Default::default()),
        B::ManageData(_) => R::ManageData(Default::default()),
        B::BumpSequence(_) => R::BumpSequence(Default::default()),
        B::ManageBuyOffer(_) => R::ManageBuyOffer(Default::default()),
        B::PathPaymentStrictSend(_) => R::PathPaymentStrictSend(Default::default()),
        B::CreateClaimableBalance(_) => R::CreateClaimableBalance(Default::default()),
        B::ClaimClaimableBalance(_) => R::ClaimClaimableBalance(Default::default()),
        B::BeginSponsoringFutureReserves(_) => R::BeginSponsoringFutureReserves(Default::default()),
        B::EndSponsoringFutureReserves => R::EndSponsoringFutureReserves(Default::default()),
        B::RevokeSponsorship(_) => R::RevokeSponsorship(Default::default()),
        B::Clawback(_) => R::Clawback(Default::default()),
        B::ClawbackClaimableBalance(_) => R::ClawbackClaimableBalance(Default::default()),
        B::SetTrustLineFlags(_) => R::SetTrustLineFlags(Default::default()),
        B::LiquidityPoolDeposit(_) => R::LiquidityPoolDeposit(Default::default()),
        B::LiquidityPoolWithdraw(_) => R::LiquidityPoolWithdraw(Default::default()),
        B::InvokeHostFunction(_) => R::InvokeHostFunction(Default::default()),
        B::ExtendFootprintTtl(_) => R::ExtendFootprintTtl(Default::default()),
        B::RestoreFootprint(_) => R::RestoreFootprint(Default::default()),
    })
}

/// The operation's own rules; the result to fail with, if one is broken.
fn op_rules(
    op: &soroban_env_host::xdr::Operation,
    settings: &Settings,
    data: &soroban_env_host::xdr::SorobanTransactionData,
    diag: &mut Vec<DiagnosticEvent>,
) -> Option<OperationResult> {
    let fp = &data.resources.footprint;
    match &op.body {
        OperationBody::InvokeHostFunction(f) => {
            let broken = match &f.host_function {
                HostFunction::UploadContractWasm(wasm)
                    if wasm.len() > settings.max_contract_size as usize =>
                {
                    diag.push(diag_error(
                        ScErrorType::Budget,
                        ScErrorCode::ExceededLimit,
                        "uploaded Wasm size exceeds network config maximum contract size",
                        &[wasm.len() as u64, u64::from(settings.max_contract_size)],
                    ));
                    true
                }
                HostFunction::CreateContract(soroban_env_host::xdr::CreateContractArgs {
                    contract_id_preimage: ContractIdPreimage::Asset(asset),
                    ..
                }) if !asset_valid(asset) => {
                    diag.push(diag_error(
                        ScErrorType::Value,
                        ScErrorCode::InvalidInput,
                        "invalid asset to create contract from",
                        &[],
                    ));
                    true
                }
                _ => false,
            };
            // stellar-core fails the transaction here without setting the
            // operation's code, so the result reads as a success with a
            // zero hash. Twin reports it the same way.
            broken.then_some(OperationResult::OpInner(
                OperationResultTr::InvokeHostFunction(InvokeHostFunctionResult::Success(Hash(
                    [0; 32],
                ))),
            ))
        }
        OperationBody::ExtendFootprintTtl(extend) => {
            let malformed = || {
                Some(OperationResult::OpInner(
                    OperationResultTr::ExtendFootprintTtl(ExtendFootprintTtlResult::Malformed),
                ))
            };
            let error = |diag: &mut Vec<_>, msg: &str, args: &[u64]| {
                diag.push(diag_error(
                    ScErrorType::Storage,
                    ScErrorCode::InvalidInput,
                    msg,
                    args,
                ))
            };
            if !fp.read_write.is_empty() {
                error(
                    diag,
                    "read-write footprint must be empty for ExtendFootprintTTL operation",
                    &[],
                );
                return malformed();
            }
            if !fp.read_only.iter().all(fees::is_soroban_entry) {
                error(
                    diag,
                    "only entries with TTL (contract data or code entries) can have it extended",
                    &[],
                );
                return malformed();
            }
            let max = settings.archival.max_entry_ttl - 1;
            if extend.extend_to > max {
                error(
                    diag,
                    "TTL extension is too large: {} > {}",
                    &[u64::from(extend.extend_to), u64::from(max)],
                );
                return malformed();
            }
            None
        }
        OperationBody::RestoreFootprint(_) => {
            let malformed = Some(OperationResult::OpInner(
                OperationResultTr::RestoreFootprint(RestoreFootprintResult::Malformed),
            ));
            if !fp.read_only.is_empty() {
                diag.push(diag_error(
                    ScErrorType::Storage,
                    ScErrorCode::InvalidInput,
                    "read-only footprint must be empty for RestoreFootprint operation",
                    &[],
                ));
                return malformed;
            }
            if !fp.read_write.iter().all(is_persistent) {
                diag.push(diag_error(
                    ScErrorType::Storage,
                    ScErrorCode::InvalidInput,
                    "only persistent Soroban entries can be restored",
                    &[],
                ));
                return malformed;
            }
            None
        }
        _ => None,
    }
}

/// The checks on declared resources (TransactionFrame::checkSorobanResources).
fn resources_valid(
    frame: &Frame,
    s: &Settings,
    tx_size: u32,
    is_restore: bool,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<bool> {
    let data = frame.soroban_data().expect("checked by the caller");
    let r = &data.resources;
    let fp = &r.footprint;
    let mut fail = |ty, code, msg: &str, args: &[u64]| -> Result<bool> {
        diag.push(diag_error(ty, code, msg, args));
        Ok(false)
    };
    use ScErrorCode::{ExceededLimit, InvalidInput, UnexpectedType};
    use ScErrorType::{Budget, Storage};
    if i64::from(r.instructions) > s.compute.tx_max_instructions {
        return fail(
            Budget,
            ExceededLimit,
            "transaction instructions resources exceed network config limit",
            &[
                u64::from(r.instructions),
                s.compute.tx_max_instructions as u64,
            ],
        );
    }
    if r.disk_read_bytes > s.ledger_cost.tx_max_disk_read_bytes {
        return fail(
            Storage,
            ExceededLimit,
            "transaction byte-read resources exceed network config limit",
            &[
                u64::from(r.disk_read_bytes),
                u64::from(s.ledger_cost.tx_max_disk_read_bytes),
            ],
        );
    }
    if r.write_bytes > s.ledger_cost.tx_max_write_bytes {
        return fail(
            Storage,
            ExceededLimit,
            "transaction byte-write resources exceed network config limit",
            &[
                u64::from(r.write_bytes),
                u64::from(s.ledger_cost.tx_max_write_bytes),
            ],
        );
    }
    let entries = (fp.read_only.len() + fp.read_write.len()) as u64;
    if entries > u64::from(s.ledger_cost_ext.tx_max_footprint_entries) {
        return fail(
            Storage,
            ExceededLimit,
            "the number of entries in transaction footprint exceeds the network config limit",
            &[
                entries,
                u64::from(s.ledger_cost_ext.tx_max_footprint_entries),
            ],
        );
    }
    let disk_reads = fees::disk_read_entries(data, is_restore);
    if disk_reads > s.ledger_cost.tx_max_disk_read_entries {
        return fail(
            Storage,
            ExceededLimit,
            "transaction entry-disk-read resources exceed network config limit",
            &[
                u64::from(disk_reads),
                u64::from(s.ledger_cost.tx_max_disk_read_entries),
            ],
        );
    }
    if fp.read_write.len() as u32 > s.ledger_cost.tx_max_write_ledger_entries {
        return fail(
            Storage,
            ExceededLimit,
            "transaction entry-write resources exceed network config limit",
            &[
                fp.read_write.len() as u64,
                u64::from(s.ledger_cost.tx_max_write_ledger_entries),
            ],
        );
    }
    for key in fp.read_only.iter().chain(fp.read_write.iter()) {
        match key {
            LedgerKey::Account(_) | LedgerKey::ContractData(_) | LedgerKey::ContractCode(_) => {}
            LedgerKey::Trustline(tl) => {
                let issuer = match &tl.asset {
                    TrustLineAsset::CreditAlphanum4(a) => Some(&a.issuer),
                    TrustLineAsset::CreditAlphanum12(a) => Some(&a.issuer),
                    _ => None,
                };
                if !trustline_asset_valid(&tl.asset)
                    || matches!(tl.asset, TrustLineAsset::Native)
                    || issuer == Some(&tl.account_id)
                {
                    return fail(
                        Storage,
                        InvalidInput,
                        "transaction footprint contains invalid trustline asset",
                        &[],
                    );
                }
            }
            other => {
                return fail(
                    Storage,
                    UnexpectedType,
                    "transaction footprint contains unsupported ledger key type",
                    &[other.discriminant() as u64],
                )
            }
        }
        let size = key.to_xdr(XDR_LIMITS)?.len() as u64;
        if size > u64::from(s.max_contract_data_key_size) {
            return fail(
                Storage,
                ExceededLimit,
                "transaction footprint key exceeds network config limit",
                &[size, u64::from(s.max_contract_data_key_size)],
            );
        }
    }
    if tx_size > s.bandwidth.tx_max_size_bytes {
        return fail(
            Budget,
            ExceededLimit,
            "total transaction size exceeds network config limit",
            &[u64::from(tx_size), u64::from(s.bandwidth.tx_max_size_bytes)],
        );
    }
    let mut last: Option<u32> = None;
    for &index in archived_indices(data) {
        if last.is_some_and(|l| index <= l) {
            return fail(
                Storage,
                InvalidInput,
                "archivedSorobanEntries must be sorted in ascending order",
                &[],
            );
        }
        last = Some(index);
        let Some(key) = fp.read_write.get(index as usize) else {
            return fail(
                Storage,
                InvalidInput,
                "archivedSorobanEntries index is out of bounds",
                &[u64::from(index), fp.read_write.len() as u64],
            );
        };
        if !is_persistent(key) {
            return fail(
                Storage,
                InvalidInput,
                "archivedSorobanEntries index points to a non-persistent entry",
                &[u64::from(index), key.discriminant() as u64],
            );
        }
    }
    Ok(true)
}

/// Whether the envelope carries a fee Twin can read: a Soroban transaction
/// must carry Soroban data with a resource fee in range.
fn provides_valid_fee(frame: &Frame) -> bool {
    let first_is_soroban = frame
        .operations()
        .first()
        .is_some_and(|op| super::frame::is_soroban_op(&op.body));
    if !first_is_soroban {
        return true;
    }
    if frame.fee_bump.as_ref().is_some_and(|fb| fb.fee < 0) {
        return false;
    }
    // A V0 envelope arrives here as the V1 envelope it stands for, with no
    // Soroban data.
    match &frame.tx.ext {
        TransactionExt::V1(d) => (0..=MAX_RESOURCE_FEE).contains(&d.resource_fee),
        TransactionExt::V0 => false,
    }
}

pub fn outer(code: Code) -> TransactionResultResult {
    use TransactionResultResult as T;
    match code {
        Code::TxSuccess(r) => T::TxSuccess(r),
        Code::TxFailed(r) => T::TxFailed(r),
        Code::TxTooEarly => T::TxTooEarly,
        Code::TxTooLate => T::TxTooLate,
        Code::TxMissingOperation => T::TxMissingOperation,
        Code::TxBadSeq => T::TxBadSeq,
        Code::TxBadAuth => T::TxBadAuth,
        Code::TxInsufficientBalance => T::TxInsufficientBalance,
        Code::TxNoAccount => T::TxNoAccount,
        Code::TxInsufficientFee => T::TxInsufficientFee,
        Code::TxBadAuthExtra => T::TxBadAuthExtra,
        Code::TxInternalError => T::TxInternalError,
        Code::TxNotSupported => T::TxNotSupported,
        Code::TxBadSponsorship => T::TxBadSponsorship,
        Code::TxBadMinSeqAgeOrGap => T::TxBadMinSeqAgeOrGap,
        Code::TxMalformed => T::TxMalformed,
        Code::TxSorobanInvalid => T::TxSorobanInvalid,
        Code::TxFrozenKeyAccessed => T::TxFrozenKeyAccessed,
    }
}

pub fn account_key(id: &AccountId) -> LedgerKey {
    LedgerKey::Account(LedgerKeyAccount {
        account_id: id.clone(),
    })
}

pub fn load_account(view: &View, id: &AccountId) -> Result<Option<AccountEntry>> {
    Ok(view
        .get(&account_key(id))?
        .and_then(|e| match &e.entry.data {
            soroban_env_host::xdr::LedgerEntryData::Account(a) => Some(a.clone()),
            _ => None,
        }))
}

/// Balance above the reserve and selling liabilities.
pub fn available_balance(account: &AccountEntry, base_reserve: u32) -> i64 {
    let (mut selling, mut sponsoring, mut sponsored) = (0i64, 0i64, 0i64);
    if let AccountEntryExt::V1(v1) = &account.ext {
        selling = v1.liabilities.selling;
        if let AccountEntryExtensionV1Ext::V2(v2) = &v1.ext {
            sponsoring = i64::from(v2.num_sponsoring);
            sponsored = i64::from(v2.num_sponsored);
        }
    }
    let entries = 2 + i64::from(account.num_sub_entries) + sponsoring - sponsored;
    account.balance - entries * i64::from(base_reserve) - selling
}

/// The ledger and time of the account's last sequence-number change, if it
/// records them.
fn seq_ext(account: &AccountEntry) -> (u32, u64) {
    if let AccountEntryExt::V1(v1) = &account.ext {
        if let AccountEntryExtensionV1Ext::V2(v2) = &v1.ext {
            if let AccountEntryExtensionV2Ext::V3(v3) = &v2.ext {
                return (v3.seq_ledger, v3.seq_time.0);
            }
        }
    }
    (0, 0)
}

/// The entries the network has frozen.
pub fn frozen_keys(settings: &Settings) -> Vec<LedgerKey> {
    settings
        .frozen_keys
        .iter()
        .filter_map(|k| LedgerKey::from_xdr(k, XDR_LIMITS).ok())
        .collect()
}

fn bypasses_freeze(settings: &Settings, envelope_hash: &[u8; 32]) -> bool {
    settings
        .freeze_bypass_txs
        .iter()
        .any(|h| h.0 == *envelope_hash)
}

fn code_valid(code: &[u8], min_chars: usize) -> bool {
    let mut zeros = false;
    let mut chars = 0;
    for &b in code {
        if b == 0 {
            zeros = true;
        } else if zeros || !b.is_ascii_alphanumeric() {
            return false;
        } else {
            chars += 1;
        }
    }
    chars >= min_chars
}

pub fn asset_valid(asset: &Asset) -> bool {
    match asset {
        Asset::Native => true,
        Asset::CreditAlphanum4(a) => code_valid(&a.asset_code.0, 1),
        Asset::CreditAlphanum12(a) => code_valid(&a.asset_code.0, 5),
    }
}

fn trustline_asset_valid(asset: &TrustLineAsset) -> bool {
    match asset {
        TrustLineAsset::Native => true,
        TrustLineAsset::CreditAlphanum4(a) => code_valid(&a.asset_code.0, 1),
        TrustLineAsset::CreditAlphanum12(a) => code_valid(&a.asset_code.0, 5),
        TrustLineAsset::PoolShare(_) => true,
    }
}

/// A diagnostic error event, as stellar-core writes them: topics
/// `["error", error]`, data the message, or the message and its arguments.
pub fn diag_error(
    ty: ScErrorType,
    code: ScErrorCode,
    message: &str,
    args: &[u64],
) -> DiagnosticEvent {
    let message = ScVal::String(ScString(message.try_into().unwrap_or_default()));
    let data = if args.is_empty() {
        message
    } else {
        let mut v = vec![message];
        v.extend(args.iter().map(|a| ScVal::U64(*a)));
        ScVal::Vec(Some(v.try_into().unwrap_or_default()))
    };
    DiagnosticEvent {
        in_successful_contract_call: false,
        event: ContractEvent {
            ext: ExtensionPoint::V0,
            contract_id: None,
            type_: ContractEventType::Diagnostic,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: vec![
                    ScVal::Symbol(ScSymbol("error".try_into().unwrap())),
                    ScVal::Error(sc_error(ty, code)),
                ]
                .try_into()
                .unwrap(),
                data,
            }),
        },
    }
}

fn sc_error(ty: ScErrorType, code: ScErrorCode) -> ScError {
    match ty {
        ScErrorType::Contract => ScError::Contract(code as u32),
        ScErrorType::WasmVm => ScError::WasmVm(code),
        ScErrorType::Context => ScError::Context(code),
        ScErrorType::Storage => ScError::Storage(code),
        ScErrorType::Object => ScError::Object(code),
        ScErrorType::Crypto => ScError::Crypto(code),
        ScErrorType::Events => ScError::Events(code),
        ScErrorType::Budget => ScError::Budget(code),
        ScErrorType::Value => ScError::Value(code),
        ScErrorType::Auth => ScError::Auth(code),
    }
}
