//! Follows the forked network after the fork, so Twin can still tell what an
//! entry held at the fork ledger once the network has changed it.
//!
//! Stellar RPC only reads current state, but every ledger's close meta
//! records the value each entry had just before the ledger changed it. Twin
//! reads every ledger that closes after the fork and keeps, for each entry,
//! the value before its first change: the value at the fork.
//!
//! A value read from upstream at ledger L is proven once Twin has read every
//! ledger up to L. If the network closed a ledger in between, the reader
//! wakes the follower and waits for it, which takes about one call.

use crate::books::Pair;
use crate::chain::sha256;
use crate::horizon::Listed;
use crate::state::{Mark, StoredEntry};
use crate::upstream::Upstream;
use crate::XDR_LIMITS;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use soroban_env_host::xdr::{
    Asset, ContractDataDurability, LedgerCloseMeta, LedgerEntry, LedgerEntryChange,
    LedgerEntryData, LedgerKey, LedgerKeyTtl, ReadXdr, ScVal, TransactionMeta, WriteXdr,
};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// Ledgers asked for in one call when catching up.
const BATCH: u32 = 5;

/// How long to leave upstream alone after reading its newest ledger. A
/// ledger closes about every 5 to 6 seconds.
const AFTER_LEDGER: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_secs(1);
const AFTER_FAILURE: Duration = Duration::from_secs(5);

/// The least time between attempts, however much a reader is waiting. A
/// load-balanced upstream can take a moment to serve its newest ledger
/// everywhere.
const RETRY: Duration = Duration::from_millis(500);

/// A reader waits for the follower only if it is at most this many ledgers
/// behind, and no longer than this.
const NEAR: u32 = 5;
const MAX_WAIT: Duration = Duration::from_secs(10);

/// Failures in a row after which readers stop waiting for the follower.
const GIVE_UP_AFTER: u32 = 5;

/// What an entry held before its first change after the fork.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Before<T> {
    Held(T),
    /// The network created it after the fork.
    Absent,
    /// The meta shows a change but not the value before it: an entry that
    /// was restored from the archive, or evicted.
    Unknown,
}

#[derive(Debug, Clone)]
struct Change<T> {
    before: Before<T>,
    /// The first and the last ledger that changed it.
    first: u32,
    last: u32,
}

type Changes<T> = HashMap<[u8; 32], Change<T>>;

/// Offers as they were at the fork, by the hash of the two assets.
type Offers = HashMap<[u8; 32], Vec<Listed>>;

struct Record {
    /// Every ledger after the fork up to this one has been read.
    through: u32,
    /// By the hash of the entry's key, which is also how a TTL entry names
    /// the entry it belongs to. Values are LedgerEntry XDR, which takes far
    /// less memory than the decoded entry.
    entries: Changes<Box<[u8]>>,
    /// The ledger each entry lives until.
    ttls: Changes<u32>,
    /// The offers among `entries` that were there at the fork.
    offers: Offers,
    /// How many closed ledgers there were left to read at the last look. None
    /// before the first.
    behind: Option<u32>,
    /// The newest ledger a reader is waiting for.
    wanted: u32,
    failures: u32,
    error: Option<String>,
}

/// What the network changed after the fork.
pub struct ForkHistory {
    fork: u32,
    /// False when Twin was told not to follow.
    following: bool,
    record: Mutex<Record>,
    /// Signalled when a reader wants a ledger the follower has not read.
    wake: Condvar,
    /// Signalled when the follower has read more, or has failed.
    advanced: Condvar,
}

/// An entry's value at the fork, as far as Twin can prove it.
pub struct AtFork {
    pub entry: Option<StoredEntry>,
    pub mark: Mark,
}

/// When an entry changed after the fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drift {
    pub first: u32,
    pub last: u32,
    /// Only its time to live changed.
    pub ttl_only: bool,
}

impl ForkHistory {
    pub fn new(fork: u32, following: bool) -> Self {
        Self {
            fork,
            following,
            record: Mutex::new(Record {
                through: fork,
                entries: HashMap::new(),
                ttls: HashMap::new(),
                offers: HashMap::new(),
                behind: None,
                wanted: 0,
                failures: 0,
                error: None,
            }),
            wake: Condvar::new(),
            advanced: Condvar::new(),
        }
    }

    pub fn fork_ledger(&self) -> u32 {
        self.fork
    }

    /// Every ledger after the fork up to this one has been read.
    pub fn through(&self) -> u32 {
        self.record.lock().unwrap().through
    }

    /// What `key` held at the fork, given what upstream returned for it at
    /// ledger `read_at`. None if Twin cannot prove it.
    pub fn at_fork(
        &self,
        key: &LedgerKey,
        read: Option<&StoredEntry>,
        read_at: u32,
    ) -> Result<Option<AtFork>> {
        let hash = key_hash(key)?;
        let (caught_up, entry_change, ttl_change) = {
            let record = self.record.lock().unwrap();
            (
                record.through >= read_at,
                record.entries.get(&hash).map(|c| c.before.clone()),
                record.ttls.get(&hash).map(|c| c.before.clone()),
            )
        };
        let mut recovered = false;
        let entry = match entry_change {
            Some(Before::Held(xdr)) => {
                recovered = true;
                Arc::new(LedgerEntry::from_xdr(&xdr, XDR_LIMITS)?)
            }
            Some(Before::Absent) => {
                return Ok(Some(AtFork {
                    entry: None,
                    mark: Mark::Recovered,
                }))
            }
            Some(Before::Unknown) => return Ok(None),
            None => match read {
                Some(r) if r.entry.last_modified_ledger_seq <= self.fork => r.entry.clone(),
                None if caught_up && (read_at <= self.fork || !expires_unseen(key)) => {
                    return Ok(Some(AtFork {
                        entry: None,
                        mark: Mark::Exact,
                    }))
                }
                _ => return Ok(None),
            },
        };
        let live_until = if has_ttl(key) {
            let read_ttl = read.and_then(|r| r.live_until);
            match ttl_change {
                Some(Before::Held(ttl)) => {
                    recovered |= read_ttl != Some(ttl);
                    Some(ttl)
                }
                None if caught_up && read_ttl.is_some() => read_ttl,
                _ => return Ok(None),
            }
        } else {
            None
        };
        let mark = if recovered {
            Mark::Recovered
        } else {
            Mark::Exact
        };
        Ok(Some(AtFork {
            entry: Some(StoredEntry {
                entry,
                live_until,
                mark,
            }),
            mark,
        }))
    }

    /// When `key` changed after the fork, if it did.
    pub fn drift(&self, key: &LedgerKey) -> Result<Option<Drift>> {
        let hash = key_hash(key)?;
        let record = self.record.lock().unwrap();
        let entry = record.entries.get(&hash).map(|c| (c.first, c.last));
        let ttl = record.ttls.get(&hash).map(|c| (c.first, c.last));
        Ok(match (entry, ttl) {
            (None, None) => None,
            (Some((first, last)), None) => Some(Drift {
                first,
                last,
                ttl_only: false,
            }),
            (None, Some((first, last))) => Some(Drift {
                first,
                last,
                ttl_only: true,
            }),
            (Some(a), Some(b)) => Some(Drift {
                first: a.0.min(b.0),
                last: a.1.max(b.1),
                ttl_only: false,
            }),
        })
    }

    /// The offers that sold `pair.0` for `pair.1` at the fork and have
    /// changed since, as they were.
    pub fn offers(&self, pair: &Pair) -> Result<Vec<Listed>> {
        let record = self.record.lock().unwrap();
        let offers = record.offers.get(&pair_hash(&pair.0, &pair.1)?);
        Ok(offers.cloned().unwrap_or_default())
    }

    /// The follower's progress, for twin_info.
    pub fn status(&self) -> Value {
        let record = self.record.lock().unwrap();
        json!({
            "following": self.following,
            "throughLedger": record.through,
            "behind": record.behind,
            "entriesChanged": record.entries.len(),
            "error": record.error,
        })
    }

    /// How many of the network's entries changed after the fork, and how
    /// many only had their time to live changed.
    pub fn totals(&self) -> (usize, usize) {
        let record = self.record.lock().unwrap();
        let ttl_only = record
            .ttls
            .keys()
            .filter(|k| !record.entries.contains_key(*k))
            .count();
        (record.entries.len(), ttl_only)
    }

    /// Waits until every ledger up to `ledger` has been read, if the
    /// follower is close to it and working.
    pub fn wait_for(&self, ledger: u32) {
        let mut record = self.record.lock().unwrap();
        let near = ledger.saturating_sub(record.through) <= NEAR;
        if !self.following || !near {
            return;
        }
        let deadline = Instant::now() + MAX_WAIT;
        while record.through < ledger && record.failures < GIVE_UP_AFTER {
            if ledger > record.wanted {
                record.wanted = ledger;
                self.wake.notify_all();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            record = self.advanced.wait_timeout(record, left).unwrap().0;
        }
    }

    /// Records what `meta` changed. Ledgers must be recorded in order, with
    /// none missing.
    pub fn record(&self, meta: &LedgerCloseMeta) -> Result<()> {
        let ledger = Ledger::of(meta)?;
        let mut record = self.record.lock().unwrap();
        if ledger.sequence != record.through + 1 {
            bail!(
                "expected ledger {}, got {}",
                record.through + 1,
                ledger.sequence
            );
        }
        for change in &ledger.changes {
            record.note(ledger.sequence, change)?;
        }
        for key in ledger.evicted {
            record.note_evicted(ledger.sequence, key)?;
        }
        record.through = ledger.sequence;
        drop(record);
        self.advanced.notify_all();
        Ok(())
    }

    /// Reads the ledgers that closed since the last one read, up to
    /// [`BATCH`] of them. Returns how many more there are to read now.
    fn advance(&self, upstream: &Upstream) -> Result<u32> {
        let (next, wanted) = {
            let record = self.record.lock().unwrap();
            (record.through + 1, record.wanted)
        };
        // A reader that wants a ledger has already seen upstream at it.
        let latest = if wanted >= next {
            wanted
        } else {
            let health = upstream.health()?;
            if health.oldest_ledger > next {
                bail!(
                    "upstream no longer has ledger {next}: its history starts at ledger {}",
                    health.oldest_ledger
                );
            }
            health.latest_ledger
        };
        if latest < next {
            return Ok(0);
        }
        let page = upstream.ledgers(next, BATCH.min(latest - next + 1))?;
        if page.is_empty() {
            bail!("upstream returned no ledgers from {next}");
        }
        for ledger in &page {
            let meta = LedgerCloseMeta::from_xdr_base64(&ledger.metadata_xdr, XDR_LIMITS)
                .with_context(|| format!("decoding ledger {}", ledger.sequence))?;
            self.record(&meta)?;
        }
        Ok(page.last().map_or(0, |l| latest.saturating_sub(l.sequence)))
    }

    /// Sleeps until `pause` has passed or a reader wants a newer ledger.
    fn pause(&self, pause: Duration) {
        let record = self.record.lock().unwrap();
        let _ = self
            .wake
            .wait_timeout_while(record, pause, |r| r.wanted <= r.through)
            .unwrap();
    }

    fn note_outcome(&self, outcome: &Result<u32>) {
        let mut record = self.record.lock().unwrap();
        match outcome {
            Ok(left) => {
                record.behind = Some(*left);
                if record.failures >= GIVE_UP_AFTER {
                    tracing::info!("following the network again");
                }
                record.failures = 0;
                record.error = None;
            }
            Err(e) => {
                record.failures += 1;
                record.wanted = 0;
                record.error = Some(format!("{e:#}"));
                if record.failures == GIVE_UP_AFTER {
                    tracing::warn!(
                        "cannot follow the network past ledger {} ({e:#}); entries that changed \
                         after it will be marked unverified until this works again",
                        record.through
                    );
                }
            }
        }
        drop(record);
        self.advanced.notify_all();
    }
}

/// Starts a thread that keeps `history` up to date with the network behind
/// `url`, until `history` is dropped. It has its own upstream client, so its
/// calls are not counted among Twin's reads.
pub fn start(history: &Arc<ForkHistory>, url: &str) -> Result<()> {
    let upstream = Upstream::new(url)?;
    let history = Arc::downgrade(history);
    std::thread::Builder::new()
        .name("twin-follower".into())
        .spawn(move || run(history, upstream))
        .context("starting the ledger follower")?;
    Ok(())
}

fn run(history: Weak<ForkHistory>, upstream: Upstream) {
    let mut read_one = false;
    let mut behind = false;
    while let Some(history) = history.upgrade() {
        let before = history.through();
        let outcome = history.advance(&upstream);
        history.note_outcome(&outcome);
        read_one |= history.through() > before;
        match outcome {
            Ok(left @ 1..) => {
                // So for a fork continued later, hardly ever for a new one.
                if !behind && left > NEAR {
                    tracing::info!(
                        "reading the {left} ledgers the network closed since the fork; until \
                         then, entries that it changed since cannot be recovered"
                    );
                    behind = true;
                }
            }
            Ok(0) => {
                if behind {
                    tracing::info!(
                        "caught up with the network, at ledger {}",
                        history.through()
                    );
                    behind = false;
                }
                history.pause(if read_one { AFTER_LEDGER } else { POLL });
                read_one = false;
            }
            Err(e) => {
                tracing::debug!("following the network: {e:#}");
                std::thread::sleep(RETRY);
                history.pause(AFTER_FAILURE);
            }
        }
    }
}

impl Record {
    fn note(&mut self, ledger: u32, change: &LedgerEntryChange) -> Result<()> {
        // The entry's value before this ledger is the STATE that an earlier
        // ledger stamped; a STATE stamped with this ledger is a value from
        // the middle of it.
        match change {
            LedgerEntryChange::State(e) => {
                let held = e.last_modified_ledger_seq < ledger;
                match &e.data {
                    LedgerEntryData::Ttl(t) => {
                        let before = if held {
                            Before::Held(t.live_until_ledger_seq)
                        } else {
                            Before::Unknown
                        };
                        note(&mut self.ttls, t.key_hash.0, ledger, || Ok(before))
                    }
                    data => {
                        let hash = key_hash(&e.to_key())?;
                        if let (LedgerEntryData::Offer(o), true) = (data, held) {
                            if !self.entries.contains_key(&hash) {
                                let pair = pair_hash(&o.selling, &o.buying)?;
                                self.offers.entry(pair).or_default().push(Listed {
                                    id: o.offer_id,
                                    seller: o.seller_id.clone(),
                                    price: o.price.clone(),
                                    last_modified: e.last_modified_ledger_seq,
                                });
                            }
                        }
                        note(&mut self.entries, hash, ledger, || {
                            Ok(if held {
                                Before::Held(e.to_xdr(XDR_LIMITS)?.into())
                            } else {
                                Before::Unknown
                            })
                        })
                    }
                }
            }
            LedgerEntryChange::Created(e) => {
                self.note_key(ledger, &e.to_key(), Before::Absent, Before::Absent)
            }
            LedgerEntryChange::Updated(e) | LedgerEntryChange::Restored(e) => {
                self.note_key(ledger, &e.to_key(), Before::Unknown, Before::Unknown)
            }
            LedgerEntryChange::Removed(k) => {
                self.note_key(ledger, k, Before::Unknown, Before::Unknown)
            }
        }
    }

    /// An evicted entry had expired. Its value did not change, but Twin can
    /// no longer read it.
    fn note_evicted(&mut self, ledger: u32, key: &LedgerKey) -> Result<()> {
        self.note_key(ledger, key, Before::Unknown, Before::Unknown)
    }

    fn note_key(
        &mut self,
        ledger: u32,
        key: &LedgerKey,
        entry: Before<Box<[u8]>>,
        ttl: Before<u32>,
    ) -> Result<()> {
        match key {
            LedgerKey::Ttl(LedgerKeyTtl { key_hash }) => {
                note(&mut self.ttls, key_hash.0, ledger, || Ok(ttl))
            }
            _ => note(&mut self.entries, key_hash(key)?, ledger, || Ok(entry)),
        }
    }
}

/// Keeps the value before the first change only.
fn note<T>(
    changes: &mut Changes<T>,
    hash: [u8; 32],
    ledger: u32,
    before: impl FnOnce() -> Result<Before<T>>,
) -> Result<()> {
    match changes.entry(hash) {
        Entry::Occupied(mut e) => e.get_mut().last = ledger,
        Entry::Vacant(e) => {
            e.insert(Change {
                before: before()?,
                first: ledger,
                last: ledger,
            });
        }
    }
    Ok(())
}

fn key_hash(key: &LedgerKey) -> Result<[u8; 32]> {
    Ok(sha256(&key.to_xdr(XDR_LIMITS)?))
}

fn pair_hash(selling: &Asset, buying: &Asset) -> Result<[u8; 32]> {
    let mut both = selling.to_xdr(XDR_LIMITS)?;
    both.extend(buying.to_xdr(XDR_LIMITS)?);
    Ok(sha256(&both))
}

/// Whether the network keeps a TTL for entries of this kind.
pub fn has_ttl(key: &LedgerKey) -> bool {
    matches!(key, LedgerKey::ContractData(_) | LedgerKey::ContractCode(_))
}

/// Whether an entry under `key` can go without any ledger saying so. Upstream
/// leaves out a temporary entry from the ledger it expires in, and no meta
/// records that, so one it does not have now may have been there at the fork.
///
/// Nonces are temporary too, but random: one that Twin is asked about was not
/// used on the network before the fork, unless someone sends an authorization
/// made for the network again, which the real-key guard refuses.
pub fn expires_unseen(key: &LedgerKey) -> bool {
    matches!(
        key,
        LedgerKey::ContractData(d) if d.durability == ContractDataDurability::Temporary
            && !matches!(d.key, ScVal::LedgerKeyNonce(_))
    )
}

/// What a closed ledger changed, in the order it changed it.
pub struct Ledger<'a> {
    pub sequence: u32,
    pub changes: Vec<&'a LedgerEntryChange>,
    pub evicted: &'a [LedgerKey],
}

impl<'a> Ledger<'a> {
    pub fn of(meta: &'a LedgerCloseMeta) -> Result<Self> {
        // stellar-core charges every transaction's fee first, then applies
        // the transactions, then refunds Soroban fees, then applies upgrades.
        let mut changes: Vec<&LedgerEntryChange> = Vec::new();
        let (header, upgrades, evicted) = match meta {
            LedgerCloseMeta::V0(_) => bail!("ledger close meta v0 is not supported"),
            LedgerCloseMeta::V1(m) => {
                for tx in m.tx_processing.iter() {
                    changes.extend(tx.fee_processing.iter());
                }
                for tx in m.tx_processing.iter() {
                    changes.extend(transaction_changes(&tx.tx_apply_processing));
                }
                (&m.ledger_header, &m.upgrades_processing, &m.evicted_keys)
            }
            LedgerCloseMeta::V2(m) => {
                for tx in m.tx_processing.iter() {
                    changes.extend(tx.fee_processing.iter());
                }
                for tx in m.tx_processing.iter() {
                    changes.extend(transaction_changes(&tx.tx_apply_processing));
                }
                for tx in m.tx_processing.iter() {
                    changes.extend(tx.post_tx_apply_fee_processing.iter());
                }
                (&m.ledger_header, &m.upgrades_processing, &m.evicted_keys)
            }
        };
        for upgrade in upgrades.iter() {
            changes.extend(upgrade.changes.iter());
        }
        Ok(Self {
            sequence: header.header.ledger_seq,
            changes,
            evicted,
        })
    }
}

/// Every change in a transaction's meta, in order.
pub fn transaction_changes(meta: &TransactionMeta) -> Vec<&LedgerEntryChange> {
    match meta {
        TransactionMeta::V0(ops) => ops.iter().flat_map(|o| o.changes.iter()).collect(),
        TransactionMeta::V1(m) => m
            .tx_changes
            .iter()
            .chain(m.operations.iter().flat_map(|o| o.changes.iter()))
            .collect(),
        TransactionMeta::V2(m) => m
            .tx_changes_before
            .iter()
            .chain(m.operations.iter().flat_map(|o| o.changes.iter()))
            .chain(m.tx_changes_after.iter())
            .collect(),
        TransactionMeta::V3(m) => m
            .tx_changes_before
            .iter()
            .chain(m.operations.iter().flat_map(|o| o.changes.iter()))
            .chain(m.tx_changes_after.iter())
            .collect(),
        TransactionMeta::V4(m) => m
            .tx_changes_before
            .iter()
            .chain(m.operations.iter().flat_map(|o| o.changes.iter()))
            .chain(m.tx_changes_after.iter())
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use soroban_env_host::xdr::{
        ContractDataEntry, ContractId, ExtensionPoint, Hash, LedgerCloseMetaV2, LedgerEntryChanges,
        LedgerEntryExt, OperationMetaV2, ScAddress, ScNonceKey, TransactionMetaV4,
        TransactionResultMetaV1, TtlEntry,
    };

    const FORK: u32 = 100;

    fn data(value: u32, last_modified: u32) -> LedgerEntry {
        LedgerEntry {
            last_modified_ledger_seq: last_modified,
            data: LedgerEntryData::ContractData(ContractDataEntry {
                ext: ExtensionPoint::V0,
                contract: ScAddress::Contract(ContractId(Hash([7; 32]))),
                key: ScVal::U32(1),
                durability: ContractDataDurability::Persistent,
                val: ScVal::U32(value),
            }),
            ext: LedgerEntryExt::V0,
        }
    }

    fn ttl(live_until: u32, last_modified: u32) -> LedgerEntry {
        LedgerEntry {
            last_modified_ledger_seq: last_modified,
            data: LedgerEntryData::Ttl(TtlEntry {
                key_hash: Hash(key_hash(&key()).unwrap()),
                live_until_ledger_seq: live_until,
            }),
            ext: LedgerEntryExt::V0,
        }
    }

    fn key() -> LedgerKey {
        data(0, 0).to_key()
    }

    fn read(value: u32, last_modified: u32, live_until: u32) -> StoredEntry {
        StoredEntry {
            entry: Arc::new(data(value, last_modified)),
            live_until: Some(live_until),
            mark: Mark::Unverified,
        }
    }

    /// A ledger whose one transaction made `changes`.
    pub(crate) fn ledger(sequence: u32, changes: Vec<LedgerEntryChange>) -> LedgerCloseMeta {
        let mut meta = LedgerCloseMetaV2::default();
        meta.ledger_header.header.ledger_seq = sequence;
        meta.tx_processing = vec![TransactionResultMetaV1 {
            tx_apply_processing: TransactionMeta::V4(TransactionMetaV4 {
                operations: vec![OperationMetaV2 {
                    changes: LedgerEntryChanges(changes.try_into().unwrap()),
                    ..Default::default()
                }]
                .try_into()
                .unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        }]
        .try_into()
        .unwrap();
        LedgerCloseMeta::V2(meta)
    }

    fn history(ledgers: Vec<Vec<LedgerEntryChange>>) -> ForkHistory {
        let history = ForkHistory::new(FORK, false);
        for (i, changes) in ledgers.into_iter().enumerate() {
            history
                .record(&ledger(FORK + 1 + i as u32, changes))
                .unwrap();
        }
        history
    }

    use LedgerEntryChange::{Created, Removed, Restored, State, Updated};

    #[test]
    fn recovers_the_value_before_the_first_change() {
        let h = history(vec![
            vec![State(data(1, 90)), Updated(data(2, 101))],
            vec![State(data(2, 101)), Updated(data(3, 102))],
        ]);
        let got = h
            .at_fork(&key(), Some(&read(3, 102, 500)), 102)
            .unwrap()
            .unwrap();
        assert_eq!(got.mark, Mark::Recovered);
        let entry = got.entry.unwrap();
        assert_eq!(*entry.entry, data(1, 90));
        assert_eq!(entry.live_until, Some(500));
        assert_eq!(
            h.drift(&key()).unwrap(),
            Some(Drift {
                first: 101,
                last: 102,
                ttl_only: false
            })
        );
    }

    #[test]
    fn recovers_a_deleted_entry_and_its_ttl() {
        let LedgerKey::Ttl(_) = ttl(1, 1).to_key() else {
            panic!("expected a TTL key")
        };
        let h = history(vec![vec![
            State(data(1, 90)),
            Removed(key()),
            State(ttl(400, 80)),
            Removed(ttl(400, 80).to_key()),
        ]]);
        let got = h.at_fork(&key(), None, 101).unwrap().unwrap();
        assert_eq!(got.mark, Mark::Recovered);
        assert_eq!(got.entry.unwrap().live_until, Some(400));
    }

    #[test]
    fn an_entry_created_after_the_fork_was_absent_at_it() {
        let h = history(vec![
            vec![Created(data(1, 101)), Created(ttl(400, 101))],
            vec![State(data(1, 101)), Updated(data(2, 102))],
        ]);
        let got = h
            .at_fork(&key(), Some(&read(2, 102, 400)), 102)
            .unwrap()
            .unwrap();
        assert!(got.entry.is_none());
        assert_eq!(got.mark, Mark::Recovered);
    }

    #[test]
    fn an_extended_ttl_is_put_back() {
        let h = history(vec![vec![State(ttl(400, 80)), Updated(ttl(900, 101))]]);
        let got = h
            .at_fork(&key(), Some(&read(1, 90, 900)), 101)
            .unwrap()
            .unwrap();
        assert_eq!(got.mark, Mark::Recovered);
        assert_eq!(got.entry.unwrap().live_until, Some(400));
        assert!(h.drift(&key()).unwrap().unwrap().ttl_only);
    }

    #[test]
    fn an_unchanged_entry_is_exact_once_the_ledgers_are_read() {
        let h = history(vec![vec![]]);
        let unchanged = read(1, 90, 400);
        let got = h.at_fork(&key(), Some(&unchanged), 101).unwrap().unwrap();
        assert_eq!(got.mark, Mark::Exact);
        // Read at ledger 102, which Twin has not seen: its TTL may be new.
        assert!(h.at_fork(&key(), Some(&unchanged), 102).unwrap().is_none());
        // The same goes for an entry upstream does not have.
        let absent = h.at_fork(&key(), None, 101).unwrap().unwrap();
        assert_eq!((absent.entry.is_none(), absent.mark), (true, Mark::Exact));
        assert!(h.at_fork(&key(), None, 102).unwrap().is_none());
    }

    #[test]
    fn a_missing_temporary_entry_may_have_expired_since() {
        let with_key = |key: ScVal| {
            let LedgerKey::ContractData(mut d) = self::key() else {
                unreachable!()
            };
            d.durability = ContractDataDurability::Temporary;
            d.key = key;
            LedgerKey::ContractData(d)
        };
        let price = with_key(ScVal::U64(1));
        let h = history(vec![vec![]]);
        // Read at the fork ledger itself, it was not there.
        let at_fork = h.at_fork(&price, None, 100).unwrap().unwrap();
        assert_eq!(at_fork.mark, Mark::Exact);
        assert!(h.at_fork(&price, None, 101).unwrap().is_none());
        // A nonce is random, so a new one was never used.
        let nonce = with_key(ScVal::LedgerKeyNonce(ScNonceKey { nonce: 7 }));
        let unused = h.at_fork(&nonce, None, 101).unwrap().unwrap();
        assert_eq!(unused.mark, Mark::Exact);
    }

    #[test]
    fn a_restored_entry_stays_unproven() {
        let h = history(vec![vec![Restored(data(1, 101)), Restored(ttl(900, 101))]]);
        assert!(h
            .at_fork(&key(), Some(&read(1, 101, 900)), 101)
            .unwrap()
            .is_none());
    }

    #[test]
    fn ledgers_must_be_read_in_order() {
        let h = history(vec![vec![]]);
        assert!(h.record(&ledger(103, vec![])).is_err());
        assert_eq!(h.through(), 101);
    }
}
