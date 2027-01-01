//! Conformance: replays transactions the network has already applied, and
//! compares what Twin does with what the network recorded.
//!
//! The starting state of each transaction is rebuilt from the network's own
//! records. An entry the transaction changed has its earlier value in the
//! transaction's meta. An entry it only read is unchanged until some later
//! transaction changes it, whose meta holds the value; if none has, the
//! value is the one upstream returns now. So Twin picks a transaction as its
//! ledger goes by, then keeps reading ledgers until it reaches the present.
//!
//! The comparison is byte for byte, except for two things Stellar RPC and
//! the protocol leave open: the order of an operation's changes to different
//! entries, and the ledger a TTL was last modified in before the transaction.

use crate::apply::frame::Frame;
use crate::apply::validate::account_key;
use crate::apply::{self, classic, modules::Modules, prng_seed, Closing, Placement};
use crate::books::Source;
use crate::bundle;
use crate::chain::sha256;
use crate::follow::{expires_unseen, has_ttl};
use crate::network::{self, Settings};
use crate::state::{describe_key, MainnetCopy, Mark, Overlay, StoredEntry, View};
use crate::upstream::{Upstream, MAX_KEYS_PER_CALL};
use crate::XDR_LIMITS;
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    ConfigSettingEntry, ConfigSettingId, ContractEvent, GeneralizedTransactionSet, HostFunction,
    InnerTransactionResultResult, LedgerCloseMeta, LedgerCloseMetaV2, LedgerEntry,
    LedgerEntryChange, LedgerEntryData, LedgerHeader, LedgerKey, LedgerKeyTtl, OperationBody,
    ReadXdr, SorobanTransactionMetaExt, TransactionEnvelope, TransactionMeta, TransactionMetaV4,
    TransactionPhase, TransactionResult, TransactionResultMetaV1, TransactionResultResult,
    TxSetComponent, WriteXdr,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// Ledgers read per call.
const BATCH: u32 = 5;

/// What to replay.
#[derive(Debug, Clone)]
pub struct Plan {
    /// How many transactions.
    pub count: usize,
    /// How many of the newest ledgers to choose them from.
    pub ledgers: u32,
}

/// The kinds of transaction the sample is spread over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Invoke,
    InvokeFeeBump,
    InvokeFailed,
    Restore,
    ExtendTtl,
    Trade,
    TradeFailed,
    Classic,
    ClassicFeeBump,
    ClassicFailed,
}

impl Kind {
    pub const ALL: [Kind; 10] = [
        Kind::Invoke,
        Kind::InvokeFeeBump,
        Kind::InvokeFailed,
        Kind::Restore,
        Kind::ExtendTtl,
        Kind::Trade,
        Kind::TradeFailed,
        Kind::Classic,
        Kind::ClassicFeeBump,
        Kind::ClassicFailed,
    ];

    pub fn describe(self) -> &'static str {
        match self {
            Kind::Invoke => "contract call",
            Kind::InvokeFeeBump => "contract call, fee bump",
            Kind::InvokeFailed => "contract call, failed",
            Kind::Restore => "restores archived entries",
            Kind::ExtendTtl => "extends TTLs",
            Kind::Trade => "offers and path payments",
            Kind::TradeFailed => "offers and path payments, failed",
            Kind::Classic => "other classic operations",
            Kind::ClassicFeeBump => "other classic, fee bump",
            Kind::ClassicFailed => "other classic, failed",
        }
    }
}

/// One replayed transaction.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Replayed {
    pub hash: String,
    pub ledger: u32,
    pub kind: Kind,
    pub what: String,
    /// What differed from the network's record; empty for a match.
    pub differences: Vec<String>,
    /// The fee parts that differed; empty for a match.
    pub fee_differences: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skipped {
    pub hash: String,
    pub ledger: u32,
    pub kind: Kind,
    pub reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub twin_version: &'static str,
    pub network_passphrase: String,
    pub first_ledger: u32,
    pub last_ledger: u32,
    /// Every transaction in those ledgers.
    pub transactions: usize,
    /// How many of them are of each kind.
    pub kinds: BTreeMap<Kind, usize>,
    pub replayed: Vec<Replayed>,
    pub skipped: Vec<Skipped>,
}

impl Report {
    pub fn matched(&self) -> usize {
        self.replayed
            .iter()
            .filter(|r| r.differences.is_empty())
            .count()
    }

    pub fn fees_matched(&self) -> usize {
        self.replayed
            .iter()
            .filter(|r| r.fee_differences.is_empty())
            .count()
    }
}

/// Replays a sample of the network's latest transactions. `progress` is told
/// what is happening.
pub fn run(upstream_url: &str, plan: &Plan, progress: &dyn Fn(String)) -> Result<Report> {
    let upstream = Upstream::new(upstream_url)?;
    let network = upstream.network()?;
    if network.protocol_version != crate::host_protocol() {
        bail!(
            "upstream runs protocol {}; Twin's host replays protocol {} only",
            network.protocol_version,
            crate::host_protocol()
        );
    }
    let network_id: [u8; 32] = Sha256::digest(network.passphrase.as_bytes()).into();
    let mut sampler = Sampler::new(network_id, plan.count);

    let latest = upstream.health()?.latest_ledger;
    // One ledger more than asked for: the first only gives the header and
    // state size the next one was applied with.
    let mut next = latest.saturating_sub(plan.ledgers);
    while next <= latest {
        let page = upstream.ledgers(next, BATCH.min(latest - next + 1))?;
        for ledger in &page {
            sampler.read(&ledger.metadata_xdr, true)?;
        }
        next = page
            .last()
            .map(|l| l.sequence + 1)
            .ok_or_else(|| anyhow!("upstream returned no ledgers from {next}"))?;
        progress(format!(
            "read ledgers up to {}: {} candidates",
            next - 1,
            sampler.candidates.len()
        ));
    }
    sampler.keep_sample();

    // Entries no later transaction changed still hold the same value, so ask
    // upstream for them. Ledgers that closed up to then may have changed
    // them, so read those too.
    let (current, read_at) = read_current(&upstream, &sampler.unresolved())?;
    let settings_keys = network::setting_keys();
    let (settings, settings_at) = read_current(&upstream, &settings_keys)?;
    let caught_up = read_at.max(settings_at);
    while next <= caught_up {
        for ledger in upstream.ledgers(next, BATCH.min(caught_up - next + 1))? {
            sampler.read(&ledger.metadata_xdr, false)?;
            next = ledger.sequence + 1;
        }
    }
    sampler.resolve_with(&current);

    let modules = Modules::new()?;
    let mut report = Report {
        twin_version: env!("CARGO_PKG_VERSION"),
        network_passphrase: network.passphrase,
        first_ledger: latest + 1 - plan.ledgers,
        last_ledger: latest,
        transactions: sampler.transactions,
        kinds: std::mem::take(&mut sampler.kinds),
        replayed: Vec::new(),
        skipped: Vec::new(),
    };
    progress(format!("replaying {}", sampler.candidates.len()));
    for candidate in sampler.candidates.into_iter().flatten() {
        let (hash, ledger, kind) = (
            hex::encode(candidate.frame.hash),
            candidate.ledger,
            candidate.kind,
        );
        match candidate.replay(network_id, &settings, &modules) {
            Ok(replayed) => report.replayed.push(replayed),
            Err(Unreplayable(reason)) => report.skipped.push(Skipped {
                hash,
                ledger,
                kind,
                reason,
            }),
        }
    }
    Ok(report)
}

/// Entries as upstream holds them now, and the ledger they were read at.
type Current = HashMap<LedgerKey, StoredEntry>;

fn read_current(upstream: &Upstream, keys: &[LedgerKey]) -> Result<(Current, u32)> {
    let mut found = HashMap::new();
    let mut read_at = 0;
    for chunk in keys.chunks(MAX_KEYS_PER_CALL) {
        let encoded = chunk
            .iter()
            .map(|k| k.to_xdr_base64(XDR_LIMITS))
            .collect::<Result<Vec<_>, _>>()?;
        let reply = upstream.ledger_entries(&encoded)?;
        read_at = read_at.max(reply.latest_ledger);
        for raw in reply.entries.iter().flatten() {
            let (key, entry) = crate::state::decode(raw)?;
            found.insert(key, entry);
        }
    }
    Ok((found, read_at))
}

/// A value the candidate read, once known.
#[derive(Clone, Debug, PartialEq)]
enum Known<T> {
    Not,
    Is(T),
    /// The network's records do not say what it was.
    Lost,
}

impl<T> Known<T> {
    /// Keeps the first value found: the one closest to the transaction.
    fn learn(&mut self, value: Known<T>) {
        if matches!(self, Known::Not) {
            *self = value;
        }
    }
}

/// An entry as it was when the candidate was applied.
struct Read {
    key: LedgerKey,
    entry: Known<Option<LedgerEntry>>,
    live_until: Known<Option<u32>>,
}

impl Read {
    fn resolved(&self) -> bool {
        !matches!(self.entry, Known::Not) && !matches!(self.live_until, Known::Not)
    }

    /// Learns from a change made after the transaction, or by it: what it
    /// says the entry held before.
    fn learn(&mut self, change: &LedgerEntryChange) {
        let is_ttl = |e: &LedgerEntry| matches!(e.data, LedgerEntryData::Ttl(_));
        match change {
            LedgerEntryChange::State(e) => match &e.data {
                LedgerEntryData::Ttl(t) => self
                    .live_until
                    .learn(Known::Is(Some(t.live_until_ledger_seq))),
                _ => self.entry.learn(Known::Is(Some(e.clone()))),
            },
            LedgerEntryChange::Created(e) if is_ttl(e) => self.live_until.learn(Known::Is(None)),
            LedgerEntryChange::Created(_) => self.entry.learn(Known::Is(None)),
            LedgerEntryChange::Updated(e) | LedgerEntryChange::Restored(e) if is_ttl(e) => {
                self.live_until.learn(Known::Lost)
            }
            LedgerEntryChange::Updated(_) | LedgerEntryChange::Restored(_) => {
                self.entry.learn(Known::Lost)
            }
            LedgerEntryChange::Removed(key) => self.lose(key),
        }
    }

    /// Learns from what upstream holds now, when nothing has changed it since
    /// the transaction.
    fn learn_now(&mut self, now: Option<&StoredEntry>) {
        let Some(now) = now else {
            self.entry.learn(if expires_unseen(&self.key) {
                Known::Lost
            } else {
                Known::Is(None)
            });
            // An entry that was there has expired, so when is not known.
            self.live_until.learn(match self.entry {
                Known::Is(None) => Known::Is(None),
                _ => Known::Lost,
            });
            return;
        };
        self.entry.learn(Known::Is(Some((*now.entry).clone())));
        self.live_until.learn(Known::Is(now.live_until));
    }

    fn lose(&mut self, key: &LedgerKey) {
        match key {
            LedgerKey::Ttl(_) => self.live_until.learn(Known::Lost),
            _ => self.entry.learn(Known::Lost),
        }
    }

    /// Learns from a change the transaction itself made. A restored entry
    /// held the same value, and had expired.
    fn learn_own(&mut self, change: &LedgerEntryChange, ledger: u32) {
        match change {
            LedgerEntryChange::Restored(e) => match &e.data {
                LedgerEntryData::Ttl(t) => {
                    let before = Some(t.live_until_ledger_seq).filter(|l| *l < ledger);
                    self.live_until
                        .learn(Known::Is(Some(before.unwrap_or(ledger - 1))));
                }
                _ => self.entry.learn(Known::Is(Some(e.clone()))),
            },
            other => self.learn(other),
        }
    }
}

/// A closed ledger's header and hash.
type Parent = (LedgerHeader, [u8; 32]);

/// A transaction chosen for replay.
struct Candidate {
    kind: Kind,
    what: String,
    /// Not the first of its kind and contract, so the last to be kept.
    repeat: bool,
    frame: Frame,
    ledger: u32,
    close_time: u64,
    /// The header of the ledger before, which it was applied on top of.
    parent: Arc<Parent>,
    /// The average state size rent fees were computed from.
    state_size: u64,
    placement: Placement,
    /// What the network recorded.
    recorded: TransactionResultMetaV1,
    reads: Vec<Read>,
}

/// Why a candidate could not be replayed.
struct Unreplayable(String);

impl From<anyhow::Error> for Unreplayable {
    fn from(e: anyhow::Error) -> Self {
        Self(format!("{e:#}"))
    }
}

struct Sampler {
    network_id: [u8; 32],
    count: usize,
    /// The last ledger read: its header and hash, and average state size.
    previous: Option<(Arc<Parent>, u64)>,
    candidates: Vec<Option<Candidate>>,
    /// Which candidates read each entry, by the hash of its key.
    readers: HashMap<[u8; 32], Vec<(usize, usize)>>,
    seen: HashSet<(Kind, String)>,
    per_kind: BTreeMap<Kind, usize>,
    kinds: BTreeMap<Kind, usize>,
    transactions: usize,
}

impl Sampler {
    fn new(network_id: [u8; 32], count: usize) -> Self {
        Self {
            network_id,
            count,
            previous: None,
            candidates: Vec::new(),
            readers: HashMap::new(),
            seen: HashSet::new(),
            per_kind: BTreeMap::new(),
            kinds: BTreeMap::new(),
            transactions: 0,
        }
    }

    /// Reads the next ledger: earlier candidates learn from its changes, and
    /// if `choose` is set, it gives new candidates.
    fn read(&mut self, metadata_xdr: &str, choose: bool) -> Result<()> {
        let meta = LedgerCloseMeta::from_xdr_base64(metadata_xdr, XDR_LIMITS)
            .context("decoding a ledger")?;
        let LedgerCloseMeta::V2(ledger) = meta else {
            bail!("expected ledger close meta v2");
        };
        let header = &ledger.ledger_header.header;
        if let Some((previous, _)) = &self.previous {
            if header.ledger_seq != previous.0.ledger_seq + 1 {
                bail!("expected ledger {}", previous.0.ledger_seq + 1);
            }
        }

        // In the order stellar-core applied them: every fee, then every
        // transaction, then the refunds and upgrades.
        for tx in ledger.tx_processing.iter() {
            self.learn(tx.fee_processing.iter())?;
        }
        let mut placed = match (&self.previous, choose) {
            (Some(_), true) => place(&ledger, self.network_id)?,
            _ => HashMap::new(),
        };
        for (index, tx) in ledger.tx_processing.iter().enumerate() {
            let TransactionMeta::V4(apply_meta) = &tx.tx_apply_processing else {
                bail!("expected transaction meta v4");
            };
            self.learn(changes_of(apply_meta))?;
            if let Some((envelope, base_fee)) = placed.remove(&tx.result.transaction_hash.0) {
                self.consider(&ledger, index, tx, envelope, base_fee)?;
            }
        }
        for tx in ledger.tx_processing.iter() {
            self.learn(tx.post_tx_apply_fee_processing.iter())?;
        }
        for upgrade in ledger.upgrades_processing.iter() {
            self.learn(upgrade.changes.iter())?;
        }
        for key in ledger.evicted_keys.iter() {
            for (c, r) in self.readers_of(key)? {
                if let Some(candidate) = &mut self.candidates[c] {
                    candidate.reads[r].lose(key);
                }
            }
        }
        self.previous = Some((
            Arc::new((header.clone(), ledger.ledger_header.hash.0)),
            ledger.total_byte_size_of_live_soroban_state,
        ));
        Ok(())
    }

    fn readers_of(&self, key: &LedgerKey) -> Result<Vec<(usize, usize)>> {
        Ok(self
            .readers
            .get(&entry_hash(key)?)
            .cloned()
            .unwrap_or_default())
    }

    fn learn<'a>(&mut self, changes: impl Iterator<Item = &'a LedgerEntryChange>) -> Result<()> {
        if self.readers.is_empty() {
            return Ok(());
        }
        for change in changes {
            for (c, r) in self.readers_of(&key_of(change))? {
                if let Some(candidate) = &mut self.candidates[c] {
                    candidate.reads[r].learn(change);
                }
            }
        }
        Ok(())
    }

    /// Counts a transaction, and makes it a candidate if the sample could
    /// use it.
    fn consider(
        &mut self,
        ledger: &LedgerCloseMetaV2,
        index: usize,
        tx: &TransactionResultMetaV1,
        envelope: TransactionEnvelope,
        base_fee: i64,
    ) -> Result<()> {
        self.transactions += 1;
        let frame = Frame::new(envelope, self.network_id)?;
        let kind = kind_of(&frame, &tx.result.result);
        *self.kinds.entry(kind).or_default() += 1;
        let what = describe(&frame);
        let repeat = !self.seen.insert((kind, what.clone()));
        let taken = self.per_kind.entry(kind).or_default();
        if repeat && *taken >= self.count {
            return Ok(());
        }
        *taken += 1;

        let (parent, state_size) = self
            .previous
            .clone()
            .ok_or_else(|| anyhow!("internal error: no ledger before"))?;
        let header = &ledger.ledger_header.header;
        let reads = reads_of(&frame, tx, header.ledger_seq)?;
        let id_pool = first_offer_id(tx)?.map_or(parent.0.id_pool, |id| id - 1);
        let at = self.candidates.len();
        for (r, read) in reads.iter().enumerate() {
            if !read.resolved() {
                self.readers
                    .entry(entry_hash(&read.key)?)
                    .or_default()
                    .push((at, r));
            }
        }
        self.candidates.push(Some(Candidate {
            kind,
            what,
            repeat,
            frame,
            ledger: header.ledger_seq,
            close_time: header.scp_value.close_time.0,
            parent,
            state_size,
            placement: Placement {
                base_fee,
                prng_seed: prng_seed(header.scp_value.tx_set_hash.0, index as u64),
                id_pool,
            },
            recorded: tx.clone(),
            reads,
        }));
        Ok(())
    }

    /// Drops candidates until `count` are left: as even a share of each kind
    /// as there is, each contract function or classic operation once before
    /// any twice.
    fn keep_sample(&mut self) {
        let mut by_kind: BTreeMap<Kind, VecDeque<usize>> = BTreeMap::new();
        for repeats in [false, true] {
            for (i, c) in self.candidates.iter().enumerate() {
                if let Some(c) = c.as_ref().filter(|c| c.repeat == repeats) {
                    by_kind.entry(c.kind).or_default().push_back(i);
                }
            }
        }
        let mut keep = BTreeSet::new();
        while keep.len() < self.count && by_kind.values().any(|q| !q.is_empty()) {
            for queue in by_kind.values_mut() {
                if keep.len() < self.count {
                    keep.extend(queue.pop_front());
                }
            }
        }
        for (i, slot) in self.candidates.iter_mut().enumerate() {
            if !keep.contains(&i) {
                *slot = None;
            }
        }
    }

    fn unresolved(&self) -> Vec<LedgerKey> {
        let reads = self.candidates.iter().flatten().flat_map(|c| &c.reads);
        let keys: BTreeSet<&LedgerKey> = reads.filter(|r| !r.resolved()).map(|r| &r.key).collect();
        keys.into_iter().cloned().collect()
    }

    /// What nothing changed since the transaction is what upstream has now.
    fn resolve_with(&mut self, current: &Current) {
        for candidate in self.candidates.iter_mut().flatten() {
            for read in &mut candidate.reads {
                read.learn_now(current.get(&read.key));
            }
        }
    }
}

/// Every transaction in a ledger's transaction set, by hash, with the base
/// fee its part of the set paid.
fn place(
    ledger: &LedgerCloseMetaV2,
    network_id: [u8; 32],
) -> Result<HashMap<[u8; 32], (TransactionEnvelope, i64)>> {
    let GeneralizedTransactionSet::V1(set) = &ledger.tx_set;
    let mut envelopes: Vec<(&TransactionEnvelope, Option<i64>)> = Vec::new();
    for phase in set.phases.iter() {
        match phase {
            TransactionPhase::V0(components) => {
                for component in components.iter() {
                    let TxSetComponent::TxsetCompTxsMaybeDiscountedFee(c) = component;
                    envelopes.extend(c.txs.iter().map(|t| (t, c.base_fee)));
                }
            }
            TransactionPhase::V1(p) => {
                let stages = p.execution_stages.iter();
                let txs = stages.flat_map(|s| s.iter()).flat_map(|c| c.iter());
                envelopes.extend(txs.map(|t| (t, p.base_fee)));
            }
        }
    }
    envelopes
        .into_iter()
        // With no base fee, a transaction pays all it bid.
        .map(|(e, fee)| Ok((e.hash(network_id)?, (e.clone(), fee.unwrap_or(i64::MAX)))))
        .collect()
}

fn kind_of(frame: &Frame, result: &TransactionResult) -> Kind {
    let bumped = frame.fee_bump.is_some();
    let succeeded = matches!(
        result.result,
        TransactionResultResult::TxSuccess(_) | TransactionResultResult::TxFeeBumpInnerSuccess(_)
    );
    let trades = || {
        let mut ops = frame.operations().iter();
        ops.any(|op| !classic::trades(&op.body).is_empty())
    };
    match (&frame.operations()[0].body, succeeded) {
        (OperationBody::RestoreFootprint(_), _) => Kind::Restore,
        (OperationBody::ExtendFootprintTtl(_), _) => Kind::ExtendTtl,
        (OperationBody::InvokeHostFunction(_), true)
            if frame
                .soroban_data()
                .is_some_and(|d| !apply::fees::archived_indices(d).is_empty()) =>
        {
            Kind::Restore
        }
        (OperationBody::InvokeHostFunction(_), false) => Kind::InvokeFailed,
        (OperationBody::InvokeHostFunction(_), true) if bumped => Kind::InvokeFeeBump,
        (OperationBody::InvokeHostFunction(_), true) => Kind::Invoke,
        (_, false) if trades() => Kind::TradeFailed,
        (_, true) if trades() => Kind::Trade,
        (_, false) => Kind::ClassicFailed,
        (_, true) if bumped => Kind::ClassicFeeBump,
        (_, true) => Kind::Classic,
    }
}

/// What a transaction does, in a few words.
fn describe(frame: &Frame) -> String {
    let op = &frame.operations()[0].body;
    match op {
        OperationBody::InvokeHostFunction(f) => match &f.host_function {
            HostFunction::InvokeContract(c) => {
                let name = String::from_utf8_lossy(c.function_name.0.as_slice()).into_owned();
                format!("{}.{name}", c.contract_address)
            }
            other => other.name().to_string(),
        },
        _ => {
            let names: BTreeSet<&str> = frame.operations().iter().map(|o| o.body.name()).collect();
            names.into_iter().collect::<Vec<_>>().join(" + ")
        }
    }
}

/// The entries a transaction reads, with what its own meta says they held.
fn reads_of(frame: &Frame, tx: &TransactionResultMetaV1, ledger: u32) -> Result<Vec<Read>> {
    let mut keys = BTreeSet::from([
        account_key(&frame.source()),
        account_key(&frame.fee_source()),
    ]);
    for op in frame.operations() {
        keys.extend(classic::reads(op, &frame.op_source(op)));
    }
    if let Some(data) = frame.soroban_data() {
        let footprint = &data.resources.footprint;
        keys.extend(footprint.read_only.iter().cloned());
        keys.extend(footprint.read_write.iter().cloned());
    }
    let TransactionMeta::V4(meta) = &tx.tx_apply_processing else {
        bail!("expected transaction meta v4");
    };
    // A classic operation can also touch entries its body does not name,
    // such as the sponsor of a trust line it deletes.
    for change in changes_of(meta) {
        match key_of(change) {
            LedgerKey::Ttl(_) => {}
            key => drop(keys.insert(key)),
        }
    }
    let mut reads: Vec<Read> = keys
        .into_iter()
        .map(|key| Read {
            entry: Known::Not,
            live_until: if has_ttl(&key) {
                Known::Not
            } else {
                Known::Is(None)
            },
            key,
        })
        .collect();
    let by_hash: HashMap<[u8; 32], usize> = reads
        .iter()
        .enumerate()
        .map(|(i, r)| Ok((entry_hash(&r.key)?, i)))
        .collect::<Result<_>>()?;
    for change in changes_of(meta) {
        if let Some(i) = by_hash.get(&entry_hash(&key_of(change))?) {
            reads[*i].learn_own(change, ledger);
        }
    }
    // The fee was charged before any transaction ran. Put it back, so Twin
    // charges it itself.
    let fee_source = account_key(&frame.fee_source());
    let charged = fee_charged_first(tx)?;
    for read in reads.iter_mut().filter(|r| r.key == fee_source) {
        if let Known::Is(Some(LedgerEntry {
            data: LedgerEntryData::Account(account),
            ..
        })) = &mut read.entry
        {
            account.balance += charged;
        }
    }
    Ok(reads)
}

/// The ID of the first offer the transaction put on a book. IDs are given out
/// in order, so it is one more than the last one before the transaction.
fn first_offer_id(tx: &TransactionResultMetaV1) -> Result<Option<u64>> {
    let TransactionMeta::V4(meta) = &tx.tx_apply_processing else {
        bail!("expected transaction meta v4");
    };
    let created = changes_of(meta).filter_map(|change| match change {
        LedgerEntryChange::Created(LedgerEntry {
            data: LedgerEntryData::Offer(o),
            ..
        }) => u64::try_from(o.offer_id).ok(),
        _ => None,
    });
    Ok(created.min())
}

/// What the fee source paid before the transactions ran.
fn fee_charged_first(tx: &TransactionResultMetaV1) -> Result<i64> {
    let balance = |e: &LedgerEntry| match &e.data {
        LedgerEntryData::Account(a) => Ok(a.balance),
        _ => Err(anyhow!("a fee change that is not to an account")),
    };
    match tx.fee_processing.as_slice() {
        [LedgerEntryChange::State(a), LedgerEntryChange::Updated(b)] => {
            Ok(balance(a)? - balance(b)?)
        }
        other => bail!("expected one fee change, found {}", other.len() / 2),
    }
}

impl Candidate {
    /// Applies the transaction to its starting state and compares.
    fn replay(
        &self,
        network_id: [u8; 32],
        settings: &Current,
        modules: &Modules,
    ) -> Result<Replayed, Unreplayable> {
        let view = View::new(Overlay::new(), Arc::new(self.state(settings)?), false);
        let settings = Settings::load(&view)?;
        let (parent, parent_hash) = &*self.parent;
        let impersonating = BTreeSet::new();
        let cx = apply::validate::Context {
            view: &view,
            settings: &settings,
            ledger_seq: self.ledger,
            close_time: self.close_time,
            base_fee: parent.base_fee,
            base_reserve: parent.base_reserve,
            pool_flags: apply::pool_flags(parent),
            impersonating: &impersonating,
        };
        let mut replayed = Replayed {
            hash: hex::encode(self.frame.hash),
            ledger: self.ledger,
            kind: self.kind,
            what: self.what.clone(),
            differences: Vec::new(),
            fee_differences: Vec::new(),
        };
        let checked = match apply::validate::check(&self.frame, &cx)? {
            Ok(checked) => checked,
            Err(rejection) => {
                replayed.differences.push(format!(
                    "result: Twin refused it with {}, the network recorded {}",
                    rejection.result.result.name(),
                    self.recorded.result.result.result.name()
                ));
                return Ok(replayed);
            }
        };
        let closed = apply::apply(
            &self.frame,
            &checked,
            &view,
            &settings,
            Closing {
                parent,
                parent_hash: *parent_hash,
                close_time: self.close_time,
                network_id,
                modules,
                impersonation: None,
                placement: Some(self.placement),
            },
        )
        .map_err(|e| view.take_failure().unwrap_or(e))?;
        let ours = bundle::applied(&closed.ledger.close_meta)?;
        (replayed.differences, replayed.fee_differences) = compare(&ours, &self.recorded)?;
        Ok(replayed)
    }

    /// The state it was applied to: what it read, and the network settings.
    fn state(&self, settings: &Current) -> Result<MainnetCopy, Unreplayable> {
        let mut entries: Vec<(LedgerKey, Option<StoredEntry>)> = Vec::new();
        for read in &self.reads {
            let (Known::Is(entry), Known::Is(live_until)) = (&read.entry, &read.live_until) else {
                return Err(Unreplayable(format!(
                    "the network's records do not say what {} held",
                    describe_key(&read.key)
                )));
            };
            entries.push((
                read.key.clone(),
                entry.clone().map(|entry| StoredEntry {
                    entry: Arc::new(entry),
                    live_until: *live_until,
                    mark: Mark::Exact,
                }),
            ));
        }
        for (key, stored) in settings {
            let mut stored = stored.clone();
            if let LedgerEntryData::ConfigSetting(setting) = &stored.entry.data {
                match setting {
                    // The network samples its size every few ledgers. The
                    // ledger before says what the average was.
                    ConfigSettingEntry::LiveSorobanStateSizeWindow(_) => {
                        let size = vec![self.state_size].try_into().expect("one fits");
                        let mut entry = (*stored.entry).clone();
                        entry.data = LedgerEntryData::ConfigSetting(
                            ConfigSettingEntry::LiveSorobanStateSizeWindow(size),
                        );
                        stored.entry = Arc::new(entry);
                    }
                    // Changes every ledger, and no transaction reads it.
                    ConfigSettingEntry::EvictionIterator(_) => {}
                    other if stored.entry.last_modified_ledger_seq >= self.ledger => {
                        return Err(Unreplayable(format!(
                            "the network setting {} has changed since",
                            other.discriminant().name()
                        )));
                    }
                    _ => {}
                }
            }
            entries.push((key.clone(), Some(stored)));
        }
        for id in ConfigSettingId::VARIANTS {
            let key = network::setting_key(id);
            if !settings.contains_key(&key) {
                entries.push((key, None));
            }
        }
        let copy = MainnetCopy::recorded(self.ledger - 1, entries);
        // The offers a transaction traded with are in its meta. One that
        // failed has none, so which offers it met is not known.
        Ok(match self.kind {
            Kind::TradeFailed => copy.with_books(Source::Unrecorded),
            _ => copy,
        })
    }
}

/// What differs between two records of a transaction: in what it did, and in
/// what it cost.
pub(crate) fn compare(
    ours: &TransactionResultMetaV1,
    theirs: &TransactionResultMetaV1,
) -> Result<(Vec<String>, Vec<String>)> {
    let (TransactionMeta::V4(a), TransactionMeta::V4(b)) =
        (&ours.tx_apply_processing, &theirs.tx_apply_processing)
    else {
        bail!("expected transaction meta v4");
    };
    let mut differences = Vec::new();
    let (ra, rb) = (&ours.result.result, &theirs.result.result);
    if without_fee(ra) != without_fee(rb) {
        let (a, b) = (outcome(ra), outcome(rb));
        differences.push(if a == b {
            format!("result: {a}, with other details")
        } else {
            format!("result: {a}, not {b}")
        });
    }
    let returned = |m: &TransactionMetaV4| m.soroban_meta.as_ref().map(|s| s.return_value.clone());
    if returned(a) != returned(b) {
        differences.push("return value".into());
    }
    let events = |m: &TransactionMetaV4| -> Vec<Vec<ContractEvent>> {
        m.operations.iter().map(|o| o.events.to_vec()).collect()
    };
    if events(a) != events(b) {
        differences.push("events".into());
    }
    if normalized(&a.tx_changes_before)? != normalized(&b.tx_changes_before)? {
        differences.push("changes before the operations".into());
    }
    let ops = |m: &TransactionMetaV4| -> Result<Vec<_>> {
        m.operations
            .iter()
            .map(|o| normalized(&o.changes))
            .collect()
    };
    let (oa, ob) = (ops(a)?, ops(b)?);
    if oa != ob {
        let keys = |ops: &[Normalized]| -> HashMap<[u8; 32], Vec<LedgerEntryChange>> {
            ops.iter().flat_map(|o| o.clone()).collect()
        };
        let (ka, kb) = (keys(&oa), keys(&ob));
        let differing: BTreeSet<String> = ka
            .keys()
            .chain(kb.keys())
            .filter(|k| ka.get(*k) != kb.get(*k))
            .filter_map(|k| ka.get(k).or(kb.get(k)).and_then(|c| c.first()))
            .map(|c| describe_key(&key_of(c)))
            .collect();
        let names = differing.into_iter().collect::<Vec<_>>().join(", ");
        differences.push(format!("entry changes: {names}"));
    }
    if normalized(&a.tx_changes_after)? != normalized(&b.tx_changes_after)? {
        differences.push("changes after the operations".into());
    }

    let mut fees = Vec::new();
    let mut fee = |what: &str, a: i64, b: i64| {
        if a != b {
            fees.push(format!("{what}: {a}, not {b}"));
        }
    };
    fee("charged", ra.fee_charged, rb.fee_charged);
    fee(
        "charged first",
        fee_charged_first(ours)?,
        fee_charged_first(theirs)?,
    );
    let parts = |m: &TransactionMetaV4| match m.soroban_meta.as_ref().map(|s| &s.ext) {
        Some(SorobanTransactionMetaExt::V1(e)) => (
            e.total_non_refundable_resource_fee_charged,
            e.total_refundable_resource_fee_charged,
            e.rent_fee_charged,
        ),
        _ => (0, 0, 0),
    };
    let (pa, pb) = (parts(a), parts(b));
    fee("non-refundable", pa.0, pb.0);
    fee("refundable", pa.1, pb.1);
    fee("rent", pa.2, pb.2);
    if a.events != b.events {
        fees.push("fee events".into());
    }
    Ok((differences, fees))
}

/// Each entry's changes in order, with the entries themselves sorted. A
/// TTL's earlier last-modified ledger is blanked: Stellar RPC does not say
/// what it is.
type Normalized = Vec<([u8; 32], Vec<LedgerEntryChange>)>;

fn normalized(changes: &[LedgerEntryChange]) -> Result<Normalized> {
    let mut by_key: BTreeMap<[u8; 32], Vec<LedgerEntryChange>> = BTreeMap::new();
    for change in changes {
        let mut change = change.clone();
        if let LedgerEntryChange::State(e) = &mut change {
            if matches!(e.data, LedgerEntryData::Ttl(_)) {
                e.last_modified_ledger_seq = 0;
            }
        }
        let key = sha256(&key_of(&change).to_xdr(XDR_LIMITS)?);
        by_key.entry(key).or_default().push(change);
    }
    Ok(by_key.into_iter().collect())
}

fn without_fee(result: &TransactionResult) -> TransactionResult {
    let mut result = result.clone();
    result.fee_charged = 0;
    if let TransactionResultResult::TxFeeBumpInnerSuccess(p)
    | TransactionResultResult::TxFeeBumpInnerFailed(p) = &mut result.result
    {
        p.result.fee_charged = 0;
    }
    result
}

/// A result's code, with the first failed operation's.
fn outcome(result: &TransactionResult) -> String {
    let failed = |ops: &[_]| {
        ops.iter()
            .map(|o| serde_json::to_string(o).unwrap_or_default())
            .next()
            .unwrap_or_default()
    };
    match &result.result {
        TransactionResultResult::TxFailed(ops) => format!("TxFailed {}", failed(ops)),
        TransactionResultResult::TxFeeBumpInnerFailed(p) => match &p.result.result {
            InnerTransactionResultResult::TxFailed(ops) => {
                format!("TxFeeBumpInnerFailed {}", failed(ops))
            }
            other => format!("TxFeeBumpInnerFailed {}", other.name()),
        },
        other => other.name().to_string(),
    }
}

fn changes_of(meta: &TransactionMetaV4) -> impl Iterator<Item = &LedgerEntryChange> {
    meta.tx_changes_before
        .iter()
        .chain(meta.operations.iter().flat_map(|o| o.changes.iter()))
        .chain(meta.tx_changes_after.iter())
}

fn key_of(change: &LedgerEntryChange) -> LedgerKey {
    match change {
        LedgerEntryChange::Created(e)
        | LedgerEntryChange::Updated(e)
        | LedgerEntryChange::State(e)
        | LedgerEntryChange::Restored(e) => e.to_key(),
        LedgerEntryChange::Removed(k) => k.clone(),
    }
}

/// The hash an entry and its TTL share.
fn entry_hash(key: &LedgerKey) -> Result<[u8; 32]> {
    Ok(match key {
        LedgerKey::Ttl(LedgerKeyTtl { key_hash }) => key_hash.0,
        _ => sha256(&key.to_xdr(XDR_LIMITS)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{
        ContractDataDurability, ContractDataEntry, ContractId, ExtensionPoint, Hash,
        LedgerEntryExt, ScAddress, ScVal,
    };

    fn data(durability: ContractDataDurability) -> LedgerEntry {
        LedgerEntry {
            last_modified_ledger_seq: 90,
            data: LedgerEntryData::ContractData(ContractDataEntry {
                ext: ExtensionPoint::V0,
                contract: ScAddress::Contract(ContractId(Hash([7; 32]))),
                key: ScVal::U32(1),
                durability,
                val: ScVal::U32(2),
            }),
            ext: LedgerEntryExt::V0,
        }
    }

    fn read(entry: &LedgerEntry) -> Read {
        Read {
            key: entry.to_key(),
            entry: Known::Not,
            live_until: Known::Not,
        }
    }

    #[test]
    fn a_missing_temporary_entry_may_have_expired_since() {
        let entry = data(ContractDataDurability::Temporary);
        let mut unseen = read(&entry);
        unseen.learn_now(None);
        assert_eq!(unseen.entry, Known::Lost);

        // The transaction wrote it but left its TTL alone, so only the
        // network could say what that was, and the entry has gone.
        let mut written = read(&entry);
        written.learn_own(&LedgerEntryChange::State(entry.clone()), 100);
        written.learn_now(None);
        assert_eq!(written.entry, Known::Is(Some(entry.clone())));
        assert_eq!(written.live_until, Known::Lost);

        // It did not exist until the transaction created it.
        let mut created = read(&entry);
        created.learn_own(&LedgerEntryChange::Created(entry), 100);
        created.learn_now(None);
        assert_eq!(created.entry, Known::Is(None));
        assert_eq!(created.live_until, Known::Is(None));
    }

    #[test]
    fn a_missing_persistent_entry_was_never_there() {
        // Had it been deleted or evicted, a ledger would have said so.
        let mut persistent = read(&data(ContractDataDurability::Persistent));
        persistent.learn_now(None);
        assert_eq!(persistent.entry, Known::Is(None));
        assert_eq!(persistent.live_until, Known::Is(None));
    }
}
