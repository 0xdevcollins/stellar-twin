//! What an account, trustline or offer entry says: its flags, liabilities,
//! reserves and room, as stellar-core's TransactionUtils reads and changes
//! them.

use crate::apply::validate::account_key;
use anyhow::{anyhow, bail, Result};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1, AccountEntryExtensionV1Ext,
    AccountEntryExtensionV2, AccountEntryExtensionV2Ext, AccountId, Asset, LedgerEntry,
    LedgerEntryData, LedgerEntryExt, LedgerEntryExtensionV1, LedgerEntryExtensionV1Ext, LedgerKey,
    LedgerKeyOffer, LedgerKeyTrustLine, Liabilities, LiquidityPoolEntryBody,
    LiquidityPoolEntryConstantProduct, OfferEntry, SponsorshipDescriptor, TrustLineAsset,
    TrustLineEntry, TrustLineEntryExt, TrustLineEntryExtensionV2, TrustLineEntryExtensionV2Ext,
    TrustLineEntryV1, TrustLineEntryV1Ext,
};

/// Account flags (AccountFlags).
pub const AUTH_REQUIRED: u32 = 0x1;
pub const AUTH_REVOCABLE: u32 = 0x2;
pub const AUTH_IMMUTABLE: u32 = 0x4;
pub const AUTH_CLAWBACK_ENABLED: u32 = 0x8;
pub const ACCOUNT_FLAGS: u32 =
    AUTH_REQUIRED | AUTH_REVOCABLE | AUTH_IMMUTABLE | AUTH_CLAWBACK_ENABLED;
/// Trustline flags (TrustLineFlags).
pub const AUTHORIZED: u32 = 0x1;
pub const AUTHORIZED_TO_MAINTAIN_LIABILITIES: u32 = 0x2;
pub const TRUSTLINE_AUTH_FLAGS: u32 = AUTHORIZED | AUTHORIZED_TO_MAINTAIN_LIABILITIES;
pub const TRUSTLINE_CLAWBACK_ENABLED: u32 = 0x4;
pub const TRUSTLINE_FLAGS: u32 = TRUSTLINE_AUTH_FLAGS | TRUSTLINE_CLAWBACK_ENABLED;

pub fn account(entry: &LedgerEntry) -> Result<&AccountEntry> {
    match &entry.data {
        LedgerEntryData::Account(a) => Ok(a),
        _ => Err(anyhow!("internal error: not an account entry")),
    }
}

pub fn account_mut(entry: &mut LedgerEntry) -> Result<&mut AccountEntry> {
    match &mut entry.data {
        LedgerEntryData::Account(a) => Ok(a),
        _ => Err(anyhow!("internal error: not an account entry")),
    }
}

pub fn trustline(entry: &LedgerEntry) -> Result<&TrustLineEntry> {
    match &entry.data {
        LedgerEntryData::Trustline(t) => Ok(t),
        _ => Err(anyhow!("internal error: not a trustline entry")),
    }
}

pub fn trustline_mut(entry: &mut LedgerEntry) -> Result<&mut TrustLineEntry> {
    match &mut entry.data {
        LedgerEntryData::Trustline(t) => Ok(t),
        _ => Err(anyhow!("internal error: not a trustline entry")),
    }
}

pub fn offer(entry: &LedgerEntry) -> Result<&OfferEntry> {
    match &entry.data {
        LedgerEntryData::Offer(o) => Ok(o),
        _ => Err(anyhow!("internal error: not an offer entry")),
    }
}

pub fn offer_mut(entry: &mut LedgerEntry) -> Result<&mut OfferEntry> {
    match &mut entry.data {
        LedgerEntryData::Offer(o) => Ok(o),
        _ => Err(anyhow!("internal error: not an offer entry")),
    }
}

/// A pool's constant product, the only kind of pool there is.
pub fn pool(entry: &LedgerEntry) -> Result<&LiquidityPoolEntryConstantProduct> {
    match &entry.data {
        LedgerEntryData::LiquidityPool(p) => {
            let LiquidityPoolEntryBody::LiquidityPoolConstantProduct(cp) = &p.body;
            Ok(cp)
        }
        _ => Err(anyhow!("internal error: not a liquidity pool entry")),
    }
}

pub fn pool_mut(entry: &mut LedgerEntry) -> Result<&mut LiquidityPoolEntryConstantProduct> {
    match &mut entry.data {
        LedgerEntryData::LiquidityPool(p) => {
            let LiquidityPoolEntryBody::LiquidityPoolConstantProduct(cp) = &mut p.body;
            Ok(cp)
        }
        _ => Err(anyhow!("internal error: not a liquidity pool entry")),
    }
}

/// The account's first extension, added if it has none.
fn extension_v1_mut(account: &mut AccountEntry) -> &mut AccountEntryExtensionV1 {
    if matches!(account.ext, AccountEntryExt::V0) {
        account.ext = AccountEntryExt::V1(AccountEntryExtensionV1 {
            liabilities: Liabilities {
                buying: 0,
                selling: 0,
            },
            ext: AccountEntryExtensionV1Ext::V0,
        });
    }
    match &mut account.ext {
        AccountEntryExt::V1(v1) => v1,
        AccountEntryExt::V0 => unreachable!(),
    }
}

/// The account's second extension, added with the first if it has none.
pub fn extension_v2_mut(account: &mut AccountEntry) -> &mut AccountEntryExtensionV2 {
    let signers = account.signers.len();
    let v1 = extension_v1_mut(account);
    if matches!(v1.ext, AccountEntryExtensionV1Ext::V0) {
        v1.ext = AccountEntryExtensionV1Ext::V2(AccountEntryExtensionV2 {
            num_sponsored: 0,
            num_sponsoring: 0,
            signer_sponsoring_i_ds: vec![SponsorshipDescriptor(None); signers]
                .try_into()
                .unwrap_or_default(),
            ext: AccountEntryExtensionV2Ext::V0,
        });
    }
    match &mut v1.ext {
        AccountEntryExtensionV1Ext::V2(v2) => v2,
        AccountEntryExtensionV1Ext::V0 => unreachable!(),
    }
}

pub fn extension_v2(account: &AccountEntry) -> Option<&AccountEntryExtensionV2> {
    match &account.ext {
        AccountEntryExt::V1(v1) => match &v1.ext {
            AccountEntryExtensionV1Ext::V2(v2) => Some(v2),
            AccountEntryExtensionV1Ext::V0 => None,
        },
        AccountEntryExt::V0 => None,
    }
}

/// An account's buying and selling liabilities.
pub fn account_liabilities(account: &AccountEntry) -> (i64, i64) {
    match &account.ext {
        AccountEntryExt::V1(v1) => (v1.liabilities.buying, v1.liabilities.selling),
        AccountEntryExt::V0 => (0, 0),
    }
}

/// How many entries an account sponsors, and how many of its own are
/// sponsored.
pub fn sponsorship_counts(account: &AccountEntry) -> (u32, u32) {
    extension_v2(account).map_or((0, 0), |v2| (v2.num_sponsoring, v2.num_sponsored))
}

/// The balance an account must keep (getMinBalance).
pub fn min_balance(account: &AccountEntry, base_reserve: u32) -> i64 {
    let (sponsoring, sponsored) = sponsorship_counts(account);
    let entries =
        2 + i64::from(account.num_sub_entries) + i64::from(sponsoring) - i64::from(sponsored);
    entries * i64::from(base_reserve)
}

/// `value + delta` if it stays within 0 and `max` (stellar-core's
/// addBalance on a plain balance).
pub fn add(value: i64, delta: i64, max: i64) -> Option<i64> {
    if delta < -value || max - value < delta {
        None
    } else {
        Some(value + delta)
    }
}

/// Adds `delta` to an account's balance if it stays above the reserve and
/// selling liabilities, and leaves room for buying liabilities.
pub fn add_account_balance(account: &mut AccountEntry, delta: i64, base_reserve: u32) -> bool {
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

/// Adds to an account's buying and selling liabilities, if it can take them.
pub fn add_account_liabilities(
    account: &mut AccountEntry,
    buying: i64,
    selling: i64,
    base_reserve: u32,
) -> bool {
    let (now_buying, now_selling) = account_liabilities(account);
    let mut after = (now_buying, now_selling);
    if buying != 0 {
        let Some(v) = add(now_buying, buying, i64::MAX - account.balance) else {
            return false;
        };
        after.0 = v;
    }
    if selling != 0 {
        let most = account.balance - min_balance(account, base_reserve);
        let Some(v) = (most >= 0)
            .then(|| add(now_selling, selling, most))
            .flatten()
        else {
            return false;
        };
        after.1 = v;
    }
    if buying != 0 || selling != 0 {
        extension_v1_mut(account).liabilities = Liabilities {
            buying: after.0,
            selling: after.1,
        };
    }
    true
}

/// A trustline's buying and selling liabilities.
pub fn trustline_liabilities(line: &TrustLineEntry) -> (i64, i64) {
    match &line.ext {
        TrustLineEntryExt::V1(v1) => (v1.liabilities.buying, v1.liabilities.selling),
        TrustLineEntryExt::V0 => (0, 0),
    }
}

/// How many pool shares the account holds of pools with the line's asset.
pub fn pool_use_count(line: &TrustLineEntry) -> i32 {
    match &line.ext {
        TrustLineEntryExt::V1(v1) => match &v1.ext {
            TrustLineEntryV1Ext::V2(v2) => v2.liquidity_pool_use_count,
            TrustLineEntryV1Ext::V0 => 0,
        },
        TrustLineEntryExt::V0 => 0,
    }
}

fn trustline_v1_mut(line: &mut TrustLineEntry) -> &mut TrustLineEntryV1 {
    if matches!(line.ext, TrustLineEntryExt::V0) {
        line.ext = TrustLineEntryExt::V1(TrustLineEntryV1 {
            liabilities: Liabilities {
                buying: 0,
                selling: 0,
            },
            ext: TrustLineEntryV1Ext::V0,
        });
    }
    match &mut line.ext {
        TrustLineEntryExt::V1(v1) => v1,
        TrustLineEntryExt::V0 => unreachable!(),
    }
}

pub fn pool_use_count_mut(line: &mut TrustLineEntry) -> &mut i32 {
    let v1 = trustline_v1_mut(line);
    if matches!(v1.ext, TrustLineEntryV1Ext::V0) {
        v1.ext = TrustLineEntryV1Ext::V2(TrustLineEntryExtensionV2 {
            liquidity_pool_use_count: 0,
            ext: TrustLineEntryExtensionV2Ext::V0,
        });
    }
    match &mut v1.ext {
        TrustLineEntryV1Ext::V2(v2) => &mut v2.liquidity_pool_use_count,
        TrustLineEntryV1Ext::V0 => unreachable!(),
    }
}

pub fn authorized(line: &TrustLineEntry) -> bool {
    line.flags & AUTHORIZED != 0
}

/// Whether the line may keep what it holds and its offers, which a pool
/// share always may.
pub fn maintains_liabilities(line: &TrustLineEntry) -> bool {
    matches!(line.asset, TrustLineAsset::PoolShare(_)) || line.flags & TRUSTLINE_AUTH_FLAGS != 0
}

fn must_maintain(line: &TrustLineEntry) -> Result<()> {
    if !maintains_liabilities(line) {
        bail!("internal error: balance change on an unauthorized trustline");
    }
    Ok(())
}

/// Adds `delta` to a trustline's balance if it stays within the limit,
/// above selling liabilities, and leaves room for buying liabilities.
pub fn add_trustline_balance(line: &mut TrustLineEntry, delta: i64) -> Result<bool> {
    if delta == 0 {
        return Ok(true);
    }
    must_maintain(line)?;
    Ok(add_trustline_balance_unchecked(line, delta))
}

/// The same for a line that may not be authorized: a clawback
/// (addBalanceSkipAuthorization).
pub fn add_trustline_balance_unchecked(line: &mut TrustLineEntry, delta: i64) -> bool {
    let Some(balance) = add(line.balance, delta, line.limit) else {
        return false;
    };
    let (buying, selling) = trustline_liabilities(line);
    if balance < selling || balance > line.limit - buying {
        return false;
    }
    line.balance = balance;
    true
}

/// Adds to a trustline's buying and selling liabilities, if it can take them.
pub fn add_trustline_liabilities(
    line: &mut TrustLineEntry,
    buying: i64,
    selling: i64,
) -> Result<bool> {
    if buying == 0 && selling == 0 {
        return Ok(true);
    }
    must_maintain(line)?;
    let (now_buying, now_selling) = trustline_liabilities(line);
    let after = (
        add(now_buying, buying, line.limit - line.balance),
        add(now_selling, selling, line.balance),
    );
    let (Some(buying), Some(selling)) = after else {
        return Ok(false);
    };
    trustline_v1_mut(line).liabilities = Liabilities { buying, selling };
    Ok(true)
}

/// Who pays the entry's reserve, if not its owner.
pub fn sponsor_of(entry: &LedgerEntry) -> Option<&AccountId> {
    match &entry.ext {
        LedgerEntryExt::V1(v1) => v1.sponsoring_id.0.as_ref(),
        LedgerEntryExt::V0 => None,
    }
}

/// Once an entry has had a sponsor it keeps the extension that names it.
pub fn set_sponsor(entry: &mut LedgerEntry, sponsor: Option<AccountId>) {
    match &mut entry.ext {
        LedgerEntryExt::V1(v1) => v1.sponsoring_id = SponsorshipDescriptor(sponsor),
        LedgerEntryExt::V0 if sponsor.is_some() => {
            entry.ext = LedgerEntryExt::V1(LedgerEntryExtensionV1 {
                sponsoring_id: SponsorshipDescriptor(sponsor),
                ext: LedgerEntryExtensionV1Ext::V0,
            });
        }
        LedgerEntryExt::V0 => {}
    }
}

/// How many base reserves an entry takes (computeMultiplier).
pub fn reserves(entry: &LedgerEntry) -> Result<u32> {
    Ok(match &entry.data {
        LedgerEntryData::Account(_) => 2,
        LedgerEntryData::Trustline(t) => match t.asset {
            TrustLineAsset::PoolShare(_) => 2,
            _ => 1,
        },
        LedgerEntryData::Offer(_) | LedgerEntryData::Data(_) => 1,
        LedgerEntryData::ClaimableBalance(b) => b.claimants.len() as u32,
        other => bail!("internal error: a {} takes no reserve", other.name()),
    })
}

pub fn issuer_of(asset: &Asset) -> Option<&AccountId> {
    match asset {
        Asset::Native => None,
        Asset::CreditAlphanum4(a) => Some(&a.issuer),
        Asset::CreditAlphanum12(a) => Some(&a.issuer),
    }
}

pub fn trustline_asset(asset: &Asset) -> TrustLineAsset {
    match asset {
        Asset::Native => TrustLineAsset::Native,
        Asset::CreditAlphanum4(a) => TrustLineAsset::CreditAlphanum4(a.clone()),
        Asset::CreditAlphanum12(a) => TrustLineAsset::CreditAlphanum12(a.clone()),
    }
}

pub fn trustline_key(account: &AccountId, asset: &Asset) -> LedgerKey {
    line_key(account, trustline_asset(asset))
}

pub fn line_key(account: &AccountId, asset: TrustLineAsset) -> LedgerKey {
    LedgerKey::Trustline(LedgerKeyTrustLine {
        account_id: account.clone(),
        asset,
    })
}

/// What an account holds an asset in: its account entry for lumens, and a
/// trustline for another asset.
pub fn holding_key(id: &AccountId, asset: &Asset) -> LedgerKey {
    match asset {
        Asset::Native => account_key(id),
        asset => trustline_key(id, asset),
    }
}

pub fn offer_key(seller: &AccountId, offer_id: i64) -> LedgerKey {
    LedgerKey::Offer(LedgerKeyOffer {
        seller_id: seller.clone(),
        offer_id,
    })
}
