//! The classic operations, as stellar-core 30 applies them, with the CAP-67
//! events it emits:
//!
//! * [`accounts`]: creating, configuring and merging accounts, their data
//!   entries and sequence numbers;
//! * [`trust`]: trustlines, and what an asset's issuer can do to them;
//! * [`offers`]: payments, offers and path payments;
//! * [`pools`]: liquidity pools;
//! * [`balances`]: claimable balances;
//! * [`sponsorship`]: who pays an entry's reserve.
//!
//! Each operation works on a [`Tracked`] copy of the state, which is kept
//! only if the operation succeeds.
//!
//! One difference from stellar-core, invisible to results and state:
//! stellar-core lists an operation's ledger changes in hash-map order,
//! which differs from node to node. Twin lists them in the order the
//! operation first touched each entry.

pub mod accounts;
pub mod balances;
pub mod entries;
pub mod events;
pub mod exchange;
pub mod offers;
pub mod pools;
pub mod sponsorship;
pub mod tracked;
pub mod trust;

use super::frame::{account_of, Frame};
use super::validate::{account_key, asset_valid};
use super::working::Working;
use anyhow::Result;
use entries::issuer_of;
pub use entries::{holding_key, offer_key, trustline_key};
pub use events::asset_contract;
use offers::{as_buy, Terms};
use soroban_env_host::xdr::{
    AccountId, Asset, BeginSponsoringFutureReservesResult, BumpSequenceResult, ChangeTrustAsset,
    ContractEvent, CreateAccountResult, ExtensionPoint, InnerTransactionResultResult,
    LedgerEntryChanges, LedgerKey, LiquidityPoolParameters, ManageBuyOfferResult, ManageDataResult,
    ManageSellOfferResult, Memo, MuxedAccount, Operation, OperationBody, OperationMetaV2,
    OperationResult, OperationResultTr, PathPaymentStrictReceiveResult,
    PathPaymentStrictSendResult, PaymentResult, RevokeSponsorshipOp, RevokeSponsorshipResult,
    ScAddress, SequenceNumber, TrustLineAsset,
};
use tracked::{Carried, Step, Stop, Tracked};

/// Header flags that stop deposits to and withdrawals from liquidity pools.
const DEPOSIT_DISABLED: u32 = 0x2;
const WITHDRAWAL_DISABLED: u32 = 0x4;

/// What the classic operations need besides the state.
pub struct Env<'a> {
    pub network_id: [u8; 32],
    /// The ledger's base reserve, in stroops.
    pub base_reserve: u32,
    pub close_time: u64,
    /// What the network has disabled about liquidity pools (LedgerHeaderFlags).
    pub pool_flags: u32,
    /// The entries the network has frozen.
    pub frozen: &'a [LedgerKey],
    /// The transaction's memo, which transfer events can carry.
    pub memo: &'a Memo,
}

impl Env<'_> {
    pub fn is_frozen(&self, key: &LedgerKey) -> bool {
        self.frozen.contains(key)
    }
}

/// Where an operation runs.
pub struct Op {
    pub source: AccountId,
    /// The source as the transaction names it.
    pub muxed_source: MuxedAccount,
    pub tx_source: AccountId,
    pub tx_seq: SequenceNumber,
    /// The operation's place in the transaction.
    pub index: u32,
}

impl Op {
    fn of(frame: &Frame, op: &Operation, index: u32) -> Self {
        Self {
            source: frame.op_source(op),
            muxed_source: op
                .source_account
                .clone()
                .unwrap_or_else(|| frame.tx.source_account.clone()),
            tx_source: frame.source(),
            tx_seq: frame.tx.seq_num.clone(),
            index,
        }
    }

    pub fn address(&self) -> ScAddress {
        events::muxed_address(&self.muxed_source)
    }
}

/// An operation that succeeded.
pub struct Done {
    pub result: OperationResultTr,
    pub events: Vec<ContractEvent>,
}

impl Done {
    /// One that emits nothing.
    pub fn quietly(result: OperationResultTr) -> Self {
        Self {
            result,
            events: Vec::new(),
        }
    }
}

/// The two assets an operation trades on the order book, one pair for each
/// trade: what is sent, then what is received.
pub fn trades(body: &OperationBody) -> Vec<(&Asset, &Asset)> {
    fn hops<'a>(
        send: &'a Asset,
        path: &'a [Asset],
        receive: &'a Asset,
    ) -> Vec<(&'a Asset, &'a Asset)> {
        let stops: Vec<&Asset> = [send].into_iter().chain(path).chain([receive]).collect();
        let pairs = stops.windows(2).map(|w| (w[0], w[1]));
        pairs.filter(|(a, b)| a != b).collect()
    }
    match body {
        OperationBody::PathPaymentStrictReceive(p) => hops(&p.send_asset, &p.path, &p.dest_asset),
        OperationBody::PathPaymentStrictSend(p) => hops(&p.send_asset, &p.path, &p.dest_asset),
        body => terms(body).and_then(|t| t.pair()).into_iter().collect(),
    }
}

fn terms(body: &OperationBody) -> Option<Terms<'_>> {
    Some(match body {
        OperationBody::ManageSellOffer(o) => Terms::sell(o),
        OperationBody::ManageBuyOffer(o) => Terms::buy(o),
        OperationBody::CreatePassiveSellOffer(o) => Terms::passive(o),
        _ => return None,
    })
}

/// A classic operation's own rules (isOpSupported and doCheckValid), and the
/// result it fails with. `source` is the operation's source account.
pub fn check_op(op: &Operation, source: &AccountId, pool_flags: u32) -> Option<OperationResult> {
    use OperationBody as B;
    use OperationResultTr as R;
    let unless = |valid: bool, otherwise: OperationResultTr| (!valid).then_some(otherwise);
    let failed = match &op.body {
        B::CreateAccount(c) => unless(
            c.starting_balance >= 0 && c.destination != *source,
            R::CreateAccount(CreateAccountResult::Malformed),
        ),
        B::Payment(p) => unless(
            p.amount > 0 && asset_valid(&p.asset),
            R::Payment(PaymentResult::Malformed),
        ),
        B::PathPaymentStrictReceive(p) => unless(
            offers::check_path(
                &p.send_asset,
                &p.dest_asset,
                &p.path,
                p.send_max,
                p.dest_amount,
            ),
            R::PathPaymentStrictReceive(PathPaymentStrictReceiveResult::Malformed),
        ),
        B::PathPaymentStrictSend(p) => unless(
            offers::check_path(
                &p.send_asset,
                &p.dest_asset,
                &p.path,
                p.send_amount,
                p.dest_min,
            ),
            R::PathPaymentStrictSend(PathPaymentStrictSendResult::Malformed),
        ),
        B::ManageSellOffer(_) | B::CreatePassiveSellOffer(_) => unless(
            terms(&op.body).is_some_and(|t| t.valid()),
            R::ManageSellOffer(ManageSellOfferResult::Malformed),
        ),
        B::ManageBuyOffer(_) => unless(
            terms(&op.body).is_some_and(|t| t.valid()),
            R::ManageBuyOffer(ManageBuyOfferResult::Malformed),
        ),
        B::SetOptions(o) => accounts::check_options(o, source).err().map(R::SetOptions),
        B::ChangeTrust(c) => trust::check_change(c, source).err().map(R::ChangeTrust),
        B::AllowTrust(a) => trust::check_allow(a, source).err().map(R::AllowTrust),
        B::AccountMerge(destination) => unless(
            account_of(destination) != *source,
            R::AccountMerge(soroban_env_host::xdr::AccountMergeResult::Malformed),
        ),
        // Not since protocol 12.
        B::Inflation => return Some(OperationResult::OpNotSupported),
        B::ManageData(d) => unless(
            !d.data_name.is_empty() && accounts::printable(&d.data_name),
            R::ManageData(ManageDataResult::InvalidName),
        ),
        B::BumpSequence(b) => unless(
            b.bump_to.0 >= 0,
            R::BumpSequence(BumpSequenceResult::BadSeq),
        ),
        B::CreateClaimableBalance(c) => balances::check_create(c)
            .err()
            .map(R::CreateClaimableBalance),
        B::BeginSponsoringFutureReserves(b) => unless(
            b.sponsored_id != *source,
            R::BeginSponsoringFutureReserves(BeginSponsoringFutureReservesResult::Malformed),
        ),
        B::RevokeSponsorship(r) => unless(
            match r {
                RevokeSponsorshipOp::LedgerEntry(key) => revocable(key),
                RevokeSponsorshipOp::Signer(_) => true,
            },
            R::RevokeSponsorship(RevokeSponsorshipResult::Malformed),
        ),
        B::Clawback(c) => trust::check_clawback(c, source).err().map(R::Clawback),
        B::SetTrustLineFlags(s) => trust::check_set_flags(s, source)
            .err()
            .map(R::SetTrustLineFlags),
        B::LiquidityPoolDeposit(d) => {
            if pool_flags & DEPOSIT_DISABLED != 0 {
                return Some(OperationResult::OpNotSupported);
            }
            pools::check_deposit(d).err().map(R::LiquidityPoolDeposit)
        }
        B::LiquidityPoolWithdraw(w) => {
            if pool_flags & WITHDRAWAL_DISABLED != 0 {
                return Some(OperationResult::OpNotSupported);
            }
            pools::check_withdraw(w).err().map(R::LiquidityPoolWithdraw)
        }
        B::ClaimClaimableBalance(_)
        | B::EndSponsoringFutureReserves
        | B::ClawbackClaimableBalance(_)
        | B::InvokeHostFunction(_)
        | B::ExtendFootprintTtl(_)
        | B::RestoreFootprint(_) => None,
    };
    failed.map(OperationResult::OpInner)
}

/// Whether `key` names an entry whose reserve can change hands.
fn revocable(key: &LedgerKey) -> bool {
    match key {
        LedgerKey::Account(_) | LedgerKey::ClaimableBalance(_) => true,
        LedgerKey::Trustline(t) => match &t.asset {
            TrustLineAsset::Native => false,
            TrustLineAsset::PoolShare(_) => true,
            TrustLineAsset::CreditAlphanum4(a) => {
                asset_valid(&Asset::CreditAlphanum4(a.clone())) && a.issuer != t.account_id
            }
            TrustLineAsset::CreditAlphanum12(a) => {
                asset_valid(&Asset::CreditAlphanum12(a.clone())) && a.issuer != t.account_id
            }
        },
        LedgerKey::Offer(o) => o.offer_id > 0,
        LedgerKey::Data(d) => !d.data_name.is_empty() && accounts::printable(&d.data_name),
        _ => false,
    }
}

/// An account's trustline to `asset`, unless it is lumens.
fn line(account: &AccountId, asset: &Asset) -> Option<LedgerKey> {
    (*asset != Asset::Native).then(|| trustline_key(account, asset))
}

/// The entries a classic operation reads or writes that a freeze can cover
/// (doesAccessFrozenKey), besides its source account. `source` is the
/// operation's source account.
pub fn frozen_keys(op: &Operation, source: &AccountId) -> Vec<LedgerKey> {
    use OperationBody as B;
    let paid = |send: &Asset, receive: &Asset, destination: &MuxedAccount| {
        let id = account_of(destination);
        let into = line(&id, receive).unwrap_or_else(|| account_key(&id));
        line(source, send).into_iter().chain([into]).collect()
    };
    match &op.body {
        B::CreateAccount(c) => vec![account_key(&c.destination)],
        B::Payment(p) => paid(&p.asset, &p.asset, &p.destination),
        B::PathPaymentStrictReceive(p) => paid(&p.send_asset, &p.dest_asset, &p.destination),
        B::PathPaymentStrictSend(p) => paid(&p.send_asset, &p.dest_asset, &p.destination),
        B::ManageSellOffer(_) | B::ManageBuyOffer(_) | B::CreatePassiveSellOffer(_) => {
            terms(&op.body)
                .into_iter()
                .flat_map(|t| t.assets())
                .filter_map(|a| line(source, a))
                .collect()
        }
        B::ChangeTrust(ct) => trust::credit_asset(&ct.line)
            .and_then(|a| line(source, &a))
            .into_iter()
            .collect(),
        B::AllowTrust(a) => vec![trustline_key(
            &a.trustor,
            &trust::allowed_asset(&a.asset, source),
        )],
        B::SetTrustLineFlags(s) => line(&s.trustor, &s.asset).into_iter().collect(),
        B::Clawback(c) => line(&account_of(&c.from), &c.asset).into_iter().collect(),
        B::AccountMerge(destination) => vec![account_key(&account_of(destination))],
        B::CreateClaimableBalance(c) => line(source, &c.asset).into_iter().collect(),
        B::RevokeSponsorship(RevokeSponsorshipOp::LedgerEntry(key)) => vec![key.clone()],
        B::RevokeSponsorship(RevokeSponsorshipOp::Signer(s)) => vec![account_key(&s.account_id)],
        _ => Vec::new(),
    }
}

/// The entries an operation may read that can be told from the operation
/// alone: a superset of [`frozen_keys`].
pub fn reads(op: &Operation, source: &AccountId) -> Vec<LedgerKey> {
    use OperationBody as B;
    let mut keys = vec![account_key(source)];
    let mut assets: Vec<Asset> = Vec::new();
    match &op.body {
        B::CreateAccount(c) => keys.push(account_key(&c.destination)),
        B::Payment(p) => {
            keys.push(account_key(&account_of(&p.destination)));
            assets.push(p.asset.clone());
        }
        B::PathPaymentStrictReceive(p) => keys.push(account_key(&account_of(&p.destination))),
        B::PathPaymentStrictSend(p) => keys.push(account_key(&account_of(&p.destination))),
        B::ManageSellOffer(_) | B::ManageBuyOffer(_) | B::CreatePassiveSellOffer(_) => {
            let id = terms(&op.body).map_or(0, |t| t.offer_id());
            if id > 0 {
                keys.push(offer_key(source, id));
            }
        }
        B::SetOptions(o) => keys.extend(o.inflation_dest.iter().map(account_key)),
        B::ChangeTrust(ct) => match &ct.line {
            ChangeTrustAsset::PoolShare(parameters) => {
                let LiquidityPoolParameters::LiquidityPoolConstantProduct(p) = parameters;
                keys.extend(
                    [&p.asset_a, &p.asset_b]
                        .into_iter()
                        .filter_map(|a| line(source, a)),
                );
                if let Ok(id) = pools::pool_id(parameters) {
                    keys.extend([pools::key(&id), pools::share_key(source, &id)]);
                }
            }
            line => assets.extend(trust::credit_asset(line)),
        },
        B::ManageData(d) => keys.push(accounts::data_key(source, &d.data_name)),
        B::ClaimClaimableBalance(c) => keys.push(balances::key(&c.balance_id)),
        B::ClawbackClaimableBalance(c) => keys.push(balances::key(&c.balance_id)),
        B::LiquidityPoolDeposit(d) => {
            let id = &d.liquidity_pool_id;
            keys.extend([pools::key(id), pools::share_key(source, id)]);
        }
        B::LiquidityPoolWithdraw(w) => {
            let id = &w.liquidity_pool_id;
            keys.extend([pools::key(id), pools::share_key(source, id)]);
        }
        _ => {}
    }
    if let B::PathPaymentStrictReceive(_) | B::PathPaymentStrictSend(_) = &op.body {
        // Each hop compares the order book with the pool of its two assets.
        let pools = trades(&op.body)
            .into_iter()
            .map(|(a, b)| pools::pool_of(a, b));
        keys.extend(pools.flatten().map(|id| pools::key(&id)));
    }
    keys.extend(assets.iter().filter_map(issuer_of).map(account_key));
    keys.extend(frozen_keys(op, source));
    keys
}

/// The operations' results, and their meta when they all succeeded.
pub struct Applied {
    pub code: InnerTransactionResultResult,
    pub op_metas: Vec<OperationMetaV2>,
    /// The last offer ID the network has given out after it.
    pub id_pool: u64,
}

/// Applies a classic transaction's operations in order
/// (TransactionFrame::applyOperations). Each runs on the state the ones
/// before it left; one that fails leaves nothing behind, and the rest still
/// run, so each reports its own result. `w` keeps the changes only if
/// every operation succeeded.
pub fn apply_ops(frame: &Frame, w: &mut Working, env: &Env, id_pool: u64) -> Result<Applied> {
    let mut tx_w = w.fork();
    let mut carried = Carried {
        id_pool,
        ..Default::default()
    };
    let mut results = Vec::new();
    let mut op_metas = Vec::new();
    let mut success = true;
    for (i, op) in frame.operations().iter().enumerate() {
        let mut st = Tracked::new(tx_w.fork(), env, carried.clone());
        let cx = Op::of(frame, op, i as u32);
        match apply_op(op, &cx, &mut st) {
            Ok(done) => {
                let (after, passed_on, changes) = st.finish()?;
                // Meta is kept only while every operation so far succeeded.
                if success {
                    op_metas.push(OperationMetaV2 {
                        ext: ExtensionPoint::V0,
                        changes: LedgerEntryChanges(changes.try_into()?),
                        events: done.events.try_into()?,
                    });
                }
                (tx_w, carried) = (after, passed_on);
                results.push(OperationResult::OpInner(done.result));
            }
            Err(Stop::Failed(result)) => {
                success = false;
                results.push(*result);
            }
            Err(Stop::Broken(e)) => return Err(e),
        }
    }
    let failed = |code| Applied {
        code,
        op_metas: Vec::new(),
        id_pool,
    };
    if !success {
        return Ok(failed(InnerTransactionResultResult::TxFailed(
            results.try_into()?,
        )));
    }
    // Every sponsorship that began must have ended.
    if !carried.sponsors.is_empty() {
        return Ok(failed(InnerTransactionResultResult::TxBadSponsorship));
    }
    *w = tx_w;
    Ok(Applied {
        code: InnerTransactionResultResult::TxSuccess(results.try_into()?),
        op_metas,
        id_pool: carried.id_pool,
    })
}

/// One operation (OperationFrame::apply): its source must exist now, since
/// an earlier operation may have created it, then it runs.
fn apply_op(op: &Operation, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use OperationBody as B;
    if st.peek(&account_key(&cx.source))?.is_none() {
        return Err(OperationResult::OpNoAccount.into());
    }
    if let Some(r) = check_op(op, &cx.source, st.env.pool_flags) {
        return Err(r.into());
    }
    match &op.body {
        B::CreateAccount(o) => accounts::create(o, cx, st),
        B::Payment(o) => offers::pay(o, cx, st),
        B::PathPaymentStrictReceive(o) => offers::strict_receive(o, cx, st),
        B::PathPaymentStrictSend(o) => offers::strict_send(o, cx, st),
        // stellar-core gives a passive offer a sell offer's result.
        B::ManageSellOffer(_) | B::CreatePassiveSellOffer(_) => {
            manage(op, OperationResultTr::ManageSellOffer, cx, st)
        }
        B::ManageBuyOffer(_) => {
            manage(op, |r| OperationResultTr::ManageBuyOffer(as_buy(r)), cx, st)
        }
        B::SetOptions(o) => accounts::set_options(o, cx, st),
        B::ChangeTrust(o) => trust::change(o, cx, st),
        B::AllowTrust(o) => trust::allow(o, cx, st),
        B::AccountMerge(destination) => accounts::merge(destination, cx, st),
        B::ManageData(o) => accounts::manage_data(o, cx, st),
        B::BumpSequence(o) => accounts::bump_sequence(o, cx, st),
        B::CreateClaimableBalance(o) => balances::create(o, cx, st),
        B::ClaimClaimableBalance(o) => balances::claim(o, cx, st),
        B::ClawbackClaimableBalance(o) => balances::clawback(o, cx, st),
        B::BeginSponsoringFutureReserves(o) => sponsorship::begin(o, cx, st),
        B::EndSponsoringFutureReserves => sponsorship::end(cx, st),
        B::RevokeSponsorship(o) => sponsorship::revoke(o, cx, st),
        B::Clawback(o) => trust::clawback(o, st),
        B::SetTrustLineFlags(o) => trust::set_line_flags(o, cx, st),
        B::LiquidityPoolDeposit(o) => pools::deposit(o, cx, st),
        B::LiquidityPoolWithdraw(o) => pools::withdraw(o, cx, st),
        B::Inflation
        | B::InvokeHostFunction(_)
        | B::ExtendFootprintTtl(_)
        | B::RestoreFootprint(_) => Err(OperationResult::OpNotSupported.into()),
    }
}

fn manage(
    op: &Operation,
    result: fn(ManageSellOfferResult) -> OperationResultTr,
    cx: &Op,
    st: &mut Tracked,
) -> Step<Done> {
    match terms(&op.body) {
        Some(terms) => offers::manage(&terms, result, cx, st),
        None => Err(OperationResult::OpNotSupported.into()),
    }
}
