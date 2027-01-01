//! The operations on an account itself: creating, configuring and merging
//! it, its data entries and its sequence number.

use super::entries::{
    account, account_mut, add_account_balance, extension_v2, extension_v2_mut, sponsorship_counts,
    ACCOUNT_FLAGS, AUTH_CLAWBACK_ENABLED, AUTH_IMMUTABLE, AUTH_REVOCABLE,
};
use super::tracked::{new_entry, require, Step, Tracked};
use super::{events, sponsorship, Done, Op};
use crate::apply::frame::account_of;
use crate::apply::set_seq_ext;
use crate::apply::validate::{account_key, available_balance};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountId, AccountMergeResult, Asset, BumpSequenceOp,
    BumpSequenceResult, CreateAccountOp, CreateAccountResult, DataEntry, DataEntryExt,
    LedgerEntryData, LedgerKey, LedgerKeyData, ManageDataOp, ManageDataResult, MuxedAccount,
    OperationResultTr, ScAddress, SequenceNumber, SetOptionsOp, SetOptionsResult, Signer,
    SignerKey, SponsorshipDescriptor, String64, Thresholds,
};

/// The most signers an account may have.
const SIGNER_LIMIT: usize = 20;

pub fn create(op: &CreateAccountOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use CreateAccountResult as R;
    let result = OperationResultTr::CreateAccount;
    let exists = st.load(&account_key(&op.destination))?.is_some();
    require(!exists, result(R::AlreadyExist))?;
    let new = new_entry(LedgerEntryData::Account(AccountEntry {
        account_id: op.destination.clone(),
        balance: op.starting_balance,
        seq_num: SequenceNumber(i64::from(st.ledger_seq()) << 32),
        num_sub_entries: 0,
        inflation_dest: None,
        flags: 0,
        home_domain: Default::default(),
        thresholds: Thresholds([1, 0, 0, 0]),
        signers: Default::default(),
        ext: AccountEntryExt::V0,
    }));
    // Meta lists the source before the new account, whatever fails first.
    st.must_load_account(&cx.source)?;
    sponsorship::create_entry(st, new, &op.destination)?
        .map_err(|r| r.or(result(R::LowReserve)))?;
    let base_reserve = st.env.base_reserve;
    let mut entry = st.must_load_account(&cx.source)?;
    let source = account_mut(&mut entry)?;
    let affordable = available_balance(source, base_reserve) >= op.starting_balance;
    require(affordable, result(R::Underfunded))?;
    if !add_account_balance(source, -op.starting_balance, base_reserve) {
        return Err(anyhow::anyhow!(
            "internal error: an affordable starting balance could not be debited"
        )
        .into());
    }
    st.put_account(&entry)?;
    let event = events::transfer(
        st.env,
        &Asset::Native,
        &cx.address(),
        &ScAddress::Account(op.destination.clone()),
        op.starting_balance,
        true,
    )?;
    Ok(Done {
        result: result(R::Success),
        events: vec![event],
    })
}

/// SetOptions' own rules.
pub fn check_options(op: &SetOptionsOp, source: &AccountId) -> Result<(), SetOptionsResult> {
    use SetOptionsResult as R;
    let (set, clear) = (op.set_flags.unwrap_or(0), op.clear_flags.unwrap_or(0));
    if (set | clear) & !ACCOUNT_FLAGS != 0 {
        return Err(R::UnknownFlag);
    }
    if set & clear != 0 {
        return Err(R::BadFlags);
    }
    let weights = [
        op.master_weight,
        op.low_threshold,
        op.med_threshold,
        op.high_threshold,
    ];
    if weights.iter().flatten().any(|w| *w > u8::MAX.into()) {
        return Err(R::ThresholdOutOfRange);
    }
    if let Some(signer) = &op.signer {
        let AccountId(soroban_env_host::xdr::PublicKey::PublicKeyTypeEd25519(own)) = source;
        let bad = match &signer.key {
            SignerKey::Ed25519(k) => k == own,
            SignerKey::Ed25519SignedPayload(p) => p.payload.is_empty(),
            _ => false,
        };
        if bad || signer.weight > u8::MAX.into() {
            return Err(R::BadSigner);
        }
    }
    if op.home_domain.as_ref().is_some_and(|d| !printable(d)) {
        return Err(R::InvalidHomeDomain);
    }
    Ok(())
}

/// Whether text has only the characters stellar-core allows in names.
pub fn printable(text: &[u8]) -> bool {
    text.iter().all(|c| (0x20..0x7f).contains(c))
}

pub fn set_options(op: &SetOptionsOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use SetOptionsResult as R;
    let result = OperationResultTr::SetOptions;
    let mut entry = st.must_load_account(&cx.source)?;
    if let Some(destination) = &op.inflation_dest {
        let exists = *destination == cx.source || st.peek(&account_key(destination))?.is_some();
        require(exists, result(R::InvalidInflation))?;
        account_mut(&mut entry)?.inflation_dest = Some(destination.clone());
    }
    let a = account_mut(&mut entry)?;
    for (flags, set) in [(op.clear_flags, false), (op.set_flags, true)] {
        let Some(flags) = flags else { continue };
        let locked = flags & ACCOUNT_FLAGS != 0 && a.flags & AUTH_IMMUTABLE != 0;
        require(!locked, result(R::CantChange))?;
        if set {
            a.flags |= flags;
        } else {
            a.flags &= !flags;
        }
    }
    if op.clear_flags.is_some() || op.set_flags.is_some() {
        let valid = a.flags & AUTH_CLAWBACK_ENABLED == 0 || a.flags & AUTH_REVOCABLE != 0;
        require(valid, result(R::AuthRevocableRequired))?;
    }
    if let Some(domain) = &op.home_domain {
        a.home_domain = domain.clone();
    }
    let weights = [
        op.master_weight,
        op.low_threshold,
        op.med_threshold,
        op.high_threshold,
    ];
    for (held, new) in a.thresholds.0.iter_mut().zip(weights) {
        if let Some(new) = new {
            *held = new as u8;
        }
    }
    st.put_account(&entry)?;
    if let Some(signer) = &op.signer {
        set_signer(signer, cx, st)?;
    }
    Ok(Done::quietly(result(R::Success)))
}

/// Adds a signer, changes its weight, or (with a weight of 0) removes it.
fn set_signer(signer: &Signer, cx: &Op, st: &mut Tracked) -> Step<()> {
    use SetOptionsResult as R;
    let result = OperationResultTr::SetOptions;
    let mut entry = st.must_load_account(&cx.source)?;
    let a = account_mut(&mut entry)?;
    let held = sponsorship::position(a, &signer.key);
    if signer.weight == 0 {
        if let Some(at) = held {
            sponsorship::remove_signer(st, &cx.source, at)?;
        }
        return Ok(());
    }
    let mut signers = a.signers.to_vec();
    if let Some(at) = held {
        signers[at].weight = signer.weight;
        a.signers = signers.try_into()?;
        st.put_account(&entry)?;
        return Ok(());
    }
    require(signers.len() < SIGNER_LIMIT, result(R::TooManySigners))?;
    // Signers are kept in the order of their keys.
    let at = signers.partition_point(|s| s.key < signer.key);
    signers.insert(at, signer.clone());
    a.signers = signers.try_into()?;
    if extension_v2(a).is_some() {
        let v2 = extension_v2_mut(a);
        let mut ids = v2.signer_sponsoring_i_ds.to_vec();
        ids.insert(at, SponsorshipDescriptor(None));
        v2.signer_sponsoring_i_ds = ids.try_into()?;
    }
    st.put_account(&entry)?;
    sponsorship::add_signer(st, &cx.source, at)?.map_err(|r| r.or(result(R::LowReserve)))
}

pub fn data_key(id: &AccountId, name: &String64) -> LedgerKey {
    LedgerKey::Data(LedgerKeyData {
        account_id: id.clone(),
        data_name: name.clone(),
    })
}

/// Sets or deletes one of the account's data entries.
pub fn manage_data(op: &ManageDataOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use ManageDataResult as R;
    let result = OperationResultTr::ManageData;
    let key = data_key(&cx.source, &op.data_name);
    match (st.load(&key)?, &op.data_value) {
        (Some(mut entry), Some(value)) => {
            if let LedgerEntryData::Data(d) = &mut entry.data {
                d.data_value = value.clone();
            }
            st.put(&key, &entry);
        }
        (None, Some(value)) => {
            let new = new_entry(LedgerEntryData::Data(DataEntry {
                account_id: cx.source.clone(),
                data_name: op.data_name.clone(),
                data_value: value.clone(),
                ext: DataEntryExt::V0,
            }));
            sponsorship::create_entry(st, new, &cx.source)?
                .map_err(|r| r.or(result(R::LowReserve)))?;
        }
        (Some(entry), None) => sponsorship::remove_entry(st, &entry, &cx.source)?,
        (None, None) => return Err(result(R::NameNotFound).into()),
    }
    Ok(Done::quietly(result(R::Success)))
}

pub fn bump_sequence(op: &BumpSequenceOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    let mut entry = st.must_load_account(&cx.source)?;
    let a = account_mut(&mut entry)?;
    set_seq_ext(a, st.ledger_seq(), st.env.close_time);
    a.seq_num = a.seq_num.clone().max(op.bump_to.clone());
    st.put_account(&entry)?;
    Ok(Done::quietly(OperationResultTr::BumpSequence(
        BumpSequenceResult::Success,
    )))
}

/// Moves everything the account has to another, and deletes it.
pub fn merge(destination: &MuxedAccount, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use AccountMergeResult as R;
    let result = OperationResultTr::AccountMerge;
    let destination_id = account_of(destination);
    let exists = st.load(&account_key(&destination_id))?.is_some();
    require(exists, result(R::NoAccount))?;
    let entry = st.must_load_account(&cx.source)?;
    let a = account(&entry)?;
    require(a.flags & AUTH_IMMUTABLE == 0, result(R::ImmutableSet))?;
    let only_signers = a.num_sub_entries as usize == a.signers.len();
    require(only_signers, result(R::HasSubEntries))?;
    // A later transaction could otherwise run again once the account is
    // created anew.
    let starting = i64::from(st.ledger_seq()) << 32;
    let sequence = st.working().network_sequence(a)?;
    require(sequence < starting, result(R::SeqnumTooFar))?;
    let sponsoring =
        st.carried.sponsors.values().any(|s| *s == cx.source) || sponsorship_counts(a).0 > 0;
    require(!sponsoring, result(R::IsSponsor))?;
    for at in (0..a.signers.len()).rev() {
        sponsorship::remove_signer(st, &cx.source, at)?;
    }
    let entry = st.must_load_account(&cx.source)?;
    let balance = account(&entry)?.balance;
    let paid = st.add_to_balance(&destination_id, &Asset::Native, balance)?;
    require(paid, result(R::DestFull))?;
    sponsorship::remove_entry(st, &entry, &cx.source)?;
    let event = events::transfer(
        st.env,
        &Asset::Native,
        &cx.address(),
        &events::muxed_address(destination),
        balance,
        true,
    )?;
    Ok(Done {
        result: result(R::Success(balance)),
        events: vec![event],
    })
}
