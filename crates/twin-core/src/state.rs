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

use crate::books::{Books, Pair, Source};
use crate::follow::ForkHistory;
use crate::upstream::{RawEntry, Upstream, MAX_KEYS_PER_CALL};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soroban_env_host::storage::{EntryWithLiveUntil, SnapshotSource};
use soroban_env_host::xdr::{
    AccountEntry, LedgerEntry, LedgerEntryData, LedgerEntryExt, LedgerKey, LedgerKeyAccount,
    ReadXdr, ScErrorCode, ScErrorType, ScVal, WriteXdr,
};
use soroban_env_host::{HostError, DEFAULT_XDR_RW_LIMITS};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// How far Twin can vouch for an entry's value at the fork ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mark {
    /// Not changed on mainnet between the fork ledger and the ledger Twin
    /// read it at, so it is exactly the value mainnet had at the fork.
    Exact,
    /// Changed on mainnet after the fork ledger. Twin serves the value it had
    /// at the fork, taken from the meta of the first ledger that changed it.
    Recovered,
    /// Twin cannot prove what it was at the fork, so it serves the value it
    /// read, which may be newer.
    Unverified,
    /// Written by Twin itself, so not a mainnet value at all.
    Local,
}

#[derive(Clone, Debug, PartialEq)]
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
    pub recovered: u64,
    pub unverified: u64,
    /// Keys with no entry at the fork, whatever their mark.
    pub absent: u64,
    /// Keys an offline Twin was asked for that its cache does not hold.
    pub not_cached: u64,
}

/// An answer from the copy. An absence has a mark of its own: a key with no
/// entry upstream may have had one at the fork.
#[derive(Clone, Debug, PartialEq)]
pub struct Served {
    pub entry: Option<StoredEntry>,
    pub mark: Mark,
}

/// An answer to keep for later, with the upstream ledger it was read at.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub key: LedgerKey,
    pub served: Served,
    pub read_at: u32,
}

struct Slot {
    served: Served,
    /// The upstream ledger it was read at. None if Twin was offline and never
    /// read it, so the answer says nothing about the network.
    read_at: Option<u32>,
    /// Nothing Twin learns later will change its mark.
    settled: bool,
}

/// Entries copied from upstream, each fetched on first read.
pub struct MainnetCopy {
    /// None for a copy that holds recorded state only.
    upstream: Option<Arc<Upstream>>,
    history: Arc<ForkHistory>,
    /// No reader is ever given an unverified entry, so one that turns out to
    /// be newer than the fork can be replaced by its fork value.
    strict: bool,
    entries: RwLock<HashMap<LedgerKey, Slot>>,
    /// The order books, which are lists of offers (crate::books).
    books: Books,
    /// Raised whenever `entries` or `books` changes.
    revision: AtomicU64,
    /// Keys served as absent because Twin is offline and its cache does not
    /// hold them.
    not_cached: AtomicU64,
}

impl MainnetCopy {
    pub fn new(upstream: Arc<Upstream>, history: Arc<ForkHistory>, strict: bool) -> Self {
        Self {
            upstream: Some(upstream),
            history,
            strict,
            entries: RwLock::new(HashMap::new()),
            books: Books::new(Source::Nowhere),
            revision: AtomicU64::new(0),
            not_cached: AtomicU64::new(0),
        }
    }

    /// A copy that holds `entries` and nothing else. Reading any other key
    /// is an error, so a replay cannot use state that was not recorded.
    pub fn recorded(
        fork_ledger: u32,
        entries: impl IntoIterator<Item = (LedgerKey, Option<StoredEntry>)>,
    ) -> Self {
        let slot = |entry: Option<StoredEntry>| Slot {
            served: Served {
                entry,
                mark: Mark::Exact,
            },
            read_at: Some(fork_ledger),
            settled: true,
        };
        Self {
            upstream: None,
            history: Arc::new(ForkHistory::new(fork_ledger, false)),
            strict: false,
            entries: RwLock::new(entries.into_iter().map(|(k, e)| (k, slot(e))).collect()),
            books: Books::new(Source::Recorded),
            revision: AtomicU64::new(0),
            not_cached: AtomicU64::new(0),
        }
    }

    /// Takes the lists of offers from `source`.
    pub fn with_books(mut self, source: Source) -> Self {
        self.books = Books::new(source);
        self
    }

    pub fn books(&self) -> &Books {
        &self.books
    }

    /// Notes that what it holds changed.
    pub(crate) fn changed(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn count_not_cached(&self) {
        self.not_cached.fetch_add(1, Ordering::Relaxed);
    }

    /// Calls `f` with every entry it holds, in no order.
    pub(crate) fn each_held(&self, mut f: impl FnMut(&LedgerEntry)) {
        for slot in self.entries.read().unwrap().values() {
            if let Some(stored) = &slot.served.entry {
                f(&stored.entry);
            }
        }
    }

    /// Whether it has read `key` already.
    pub(crate) fn holds(&self, key: &LedgerKey) -> bool {
        self.entries.read().unwrap().contains_key(key)
    }

    /// Puts back answers an earlier Twin kept for this fork.
    pub fn restore(&self, kept: impl IntoIterator<Item = Kept>) {
        for Kept {
            key,
            served,
            read_at,
        } in kept
        {
            // What was unverified then may yet be proven, by a follower that
            // reads past the ledger it was read at.
            let settled = served.mark != Mark::Unverified || self.is_offline();
            let slot = Slot {
                served,
                read_at: Some(read_at),
                settled,
            };
            self.insert(key, slot);
        }
    }

    /// Every answer the network gave so far, sorted by key. What an offline
    /// Twin served as absent without asking is not one.
    pub fn kept(&self) -> Result<Vec<Kept>> {
        self.settle_all()?;
        let entries = self.entries.read().unwrap();
        let mut all: Vec<Kept> = entries
            .iter()
            .filter_map(|(key, slot)| {
                Some(Kept {
                    key: key.clone(),
                    served: slot.served.clone(),
                    read_at: slot.read_at?,
                })
            })
            .collect();
        all.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(all)
    }

    /// Differs from an earlier one if any answer was added or changed since.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn is_offline(&self) -> bool {
        self.upstream.as_ref().is_some_and(|u| u.is_offline())
    }

    /// The first value seen for a key wins.
    fn insert(&self, key: LedgerKey, slot: Slot) {
        let mut entries = self.entries.write().unwrap();
        entries.entry(key).or_insert(slot);
        self.changed();
    }

    pub fn fork_ledger(&self) -> u32 {
        self.history.fork_ledger()
    }

    pub fn history(&self) -> &ForkHistory {
        &self.history
    }

    pub fn counts(&self) -> Result<MarkCounts> {
        self.settle_all()?;
        let mut counts = MarkCounts {
            not_cached: self.not_cached.load(Ordering::Relaxed),
            ..Default::default()
        };
        for slot in self.entries.read().unwrap().values() {
            if slot.served.entry.is_none() {
                counts.absent += 1;
            }
            match (slot.served.mark, &slot.served.entry) {
                (Mark::Exact, Some(_)) => counts.exact += 1,
                (Mark::Recovered, _) => counts.recovered += 1,
                (Mark::Unverified, _) => counts.unverified += 1,
                (Mark::Exact, None) | (Mark::Local, _) => {}
            }
        }
        Ok(counts)
    }

    /// The entries Twin has read that mainnet changed after the fork, those
    /// with only a new time to live apart, and how many changed in all.
    pub fn drift(&self) -> Result<Value> {
        self.settle_all()?;
        let entries = self.entries.read().unwrap();
        let mut changed = Vec::new();
        let mut ttl_only = Vec::new();
        for (key, slot) in entries.iter() {
            let Some(drift) = self.history.drift(key)? else {
                continue;
            };
            let list = if drift.ttl_only {
                &mut ttl_only
            } else {
                &mut changed
            };
            list.push((
                std::cmp::Reverse(drift.last),
                key,
                json!({
                    "key": key.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
                    "entry": describe_key(key),
                    "mark": slot.served.mark,
                    "firstChange": drift.first,
                    "lastChange": drift.last,
                }),
            ));
        }
        let newest_first = |mut list: Vec<(_, &LedgerKey, Value)>| {
            list.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            list.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>()
        };
        let (entries_changed, ttls_changed) = self.history.totals();
        Ok(json!({
            "forkLedger": self.fork_ledger(),
            "throughLedger": self.history.through(),
            "changed": newest_first(changed),
            "ttlOnly": newest_first(ttl_only),
            "network": {
                "entriesChanged": entries_changed,
                "ttlOnlyChanged": ttls_changed,
            },
        }))
    }

    /// Every entry read so far, sorted by key.
    pub fn entries(&self) -> Result<Vec<(LedgerKey, Served)>> {
        self.settle_all()?;
        let entries = self.entries.read().unwrap();
        let mut all: Vec<_> = entries
            .iter()
            .map(|(k, s)| (k.clone(), s.served.clone()))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(all)
    }

    /// Inserts entries as if upstream had returned them at ledger `read_at`.
    #[cfg(test)]
    fn insert_raw(&self, raw: &[RawEntry], read_at: u32) -> Result<()> {
        for e in raw {
            let (key, read) = decode(e)?;
            let slot = self.slot(&key, Some(read), read_at)?;
            self.insert(key, slot);
        }
        Ok(())
    }

    /// Looks up every key, fetching the ones not seen yet in as few calls as
    /// upstream allows. Results are in the order of `keys`.
    pub fn get_many(&self, keys: &[LedgerKey]) -> Result<Vec<Served>> {
        let (mut missing, mut unsettled): (Vec<&LedgerKey>, Vec<&LedgerKey>) = {
            let entries = self.entries.read().unwrap();
            let missing = keys.iter().filter(|k| !entries.contains_key(*k));
            let unsettled = keys
                .iter()
                .filter(|k| entries.get(*k).is_some_and(|s| !s.settled));
            (missing.collect(), unsettled.collect())
        };
        missing.sort();
        missing.dedup();
        unsettled.dedup();
        self.settle(&unsettled)?;
        let upstream = match (&self.upstream, missing.first()) {
            (Some(upstream), _) => upstream,
            (None, Some(key)) => bail!("{} is not in the recorded state", describe_key(key)),
            (None, None) => return self.served(keys),
        };
        if upstream.is_offline() {
            for key in missing {
                self.not_in_cache(key);
            }
            return self.served(keys);
        }
        for chunk in missing.chunks(MAX_KEYS_PER_CALL) {
            let encoded = chunk
                .iter()
                .map(|k| k.to_xdr_base64(DEFAULT_XDR_RW_LIMITS))
                .collect::<Result<Vec<_>, _>>()?;
            let reply = upstream.ledger_entries(&encoded)?;
            let mut found: HashMap<LedgerKey, StoredEntry> = HashMap::new();
            for raw in reply.entries.iter().flatten() {
                let (key, read) = decode(raw)?;
                found.insert(key, read);
            }
            let read_at = reply.latest_ledger;
            let mut waited = false;
            for key in chunk {
                let read = found.remove(*key);
                let mut slot = self.slot(key, read.clone(), read_at)?;
                if !slot.settled && !waited {
                    // A ledger closed since the follower last looked.
                    self.history.wait_for(read_at);
                    waited = true;
                    slot = self.slot(key, read, read_at)?;
                }
                // The first value seen wins: another reader may have fetched
                // the same key meanwhile, and the copy must not change under
                // a running simulation.
                self.insert((*key).clone(), slot);
            }
        }
        self.served(keys)
    }

    /// Serves `key` as absent, unverified. That is right for anything made on
    /// this Twin, such as a new account's balance in a token, and wrong for
    /// whatever the network has but nobody read while the cache was filled.
    fn not_in_cache(&self, key: &LedgerKey) {
        tracing::warn!(
            "not in the cache, so served as absent: {}",
            describe_key(key)
        );
        self.count_not_cached();
        let slot = Slot {
            served: Served {
                entry: None,
                mark: Mark::Unverified,
            },
            read_at: None,
            settled: true,
        };
        self.insert(key.clone(), slot);
    }

    /// Keys already in the copy.
    fn served(&self, keys: &[LedgerKey]) -> Result<Vec<Served>> {
        let entries = self.entries.read().unwrap();
        keys.iter()
            .map(|k| {
                entries
                    .get(k)
                    .map(|s| s.served.clone())
                    .ok_or_else(|| anyhow!("internal error: key missing after fetch"))
            })
            .collect()
    }

    /// What to serve for `key`, given what upstream returned at `read_at`.
    fn slot(&self, key: &LedgerKey, read: Option<StoredEntry>, read_at: u32) -> Result<Slot> {
        Ok(match self.history.at_fork(key, read.as_ref(), read_at)? {
            Some(proven) => Slot {
                served: Served {
                    entry: proven.entry,
                    mark: proven.mark,
                },
                read_at: Some(read_at),
                settled: true,
            },
            None => Slot {
                served: Served {
                    entry: read,
                    mark: Mark::Unverified,
                },
                read_at: Some(read_at),
                // If the follower has read past `read_at` and still cannot
                // prove the value, it never will.
                settled: self.history.through() >= read_at,
            },
        })
    }

    /// Tries again to prove entries that were read before the follower had
    /// caught up. A value already served does not change; if it turns out to
    /// be newer than the fork, it stays unverified.
    fn settle(&self, keys: &[&LedgerKey]) -> Result<()> {
        for key in keys {
            let (read, read_at) = {
                let entries = self.entries.read().unwrap();
                let Some(slot) = entries.get(*key).filter(|s| !s.settled) else {
                    continue;
                };
                (slot.served.entry.clone(), slot.read_at)
            };
            let Some(read_at) = read_at else {
                continue;
            };
            let mut slot = self.slot(key, read.clone(), read_at)?;
            if !slot.settled {
                continue;
            }
            let same = match (&slot.served.entry, &read) {
                (Some(a), Some(b)) => a.entry == b.entry && a.live_until == b.live_until,
                (None, None) => true,
                _ => false,
            };
            if !same && !self.strict {
                slot.served = Served {
                    entry: read,
                    mark: Mark::Unverified,
                };
            }
            self.entries.write().unwrap().insert((*key).clone(), slot);
            self.changed();
        }
        Ok(())
    }

    fn settle_all(&self) -> Result<()> {
        let unsettled: Vec<LedgerKey> = {
            let entries = self.entries.read().unwrap();
            let unsettled = entries.iter().filter(|(_, s)| !s.settled);
            unsettled.map(|(k, _)| k.clone()).collect()
        };
        self.settle(&unsettled.iter().collect::<Vec<_>>())
    }
}

/// Decodes an entry as upstream returned it. Its mark is for
/// [`MainnetCopy::slot`] to decide.
pub(crate) fn decode(raw: &RawEntry) -> Result<(LedgerKey, StoredEntry)> {
    let key = LedgerKey::from_xdr_base64(&raw.key, DEFAULT_XDR_RW_LIMITS)
        .context("upstream returned a key that does not decode")?;
    let data = LedgerEntryData::from_xdr_base64(&raw.xdr, DEFAULT_XDR_RW_LIMITS)
        .context("upstream returned an entry that does not decode")?;
    let ext = match &raw.ext_xdr {
        Some(x) => LedgerEntryExt::from_xdr_base64(x, DEFAULT_XDR_RW_LIMITS)
            .context("upstream returned an entry extension that does not decode")?,
        None => LedgerEntryExt::V0,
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
            mark: Mark::Unverified,
        },
    ))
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
    /// The keys read so far, if they are being recorded.
    reads: RefCell<Option<BTreeSet<LedgerKey>>>,
    /// The order books read that Twin cannot prove.
    unproven: RefCell<BTreeSet<Pair>>,
}

impl View {
    pub fn new(overlay: Overlay, copy: Arc<MainnetCopy>, strict: bool) -> Self {
        Self {
            overlay,
            copy,
            strict,
            sequence_offset: 0,
            failure: RefCell::new(None),
            reads: RefCell::new(None),
            unproven: RefCell::default(),
        }
    }

    /// Serves accounts from the mainnet copy with `offset` added to their
    /// sequence numbers. Accounts Twin wrote already carry it.
    pub fn with_sequence_offset(mut self, offset: i64) -> Self {
        self.sequence_offset = offset;
        self
    }

    /// The sequence number `account` would have on the network: without what
    /// Twin added to it, if it is a copy of an account there.
    pub fn network_sequence(&self, account: &AccountEntry) -> Result<i64> {
        let sequence = account.seq_num.0;
        if self.sequence_offset == 0 || sequence < self.sequence_offset {
            return Ok(sequence);
        }
        let key = LedgerKey::Account(LedgerKeyAccount {
            account_id: account.account_id.clone(),
        });
        let copied = self.copy.get_many(&[key])?;
        Ok(match copied.first().and_then(|s| s.entry.as_ref()) {
            Some(_) => sequence - self.sequence_offset,
            None => sequence,
        })
    }

    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    pub fn is_strict(&self) -> bool {
        self.strict
    }

    pub fn copy(&self) -> &Arc<MainnetCopy> {
        &self.copy
    }

    /// From now on, keeps every key read for [`View::take_reads`].
    pub fn record_reads(&self) {
        *self.reads.borrow_mut() = Some(BTreeSet::new());
    }

    pub fn take_reads(&self) -> BTreeSet<LedgerKey> {
        self.reads.borrow_mut().take().unwrap_or_default()
    }

    pub(crate) fn note_unproven(&self, pair: &Pair) {
        self.unproven.borrow_mut().insert(pair.clone());
    }

    /// The order books read that may not be what they were at the fork.
    pub fn take_unproven(&self) -> BTreeSet<Pair> {
        self.unproven.take()
    }

    pub fn take_failure(&self) -> Option<anyhow::Error> {
        self.failure.borrow_mut().take()
    }

    /// Looks up every key through the layers. Results are in the order of
    /// `keys`.
    pub fn get_many(&self, keys: &[LedgerKey]) -> Result<Vec<Option<StoredEntry>>> {
        if let Some(reads) = self.reads.borrow_mut().as_mut() {
            reads.extend(keys.iter().cloned());
        }
        let mut results: Vec<Option<Option<StoredEntry>>> =
            keys.iter().map(|k| self.overlay.get(k).cloned()).collect();
        let misses: Vec<LedgerKey> = keys
            .iter()
            .zip(&results)
            .filter(|(_, r)| r.is_none())
            .map(|(k, _)| k.clone())
            .collect();
        if !misses.is_empty() {
            let fetched = self.copy.get_many(&misses)?;
            if self.strict {
                if let Some(i) = fetched.iter().position(|s| s.mark == Mark::Unverified) {
                    if self.copy.is_offline() {
                        bail!(
                            "the cache does not prove what {} held at the fork ledger {}, and \
                             --strict refuses it",
                            describe_key(&misses[i]),
                            self.copy.fork_ledger()
                        );
                    }
                    bail!(
                        "Twin cannot prove what {} held at the fork ledger {} (mainnet has \
                         changed it since, or it is temporary and may have expired since, or Twin \
                         has not read the ledgers in between yet), and --strict refuses it",
                        describe_key(&misses[i]),
                        self.copy.fork_ledger()
                    );
                }
            }
            let mut fetched = fetched.into_iter();
            for slot in results.iter_mut().filter(|r| r.is_none()) {
                let entry = fetched.next().and_then(|s| s.entry);
                *slot = Some(entry.map(|e| offset_sequence(e, self.sequence_offset)));
            }
        }
        Ok(results.into_iter().map(Option::flatten).collect())
    }

    pub fn get(&self, key: &LedgerKey) -> Result<Option<StoredEntry>> {
        Ok(self.get_many(std::slice::from_ref(key))?.pop().flatten())
    }

    /// Fetches entries that are likely to be read next, in one call rather
    /// than one each. This is not a read of them.
    pub fn warm(&self, mut keys: Vec<LedgerKey>) -> Result<()> {
        if self.copy.upstream.as_ref().is_some_and(|u| !u.is_offline()) {
            keys.retain(|k| !self.overlay.contains_key(k));
            self.copy.get_many(&keys)?;
        }
        Ok(())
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
        LedgerKey::ContractData(k) => match &k.key {
            ScVal::LedgerKeyContractInstance => format!("contract instance of {}", k.contract),
            key => format!(
                "contract data {} of {}",
                crate::trace::short(key, &|_| None),
                k.contract
            ),
        },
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
        let history = Arc::new(ForkHistory::new(FORK, false));
        let copy = Arc::new(MainnetCopy::new(upstream, history, false));
        copy.insert_raw(entries, FORK).unwrap();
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
        let counts = copy.counts().unwrap();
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
