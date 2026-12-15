//! The classic operations Twin applies, as stellar-core 30 applies them:
//! CreateAccount (CreateAccountOpFrame), Payment (PaymentOpFrame, which
//! runs a path payment with an empty path) and ChangeTrust
//! (ChangeTrustOpFrame), with the CAP-67 events stellar-core emits.
//!
//! Twin applies no sponsorship operations, so it never creates a sponsored
//! entry. Removing a trustline mainnet sponsored releases the sponsor's
//! reserve, as stellar-core does.
//!
//! One difference from stellar-core, invisible to results and state:
//! stellar-core lists an operation's ledger changes in hash-map order,
//! which differs from node to node. Twin lists them in the order the
//! operation first touched each entry.

use super::frame::{account_of, Frame};
use super::validate::{account_key, asset_valid, available_balance};
use super::working::{changes, Working};
use crate::chain::sha256;
use crate::XDR_LIMITS;
use anyhow::{anyhow, bail, Result};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1Ext, AccountEntryExtensionV2, AccountId,
    Asset, ChangeTrustAsset, ChangeTrustOp, ChangeTrustResult, ContractEvent, ContractEventBody,
    ContractEventType, ContractEventV0, ContractId, ContractIdPreimage, CreateAccountOp,
    CreateAccountResult, ExtensionPoint, Hash, HashIdPreimage, HashIdPreimageContractId,
    InnerTransactionResultResult, Int128Parts, LedgerEntry, LedgerEntryChange, LedgerEntryChanges,
    LedgerEntryData, LedgerEntryExt, LedgerKey, LedgerKeyTrustLine, LiquidityPoolParameters, Memo,
    MuxedAccount, MuxedEd25519Account, Operation, OperationBody, OperationMetaV2, OperationResult,
    OperationResultTr, PaymentOp, PaymentResult, PublicKey, ScAddress, ScBytes, ScMap, ScMapEntry,
    ScString, ScSymbol, ScVal, SequenceNumber, Thresholds, TrustLineAsset, TrustLineEntry,
    TrustLineEntryExt, TrustLineEntryV1Ext, WriteXdr,
};

/// Account flags (AccountFlags).
const AUTH_REQUIRED: u32 = 0x1;
const AUTH_CLAWBACK_ENABLED: u32 = 0x8;
/// Trustline flags (TrustLineFlags).
const AUTHORIZED: u32 = 0x1;
const AUTHORIZED_TO_MAINTAIN_LIABILITIES: u32 = 0x2;
const TRUSTLINE_CLAWBACK_ENABLED: u32 = 0x4;
/// The most subentries an account may have (ACCOUNT_SUBENTRY_LIMIT).
const SUBENTRY_LIMIT: u32 = 1000;
/// The only pool fee a liquidity pool may have (LIQUIDITY_POOL_FEE_V18).
const POOL_FEE: i32 = 30;

/// Why Twin cannot apply `frame`, if it cannot: the first operation it does
/// not apply. A transaction with a Soroban operation is left to the checks,
/// which find one mixing Soroban and classic operations malformed, as
/// stellar-core does.
pub fn unsupported(frame: &Frame) -> Option<String> {
    if frame.is_soroban() {
        return None;
    }
    let ops = frame.operations();
    let (i, op) = ops
        .iter()
        .enumerate()
        .find(|(_, op)| !supported(&op.body))?;
    let what = match &op.body {
        OperationBody::ChangeTrust(_) => "ChangeTrust to a liquidity pool share".to_string(),
        other => other.name().to_string(),
    };
    Some(format!(
        "{what} (operation {} of {}) is not supported by Twin yet. Twin applies CreateAccount, \
         Payment and ChangeTrust, and the Soroban operations InvokeHostFunction, \
         ExtendFootprintTTL and RestoreFootprint; the other operations are not supported by \
         Twin yet.",
        i + 1,
        ops.len()
    ))
}

fn supported(body: &OperationBody) -> bool {
    match body {
        OperationBody::CreateAccount(_) | OperationBody::Payment(_) => true,
        OperationBody::ChangeTrust(ct) => !matches!(ct.line, ChangeTrustAsset::PoolShare(_)),
        _ => false,
    }
}

/// A classic operation's own rules (doCheckValid), for the operations Twin
/// applies. `source` is the operation's source account.
pub fn check_op(op: &Operation, source: &AccountId) -> Option<OperationResult> {
    let fail = |r| Some(OperationResult::OpInner(r));
    match &op.body {
        OperationBody::CreateAccount(c) => {
            if c.starting_balance < 0 || c.destination == *source {
                return fail(OperationResultTr::CreateAccount(
                    CreateAccountResult::Malformed,
                ));
            }
        }
        OperationBody::Payment(p) => {
            if p.amount <= 0 || !asset_valid(&p.asset) {
                return fail(OperationResultTr::Payment(PaymentResult::Malformed));
            }
        }
        OperationBody::ChangeTrust(ct) => {
            let valid = match &ct.line {
                ChangeTrustAsset::Native => false,
                ChangeTrustAsset::PoolShare(
                    LiquidityPoolParameters::LiquidityPoolConstantProduct(cp),
                ) => {
                    asset_valid(&cp.asset_a)
                        && asset_valid(&cp.asset_b)
                        && cp.asset_a < cp.asset_b
                        && cp.fee == POOL_FEE
                }
                line => credit_asset(line).is_some_and(|a| asset_valid(&a)),
            };
            let own_asset = credit_asset(&ct.line).is_some_and(|a| issuer_of(&a) == Some(source));
            if ct.limit < 0 || !valid || own_asset {
                return fail(OperationResultTr::ChangeTrust(ChangeTrustResult::Malformed));
            }
        }
        _ => {}
    }
    None
}

/// The entries a classic operation reads or writes that a freeze can cover
/// (doesAccessFrozenKey), besides its source account. `source` is the
/// operation's source account.
pub fn frozen_keys(op: &Operation, source: &AccountId) -> Vec<LedgerKey> {
    match &op.body {
        OperationBody::CreateAccount(c) => vec![account_key(&c.destination)],
        OperationBody::Payment(p) => {
            let destination = account_of(&p.destination);
            match &p.asset {
                Asset::Native => vec![account_key(&destination)],
                asset => vec![
                    trustline_key(source, asset),
                    trustline_key(&destination, asset),
                ],
            }
        }
        OperationBody::ChangeTrust(ct) => credit_asset(&ct.line)
            .map(|asset| vec![trustline_key(source, &asset)])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The entries an operation may read: its source and destination, the asset's
/// issuer, and their trust lines. A superset of [`frozen_keys`].
pub fn reads(op: &Operation, source: &AccountId) -> Vec<LedgerKey> {
    let mut keys = vec![account_key(source)];
    let asset = match &op.body {
        OperationBody::CreateAccount(c) => {
            keys.push(account_key(&c.destination));
            None
        }
        OperationBody::Payment(p) => {
            keys.push(account_key(&account_of(&p.destination)));
            Some(p.asset.clone())
        }
        OperationBody::ChangeTrust(ct) => credit_asset(&ct.line),
        _ => None,
    };
    if let Some(issuer) = asset.as_ref().and_then(issuer_of) {
        keys.push(account_key(issuer));
    }
    keys.extend(frozen_keys(op, source));
    keys
}

/// What the classic operations need besides the state.
pub struct Env<'a> {
    pub network_id: [u8; 32],
    /// The ledger's base reserve, in stroops.
    pub base_reserve: u32,
    /// The transaction's memo, which transfer events can carry.
    pub memo: &'a Memo,
}

/// The operations' results, and their meta when they all succeeded.
pub struct Applied {
    pub code: InnerTransactionResultResult,
    pub op_metas: Vec<OperationMetaV2>,
}

/// Applies a classic transaction's operations in order
/// (TransactionFrame::applyOperations). Each runs on the state the ones
/// before it left; one that fails leaves nothing behind, and the rest still
/// run, so each reports its own result. `w` keeps the changes only if
/// every operation succeeded.
pub fn apply_ops(frame: &Frame, w: &mut Working, env: &Env) -> Result<Applied> {
    let mut tx_w = w.fork();
    let mut results = Vec::new();
    let mut op_metas = Vec::new();
    let mut success = true;
    for op in frame.operations() {
        let mut op_w = tx_w.fork();
        let mut st = Tracked::new(&mut op_w);
        let (result, events) = apply_op(frame, op, &mut st, env)?;
        match events {
            Some(events) => {
                let changes = st.finish()?;
                // Meta is kept only while every operation so far succeeded.
                if success {
                    op_metas.push(OperationMetaV2 {
                        ext: ExtensionPoint::V0,
                        changes: LedgerEntryChanges(changes.try_into()?),
                        events: events.try_into()?,
                    });
                }
                tx_w = op_w;
            }
            None => success = false,
        }
        results.push(result);
    }
    let results = results.try_into()?;
    Ok(if success {
        *w = tx_w;
        Applied {
            code: InnerTransactionResultResult::TxSuccess(results),
            op_metas,
        }
    } else {
        Applied {
            code: InnerTransactionResultResult::TxFailed(results),
            op_metas: Vec::new(),
        }
    })
}

enum Outcome {
    Done(OperationResultTr, Vec<ContractEvent>),
    Failed(OperationResult),
}

/// One operation (OperationFrame::apply): its source must exist now, since
/// an earlier operation may have created it, then it runs. Its result, and
/// its events if it succeeded.
fn apply_op(
    frame: &Frame,
    op: &Operation,
    st: &mut Tracked,
    env: &Env,
) -> Result<(OperationResult, Option<Vec<ContractEvent>>)> {
    let source_id = frame.op_source(op);
    if st.peek(&account_key(&source_id))?.is_none() {
        return Ok((OperationResult::OpNoAccount, None));
    }
    if let Some(r) = check_op(op, &source_id) {
        return Ok((r, None));
    }
    let source = op
        .source_account
        .clone()
        .unwrap_or_else(|| frame.tx.source_account.clone());
    let outcome = match &op.body {
        OperationBody::CreateAccount(c) => create_account(c, &source, st, env)?,
        OperationBody::Payment(p) => payment(p, &source, st, env)?,
        OperationBody::ChangeTrust(ct) => change_trust(ct, &source_id, st, env)?,
        other => bail!("Twin does not apply {} operations", other.name()),
    };
    Ok(match outcome {
        Outcome::Done(result, events) => (OperationResult::OpInner(result), Some(events)),
        Outcome::Failed(result) => (result, None),
    })
}

fn create_account(
    op: &CreateAccountOp,
    source: &MuxedAccount,
    st: &mut Tracked,
    env: &Env,
) -> Result<Outcome> {
    let fail = |r| -> Result<Outcome> {
        Ok(Outcome::Failed(OperationResult::OpInner(
            OperationResultTr::CreateAccount(r),
        )))
    };
    let destination_key = account_key(&op.destination);
    if st.load(&destination_key)?.is_some() {
        return fail(CreateAccountResult::AlreadyExist);
    }
    // The new account must hold its own reserve: two base reserves.
    if op.starting_balance < 2 * i64::from(env.base_reserve) {
        return fail(CreateAccountResult::LowReserve);
    }
    let source_key = account_key(&account_of(source));
    let mut entry = st.load(&source_key)?.ok_or_else(missing)?;
    let account = account_mut(&mut entry)?;
    if available_balance(account, env.base_reserve) < op.starting_balance {
        return fail(CreateAccountResult::Underfunded);
    }
    if !add_account_balance(account, -op.starting_balance, env.base_reserve) {
        bail!("internal error: an affordable starting balance could not be debited");
    }
    st.put(&source_key, &entry);
    let seq_num = SequenceNumber(i64::from(st.ledger_seq()) << 32);
    st.create(
        destination_key,
        LedgerEntryData::Account(AccountEntry {
            account_id: op.destination.clone(),
            balance: op.starting_balance,
            seq_num,
            num_sub_entries: 0,
            inflation_dest: None,
            flags: 0,
            home_domain: Default::default(),
            thresholds: Thresholds([1, 0, 0, 0]),
            signers: Default::default(),
            ext: AccountEntryExt::V0,
        }),
    );
    let event = transfer_event(
        env,
        &Asset::Native,
        &muxed_address(source),
        &ScAddress::Account(op.destination.clone()),
        op.starting_balance,
    )?;
    Ok(Outcome::Done(
        OperationResultTr::CreateAccount(CreateAccountResult::Success),
        vec![event],
    ))
}

/// A payment, as stellar-core makes it: a path payment with an empty path,
/// crediting the destination before debiting the source. An asset's issuer
/// has no trustline for it; it pays and is paid without one, which mints
/// and burns the asset.
fn payment(op: &PaymentOp, source: &MuxedAccount, st: &mut Tracked, env: &Env) -> Result<Outcome> {
    let fail = |r| -> Result<Outcome> {
        Ok(Outcome::Failed(OperationResult::OpInner(
            OperationResultTr::Payment(r),
        )))
    };
    let source_id = account_of(source);
    let destination_id = account_of(&op.destination);
    let done = || -> Result<Outcome> {
        let event = transfer_event(
            env,
            &op.asset,
            &muxed_address(source),
            &muxed_address(&op.destination),
            op.amount,
        )?;
        Ok(Outcome::Done(
            OperationResultTr::Payment(PaymentResult::Success),
            vec![event],
        ))
    };
    // Paying oneself lumens changes nothing.
    if destination_id == source_id && op.asset == Asset::Native {
        return done();
    }
    let issuer = issuer_of(&op.asset);
    // Paying an asset back to its issuer needs no destination account.
    if issuer != Some(&destination_id) && st.peek(&account_key(&destination_id))?.is_none() {
        return fail(PaymentResult::NoDestination);
    }

    match issuer {
        None => {
            let key = account_key(&destination_id);
            let mut entry = st.load(&key)?.ok_or_else(missing)?;
            if !add_account_balance(account_mut(&mut entry)?, op.amount, env.base_reserve) {
                return fail(PaymentResult::LineFull);
            }
            st.put(&key, &entry);
        }
        Some(issuer) if *issuer == destination_id => {}
        Some(_) => {
            let key = trustline_key(&destination_id, &op.asset);
            let Some(mut entry) = st.load(&key)? else {
                return fail(PaymentResult::NoTrust);
            };
            let line = trustline_mut(&mut entry)?;
            if !authorized(line) {
                return fail(PaymentResult::NotAuthorized);
            }
            if !add_trustline_balance(line, op.amount)? {
                return fail(PaymentResult::LineFull);
            }
            st.put(&key, &entry);
        }
    }

    match issuer {
        None => {
            let key = account_key(&source_id);
            let mut entry = st.load(&key)?.ok_or_else(missing)?;
            let account = account_mut(&mut entry)?;
            if op.amount > available_balance(account, env.base_reserve) {
                return fail(PaymentResult::Underfunded);
            }
            if !add_account_balance(account, -op.amount, env.base_reserve) {
                bail!("internal error: an affordable payment could not be debited");
            }
            st.put(&key, &entry);
        }
        Some(issuer) if *issuer == source_id => {}
        Some(_) => {
            let key = trustline_key(&source_id, &op.asset);
            let Some(mut entry) = st.load(&key)? else {
                return fail(PaymentResult::SrcNoTrust);
            };
            let line = trustline_mut(&mut entry)?;
            if !authorized(line) {
                return fail(PaymentResult::SrcNotAuthorized);
            }
            if !add_trustline_balance(line, -op.amount)? {
                return fail(PaymentResult::Underfunded);
            }
            st.put(&key, &entry);
        }
    }
    done()
}

/// Creates, changes the limit of, or (with a limit of 0) deletes the
/// source's trustline to a credit asset.
fn change_trust(
    op: &ChangeTrustOp,
    source_id: &AccountId,
    st: &mut Tracked,
    env: &Env,
) -> Result<Outcome> {
    let fail = |r| -> Result<Outcome> {
        Ok(Outcome::Failed(OperationResult::OpInner(
            OperationResultTr::ChangeTrust(r),
        )))
    };
    let done = || -> Result<Outcome> {
        Ok(Outcome::Done(
            OperationResultTr::ChangeTrust(ChangeTrustResult::Success),
            Vec::new(),
        ))
    };
    let Some(asset) = credit_asset(&op.line) else {
        bail!("Twin does not apply ChangeTrust to a liquidity pool share");
    };
    let issuer = issuer_of(&asset).ok_or_else(|| anyhow!("internal error: no issuer"))?;
    if issuer == source_id {
        return fail(ChangeTrustResult::SelfNotAllowed);
    }
    let key = trustline_key(source_id, &asset);

    if let Some(mut entry) = st.load(&key)? {
        let line = trustline_mut(&mut entry)?;
        let (buying, _) = trustline_liabilities(line);
        // The limit cannot drop below what the line holds or is buying.
        if op.limit < line.balance.saturating_add(buying) {
            return fail(ChangeTrustResult::InvalidLimit);
        }
        if op.limit == 0 {
            if pool_use_count(line) != 0 {
                return fail(ChangeTrustResult::CannotDelete);
            }
            let source_key = account_key(source_id);
            let mut source_entry = st.load(&source_key)?.ok_or_else(missing)?;
            release_reserve(st, &entry, &mut source_entry)?;
            st.put(&source_key, &source_entry);
            st.delete(&key);
        } else {
            if st.peek(&account_key(issuer))?.is_none() {
                return fail(ChangeTrustResult::NoIssuer);
            }
            line.limit = op.limit;
            st.put(&key, &entry);
        }
        return done();
    }

    if op.limit == 0 {
        return fail(ChangeTrustResult::InvalidLimit);
    }
    let Some(issuer_entry) = st.peek(&account_key(issuer))? else {
        return fail(ChangeTrustResult::NoIssuer);
    };
    // The new line is authorized unless the issuer requires authorization,
    // and can be clawed back if the issuer enabled clawback.
    let issuer_flags = account(&issuer_entry)?.flags;
    let mut flags = 0;
    if issuer_flags & AUTH_REQUIRED == 0 {
        flags |= AUTHORIZED;
    }
    if issuer_flags & AUTH_CLAWBACK_ENABLED != 0 {
        flags |= TRUSTLINE_CLAWBACK_ENABLED;
    }
    let source_key = account_key(source_id);
    let mut source_entry = st.load(&source_key)?.ok_or_else(missing)?;
    let source = account_mut(&mut source_entry)?;
    let (sponsoring, _) = sponsorship_counts(source);
    if source.num_sub_entries > SUBENTRY_LIMIT - 1
        || u64::from(sponsoring) + u64::from(source.num_sub_entries) + 1 > u64::from(u32::MAX)
    {
        return Ok(Outcome::Failed(OperationResult::OpTooManySubentries));
    }
    // The line is a subentry: the source must afford one more base reserve.
    if available_balance(source, env.base_reserve) < i64::from(env.base_reserve) {
        return fail(ChangeTrustResult::LowReserve);
    }
    source.num_sub_entries += 1;
    st.put(&source_key, &source_entry);
    st.create(
        key,
        LedgerEntryData::Trustline(TrustLineEntry {
            account_id: source_id.clone(),
            asset: trustline_asset(&asset),
            balance: 0,
            limit: op.limit,
            flags,
            ext: TrustLineEntryExt::V0,
        }),
    );
    done()
}

/// Releases the reserve a removed entry held
/// (removeEntryWithPossibleSponsorship): one subentry of its owner, and if
/// the entry was sponsored, one sponsored entry of the owner and one
/// sponsoring entry of the sponsor.
fn release_reserve(st: &mut Tracked, entry: &LedgerEntry, owner: &mut LedgerEntry) -> Result<()> {
    let invalid = || anyhow!("internal error: invalid sponsorship state");
    let owner = account_mut(owner)?;
    owner.num_sub_entries = owner.num_sub_entries.checked_sub(1).ok_or_else(invalid)?;
    let sponsor = match &entry.ext {
        LedgerEntryExt::V1(v1) => v1.sponsoring_id.0.clone(),
        LedgerEntryExt::V0 => None,
    };
    let Some(sponsor_id) = sponsor else {
        return Ok(());
    };
    if sponsor_id == owner.account_id {
        return Err(invalid());
    }
    let owner_v2 = extension_v2(owner).ok_or_else(invalid)?;
    owner_v2.num_sponsored = owner_v2.num_sponsored.checked_sub(1).ok_or_else(invalid)?;
    let sponsor_key = account_key(&sponsor_id);
    let mut sponsor_entry = st.load(&sponsor_key)?.ok_or_else(invalid)?;
    let sponsor_v2 = extension_v2(account_mut(&mut sponsor_entry)?).ok_or_else(invalid)?;
    sponsor_v2.num_sponsoring = sponsor_v2
        .num_sponsoring
        .checked_sub(1)
        .ok_or_else(invalid)?;
    st.put(&sponsor_key, &sponsor_entry);
    Ok(())
}

/// An operation's view of the state. Like stellar-core's LedgerTxn, it
/// records each entry the operation loads for writing: such an entry is
/// written back, stamped with this ledger, even if nothing changed.
struct Tracked<'s, 'a> {
    w: &'s mut Working<'a>,
    /// Each entry loaded for writing or created, in the order the operation
    /// first did so, with its value before the operation.
    touched: Vec<(LedgerKey, Option<LedgerEntry>)>,
}

impl<'s, 'a> Tracked<'s, 'a> {
    fn new(w: &'s mut Working<'a>) -> Self {
        Self {
            w,
            touched: Vec::new(),
        }
    }

    fn ledger_seq(&self) -> u32 {
        self.w.ledger_seq
    }

    /// Reads an entry without recording it (loadWithoutRecord).
    fn peek(&self, key: &LedgerKey) -> Result<Option<LedgerEntry>> {
        Ok(self.w.get(key)?.map(|e| (*e.entry).clone()))
    }

    /// Loads an entry for writing (LedgerTxn::load).
    fn load(&mut self, key: &LedgerKey) -> Result<Option<LedgerEntry>> {
        let entry = self.peek(key)?;
        if entry.is_some() && !self.touched.iter().any(|(k, _)| k == key) {
            self.touched.push((key.clone(), entry.clone()));
        }
        Ok(entry)
    }

    fn put(&mut self, key: &LedgerKey, entry: &LedgerEntry) {
        self.w
            .put(key.clone(), entry.data.clone(), entry.ext.clone(), None);
    }

    fn create(&mut self, key: LedgerKey, data: LedgerEntryData) {
        self.touched.push((key.clone(), None));
        self.w.put(key, data, LedgerEntryExt::V0, None);
    }

    fn delete(&mut self, key: &LedgerKey) {
        self.w.delete(key.clone());
    }

    /// Writes back what the operation loaded, and returns its changes.
    fn finish(self) -> Result<Vec<LedgerEntryChange>> {
        let Tracked { w, touched } = self;
        let mut out = Vec::new();
        for (key, before) in &touched {
            if let Some(e) = w.get(key)? {
                w.put(key.clone(), e.entry.data.clone(), e.entry.ext.clone(), None);
            }
            let after = w.get(key)?.map(|e| (*e.entry).clone());
            out.extend(changes(key, before.as_ref(), after.as_ref()));
        }
        Ok(out)
    }
}

fn missing() -> anyhow::Error {
    anyhow!("internal error: an account checked to exist is missing")
}

fn account(entry: &LedgerEntry) -> Result<&AccountEntry> {
    match &entry.data {
        LedgerEntryData::Account(a) => Ok(a),
        _ => Err(anyhow!("internal error: not an account entry")),
    }
}

fn account_mut(entry: &mut LedgerEntry) -> Result<&mut AccountEntry> {
    match &mut entry.data {
        LedgerEntryData::Account(a) => Ok(a),
        _ => Err(anyhow!("internal error: not an account entry")),
    }
}

fn trustline_mut(entry: &mut LedgerEntry) -> Result<&mut TrustLineEntry> {
    match &mut entry.data {
        LedgerEntryData::Trustline(t) => Ok(t),
        _ => Err(anyhow!("internal error: not a trustline entry")),
    }
}

fn extension_v2(account: &mut AccountEntry) -> Option<&mut AccountEntryExtensionV2> {
    match &mut account.ext {
        AccountEntryExt::V1(v1) => match &mut v1.ext {
            AccountEntryExtensionV1Ext::V2(v2) => Some(v2),
            AccountEntryExtensionV1Ext::V0 => None,
        },
        AccountEntryExt::V0 => None,
    }
}

/// An account's buying and selling liabilities.
fn account_liabilities(account: &AccountEntry) -> (i64, i64) {
    match &account.ext {
        AccountEntryExt::V1(v1) => (v1.liabilities.buying, v1.liabilities.selling),
        AccountEntryExt::V0 => (0, 0),
    }
}

/// How many entries an account sponsors, and how many of its own are
/// sponsored.
fn sponsorship_counts(account: &AccountEntry) -> (u32, u32) {
    if let AccountEntryExt::V1(v1) = &account.ext {
        if let AccountEntryExtensionV1Ext::V2(v2) = &v1.ext {
            return (v2.num_sponsoring, v2.num_sponsored);
        }
    }
    (0, 0)
}

/// The balance an account must keep (getMinBalance).
fn min_balance(account: &AccountEntry, base_reserve: u32) -> i64 {
    let (sponsoring, sponsored) = sponsorship_counts(account);
    let entries =
        2 + i64::from(account.num_sub_entries) + i64::from(sponsoring) - i64::from(sponsored);
    entries * i64::from(base_reserve)
}

/// `balance + delta` if it stays within 0 and `max` (stellar-core's
/// addBalance on a plain balance).
fn add(balance: i64, delta: i64, max: i64) -> Option<i64> {
    if delta < -balance || max - balance < delta {
        None
    } else {
        Some(balance + delta)
    }
}

/// Adds `delta` to an account's balance if it stays above the reserve and
/// selling liabilities, and leaves room for buying liabilities.
fn add_account_balance(account: &mut AccountEntry, delta: i64, base_reserve: u32) -> bool {
    if delta == 0 {
        return true;
    }
    let Some(balance) = add(account.balance, delta, i64::MAX) else {
        return false;
    };
    let (buying, selling) = account_liabilities(account);
    if delta < 0 && balance - min_balance(account, base_reserve) < selling {
        return false;
    }
    if balance > i64::MAX - buying {
        return false;
    }
    account.balance = balance;
    true
}

/// A trustline's buying and selling liabilities.
fn trustline_liabilities(line: &TrustLineEntry) -> (i64, i64) {
    match &line.ext {
        TrustLineEntryExt::V1(v1) => (v1.liabilities.buying, v1.liabilities.selling),
        TrustLineEntryExt::V0 => (0, 0),
    }
}

fn pool_use_count(line: &TrustLineEntry) -> i32 {
    match &line.ext {
        TrustLineEntryExt::V1(v1) => match &v1.ext {
            TrustLineEntryV1Ext::V2(v2) => v2.liquidity_pool_use_count,
            TrustLineEntryV1Ext::V0 => 0,
        },
        TrustLineEntryExt::V0 => 0,
    }
}

fn authorized(line: &TrustLineEntry) -> bool {
    line.flags & AUTHORIZED != 0
}

/// Adds `delta` to a trustline's balance if it stays within the limit,
/// above selling liabilities, and leaves room for buying liabilities.
fn add_trustline_balance(line: &mut TrustLineEntry, delta: i64) -> Result<bool> {
    if delta == 0 {
        return Ok(true);
    }
    if line.flags & (AUTHORIZED | AUTHORIZED_TO_MAINTAIN_LIABILITIES) == 0 {
        bail!("internal error: balance change on an unauthorized trustline");
    }
    let Some(balance) = add(line.balance, delta, line.limit) else {
        return Ok(false);
    };
    let (buying, selling) = trustline_liabilities(line);
    if balance < selling || balance > line.limit - buying {
        return Ok(false);
    }
    line.balance = balance;
    Ok(true)
}

/// The asset a ChangeTrust line names, unless it is native or a pool share.
fn credit_asset(line: &ChangeTrustAsset) -> Option<Asset> {
    match line {
        ChangeTrustAsset::CreditAlphanum4(a) => Some(Asset::CreditAlphanum4(a.clone())),
        ChangeTrustAsset::CreditAlphanum12(a) => Some(Asset::CreditAlphanum12(a.clone())),
        ChangeTrustAsset::Native | ChangeTrustAsset::PoolShare(_) => None,
    }
}

fn issuer_of(asset: &Asset) -> Option<&AccountId> {
    match asset {
        Asset::Native => None,
        Asset::CreditAlphanum4(a) => Some(&a.issuer),
        Asset::CreditAlphanum12(a) => Some(&a.issuer),
    }
}

fn trustline_asset(asset: &Asset) -> TrustLineAsset {
    match asset {
        Asset::Native => TrustLineAsset::Native,
        Asset::CreditAlphanum4(a) => TrustLineAsset::CreditAlphanum4(a.clone()),
        Asset::CreditAlphanum12(a) => TrustLineAsset::CreditAlphanum12(a.clone()),
    }
}

pub fn trustline_key(account: &AccountId, asset: &Asset) -> LedgerKey {
    LedgerKey::Trustline(LedgerKeyTrustLine {
        account_id: account.clone(),
        asset: trustline_asset(asset),
    })
}

/// The Stellar Asset Contract of `asset`, which its events are attributed
/// to.
pub fn asset_contract(network_id: [u8; 32], asset: &Asset) -> Result<ContractId> {
    let preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
        network_id: Hash(network_id),
        contract_id_preimage: ContractIdPreimage::Asset(asset.clone()),
    });
    Ok(ContractId(Hash(sha256(&preimage.to_xdr(XDR_LIMITS)?))))
}

/// The asset's SEP-11 name: `native`, or its code and issuer.
fn sep11(asset: &Asset) -> String {
    let (code, issuer): (&[u8], _) = match asset {
        Asset::Native => return "native".to_string(),
        Asset::CreditAlphanum4(a) => (&a.asset_code.0, &a.issuer),
        Asset::CreditAlphanum12(a) => (&a.asset_code.0, &a.issuer),
    };
    let code: Vec<u8> = code.iter().copied().take_while(|b| *b != 0).collect();
    format!("{}:{issuer}", String::from_utf8_lossy(&code))
}

fn muxed_address(account: &MuxedAccount) -> ScAddress {
    match account {
        MuxedAccount::Ed25519(k) => {
            ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(k.clone())))
        }
        MuxedAccount::MuxedEd25519(m) => ScAddress::MuxedAccount(MuxedEd25519Account {
            id: m.id,
            ed25519: m.ed25519.clone(),
        }),
    }
}

/// The address as an event topic shows it: without a muxed ID.
fn topic_address(address: &ScAddress) -> ScVal {
    ScVal::Address(match address {
        ScAddress::MuxedAccount(m) => ScAddress::Account(AccountId(
            PublicKey::PublicKeyTypeEd25519(m.ed25519.clone()),
        )),
        other => other.clone(),
    })
}

fn is_account(address: &ScAddress, id: &AccountId) -> bool {
    match address {
        ScAddress::Account(a) => a == id,
        ScAddress::MuxedAccount(m) => {
            AccountId(PublicKey::PublicKeyTypeEd25519(m.ed25519.clone())) == *id
        }
        _ => false,
    }
}

fn amount_val(amount: i64) -> ScVal {
    ScVal::I128(Int128Parts {
        hi: if amount < 0 { -1 } else { 0 },
        lo: amount as u64,
    })
}

fn symbol(s: &str) -> Result<ScVal> {
    Ok(ScVal::Symbol(ScSymbol(s.try_into()?)))
}

/// What a transfer or mint carries (getPossibleMuxedData): the amount, or,
/// when the recipient is a muxed account or the transaction has a memo, a
/// map of the amount and the muxed ID or memo.
fn transfer_data(to: &ScAddress, amount: i64, memo: &Memo) -> Result<ScVal> {
    let id = match (to, memo) {
        (ScAddress::MuxedAccount(m), _) => ScVal::U64(m.id),
        (ScAddress::Account(_), Memo::Text(t)) => ScVal::String(ScString(t.to_vec().try_into()?)),
        (ScAddress::Account(_), Memo::Id(id)) => ScVal::U64(*id),
        (ScAddress::Account(_), Memo::Hash(h) | Memo::Return(h)) => {
            ScVal::Bytes(ScBytes(h.0.to_vec().try_into()?))
        }
        _ => return Ok(amount_val(amount)),
    };
    let entries = vec![
        ScMapEntry {
            key: symbol("amount")?,
            val: amount_val(amount),
        },
        ScMapEntry {
            key: symbol("to_muxed_id")?,
            val: id,
        },
    ];
    Ok(ScVal::Map(Some(ScMap(entries.try_into()?))))
}

/// The event for `amount` of `asset` moving from one address to another
/// (eventForTransferWithIssuerCheck): a mint when the issuer pays, a burn
/// when the issuer is paid, a transfer otherwise.
fn transfer_event(
    env: &Env,
    asset: &Asset,
    from: &ScAddress,
    to: &ScAddress,
    amount: i64,
) -> Result<ContractEvent> {
    let issuer = issuer_of(asset);
    let from_issuer = issuer.is_some_and(|i| is_account(from, i));
    let to_issuer = issuer.is_some_and(|i| is_account(to, i));
    let name = ScVal::String(ScString(sep11(asset).try_into()?));
    let (topics, data) = if from_issuer && !to_issuer {
        (
            vec![symbol("mint")?, topic_address(to), name],
            transfer_data(to, amount, env.memo)?,
        )
    } else if to_issuer && !from_issuer {
        (
            vec![symbol("burn")?, topic_address(from), name],
            amount_val(amount),
        )
    } else {
        (
            vec![
                symbol("transfer")?,
                topic_address(from),
                topic_address(to),
                name,
            ],
            transfer_data(to, amount, env.memo)?,
        )
    };
    Ok(ContractEvent {
        ext: ExtensionPoint::V0,
        contract_id: Some(asset_contract(env.network_id, asset)?),
        type_: ContractEventType::Contract,
        body: ContractEventBody::V0(ContractEventV0 {
            topics: topics.try_into()?,
            data,
        }),
    })
}
