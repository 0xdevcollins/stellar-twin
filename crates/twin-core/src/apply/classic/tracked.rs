//! An operation's view of the state, and how an operation stops.

use super::entries::{
    account, account_liabilities, account_mut, add_account_balance, add_account_liabilities,
    add_trustline_balance, add_trustline_liabilities, authorized, holding_key, issuer_of,
    maintains_liabilities, trustline, trustline_liabilities, trustline_mut,
};
use super::Env;
use crate::apply::validate::{account_key, available_balance};
use crate::apply::working::{changes, Working};
use anyhow::{anyhow, Result};
use soroban_env_host::xdr::{
    AccountId, Asset, LedgerEntry, LedgerEntryChange, LedgerEntryData, LedgerEntryExt, LedgerKey,
    OperationResult, OperationResultTr,
};
use std::collections::BTreeMap;

/// Why an operation stopped before it was done.
pub enum Stop {
    /// It failed, as it would on the network.
    Failed(Box<OperationResult>),
    /// Twin could not run it.
    Broken(anyhow::Error),
}

pub type Step<T> = std::result::Result<T, Stop>;

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Broken(e)
    }
}

impl From<soroban_env_host::xdr::Error> for Stop {
    fn from(e: soroban_env_host::xdr::Error) -> Self {
        Stop::Broken(e.into())
    }
}

impl From<OperationResult> for Stop {
    fn from(r: OperationResult) -> Self {
        Stop::Failed(Box::new(r))
    }
}

impl From<OperationResultTr> for Stop {
    fn from(r: OperationResultTr) -> Self {
        OperationResult::OpInner(r).into()
    }
}

/// Stops with an operation's own failure, unless `holds`.
pub fn require(holds: bool, otherwise: impl Into<Stop>) -> Step<()> {
    if holds {
        Ok(())
    } else {
        Err(otherwise.into())
    }
}

/// What a transaction's operations pass on besides ledger entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// The last ID given to an offer on the network (LedgerHeader::idPool).
    pub id_pool: u64,
    /// Accounts whose future reserves another account pays: who pays, by
    /// whom they pay for.
    pub sponsors: BTreeMap<AccountId, AccountId>,
}

/// An operation's view of the state. Like stellar-core's LedgerTxn, it
/// records each entry the operation loads for writing: such an entry is
/// written back, stamped with this ledger, even if nothing changed.
pub struct Tracked<'a, 'e> {
    w: Working<'a>,
    pub env: &'e Env<'e>,
    pub carried: Carried,
    /// Each entry loaded for writing or created, in the order the operation
    /// first did so.
    touched: Vec<LedgerKey>,
    /// The value of each of them before the operation.
    before: BTreeMap<LedgerKey, Option<LedgerEntry>>,
}

impl<'a, 'e> Tracked<'a, 'e> {
    pub fn new(w: Working<'a>, env: &'e Env<'e>, carried: Carried) -> Self {
        Self {
            w,
            env,
            carried,
            touched: Vec::new(),
            before: BTreeMap::new(),
        }
    }

    /// A copy to try something on, kept only if it works out.
    pub fn fork(&self) -> Tracked<'a, 'e> {
        Tracked {
            w: self.w.fork(),
            env: self.env,
            carried: self.carried.clone(),
            touched: self.touched.clone(),
            before: self.before.clone(),
        }
    }

    pub fn ledger_seq(&self) -> u32 {
        self.w.ledger_seq
    }

    pub fn working(&self) -> &Working<'a> {
        &self.w
    }

    /// Reads an entry without recording it (loadWithoutRecord).
    pub fn peek(&self, key: &LedgerKey) -> Result<Option<LedgerEntry>> {
        Ok(self.w.get(key)?.map(|e| (*e.entry).clone()))
    }

    fn touch(&mut self, key: &LedgerKey, before: Option<&LedgerEntry>) {
        if !self.before.contains_key(key) {
            self.touched.push(key.clone());
            self.before.insert(key.clone(), before.cloned());
        }
    }

    /// Loads an entry for writing (LedgerTxn::load).
    pub fn load(&mut self, key: &LedgerKey) -> Result<Option<LedgerEntry>> {
        let entry = self.peek(key)?;
        if entry.is_some() {
            self.touch(key, entry.as_ref());
        }
        Ok(entry)
    }

    /// Reads an entry that must exist, without recording it.
    pub fn must_peek(&self, key: &LedgerKey) -> Result<LedgerEntry> {
        self.peek(key)?.ok_or_else(missing)
    }

    /// Loads an entry that must exist.
    pub fn must_load(&mut self, key: &LedgerKey) -> Result<LedgerEntry> {
        self.load(key)?.ok_or_else(missing)
    }

    /// Loads an account that must exist.
    pub fn must_load_account(&mut self, id: &AccountId) -> Result<LedgerEntry> {
        self.must_load(&account_key(id))
    }

    pub fn put(&mut self, key: &LedgerKey, entry: &LedgerEntry) {
        self.w
            .put(key.clone(), entry.data.clone(), entry.ext.clone(), None);
    }

    /// Writes an account loaded with [`Tracked::must_load_account`].
    pub fn put_account(&mut self, entry: &LedgerEntry) -> Result<()> {
        let key = account_key(&account(entry)?.account_id);
        self.put(&key, entry);
        Ok(())
    }

    pub fn create(&mut self, entry: LedgerEntry) {
        let key = entry.to_key();
        self.touch(&key, None);
        self.w.put(key, entry.data, entry.ext, None);
    }

    pub fn delete(&mut self, key: &LedgerKey) {
        self.w.delete(key.clone());
    }

    /// Writes back what the operation loaded, and returns the state it
    /// leaves and its changes.
    pub fn finish(self) -> Result<(Working<'a>, Carried, Vec<LedgerEntryChange>)> {
        let Tracked {
            mut w,
            carried,
            touched,
            before,
            ..
        } = self;
        let mut out = Vec::new();
        for key in &touched {
            if let Some(e) = w.get(key)? {
                w.put(key.clone(), e.entry.data.clone(), e.entry.ext.clone(), None);
            }
            let after = w.get(key)?.map(|e| (*e.entry).clone());
            let before = before.get(key).and_then(Option::as_ref);
            out.extend(changes(key, before, after.as_ref()));
        }
        Ok((w, carried, out))
    }

    /// What `id` holds `asset` in, for reading.
    pub fn peek_holding(&self, id: &AccountId, asset: &Asset) -> Result<Option<Holding>> {
        if issuer_of(asset) == Some(id) {
            return Ok(Some(Holding::Issuer));
        }
        Ok(self.peek(&holding_key(id, asset))?.map(Holding::of))
    }

    /// The same, for writing. Write it back with [`Tracked::put_holding`]
    /// before loading it again.
    pub fn holding(&mut self, id: &AccountId, asset: &Asset) -> Result<Option<Holding>> {
        if issuer_of(asset) == Some(id) {
            return Ok(Some(Holding::Issuer));
        }
        Ok(self.load(&holding_key(id, asset))?.map(Holding::of))
    }

    /// The same, for one that must exist.
    pub fn must_hold(&mut self, id: &AccountId, asset: &Asset) -> Result<Holding> {
        self.holding(id, asset)?.ok_or_else(missing)
    }

    pub fn put_holding(&mut self, holding: &Holding) {
        if let Holding::Entry(e) = holding {
            self.put(&e.to_key(), e);
        }
    }

    /// Adds to a balance and writes it. Whether there was room for it.
    pub fn add_to_balance(&mut self, id: &AccountId, asset: &Asset, delta: i64) -> Result<bool> {
        let mut holding = self.must_hold(id, asset)?;
        let fits = holding.add(delta, self.env.base_reserve)?;
        if fits {
            self.put_holding(&holding);
        }
        Ok(fits)
    }
}

fn missing() -> anyhow::Error {
    anyhow!("internal error: a ledger entry that must exist is missing")
}

/// What an account holds an asset in: lumens in its account entry, another
/// asset in a trustline (TrustLineWrapper).
pub enum Holding {
    /// An asset's own issuer holds none of it: it can pay and be paid any
    /// amount.
    Issuer,
    Entry(Box<LedgerEntry>),
}

impl Holding {
    fn of(entry: LedgerEntry) -> Self {
        Holding::Entry(Box::new(entry))
    }

    pub fn authorized(&self) -> Result<bool> {
        Ok(match self {
            Holding::Entry(e) if matches!(e.data, LedgerEntryData::Trustline(_)) => {
                authorized(trustline(e)?)
            }
            _ => true,
        })
    }

    pub fn maintains_liabilities(&self) -> Result<bool> {
        Ok(match self {
            Holding::Entry(e) if matches!(e.data, LedgerEntryData::Trustline(_)) => {
                maintains_liabilities(trustline(e)?)
            }
            _ => true,
        })
    }

    pub fn claws_back(&self) -> bool {
        match self {
            Holding::Entry(e) => match &e.data {
                LedgerEntryData::Trustline(t) => {
                    t.flags & super::entries::TRUSTLINE_CLAWBACK_ENABLED != 0
                }
                _ => false,
            },
            Holding::Issuer => false,
        }
    }

    /// What can be paid from it (getAvailableBalance).
    pub fn available(&self, base_reserve: u32) -> Result<i64> {
        Ok(match self {
            Holding::Issuer => i64::MAX,
            Holding::Entry(e) => match &e.data {
                LedgerEntryData::Trustline(t) => t.balance - trustline_liabilities(t).1,
                _ => available_balance(account(e)?, base_reserve),
            },
        })
    }

    /// What can be paid into it (getMaxAmountReceive).
    pub fn room(&self) -> Result<i64> {
        Ok(match self {
            Holding::Issuer => i64::MAX,
            Holding::Entry(e) => match &e.data {
                LedgerEntryData::Trustline(t) => t.limit - t.balance - trustline_liabilities(t).0,
                _ => {
                    let a = account(e)?;
                    i64::MAX - a.balance - account_liabilities(a).0
                }
            },
        })
    }

    pub fn add(&mut self, delta: i64, base_reserve: u32) -> Result<bool> {
        match self {
            Holding::Issuer => Ok(true),
            Holding::Entry(e) => match &e.data {
                LedgerEntryData::Trustline(_) => add_trustline_balance(trustline_mut(e)?, delta),
                _ => Ok(add_account_balance(account_mut(e)?, delta, base_reserve)),
            },
        }
    }

    pub fn add_liabilities(
        &mut self,
        buying: i64,
        selling: i64,
        base_reserve: u32,
    ) -> Result<bool> {
        match self {
            Holding::Issuer => Ok(true),
            Holding::Entry(e) => match &e.data {
                LedgerEntryData::Trustline(_) => {
                    add_trustline_liabilities(trustline_mut(e)?, buying, selling)
                }
                _ => Ok(add_account_liabilities(
                    account_mut(e)?,
                    buying,
                    selling,
                    base_reserve,
                )),
            },
        }
    }
}

/// A new entry, which its creator stamps.
pub fn new_entry(data: LedgerEntryData) -> LedgerEntry {
    LedgerEntry {
        last_modified_ledger_seq: 0,
        data,
        ext: LedgerEntryExt::V0,
    }
}
