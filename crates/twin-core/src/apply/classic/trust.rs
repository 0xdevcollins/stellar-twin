//! The operations on trustlines: opening and closing them, and what an
//! asset's issuer can do to them.

use super::entries::{
    account, add_trustline_balance_unchecked, issuer_of, line_key, maintains_liabilities,
    pool_use_count, trustline, trustline_asset, trustline_key, trustline_liabilities,
    trustline_mut, AUTHORIZED, AUTHORIZED_TO_MAINTAIN_LIABILITIES, AUTH_CLAWBACK_ENABLED,
    AUTH_REQUIRED, AUTH_REVOCABLE, TRUSTLINE_AUTH_FLAGS, TRUSTLINE_CLAWBACK_ENABLED,
    TRUSTLINE_FLAGS,
};
use super::tracked::{new_entry, require, Step, Tracked};
use super::{events, offers, pools, sponsorship, Done, Op};
use crate::apply::frame::account_of;
use crate::apply::validate::{account_key, asset_valid};
use anyhow::{anyhow, Result};
use soroban_env_host::xdr::{
    AccountId, AllowTrustOp, AllowTrustResult, AlphaNum12, AlphaNum4, Asset, AssetCode,
    ChangeTrustAsset, ChangeTrustOp, ChangeTrustResult, ClawbackOp, ClawbackResult,
    LedgerEntryData, LiquidityPoolParameters, OperationResultTr, SetTrustLineFlagsOp,
    SetTrustLineFlagsResult, TrustLineAsset, TrustLineEntry, TrustLineEntryExt,
};

/// The asset a ChangeTrust line names, unless it is native or a pool share.
pub fn credit_asset(line: &ChangeTrustAsset) -> Option<Asset> {
    match line {
        ChangeTrustAsset::CreditAlphanum4(a) => Some(Asset::CreditAlphanum4(a.clone())),
        ChangeTrustAsset::CreditAlphanum12(a) => Some(Asset::CreditAlphanum12(a.clone())),
        ChangeTrustAsset::Native | ChangeTrustAsset::PoolShare(_) => None,
    }
}

/// The trustline a ChangeTrust is about.
pub fn line_of(line: &ChangeTrustAsset) -> Result<TrustLineAsset> {
    Ok(match line {
        ChangeTrustAsset::PoolShare(parameters) => {
            TrustLineAsset::PoolShare(pools::pool_id(parameters)?)
        }
        line => trustline_asset(&credit_asset(line).ok_or_else(|| {
            anyhow!("internal error: a ChangeTrust for lumens passed the checks")
        })?),
    })
}

pub fn check_change(op: &ChangeTrustOp, source: &AccountId) -> Result<(), ChangeTrustResult> {
    let valid = match &op.line {
        ChangeTrustAsset::Native => false,
        ChangeTrustAsset::PoolShare(LiquidityPoolParameters::LiquidityPoolConstantProduct(cp)) => {
            asset_valid(&cp.asset_a)
                && asset_valid(&cp.asset_b)
                && cp.asset_a < cp.asset_b
                && cp.fee == super::exchange::POOL_FEE
        }
        line => {
            credit_asset(line).is_some_and(|a| asset_valid(&a) && issuer_of(&a) != Some(source))
        }
    };
    if op.limit < 0 || !valid {
        return Err(ChangeTrustResult::Malformed);
    }
    Ok(())
}

/// Creates, changes the limit of, or (with a limit of 0) deletes the
/// source's trustline to an asset or a liquidity pool's shares.
pub fn change(op: &ChangeTrustOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use ChangeTrustResult as R;
    let result = OperationResultTr::ChangeTrust;
    let done = Ok(Done::quietly(result(R::Success)));
    let asset = line_of(&op.line)?;
    let credit = credit_asset(&op.line);
    let issuer = credit.as_ref().and_then(issuer_of).cloned();
    let pool = match &op.line {
        ChangeTrustAsset::PoolShare(LiquidityPoolParameters::LiquidityPoolConstantProduct(p)) => {
            Some(p)
        }
        _ => None,
    };
    let key = line_key(&cx.source, asset.clone());

    if let Some(mut entry) = st.load(&key)? {
        let line = trustline_mut(&mut entry)?;
        let (buying, _) = trustline_liabilities(line);
        // The limit cannot drop below what the line holds or is buying.
        let enough = op.limit >= line.balance.saturating_add(buying);
        require(enough, result(R::InvalidLimit))?;
        if op.limit == 0 {
            require(pool_use_count(line) == 0, result(R::CannotDelete))?;
            sponsorship::remove_entry(st, &entry, &cx.source)?;
            if let Some(parameters) = pool {
                pools::leave(st, &cx.source, parameters)?;
            }
            return done;
        }
        if let Some(issuer) = &issuer {
            let exists = st.peek(&account_key(issuer))?.is_some();
            require(exists, result(R::NoIssuer))?;
        }
        line.limit = op.limit;
        st.put(&key, &entry);
        return done;
    }

    require(op.limit != 0, result(R::InvalidLimit))?;
    // The new line is authorized unless the issuer requires authorization,
    // and can be clawed back if the issuer enabled clawback. A pool share
    // has neither flag.
    let mut flags = 0;
    if let Some(issuer) = &issuer {
        let Some(entry) = st.peek(&account_key(issuer))? else {
            return Err(result(R::NoIssuer).into());
        };
        let issuer_flags = account(&entry)?.flags;
        if issuer_flags & AUTH_REQUIRED == 0 {
            flags |= AUTHORIZED;
        }
        if issuer_flags & AUTH_CLAWBACK_ENABLED != 0 {
            flags |= TRUSTLINE_CLAWBACK_ENABLED;
        }
    }
    if let Some(parameters) = pool {
        pools::join(st, &cx.source, parameters)?;
    }
    let new = new_entry(LedgerEntryData::Trustline(TrustLineEntry {
        account_id: cx.source.clone(),
        asset,
        balance: 0,
        limit: op.limit,
        flags,
        ext: TrustLineEntryExt::V0,
    }));
    sponsorship::create_entry(st, new, &cx.source)?.map_err(|r| r.or(result(R::LowReserve)))?;
    done
}

/// The asset an AllowTrust is about: the source's own, by its code.
pub fn allowed_asset(code: &AssetCode, issuer: &AccountId) -> Asset {
    match code {
        AssetCode::CreditAlphanum4(c) => Asset::CreditAlphanum4(AlphaNum4 {
            asset_code: c.clone(),
            issuer: issuer.clone(),
        }),
        AssetCode::CreditAlphanum12(c) => Asset::CreditAlphanum12(AlphaNum12 {
            asset_code: c.clone(),
            issuer: issuer.clone(),
        }),
    }
}

pub fn check_allow(op: &AllowTrustOp, source: &AccountId) -> Result<(), AllowTrustResult> {
    let valid = op.authorize <= AUTHORIZED_TO_MAINTAIN_LIABILITIES
        && asset_valid(&allowed_asset(&op.asset, source))
        && op.trustor != *source;
    if valid {
        Ok(())
    } else {
        Err(AllowTrustResult::Malformed)
    }
}

/// Lets an account use its trustline to the source's asset, or no longer.
pub fn allow(op: &AllowTrustOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use AllowTrustResult as R;
    let result = OperationResultTr::AllowTrust;
    let asset = allowed_asset(&op.asset, &cx.source);
    let issuer = st.must_peek(&account_key(&cx.source))?;
    let revocable = account(&issuer)?.flags & AUTH_REVOCABLE != 0;
    require(revocable || op.authorize != 0, result(R::CantRevoke))?;
    let key = trustline_key(&op.trustor, &asset);
    let Some(entry) = st.load(&key)? else {
        return Err(result(R::NoTrustLine).into());
    };
    let now = trustline(&entry)?.flags;
    let flags = now & !TRUSTLINE_AUTH_FLAGS | op.authorize;
    let demotes = now & AUTHORIZED != 0 && flags & AUTHORIZED_TO_MAINTAIN_LIABILITIES != 0;
    require(revocable || !demotes, result(R::CantRevoke))?;
    let events = set_flags(&op.trustor, &asset, flags, result(R::LowReserve), cx, st)?;
    Ok(Done {
        result: result(R::Success),
        events,
    })
}

pub fn check_set_flags(
    op: &SetTrustLineFlagsOp,
    source: &AccountId,
) -> Result<(), SetTrustLineFlagsResult> {
    let (set, clear) = (op.set_flags, op.clear_flags);
    let valid = op.asset != Asset::Native
        && asset_valid(&op.asset)
        && issuer_of(&op.asset) == Some(source)
        && op.trustor != *source
        && set & clear == 0
        && set & !TRUSTLINE_AUTH_FLAGS == 0
        && set & TRUSTLINE_AUTH_FLAGS != TRUSTLINE_AUTH_FLAGS
        && clear & !TRUSTLINE_FLAGS == 0;
    if valid {
        Ok(())
    } else {
        Err(SetTrustLineFlagsResult::Malformed)
    }
}

/// Sets and clears flags on an account's trustline to the source's asset.
pub fn set_line_flags(op: &SetTrustLineFlagsOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use SetTrustLineFlagsResult as R;
    let result = OperationResultTr::SetTrustLineFlags;
    let issuer = st.must_peek(&account_key(&cx.source))?;
    let revocable = account(&issuer)?.flags & AUTH_REVOCABLE != 0;
    let revokes = op.clear_flags & TRUSTLINE_AUTH_FLAGS != 0 && op.set_flags & AUTHORIZED == 0;
    require(revocable || !revokes, result(R::CantRevoke))?;
    let key = trustline_key(&op.trustor, &op.asset);
    let Some(entry) = st.load(&key)? else {
        return Err(result(R::NoTrustLine).into());
    };
    let flags = trustline(&entry)?.flags & !op.clear_flags | op.set_flags;
    let valid = flags & TRUSTLINE_AUTH_FLAGS != TRUSTLINE_AUTH_FLAGS;
    require(valid, result(R::InvalidState))?;
    let events = set_flags(&op.trustor, &op.asset, flags, result(R::LowReserve), cx, st)?;
    Ok(Done {
        result: result(R::Success),
        events,
    })
}

/// Gives a trustline its new flags (TrustFlagsOpFrameBase). One that loses
/// every authorization first loses its offers and its shares of pools with
/// the asset.
fn set_flags(
    trustor: &AccountId,
    asset: &Asset,
    flags: u32,
    low_reserve: OperationResultTr,
    cx: &Op,
    st: &mut Tracked,
) -> Step<Vec<soroban_env_host::xdr::ContractEvent>> {
    let key = trustline_key(trustor, asset);
    let entry = st.must_load(&key)?;
    let mut out = Vec::new();
    if maintains_liabilities(trustline(&entry)?) && flags & TRUSTLINE_AUTH_FLAGS == 0 {
        offers::remove_all(st, trustor, asset)?;
        pools::take_away(st, cx, trustor, asset, low_reserve, &mut out)?;
    }
    let authorized = flags & AUTHORIZED != 0;
    out.push(events::set_authorized(st.env, asset, trustor, authorized)?);
    let mut entry = st.must_load(&key)?;
    trustline_mut(&mut entry)?.flags = flags;
    st.put(&key, &entry);
    Ok(out)
}

pub fn check_clawback(op: &ClawbackOp, source: &AccountId) -> Result<(), ClawbackResult> {
    // The sender is compared as written: a muxed form of the source passes.
    let own = op.from == soroban_env_host::xdr::MuxedAccount::from(source.clone());
    let valid = !own
        && op.amount >= 1
        && op.asset != Asset::Native
        && asset_valid(&op.asset)
        && issuer_of(&op.asset) == Some(source);
    if valid {
        Ok(())
    } else {
        Err(ClawbackResult::Malformed)
    }
}

/// The issuer takes back some of its asset.
pub fn clawback(op: &ClawbackOp, st: &mut Tracked) -> Step<Done> {
    use ClawbackResult as R;
    let result = OperationResultTr::Clawback;
    let key = trustline_key(&account_of(&op.from), &op.asset);
    let Some(mut entry) = st.load(&key)? else {
        return Err(result(R::NoTrust).into());
    };
    let line = trustline_mut(&mut entry)?;
    let enabled = line.flags & TRUSTLINE_CLAWBACK_ENABLED != 0;
    require(enabled, result(R::NotClawbackEnabled))?;
    let taken = add_trustline_balance_unchecked(line, -op.amount);
    require(taken, result(R::Underfunded))?;
    st.put(&key, &entry);
    let from = events::muxed_address(&op.from);
    Ok(Done {
        result: result(R::Success),
        events: vec![events::clawback(st.env, &op.asset, &from, op.amount)?],
    })
}
