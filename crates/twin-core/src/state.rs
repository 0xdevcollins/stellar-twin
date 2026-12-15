//! Twin's ledger state, in two layers.
//!
//! * The mainnet copy holds entries as upstream served them. An entry is
//!   fetched the first time anything reads it and is kept from then on.
//! * The overlay holds Twin's own changes. It is a persistent map, so a
//!   snapshot is a cheap clone; that is what makes snapshot and revert cheap
//!   and lets simulations run on frozen copies while the state moves on.
//!
//! Every read, from the host or from an RPC call, goes overlay first, then
//! the mainnet copy, then upstream.

use crate::upstream::{RawEntry, Upstream, MAX_KEYS_PER_CALL};
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use soroban_env_host::storage::{EntryWithLiveUntil, SnapshotSource};
use soroban_env_host::xdr::{
    LedgerEntry, LedgerEntryData, LedgerEntryExt, LedgerKey, ReadXdr, ScErrorCode, ScErrorType,
    WriteXdr,
};
use soroban_env_host::{HostError, DEFAULT_XDR_RW_LIMITS};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, RwLock};

/// How far Twin can vouch for an entry's value at the fork ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mark {
    /// Last modified at or before the fork ledger, so it is exactly the value
    /// mainnet had at the fork.
    Exact,
    /// Changed on mainnet after the fork ledger. Twin cannot yet prove what it
    /// was at the fork, so it serves mainnet's newer value.
    Unverified,
    /// Written by Twin itself, so not a mainnet value at all.
    Local,
}

#[derive(Clone, Debug)]
pub struct StoredEntry {
    pub entry: Arc<LedgerEntry>,
    pub live_until: Option<u32>,
    pub mark: Mark,
}

/// Twin's own changes. `None` means Twin deleted the entry.
pub type Overlay = imbl::OrdMap<LedgerKey, Option<StoredEntry>>;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct MarkCounts {
    pub exact: u64,
    pub unverified: u64,
    /// Keys upstream had no entry for when Twin asked.
    pub absent: u64,
}

/// Entries copied from upstream, each fetched on first read.
pub struct MainnetCopy {
    upstream: Arc<Upstream>,
    fork_ledger: u32,
    entries: RwLock<HashMap<LedgerKey, Option<StoredEntry>>>,
}

impl MainnetCopy {
    pub fn new(upstream: Arc<Upstream>, fork_ledger: u32) -> Self {
        Self {
            upstream,
            fork_ledger,
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub fn fork_ledger(&self) -> u32 {
        self.fork_ledger
    }

    pub fn counts(&self) -> MarkCounts {
        let entries = self.entries.read().unwrap();
        let mut counts = MarkCounts::default();
        for slot in entries.values() {
            match slot.as_ref().map(|e| e.mark) {
                Some(Mark::Exact) => counts.exact += 1,
                Some(Mark::Unverified) => counts.unverified += 1,
                Some(Mark::Local) => {}
                None => counts.absent += 1,
            }
        }
        counts
    }

    /// Inserts entries read from upstream outside [`MainnetCopy::get_many`],
    /// such as the network settings read when the fork starts.
    pub fn insert_raw(&self, raw: &[RawEntry]) -> Result<()> {
        let mut entries = self.entries.write().unwrap();
        for e in raw {
            let (key, stored) = self.decode(e)?;
            entries.entry(key).or_insert(Some(stored));
        }
        Ok(())
    }

    /// Looks up every key, fetching the ones not seen yet in as few calls as
    /// upstream allows. Results are in the order of `keys`.
    pub fn get_many(&self, keys: &[LedgerKey]) -> Result<Vec<Option<StoredEntry>>> {
        let mut missing: Vec<&LedgerKey> = {
            let entries = self.entries.read().unwrap();
            keys.iter().filter(|k| !entries.contains_key(*k)).collect()
        };
        missing.sort();
        missing.dedup();
        for chunk in missing.chunks(MAX_KEYS_PER_CALL) {
            let encoded = chunk
                .iter()
                .map(|k| k.to_xdr_base64(DEFAULT_XDR_RW_LIMITS))
                .collect::<Result<Vec<_>, _>>()?;
            let reply = self.upstream.ledger_entries(&encoded)?;
            let mut found: HashMap<LedgerKey, StoredEntry> = HashMap::new();
            for raw in reply.entries.iter().flatten() {
                let (key, stored) = self.decode(raw)?;
                found.insert(key, stored);
            }
            let mut entries = self.entries.write().unwrap();
            for key in chunk {
                // The first value seen wins: another reader may have fetched
                // the same key meanwhile, and the copy must not change under
                // a running simulation.
                let value = found.remove(*key);
                entries.entry((*key).clone()).or_insert(value);
            }
        }
        let entries = self.entries.read().unwrap();
        keys.iter()
            .map(|k| {
                entries
                    .get(k)
                    .cloned()
                    .ok_or_else(|| anyhow!("internal error: key missing after fetch"))
            })
            .collect()
    }

    fn decode(&self, raw: &RawEntry) -> Result<(LedgerKey, StoredEntry)> {
        let key = LedgerKey::from_xdr_base64(&raw.key, DEFAULT_XDR_RW_LIMITS)
            .context("upstream returned a key that does not decode")?;
        let data = LedgerEntryData::from_xdr_base64(&raw.xdr, DEFAULT_XDR_RW_LIMITS)
            .context("upstream returned an entry that does not decode")?;
        let ext = match &raw.ext_xdr {
            Some(x) => LedgerEntryExt::from_xdr_base64(x, DEFAULT_XDR_RW_LIMITS)
                .context("upstream returned an entry extension that does not decode")?,
            None => LedgerEntryExt::V0,
        };
        let mark = if raw.last_modified_ledger_seq <= self.fork_ledger {
            Mark::Exact
        } else {
            Mark::Unverified
        };
        let entry = LedgerEntry {
            last_modified_ledger_seq: raw.last_modified_ledger_seq,
            data,
            ext,
        };
        Ok((
            key,
            StoredEntry {
                entry: Arc::new(entry),
                live_until: raw.live_until_ledger_seq,
                mark,
            },
        ))
    }
}

/// Added to the sequence number of every account copied from mainnet, so a
/// transaction built against Twin carries a sequence number mainnet will
/// refuse. Mainnet sequence numbers are below 10^18 until roughly ledger
/// 232 million, so an offset account reads as a 1 followed by its real
/// sequence number.
pub const SEQUENCE_OFFSET: i64 = 1_000_000_000_000_000_000;

/// A frozen view of the state: the overlay as it was when the view was
/// taken, over the shared mainnet copy. Simulations each get their own.
pub struct View {
    overlay: Overlay,
    copy: Arc<MainnetCopy>,
    strict: bool,
    /// Added to the sequence number of accounts served from the mainnet copy.
    sequence_offset: i64,
    /// The first read that failed. The host only sees an internal error, so
    /// the cause is kept here to report.
    failure: RefCell<Option<anyhow::Error>>,
}

impl View {
    pub fn new(overlay: Overlay, copy: Arc<MainnetCopy>, strict: bool) -> Self {
        Self {
            overlay,
            copy,
            strict,
            sequence_offset: 0,
            failure: RefCell::new(None),
        }
    }

    /// Serves accounts from the mainnet copy with `offset` added to their
    /// sequence numbers. Accounts Twin wrote already carry it.
    pub fn with_sequence_offset(mut self, offset: i64) -> Self {
        self.sequence_offset = offset;
        self
    }

    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    pub fn copy(&self) -> &Arc<MainnetCopy> {
        &self.copy
    }

    pub fn take_failure(&self) -> Option<anyhow::Error> {
        self.failure.borrow_mut().take()
    }

    /// Looks up every key through the layers. Results are in the order of
    /// `keys`.
    pub fn get_many(&self, keys: &[LedgerKey]) -> Result<Vec<Option<StoredEntry>>> {
        let mut results: Vec<Option<Option<StoredEntry>>> =
            keys.iter().map(|k| self.overlay.get(k).cloned()).collect();
        let misses: Vec<LedgerKey> = keys
            .iter()
            .zip(&results)
            .filter(|(_, r)| r.is_none())
            .map(|(k, _)| k.clone())
            .collect();
        if !misses.is_empty() {
            let mut fetched = self.copy.get_many(&misses)?.into_iter();
            for slot in results.iter_mut().filter(|r| r.is_none()) {
                let entry = fetched.next().flatten();
                *slot = Some(entry.map(|e| offset_sequence(e, self.sequence_offset)));
            }
        }
        let results: Vec<Option<StoredEntry>> = results.into_iter().map(Option::flatten).collect();
        if self.strict {
            for (key, entry) in keys.iter().zip(&results) {
                if let Some(e) = entry {
                    if e.mark == Mark::Unverified {
                        bail!(
                            "{} changed on mainnet in ledger {}, after the fork ledger {}; \
                             Twin cannot yet prove its value at the fork, and --strict refuses it",
                            describe_key(key),
                            e.entry.last_modified_ledger_seq,
                            self.copy.fork_ledger()
                        );
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn get(&self, key: &LedgerKey) -> Result<Option<StoredEntry>> {
        Ok(self.get_many(std::slice::from_ref(key))?.pop().flatten())
    }
}

impl SnapshotSource for View {
    fn get(&self, key: &Rc<LedgerKey>) -> Result<Option<EntryWithLiveUntil>, HostError> {
        match View::get(self, key) {
            Ok(entry) => Ok(entry.map(|e| (Rc::new((*e.entry).clone()), e.live_until))),
            Err(e) => {
                let mut failure = self.failure.borrow_mut();
                if failure.is_none() {
                    *failure = Some(e);
                }
                Err((ScErrorType::Storage, ScErrorCode::InternalError).into())
            }
        }
    }
}

/// Adds `offset` to the sequence number of an account entry; other entries
/// pass through unchanged.
fn offset_sequence(stored: StoredEntry, offset: i64) -> StoredEntry {
    if offset == 0 {
        return stored;
    }
    let LedgerEntryData::Account(account) = &stored.entry.data else {
        return stored;
    };
    let mut account = account.clone();
    account.seq_num.0 = account.seq_num.0.saturating_add(offset);
    let entry = LedgerEntry {
        data: LedgerEntryData::Account(account),
        ..(*stored.entry).clone()
    };
    StoredEntry {
        entry: Arc::new(entry),
        ..stored
    }
}

/// A short, readable name for a key, for messages.
pub fn describe_key(key: &LedgerKey) -> String {
    match key {
        LedgerKey::Account(k) => format!("account {}", k.account_id),
        LedgerKey::Trustline(k) => format!("trustline of {}", k.account_id),
        LedgerKey::ContractData(k) => format!("contract data of {}", k.contract),
        LedgerKey::ContractCode(k) => format!("contract code {}", hex::encode(k.hash.0)),
        LedgerKey::ConfigSetting(k) => format!("network setting {}", k.config_setting_id.name()),
        LedgerKey::Ttl(k) => format!("TTL {}", hex::encode(k.key_hash.0)),
        other => format!("{} entry", other.name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{
        AccountEntry, AccountEntryExt, AccountId, LedgerKeyAccount, PublicKey, SequenceNumber,
        String32, Thresholds, Uint256,
    };

    const FORK: u32 = 1_000;

    fn account(n: u8) -> (LedgerKey, LedgerEntryData) {
        let id = AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([n; 32])));
        let key = LedgerKey::Account(LedgerKeyAccount {
            account_id: id.clone(),
        });
        let data = LedgerEntryData::Account(AccountEntry {
            account_id: id,
            balance: 10,
            seq_num: SequenceNumber(1),
            num_sub_entries: 0,
            inflation_dest: None,
            flags: 0,
            home_domain: String32::default(),
            thresholds: Thresholds([1, 0, 0, 0]),
            signers: Default::default(),
            ext: AccountEntryExt::V0,
        });
        (key, data)
    }

    fn raw(n: u8, last_modified: u32) -> (LedgerKey, RawEntry) {
        let (key, data) = account(n);
        let raw = RawEntry {
            key: key.to_xdr_base64(DEFAULT_XDR_RW_LIMITS).unwrap(),
            xdr: data.to_xdr_base64(DEFAULT_XDR_RW_LIMITS).unwrap(),
            last_modified_ledger_seq: last_modified,
            live_until_ledger_seq: None,
            ext_xdr: None,
        };
        (key, raw)
    }

    /// A copy whose upstream is never reached: every key the tests read is
    /// inserted first.
    fn copy_with(entries: &[RawEntry]) -> Arc<MainnetCopy> {
        let upstream = Arc::new(Upstream::new("http://127.0.0.1:9").unwrap());
        let copy = Arc::new(MainnetCopy::new(upstream, FORK));
        copy.insert_raw(entries).unwrap();
        copy
    }

    #[test]
    fn marks_follow_the_fork_ledger() {
        let (at_fork, a) = raw(1, FORK);
        let (after_fork, b) = raw(2, FORK + 1);
        let copy = copy_with(&[a, b]);
        let view = View::new(Overlay::new(), copy.clone(), false);
        assert_eq!(view.get(&at_fork).unwrap().unwrap().mark, Mark::Exact);
        assert_eq!(
            view.get(&after_fork).unwrap().unwrap().mark,
            Mark::Unverified
        );
        let counts = copy.counts();
        assert_eq!((counts.exact, counts.unverified), (1, 1));
    }

    #[test]
    fn strict_refuses_unverified_entries_only() {
        let (exact, a) = raw(1, FORK - 5);
        let (unverified, b) = raw(2, FORK + 3);
        let view = View::new(Overlay::new(), copy_with(&[a, b]), true);
        assert!(view.get(&exact).unwrap().is_some());
        let err = view.get(&unverified).unwrap_err().to_string();
        assert!(err.contains("--strict"), "{err}");
    }

    #[test]
    fn overlay_shadows_the_mainnet_copy() {
        let (changed, a) = raw(1, FORK);
        let (deleted, b) = raw(2, FORK);
        let (_, mut local) = account(1);
        if let LedgerEntryData::Account(acc) = &mut local {
            acc.balance = 99;
        }
        let mut overlay = Overlay::new();
        overlay.insert(
            changed.clone(),
            Some(StoredEntry {
                entry: Arc::new(LedgerEntry {
                    last_modified_ledger_seq: FORK,
                    data: local,
                    ext: LedgerEntryExt::V0,
                }),
                live_until: None,
                mark: Mark::Local,
            }),
        );
        overlay.insert(deleted.clone(), None);
        let view = View::new(overlay, copy_with(&[a, b]), true);
        let got = view.get(&changed).unwrap().unwrap();
        assert_eq!(got.mark, Mark::Local);
        assert!(matches!(&got.entry.data, LedgerEntryData::Account(a) if a.balance == 99));
        assert!(view.get(&deleted).unwrap().is_none());
    }

    #[test]
    fn a_view_does_not_see_later_overlay_writes() {
        let (key, a) = raw(1, FORK);
        let copy = copy_with(&[a]);
        let mut overlay = Overlay::new();
        let before = View::new(overlay.clone(), copy.clone(), false);
        overlay.insert(key.clone(), None);
        let after = View::new(overlay, copy, false);
        assert!(before.get(&key).unwrap().is_some());
        assert!(after.get(&key).unwrap().is_none());
    }
}
