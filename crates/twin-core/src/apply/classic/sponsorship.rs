//! Who pays an entry's or a signer's reserve: stellar-core's
//! SponsorshipUtils, and the operations that start, end and change it.

use super::entries::{
    account, account_mut, extension_v2, extension_v2_mut, reserves, set_sponsor, sponsor_of,
    sponsorship_counts,
};
use super::tracked::{require, Step, Stop, Tracked};
use super::{Done, Op};
use crate::apply::validate::{account_key, available_balance};
use anyhow::{anyhow, bail, Result};
use soroban_env_host::xdr::{
    AccountEntry, AccountId, BeginSponsoringFutureReservesOp, BeginSponsoringFutureReservesResult,
    EndSponsoringFutureReservesResult, LedgerEntry, LedgerEntryData, LedgerKey, OperationResult,
    OperationResultTr, RevokeSponsorshipOp, RevokeSponsorshipOpSigner, RevokeSponsorshipResult,
    SignerKey, SponsorshipDescriptor,
};

/// The most subentries an account may have (ACCOUNT_SUBENTRY_LIMIT).
const SUBENTRY_LIMIT: u32 = 1000;

/// Why a reserve could not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    LowReserve,
    TooManySubentries,
    TooManySponsoring,
}

impl Refusal {
    /// The result to fail with. `low_reserve` is the operation's own.
    pub fn or(self, low_reserve: OperationResultTr) -> Stop {
        match self {
            Refusal::LowReserve => OperationResult::OpInner(low_reserve),
            Refusal::TooManySubentries => OperationResult::OpTooManySubentries,
            Refusal::TooManySponsoring => OperationResult::OpTooManySponsoring,
        }
        .into()
    }
}

type Taken = std::result::Result<(), Refusal>;

fn sum_fits(a: &AccountEntry, more: u32) -> bool {
    let (sponsoring, _) = sponsorship_counts(a);
    u64::from(sponsoring) + u64::from(a.num_sub_entries) + u64::from(more) <= u64::from(u32::MAX)
}

fn too_many_subentries(a: &AccountEntry, more: u32) -> bool {
    a.num_sub_entries > SUBENTRY_LIMIT - more || !sum_fits(a, more)
}

/// Whether `a` can pay `more` reserves of its own.
fn can_own(a: &AccountEntry, more: u32, base_reserve: u32) -> Taken {
    if too_many_subentries(a, more) {
        return Err(Refusal::TooManySubentries);
    }
    if available_balance(a, base_reserve) < i64::from(more) * i64::from(base_reserve) {
        return Err(Refusal::LowReserve);
    }
    Ok(())
}

/// Whether `a` can pay `more` reserves for someone else.
fn can_sponsor(a: &AccountEntry, more: u32, base_reserve: u32) -> Taken {
    if available_balance(a, base_reserve) < i64::from(more) * i64::from(base_reserve) {
        return Err(Refusal::LowReserve);
    }
    let (sponsoring, _) = sponsorship_counts(a);
    if sponsoring > u32::MAX - more || !sum_fits(a, more) {
        return Err(Refusal::TooManySponsoring);
    }
    Ok(())
}

fn change(count: u32, by: i64) -> Result<u32> {
    u32::try_from(i64::from(count) + by)
        .map_err(|_| anyhow!("internal error: invalid sponsorship state"))
}

/// Changes how many reserves `id` pays for others, and how many others pay
/// for it.
fn count(st: &mut Tracked, id: &AccountId, sponsoring: i64, sponsored: i64) -> Result<()> {
    let mut entry = st.must_load_account(id)?;
    let v2 = extension_v2_mut(account_mut(&mut entry)?);
    v2.num_sponsoring = change(v2.num_sponsoring, sponsoring)?;
    v2.num_sponsored = change(v2.num_sponsored, sponsored)?;
    st.put_account(&entry)
}

/// Changes how many subentries `id` has.
fn count_subentries(st: &mut Tracked, id: &AccountId, by: i64) -> Result<()> {
    let mut entry = st.must_load_account(id)?;
    let a = account_mut(&mut entry)?;
    a.num_sub_entries = change(a.num_sub_entries, by)?;
    st.put_account(&entry)
}

/// Creates `entry`, if its reserve can be taken.
pub fn create_entry(st: &mut Tracked, mut entry: LedgerEntry, owner: &AccountId) -> Result<Taken> {
    let taken = take_reserve(st, &mut entry, owner)?;
    if taken.is_ok() {
        st.create(entry);
    }
    Ok(taken)
}

/// Takes a new entry's reserve from whoever pays it
/// (createEntryWithPossibleSponsorship): the account that sponsors `owner`
/// now, or else `owner`. A claimable balance has no owner: whoever pays
/// sponsors it.
pub fn take_reserve(st: &mut Tracked, entry: &mut LedgerEntry, owner: &AccountId) -> Result<Taken> {
    let more = reserves(entry)?;
    let base_reserve = st.env.base_reserve;
    let sponsor = st.carried.sponsors.get(owner).cloned();
    match &mut entry.data {
        // A new account holds its own reserve, or has it paid.
        LedgerEntryData::Account(new) => {
            if let Some(sponsor) = sponsor {
                let paying = st.must_load_account(&sponsor)?;
                if let Err(refusal) = can_sponsor(account(&paying)?, more, base_reserve) {
                    return Ok(Err(refusal));
                }
                extension_v2_mut(new).num_sponsored += more;
                set_sponsor(entry, Some(sponsor.clone()));
                count(st, &sponsor, more.into(), 0)?;
            } else if new.balance < i64::from(more) * i64::from(base_reserve) {
                return Ok(Err(Refusal::LowReserve));
            }
        }
        LedgerEntryData::ClaimableBalance(_) => {
            let sponsor = sponsor.unwrap_or_else(|| owner.clone());
            let paying = st.must_load_account(&sponsor)?;
            if let Err(refusal) = can_sponsor(account(&paying)?, more, base_reserve) {
                return Ok(Err(refusal));
            }
            set_sponsor(entry, Some(sponsor.clone()));
            count(st, &sponsor, more.into(), 0)?;
        }
        _ => {
            let owning = st.must_load_account(owner)?;
            if let Some(sponsor) = sponsor {
                if too_many_subentries(account(&owning)?, more) {
                    return Ok(Err(Refusal::TooManySubentries));
                }
                let paying = st.must_load_account(&sponsor)?;
                if let Err(refusal) = can_sponsor(account(&paying)?, more, base_reserve) {
                    return Ok(Err(refusal));
                }
                set_sponsor(entry, Some(sponsor.clone()));
                count(st, &sponsor, more.into(), 0)?;
                count(st, owner, 0, more.into())?;
            } else if let Err(refusal) = can_own(account(&owning)?, more, base_reserve) {
                return Ok(Err(refusal));
            }
            count_subentries(st, owner, more.into())?;
        }
    }
    Ok(Ok(()))
}

/// Sponsors a claimable balance and creates it, even if `sponsor` cannot
/// afford the reserve: what stellar-core does with a pool share it takes
/// away, whose reserve the sponsor was already paying.
pub fn create_balance_regardless(
    st: &mut Tracked,
    mut entry: LedgerEntry,
    sponsor: &AccountId,
) -> Result<()> {
    let more = reserves(&entry)?;
    set_sponsor(&mut entry, Some(sponsor.clone()));
    count(st, sponsor, more.into(), 0)?;
    st.create(entry);
    Ok(())
}

/// Deletes `entry` and gives its reserve back.
pub fn remove_entry(st: &mut Tracked, entry: &LedgerEntry, owner: &AccountId) -> Result<()> {
    give_reserve_back(st, entry, owner)?;
    st.delete(&entry.to_key());
    Ok(())
}

/// Gives an entry's reserve back to whoever paid it
/// (removeEntryWithPossibleSponsorship). `owner` is its account, which for
/// an account is itself.
pub fn give_reserve_back(st: &mut Tracked, entry: &LedgerEntry, owner: &AccountId) -> Result<()> {
    let fewer = -i64::from(reserves(entry)?);
    let (is_account, is_balance) = (
        matches!(entry.data, LedgerEntryData::Account(_)),
        matches!(entry.data, LedgerEntryData::ClaimableBalance(_)),
    );
    if let Some(sponsor) = sponsor_of(entry) {
        if sponsor == owner && !is_balance {
            bail!("internal error: invalid sponsorship state");
        }
        count(st, sponsor, fewer, 0)?;
        if !is_account && !is_balance {
            count(st, owner, 0, fewer)?;
        }
    }
    if !is_account && !is_balance {
        count_subentries(st, owner, fewer)?;
    }
    Ok(())
}

/// Takes the reserve of the signer at `at`, which `owner`'s entry in the
/// state already has, with its place for a sponsor
/// (createSignerWithPossibleSponsorship).
pub fn add_signer(st: &mut Tracked, owner: &AccountId, at: usize) -> Result<Taken> {
    let base_reserve = st.env.base_reserve;
    let owning = st.must_load_account(owner)?;
    match st.carried.sponsors.get(owner).cloned() {
        Some(sponsor) => {
            if too_many_subentries(account(&owning)?, 1) {
                return Ok(Err(Refusal::TooManySubentries));
            }
            let paying = st.must_load_account(&sponsor)?;
            if let Err(refusal) = can_sponsor(account(&paying)?, 1, base_reserve) {
                return Ok(Err(refusal));
            }
            set_signer_sponsor(st, owner, at, Some(sponsor.clone()))?;
            count(st, &sponsor, 1, 0)?;
            count(st, owner, 0, 1)?;
        }
        None => {
            if let Err(refusal) = can_own(account(&owning)?, 1, base_reserve) {
                return Ok(Err(refusal));
            }
        }
    }
    count_subentries(st, owner, 1)?;
    Ok(Ok(()))
}

fn set_signer_sponsor(
    st: &mut Tracked,
    owner: &AccountId,
    at: usize,
    sponsor: Option<AccountId>,
) -> Result<()> {
    let mut entry = st.must_load_account(owner)?;
    let v2 = extension_v2_mut(account_mut(&mut entry)?);
    let mut ids = v2.signer_sponsoring_i_ds.to_vec();
    *ids.get_mut(at)
        .ok_or_else(|| anyhow!("internal error: bad signer sponsorships"))? =
        SponsorshipDescriptor(sponsor);
    v2.signer_sponsoring_i_ds = ids.try_into()?;
    st.put_account(&entry)
}

/// Who pays for the account's signer at `at`, if not the account.
fn signer_sponsor(a: &AccountEntry, at: usize) -> Option<AccountId> {
    extension_v2(a)?.signer_sponsoring_i_ds.get(at)?.0.clone()
}

/// Takes the signer at `at` off the account. Returns who paid its reserve,
/// if that was not the account.
pub fn take_off_signer(a: &mut AccountEntry, at: usize) -> Result<Option<AccountId>> {
    let sponsor = signer_sponsor(a, at);
    a.num_sub_entries = change(a.num_sub_entries, -1)?;
    if extension_v2(a).is_some() {
        let v2 = extension_v2_mut(a);
        let mut ids = v2.signer_sponsoring_i_ds.to_vec();
        ids.remove(at);
        v2.signer_sponsoring_i_ds = ids.try_into()?;
        if sponsor.is_some() {
            v2.num_sponsored = change(v2.num_sponsored, -1)?;
        }
    }
    let mut signers = a.signers.to_vec();
    signers.remove(at);
    a.signers = signers.try_into()?;
    Ok(sponsor)
}

/// Counts one entry less that the account pays for.
pub fn stop_sponsoring_one(a: &mut AccountEntry) -> Result<()> {
    let v2 = extension_v2_mut(a);
    v2.num_sponsoring = change(v2.num_sponsoring, -1)?;
    Ok(())
}

/// Deletes `owner`'s signer at `at` and gives its reserve back to whoever
/// paid it (removeSignerWithPossibleSponsorship).
pub fn remove_signer(st: &mut Tracked, owner: &AccountId, at: usize) -> Result<()> {
    let mut entry = st.must_load_account(owner)?;
    let sponsor = take_off_signer(account_mut(&mut entry)?, at)?;
    st.put_account(&entry)?;
    if let Some(sponsor) = sponsor {
        let mut entry = st.must_load_account(&sponsor)?;
        stop_sponsoring_one(account_mut(&mut entry)?)?;
        st.put_account(&entry)?;
    }
    Ok(())
}

/// Starts paying another account's future reserves.
pub fn begin(op: &BeginSponsoringFutureReservesOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use BeginSponsoringFutureReservesResult as R;
    let result = OperationResultTr::BeginSponsoringFutureReserves;
    let sponsors = &mut st.carried.sponsors;
    require(
        !sponsors.contains_key(&op.sponsored_id),
        result(R::AlreadySponsored),
    )?;
    let chained =
        sponsors.contains_key(&cx.source) || sponsors.values().any(|s| *s == op.sponsored_id);
    require(!chained, result(R::Recursive))?;
    sponsors.insert(op.sponsored_id.clone(), cx.source.clone());
    Ok(Done::quietly(result(R::Success)))
}

/// Ends another account's payment of the source's future reserves.
pub fn end(cx: &Op, st: &mut Tracked) -> Step<Done> {
    use EndSponsoringFutureReservesResult as R;
    let result = OperationResultTr::EndSponsoringFutureReserves;
    let ended = st.carried.sponsors.remove(&cx.source).is_some();
    require(ended, result(R::NotSponsored))?;
    Ok(Done::quietly(result(R::Success)))
}

fn revoked(r: RevokeSponsorshipResult) -> OperationResultTr {
    OperationResultTr::RevokeSponsorship(r)
}

/// Hands an entry's or a signer's reserve to whoever should pay it now.
pub fn revoke(op: &RevokeSponsorshipOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    match op {
        RevokeSponsorshipOp::LedgerEntry(key) => revoke_entry(key, cx, st)?,
        RevokeSponsorshipOp::Signer(signer) => revoke_signer(signer, cx, st)?,
    }
    Ok(Done::quietly(revoked(RevokeSponsorshipResult::Success)))
}

/// The account an entry belongs to; for a claimable balance, its sponsor.
fn owner_of(entry: &LedgerEntry) -> Result<AccountId> {
    Ok(match &entry.data {
        LedgerEntryData::Account(a) => a.account_id.clone(),
        LedgerEntryData::Trustline(t) => t.account_id.clone(),
        LedgerEntryData::Offer(o) => o.seller_id.clone(),
        LedgerEntryData::Data(d) => d.account_id.clone(),
        LedgerEntryData::ClaimableBalance(_) => sponsor_of(entry)
            .cloned()
            .ok_or_else(|| anyhow!("internal error: a claimable balance without a sponsor"))?,
        other => bail!("internal error: a {} has no owner", other.name()),
    })
}

/// Who pays after a revocation: the source's own sponsor, unless that is
/// the owner, who then pays for itself.
fn next_sponsor(st: &Tracked, cx: &Op, owner: &AccountId) -> Option<AccountId> {
    let sponsor = st.carried.sponsors.get(&cx.source)?;
    (sponsor != owner).then(|| sponsor.clone())
}

/// Checks that `reserves` can move from one payer to the next.
fn can_move(
    st: &mut Tracked,
    owner: Option<&AccountId>,
    from: Option<&AccountId>,
    to: Option<&AccountId>,
    reserves: u32,
) -> Step<()> {
    let base_reserve = st.env.base_reserve;
    if let Some(from) = from {
        st.must_load_account(from)?;
    }
    if let Some(owner) = owner {
        st.must_load_account(owner)?;
    }
    let outcome = match (to, owner) {
        (Some(to), _) => {
            let paying = st.must_load_account(to)?;
            can_sponsor(account(&paying)?, reserves, base_reserve)
        }
        // The owner takes its own reserve back.
        (None, Some(owner)) if from.is_some() => {
            let owning = st.must_load_account(owner)?;
            let needed = i64::from(reserves) * i64::from(base_reserve);
            if available_balance(account(&owning)?, base_reserve) < needed {
                Err(Refusal::LowReserve)
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    };
    outcome.map_err(|r| r.or(revoked(RevokeSponsorshipResult::LowReserve)))
}

fn revoke_entry(key: &LedgerKey, cx: &Op, st: &mut Tracked) -> Step<()> {
    use RevokeSponsorshipResult as R;
    let Some(entry) = st.load(key)? else {
        return Err(revoked(R::DoesNotExist).into());
    };
    let from = sponsor_of(&entry).cloned();
    let owner = owner_of(&entry)?;
    let pays_now = from.as_ref().unwrap_or(&owner);
    require(*pays_now == cx.source, revoked(R::NotSponsor))?;
    let is_balance = matches!(entry.data, LedgerEntryData::ClaimableBalance(_));
    let to = next_sponsor(st, cx, &owner);
    require(to.is_some() || !is_balance, revoked(R::OnlyTransferable))?;
    if from.is_none() && to.is_none() {
        return Ok(());
    }
    // Only an entry that starts or stops being sponsored changes its
    // owner's count.
    let counted = (!is_balance && from.is_some() != to.is_some()).then_some(&owner);
    let moved = reserves(&entry)?;
    can_move(st, counted, from.as_ref(), to.as_ref(), moved)?;
    let more = i64::from(moved);
    if let Some(from) = &from {
        count(st, from, -more, 0)?;
    }
    if let Some(to) = &to {
        count(st, to, more, 0)?;
    }
    if let Some(owner) = counted {
        count(st, owner, 0, if to.is_some() { more } else { -more })?;
    }
    // Load it again: an account entry has just had its own count changed.
    let mut entry = st.must_load(key)?;
    set_sponsor(&mut entry, to);
    st.put(key, &entry);
    Ok(())
}

fn revoke_signer(op: &RevokeSponsorshipOpSigner, cx: &Op, st: &mut Tracked) -> Step<()> {
    use RevokeSponsorshipResult as R;
    let owner = &op.account_id;
    let Some(entry) = st.load(&account_key(owner))? else {
        return Err(revoked(R::DoesNotExist).into());
    };
    let a = account(&entry)?;
    let Some(at) = position(a, &op.signer_key) else {
        return Err(revoked(R::DoesNotExist).into());
    };
    let from = signer_sponsor(a, at);
    let pays_now = from.as_ref().unwrap_or(owner);
    require(*pays_now == cx.source, revoked(R::NotSponsor))?;
    let to = next_sponsor(st, cx, owner);
    if from.is_none() && to.is_none() {
        return Ok(());
    }
    let counted = (from.is_some() != to.is_some()).then_some(owner);
    can_move(st, counted, from.as_ref(), to.as_ref(), 1)?;
    if let Some(from) = &from {
        count(st, from, -1, 0)?;
    }
    if let Some(to) = &to {
        count(st, to, 1, 0)?;
    }
    if let Some(owner) = counted {
        count(st, owner, 0, if to.is_some() { 1 } else { -1 })?;
    }
    set_signer_sponsor(st, owner, at, to)?;
    Ok(())
}

/// Where the account lists a signer.
pub fn position(a: &AccountEntry, key: &SignerKey) -> Option<usize> {
    a.signers.iter().position(|s| s.key == *key)
}
