//! Liquidity pools: joining and leaving them, deposits and withdrawals.

use super::balances::new_balance;
use super::entries::{
    issuer_of, line_key, maintains_liabilities, pool, pool_mut, pool_use_count, pool_use_count_mut,
    sponsor_of, trustline, trustline_key, trustline_liabilities, trustline_mut,
};
use super::exchange::{mul_div, square_root};
use super::tracked::{new_entry, require, Step, Stop, Tracked};
use super::{events, sponsorship, Done, Op};
use crate::chain::sha256;
use crate::XDR_LIMITS;
use anyhow::{anyhow, Result};
use soroban_env_host::xdr::{
    AccountId, Asset, ChangeTrustResult, ClaimPredicate, ClaimableBalanceId, Claimant, ClaimantV0,
    ContractEvent, Hash, HashIdPreimage, HashIdPreimageRevokeId, LedgerEntryData, LedgerKey,
    LedgerKeyLiquidityPool, LiquidityPoolConstantProductParameters, LiquidityPoolDepositOp,
    LiquidityPoolDepositResult, LiquidityPoolEntry, LiquidityPoolEntryBody,
    LiquidityPoolEntryConstantProduct, LiquidityPoolParameters, LiquidityPoolWithdrawOp,
    LiquidityPoolWithdrawResult, OperationResultTr, PoolId, Price, ScAddress, TrustLineAsset,
    WriteXdr,
};

pub fn pool_id(parameters: &LiquidityPoolParameters) -> Result<PoolId> {
    Ok(PoolId(Hash(sha256(&parameters.to_xdr(XDR_LIMITS)?))))
}

/// The pool that trades the two assets.
pub fn pool_of(a: &Asset, b: &Asset) -> Result<PoolId> {
    let (asset_a, asset_b) = if a < b { (a, b) } else { (b, a) };
    pool_id(&LiquidityPoolParameters::LiquidityPoolConstantProduct(
        LiquidityPoolConstantProductParameters {
            asset_a: asset_a.clone(),
            asset_b: asset_b.clone(),
            fee: super::exchange::POOL_FEE,
        },
    ))
}

pub fn key(id: &PoolId) -> LedgerKey {
    LedgerKey::LiquidityPool(LedgerKeyLiquidityPool {
        liquidity_pool_id: id.clone(),
    })
}

pub fn share_key(account: &AccountId, id: &PoolId) -> LedgerKey {
    line_key(account, TrustLineAsset::PoolShare(id.clone()))
}

/// The pool's assets that `account` needs a trustline for.
fn lines<'p>(
    account: &AccountId,
    parameters: &'p LiquidityPoolConstantProductParameters,
) -> Vec<&'p Asset> {
    [&parameters.asset_a, &parameters.asset_b]
        .into_iter()
        .filter(|a| issuer_of(a).is_some_and(|i| i != account))
        .collect()
}

/// Opens a trustline to a pool's shares: counts it on the trustlines of the
/// pool's assets, and creates the pool if this is the first.
pub fn join(
    st: &mut Tracked,
    account: &AccountId,
    parameters: &LiquidityPoolConstantProductParameters,
) -> Step<()> {
    use ChangeTrustResult as R;
    let result = OperationResultTr::ChangeTrust;
    for asset in lines(account, parameters) {
        let line_key = trustline_key(account, asset);
        let Some(mut entry) = st.load(&line_key)? else {
            return Err(result(R::TrustLineMissing).into());
        };
        let line = trustline_mut(&mut entry)?;
        require(
            maintains_liabilities(line),
            result(R::NotAuthMaintainLiabilities),
        )?;
        *pool_use_count_mut(line) += 1;
        st.put(&line_key, &entry);
    }
    let parameters = parameters.clone();
    let id = pool_id(&LiquidityPoolParameters::LiquidityPoolConstantProduct(
        parameters.clone(),
    ))?;
    match st.load(&key(&id))? {
        Some(mut entry) => {
            pool_mut(&mut entry)?.pool_shares_trust_line_count += 1;
            st.put(&key(&id), &entry);
        }
        None => st.create(new_entry(LedgerEntryData::LiquidityPool(
            LiquidityPoolEntry {
                liquidity_pool_id: id,
                body: LiquidityPoolEntryBody::LiquidityPoolConstantProduct(
                    LiquidityPoolEntryConstantProduct {
                        params: parameters,
                        reserve_a: 0,
                        reserve_b: 0,
                        total_pool_shares: 0,
                        pool_shares_trust_line_count: 1,
                    },
                ),
            },
        ))),
    }
    Ok(())
}

/// Undoes [`join`] after the trustline to the pool's shares is gone. The
/// pool goes with the last one.
pub fn leave(
    st: &mut Tracked,
    account: &AccountId,
    parameters: &LiquidityPoolConstantProductParameters,
) -> Result<()> {
    for asset in lines(account, parameters) {
        let line_key = trustline_key(account, asset);
        let mut entry = st.must_load(&line_key)?;
        let uses = pool_use_count_mut(trustline_mut(&mut entry)?);
        if *uses < 1 {
            return Err(anyhow!("internal error: invalid pool use count"));
        }
        *uses -= 1;
        st.put(&line_key, &entry);
    }
    let id = pool_id(&LiquidityPoolParameters::LiquidityPoolConstantProduct(
        parameters.clone(),
    ))?;
    let mut entry = st.must_load(&key(&id))?;
    let cp = pool_mut(&mut entry)?;
    cp.pool_shares_trust_line_count -= 1;
    match cp.pool_shares_trust_line_count {
        0 => st.delete(&key(&id)),
        1.. => st.put(&key(&id), &entry),
        _ => return Err(anyhow!("internal error: invalid pool trust line count")),
    }
    Ok(())
}

/// What `shares` of a pool are worth of one of its reserves
/// (getPoolWithdrawalAmount).
fn worth(shares: i64, of: i64, reserve: i64) -> Result<i64> {
    mul_div(shares, reserve, of, false)
        .filter(|_| shares <= of)
        .ok_or_else(|| anyhow!("internal error: invalid pool shares"))
}

fn positive(p: &Price) -> bool {
    p.n > 0 && p.d > 0
}

fn product(a: i64, b: i32) -> i128 {
    i128::from(a) * i128::from(b)
}

pub fn check_deposit(op: &LiquidityPoolDepositOp) -> Result<(), LiquidityPoolDepositResult> {
    let (min, max) = (&op.min_price, &op.max_price);
    let valid = op.max_amount_a > 0
        && op.max_amount_b > 0
        && positive(min)
        && positive(max)
        && i64::from(min.n) * i64::from(max.d) <= i64::from(min.d) * i64::from(max.n);
    if valid {
        Ok(())
    } else {
        Err(LiquidityPoolDepositResult::Malformed)
    }
}

pub fn check_withdraw(op: &LiquidityPoolWithdrawOp) -> Result<(), LiquidityPoolWithdrawResult> {
    if op.amount > 0 && op.min_amount_a >= 0 && op.min_amount_b >= 0 {
        Ok(())
    } else {
        Err(LiquidityPoolWithdrawResult::Malformed)
    }
}

fn touches_frozen_line(
    st: &Tracked,
    account: &AccountId,
    parameters: &LiquidityPoolConstantProductParameters,
) -> bool {
    [&parameters.asset_a, &parameters.asset_b]
        .into_iter()
        .filter(|a| **a != Asset::Native)
        .any(|a| st.env.is_frozen(&trustline_key(account, a)))
}

pub fn deposit(op: &LiquidityPoolDepositOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use LiquidityPoolDepositResult as R;
    let result = OperationResultTr::LiquidityPoolDeposit;
    let base_reserve = st.env.base_reserve;
    let id = &op.liquidity_pool_id;
    let shares_key = share_key(&cx.source, id);
    let Some(mut shares_entry) = st.load(&shares_key)? else {
        return Err(result(R::NoTrust).into());
    };
    let mut pool_entry = st.must_load(&key(id))?;
    let cp = pool(&pool_entry)?.clone();
    let (asset_a, asset_b) = (&cp.params.asset_a, &cp.params.asset_b);
    let a = st.must_hold(&cx.source, asset_a)?;
    let b = st.must_hold(&cx.source, asset_b)?;
    let authorized = a.authorized()? && b.authorized()?;
    require(authorized, result(R::NotAuthorized))?;
    let frozen = touches_frozen_line(st, &cx.source, &cp.params);
    require(!frozen, result(R::TrustlineFrozen))?;

    let total = cp.total_pool_shares;
    let (amount_a, amount_b, shares) = if total == 0 {
        let (a, b) = (op.max_amount_a, op.max_amount_b);
        (a, b, square_root(a, b))
    } else {
        let overflowed = || anyhow!("internal error: a pool deposit overflowed");
        let by_a = mul_div(total, op.max_amount_a, cp.reserve_a, false);
        let by_b = mul_div(total, op.max_amount_b, cp.reserve_b, false);
        let shares = by_a.into_iter().chain(by_b).min().ok_or_else(overflowed)?;
        (
            mul_div(shares, cp.reserve_a, total, true).ok_or_else(overflowed)?,
            mul_div(shares, cp.reserve_b, total, true).ok_or_else(overflowed)?,
            shares,
        )
    };
    let funded = a.available(base_reserve)? >= amount_a && b.available(base_reserve)? >= amount_b;
    require(funded, result(R::Underfunded))?;
    let (min, max) = (&op.min_price, &op.max_price);
    let good_price = amount_a != 0
        && amount_b != 0
        && product(amount_a, min.d) >= product(amount_b, min.n)
        && product(amount_a, max.d) <= product(amount_b, max.n);
    require(good_price, result(R::BadPrice))?;
    let line = trustline_mut(&mut shares_entry)?;
    let room = line.limit - line.balance - trustline_liabilities(line).0;
    require(room >= shares, result(R::LineFull))?;
    let fits = i64::MAX - amount_a >= cp.reserve_a
        && i64::MAX - amount_b >= cp.reserve_b
        && i64::MAX - shares >= total;
    require(fits, result(R::PoolFull))?;
    if shares <= 0 {
        return Err(anyhow!("internal error: a pool deposit for no shares").into());
    }

    line.balance += shares;
    st.put(&shares_key, &shares_entry);
    for (asset, amount) in [(asset_a, amount_a), (asset_b, amount_b)] {
        if !st.add_to_balance(&cx.source, asset, -amount)? {
            return Err(anyhow!("internal error: an affordable deposit was not paid").into());
        }
    }
    let after = pool_mut(&mut pool_entry)?;
    after.reserve_a += amount_a;
    after.reserve_b += amount_b;
    after.total_pool_shares += shares;
    st.put(&key(id), &pool_entry);
    let to = ScAddress::LiquidityPool(id.clone());
    let from = cx.address();
    Ok(Done {
        result: result(R::Success),
        events: vec![
            events::transfer(st.env, asset_a, &from, &to, amount_a, false)?,
            events::transfer(st.env, asset_b, &from, &to, amount_b, false)?,
        ],
    })
}

pub fn withdraw(op: &LiquidityPoolWithdrawOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use LiquidityPoolWithdrawResult as R;
    let result = OperationResultTr::LiquidityPoolWithdraw;
    let id = &op.liquidity_pool_id;
    let shares_key = share_key(&cx.source, id);
    let Some(mut shares_entry) = st.load(&shares_key)? else {
        return Err(result(R::NoTrust).into());
    };
    let line = trustline_mut(&mut shares_entry)?;
    let available = line.balance - trustline_liabilities(line).1;
    require(available >= op.amount, result(R::Underfunded))?;
    let mut pool_entry = st.must_load(&key(id))?;
    let cp = pool(&pool_entry)?.clone();
    let frozen = touches_frozen_line(st, &cx.source, &cp.params);
    require(!frozen, result(R::TrustlineFrozen))?;
    let (asset_a, asset_b) = (&cp.params.asset_a, &cp.params.asset_b);
    let amount_a = worth(op.amount, cp.total_pool_shares, cp.reserve_a)?;
    let amount_b = worth(op.amount, cp.total_pool_shares, cp.reserve_b)?;
    for (asset, amount, least) in [
        (asset_a, amount_a, op.min_amount_a),
        (asset_b, amount_b, op.min_amount_b),
    ] {
        require(amount >= least, result(R::UnderMinimum))?;
        let paid = st.add_to_balance(&cx.source, asset, amount)?;
        require(paid, result(R::LineFull))?;
    }
    line.balance -= op.amount;
    st.put(&shares_key, &shares_entry);
    let after = pool_mut(&mut pool_entry)?;
    after.total_pool_shares -= op.amount;
    after.reserve_a -= amount_a;
    after.reserve_b -= amount_b;
    st.put(&key(id), &pool_entry);
    let from = ScAddress::LiquidityPool(id.clone());
    let to = cx.address();
    Ok(Done {
        result: result(R::Success),
        events: vec![
            events::transfer(st.env, asset_a, &from, &to, amount_a, true)?,
            events::transfer(st.env, asset_b, &from, &to, amount_b, true)?,
        ],
    })
}

/// Takes an account's shares of every pool with `asset` away, since it may
/// no longer hold the asset, and turns what they were worth into balances
/// it can claim (removeOffersAndPoolShareTrustLines).
pub fn take_away(
    st: &mut Tracked,
    cx: &Op,
    account: &AccountId,
    asset: &Asset,
    low_reserve: OperationResultTr,
    out: &mut Vec<ContractEvent>,
) -> Step<()> {
    let line = st.must_load(&trustline_key(account, asset))?;
    let uses = pool_use_count(trustline(&line)?);
    if uses == 0 {
        return Ok(());
    }
    let ids = st.working().pools_with(account, asset)?;
    if i32::try_from(ids.len()) != Ok(uses) {
        return Err(anyhow!(
            "Twin could not list every liquidity pool {account} had shares of at the fork, so it \
             cannot take this authorization away"
        )
        .into());
    }
    for id in ids {
        let shares_key = share_key(account, &id);
        let shares_entry = st.must_load(&shares_key)?;
        let shares = trustline(&shares_entry)?.balance;
        let backer = sponsor_of(&shares_entry).unwrap_or(account).clone();
        sponsorship::remove_entry(st, &shares_entry, account)?;
        let mut pool_entry = st.must_load(&key(&id))?;
        let cp = pool(&pool_entry)?.clone();
        if shares != 0 {
            let amount_a = worth(shares, cp.total_pool_shares, cp.reserve_a)?;
            let amount_b = worth(shares, cp.total_pool_shares, cp.reserve_b)?;
            for (asset, amount) in [
                (&cp.params.asset_a, amount_a),
                (&cp.params.asset_b, amount_b),
            ] {
                let share = Share {
                    account,
                    backer: &backer,
                    pool: &id,
                    asset,
                    amount,
                };
                redeem(st, cx, share, &low_reserve, out)?;
            }
            let after = pool_mut(&mut pool_entry)?;
            after.total_pool_shares -= shares;
            after.reserve_a -= amount_a;
            after.reserve_b -= amount_b;
            st.put(&key(&id), &pool_entry);
        }
        leave(st, account, &cp.params)?;
    }
    Ok(())
}

struct Share<'s> {
    account: &'s AccountId,
    /// Who paid the reserve of the pool shares.
    backer: &'s AccountId,
    pool: &'s PoolId,
    asset: &'s Asset,
    amount: i64,
}

fn redeem(
    st: &mut Tracked,
    cx: &Op,
    share: Share,
    low_reserve: &OperationResultTr,
    out: &mut Vec<ContractEvent>,
) -> Step<()> {
    let Share {
        account,
        backer,
        pool,
        asset,
        amount,
    } = share;
    if amount == 0 {
        return Ok(());
    }
    let from = ScAddress::LiquidityPool(pool.clone());
    if issuer_of(asset) == Some(account) {
        out.push(events::burn(st.env, asset, &from, amount)?);
        return Ok(());
    }
    let preimage = HashIdPreimage::PoolRevokeOpId(HashIdPreimageRevokeId {
        source_account: cx.tx_source.clone(),
        seq_num: cx.tx_seq.clone(),
        op_num: cx.index,
        liquidity_pool_id: pool.clone(),
        asset: asset.clone(),
    });
    let id =
        ClaimableBalanceId::ClaimableBalanceIdTypeV0(Hash(sha256(&preimage.to_xdr(XDR_LIMITS)?)));
    let to = ScAddress::ClaimableBalance(id.clone());
    out.push(events::transfer(st.env, asset, &from, &to, amount, false)?);
    let claws_back = match asset {
        Asset::Native => false,
        asset => st.must_hold(account, asset)?.claws_back(),
    };
    let claimant = Claimant::ClaimantTypeV0(ClaimantV0 {
        destination: account.clone(),
        predicate: ClaimPredicate::Unconditional,
    });
    let balance = new_balance(id, vec![claimant], asset, amount, claws_back)?;
    if st.carried.sponsors.contains_key(backer) {
        st.must_load_account(backer)?;
        sponsorship::create_entry(st, balance, backer)?
            .map_err(|r| -> Stop { r.or(low_reserve.clone()) })?;
    } else {
        sponsorship::create_balance_regardless(st, balance, backer)?;
    }
    Ok(())
}
