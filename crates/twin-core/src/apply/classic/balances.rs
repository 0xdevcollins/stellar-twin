//! The operations on claimable balances.

use super::entries::{account, issuer_of, trustline_key, AUTH_CLAWBACK_ENABLED};
use super::tracked::{new_entry, require, Step, Tracked};
use super::{events, sponsorship, Done, Op};
use crate::apply::validate::{account_key, asset_valid};
use crate::chain::sha256;
use crate::XDR_LIMITS;
use anyhow::{anyhow, Result};
use soroban_env_host::xdr::{
    AccountId, Asset, ClaimClaimableBalanceOp, ClaimClaimableBalanceResult, ClaimPredicate,
    ClaimableBalanceEntry, ClaimableBalanceEntryExt, ClaimableBalanceEntryExtensionV1,
    ClaimableBalanceEntryExtensionV1Ext, ClaimableBalanceId, Claimant, ClaimantV0,
    ClawbackClaimableBalanceOp, ClawbackClaimableBalanceResult, CreateClaimableBalanceOp,
    CreateClaimableBalanceResult, Hash, HashIdPreimage, HashIdPreimageOperationId, LedgerEntry,
    LedgerEntryData, LedgerKey, LedgerKeyClaimableBalance, OperationResultTr, ScAddress, WriteXdr,
};
use std::collections::BTreeSet;

/// The flag of a balance its asset's issuer can take back.
const CLAWBACK_ENABLED: u32 = 0x1;

pub fn key(id: &ClaimableBalanceId) -> LedgerKey {
    LedgerKey::ClaimableBalance(LedgerKeyClaimableBalance {
        balance_id: id.clone(),
    })
}

pub fn check_create(op: &CreateClaimableBalanceOp) -> Result<(), CreateClaimableBalanceResult> {
    let claimants: Vec<&ClaimantV0> = op.claimants.iter().map(v0).collect();
    let distinct: BTreeSet<&AccountId> = claimants.iter().map(|c| &c.destination).collect();
    let valid = asset_valid(&op.asset)
        && op.amount > 0
        && !claimants.is_empty()
        && distinct.len() == claimants.len()
        && claimants.iter().all(|c| well_formed(&c.predicate, 1));
    if valid {
        Ok(())
    } else {
        Err(CreateClaimableBalanceResult::Malformed)
    }
}

fn v0(claimant: &Claimant) -> &ClaimantV0 {
    let Claimant::ClaimantTypeV0(c) = claimant;
    c
}

fn well_formed(predicate: &ClaimPredicate, depth: u32) -> bool {
    let all = |ps: &[ClaimPredicate]| ps.len() == 2 && ps.iter().all(|p| well_formed(p, depth + 1));
    depth <= 4
        && match predicate {
            ClaimPredicate::Unconditional => true,
            ClaimPredicate::And(ps) | ClaimPredicate::Or(ps) => all(ps),
            ClaimPredicate::Not(p) => p.as_ref().is_some_and(|p| well_formed(p, depth + 1)),
            ClaimPredicate::BeforeAbsoluteTime(t) | ClaimPredicate::BeforeRelativeTime(t) => {
                *t >= 0
            }
        }
}

/// A predicate as the entry keeps it: a time after the balance was created
/// becomes a time of day.
fn fixed(predicate: &ClaimPredicate, close_time: u64) -> Result<ClaimPredicate> {
    let both = |ps: &[ClaimPredicate]| -> Result<Vec<ClaimPredicate>> {
        ps.iter().map(|p| fixed(p, close_time)).collect()
    };
    Ok(match predicate {
        ClaimPredicate::And(ps) => ClaimPredicate::And(both(ps)?.try_into()?),
        ClaimPredicate::Or(ps) => ClaimPredicate::Or(both(ps)?.try_into()?),
        ClaimPredicate::Not(Some(p)) => ClaimPredicate::Not(Some(Box::new(fixed(p, close_time)?))),
        ClaimPredicate::BeforeRelativeTime(t) => {
            let now = i64::try_from(close_time).unwrap_or(i64::MAX);
            ClaimPredicate::BeforeAbsoluteTime(now.saturating_add(*t))
        }
        other => other.clone(),
    })
}

/// Whether a stored predicate allows a claim now.
fn holds(predicate: &ClaimPredicate, close_time: u64) -> Result<bool> {
    let each = |ps: &[ClaimPredicate]| -> Result<Vec<bool>> {
        ps.iter().map(|p| holds(p, close_time)).collect()
    };
    Ok(match predicate {
        ClaimPredicate::Unconditional => true,
        ClaimPredicate::And(ps) => each(ps)?.into_iter().all(|h| h),
        ClaimPredicate::Or(ps) => each(ps)?.into_iter().any(|h| h),
        ClaimPredicate::Not(Some(p)) => !holds(p, close_time)?,
        ClaimPredicate::BeforeAbsoluteTime(t) => *t as u64 > close_time,
        ClaimPredicate::Not(None) | ClaimPredicate::BeforeRelativeTime(_) => {
            return Err(anyhow!("internal error: invalid claim predicate"))
        }
    })
}

/// A balance that `claimants` can claim.
pub fn new_balance(
    balance_id: ClaimableBalanceId,
    claimants: Vec<Claimant>,
    asset: &Asset,
    amount: i64,
    claws_back: bool,
) -> Result<LedgerEntry> {
    let ext = if claws_back {
        ClaimableBalanceEntryExt::V1(ClaimableBalanceEntryExtensionV1 {
            ext: ClaimableBalanceEntryExtensionV1Ext::V0,
            flags: CLAWBACK_ENABLED,
        })
    } else {
        ClaimableBalanceEntryExt::V0
    };
    Ok(new_entry(LedgerEntryData::ClaimableBalance(
        ClaimableBalanceEntry {
            balance_id,
            claimants: claimants.try_into()?,
            asset: asset.clone(),
            amount,
            ext,
        },
    )))
}

pub fn create(op: &CreateClaimableBalanceOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use CreateClaimableBalanceResult as R;
    let result = OperationResultTr::CreateClaimableBalance;
    let base_reserve = st.env.base_reserve;
    let source = st.must_load_account(&cx.source)?;
    let Some(holding) = st.holding(&cx.source, &op.asset)? else {
        return Err(result(R::NoTrust).into());
    };
    require(holding.authorized()?, result(R::NotAuthorized))?;
    let affordable = holding.available(base_reserve)? >= op.amount;
    require(affordable, result(R::Underfunded))?;
    let claws_back = if issuer_of(&op.asset) == Some(&cx.source) {
        account(&source)?.flags & AUTH_CLAWBACK_ENABLED != 0
    } else {
        holding.claws_back()
    };
    let paid = st.add_to_balance(&cx.source, &op.asset, -op.amount)?;
    require(paid, result(R::Underfunded))?;

    let preimage = HashIdPreimage::OpId(HashIdPreimageOperationId {
        source_account: cx.tx_source.clone(),
        seq_num: cx.tx_seq.clone(),
        op_num: cx.index,
    });
    let id =
        ClaimableBalanceId::ClaimableBalanceIdTypeV0(Hash(sha256(&preimage.to_xdr(XDR_LIMITS)?)));
    let claimants = op
        .claimants
        .iter()
        .map(|c| {
            let c = v0(c);
            Ok(Claimant::ClaimantTypeV0(ClaimantV0 {
                destination: c.destination.clone(),
                predicate: fixed(&c.predicate, st.env.close_time)?,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let balance = new_balance(id.clone(), claimants, &op.asset, op.amount, claws_back)?;
    sponsorship::create_entry(st, balance, &cx.source)?.map_err(|r| r.or(result(R::LowReserve)))?;
    let event = events::transfer(
        st.env,
        &op.asset,
        &cx.address(),
        &ScAddress::ClaimableBalance(id.clone()),
        op.amount,
        true,
    )?;
    Ok(Done {
        result: result(R::Success(id)),
        events: vec![event],
    })
}

fn balance(entry: &LedgerEntry) -> Result<&ClaimableBalanceEntry> {
    match &entry.data {
        LedgerEntryData::ClaimableBalance(b) => Ok(b),
        _ => Err(anyhow!("internal error: not a claimable balance entry")),
    }
}

pub fn claim(op: &ClaimClaimableBalanceOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use ClaimClaimableBalanceResult as R;
    let result = OperationResultTr::ClaimClaimableBalance;
    let Some(entry) = st.load(&key(&op.balance_id))? else {
        return Err(result(R::DoesNotExist).into());
    };
    let b = balance(&entry)?;
    let own = b.claimants.iter().map(v0);
    let claimant = own.into_iter().find(|c| c.destination == cx.source);
    let allowed = match claimant {
        Some(c) => holds(&c.predicate, st.env.close_time)?,
        None => false,
    };
    require(allowed, result(R::CannotClaim))?;
    let into = match &b.asset {
        Asset::Native => account_key(&cx.source),
        asset => trustline_key(&cx.source, asset),
    };
    require(!st.env.is_frozen(&into), result(R::TrustlineFrozen))?;
    let Some(holding) = st.holding(&cx.source, &b.asset)? else {
        return Err(result(R::NoTrust).into());
    };
    require(holding.authorized()?, result(R::NotAuthorized))?;
    let paid = st.add_to_balance(&cx.source, &b.asset, b.amount)?;
    require(paid, result(R::LineFull))?;
    st.must_load_account(&cx.source)?;
    sponsorship::remove_entry(st, &entry, &cx.source)?;
    let event = events::transfer(
        st.env,
        &b.asset,
        &ScAddress::ClaimableBalance(op.balance_id.clone()),
        &cx.address(),
        b.amount,
        true,
    )?;
    Ok(Done {
        result: result(R::Success),
        events: vec![event],
    })
}

/// The issuer takes back a balance of its asset nobody has claimed.
pub fn clawback(op: &ClawbackClaimableBalanceOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use ClawbackClaimableBalanceResult as R;
    let result = OperationResultTr::ClawbackClaimableBalance;
    let Some(entry) = st.load(&key(&op.balance_id))? else {
        return Err(result(R::DoesNotExist).into());
    };
    let b = balance(&entry)?;
    let own = issuer_of(&b.asset) == Some(&cx.source);
    require(own, result(R::NotIssuer))?;
    let enabled = match &b.ext {
        ClaimableBalanceEntryExt::V1(v1) => v1.flags & CLAWBACK_ENABLED != 0,
        ClaimableBalanceEntryExt::V0 => false,
    };
    require(enabled, result(R::NotClawbackEnabled))?;
    st.must_load_account(&cx.source)?;
    sponsorship::remove_entry(st, &entry, &cx.source)?;
    let from = ScAddress::ClaimableBalance(op.balance_id.clone());
    Ok(Done {
        result: result(R::Success),
        events: vec![events::clawback(st.env, &b.asset, &from, b.amount)?],
    })
}
