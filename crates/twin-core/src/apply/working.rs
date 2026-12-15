//! The state while a ledger is being applied: a frozen view plus what the
//! ledger has written so far, and the meta changes those writes make.
//!
//! Twin keeps an entry's TTL inside the entry (`StoredEntry::live_until`),
//! where stellar-core keeps a separate TTL entry. Meta shows TTL entries as
//! stellar-core does, so they are built here when needed. Twin does not
//! know when mainnet last changed a TTL, so a TTL Twin has not written
//! carries its entry's `lastModifiedLedgerSeq`.

use crate::chain::sha256;
use crate::state::{Mark, StoredEntry, View};
use crate::XDR_LIMITS;
use anyhow::Result;
use soroban_env_host::xdr::{
    Hash, LedgerEntry, LedgerEntryChange, LedgerEntryData, LedgerEntryExt, LedgerKey, LedgerKeyTtl,
    TtlEntry, WriteXdr,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct Working<'a> {
    view: &'a View,
    /// The ledger being applied; every write is stamped with it.
    pub ledger_seq: u32,
    written: BTreeMap<LedgerKey, Option<StoredEntry>>,
}

impl<'a> Working<'a> {
    pub fn new(view: &'a View, ledger_seq: u32) -> Self {
        Self {
            view,
            ledger_seq,
            written: BTreeMap::new(),
        }
    }

    pub fn get(&self, key: &LedgerKey) -> Result<Option<StoredEntry>> {
        match self.written.get(key) {
            Some(v) => Ok(v.clone()),
            None => self.view.get(key),
        }
    }

    /// Reads every key at once, so the ones Twin has not seen are fetched in
    /// one upstream call.
    pub fn get_many(&self, keys: &[LedgerKey]) -> Result<Vec<Option<StoredEntry>>> {
        let fetched = self.view.get_many(keys)?;
        Ok(keys
            .iter()
            .zip(fetched)
            .map(|(k, v)| match self.written.get(k) {
                Some(w) => w.clone(),
                None => v,
            })
            .collect())
    }

    /// Writes `data` with TTL `live_until`, stamped with this ledger.
    pub fn put(
        &mut self,
        key: LedgerKey,
        data: LedgerEntryData,
        ext: LedgerEntryExt,
        live_until: Option<u32>,
    ) {
        let entry = LedgerEntry {
            last_modified_ledger_seq: self.ledger_seq,
            data,
            ext,
        };
        self.put_entry(key, entry, live_until);
    }

    /// Writes `entry` as given, without restamping it.
    pub fn put_entry(&mut self, key: LedgerKey, entry: LedgerEntry, live_until: Option<u32>) {
        self.written.insert(
            key,
            Some(StoredEntry {
                entry: Arc::new(entry),
                live_until,
                mark: Mark::Local,
            }),
        );
    }

    pub fn delete(&mut self, key: LedgerKey) {
        self.written.insert(key, None);
    }

    /// Everything this ledger wrote, to commit to the overlay.
    pub fn into_writes(self) -> Vec<(LedgerKey, Option<StoredEntry>)> {
        self.written.into_iter().collect()
    }

    /// A copy to try an operation on: its writes are kept only if it
    /// succeeds.
    pub fn fork(&self) -> Working<'a> {
        Working {
            view: self.view,
            ledger_seq: self.ledger_seq,
            written: self.written.clone(),
        }
    }
}

pub fn ttl_key(key: &LedgerKey) -> Result<LedgerKey> {
    Ok(LedgerKey::Ttl(LedgerKeyTtl {
        key_hash: Hash(sha256(&key.to_xdr(XDR_LIMITS)?)),
    }))
}

/// The TTL entry stellar-core would hold for `key`.
pub fn ttl_entry(key: &LedgerKey, live_until: u32, last_modified: u32) -> Result<LedgerEntry> {
    let LedgerKey::Ttl(LedgerKeyTtl { key_hash }) = ttl_key(key)? else {
        unreachable!()
    };
    Ok(LedgerEntry {
        last_modified_ledger_seq: last_modified,
        data: LedgerEntryData::Ttl(TtlEntry {
            key_hash,
            live_until_ledger_seq: live_until,
        }),
        ext: LedgerEntryExt::V0,
    })
}

/// The changes stellar-core records for an entry written in a step:
/// STATE then UPDATED or REMOVED if it existed, CREATED if it did not.
/// Like stellar-core, an entry loaded for writing shows STATE and UPDATED
/// even when nothing changed.
pub fn changes(
    key: &LedgerKey,
    before: Option<&LedgerEntry>,
    after: Option<&LedgerEntry>,
) -> Vec<LedgerEntryChange> {
    match (before, after) {
        (Some(b), Some(a)) => vec![
            LedgerEntryChange::State(b.clone()),
            LedgerEntryChange::Updated(a.clone()),
        ],
        (Some(b), None) => vec![
            LedgerEntryChange::State(b.clone()),
            LedgerEntryChange::Removed(key.clone()),
        ],
        (None, Some(a)) => vec![LedgerEntryChange::Created(a.clone())],
        (None, None) => vec![],
    }
}
