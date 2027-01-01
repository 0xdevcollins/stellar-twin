//! Bundles: everything needed to repeat what a Twin did, with no network.
//!
//! A bundle holds the mainnet entries the transactions read, the steps since
//! the fork (transactions, direct writes, empty ledgers), and what each
//! transaction did. Replaying the steps on the entries gives the results
//! again. The hashes of the three parts are what a receipt records.
//!
//! Transactions are stored without their signatures, so no one can submit
//! them to mainnet. A replay therefore takes every account that had to sign
//! as having done so. For that reason a bundle says which accounts and
//! contracts Twin was impersonating: they had not.

use crate::apply::frame::Frame;
use crate::apply::modules::Modules;
use crate::apply::{self, classic, validate, Closing, Placement};
use crate::books::{self, Pair};
use crate::chain::{self, sha256};
use crate::follow::expires_unseen;
use crate::impersonate::{Actor, Actors, Impersonation};
use crate::network::Settings;
use crate::state::{describe_key, MainnetCopy, Mark, Overlay, StoredEntry, View};
use crate::{Twin, XDR_LIMITS};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    ContractId, FeeBumpTransactionInnerTx, LedgerCloseMeta, LedgerEntry, LedgerHeader, LedgerKey,
    OperationBody, Preconditions, ReadXdr, ScAddress, ScVal, SorobanCredentials, Transaction,
    TransactionEnvelope, TransactionMeta, TransactionResultMetaV1, VecM, WriteXdr,
};
use std::collections::BTreeSet;
use std::sync::Arc;

/// One thing that happened on Twin since the fork.
#[derive(Debug)]
pub(crate) enum Event {
    Transaction {
        hash: [u8; 32],
        /// None for a classic transaction, which has no random numbers.
        prng_seed: Option<[u8; 32]>,
        /// The accounts and contracts it needed that Twin was impersonating.
        impersonated: Actors,
        /// The order books it needed that Twin could not prove.
        unproven: BTreeSet<Pair>,
    },
    /// Entries written by friendbot, cheat methods or Twin's own set-up.
    Write(Vec<(LedgerKey, Option<StoredEntry>)>),
    /// An empty ledger.
    Close { ledger: u32, time: u64 },
}

/// Everything that happened since the fork, in order. Persistent, so a
/// snapshot can keep a copy for almost nothing.
pub(crate) type Journal = imbl::Vector<Arc<Event>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bundle {
    pub twin_version: String,
    pub state: State,
    pub transactions: Vec<Step>,
    pub results: Vec<Outcome>,
}

/// The state the steps start from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct State {
    pub network_passphrase: String,
    pub fork_ledger: u32,
    /// The fork ledger's LedgerHeader, base64.
    pub header: String,
    /// What Twin adds to the sequence numbers of these accounts.
    pub sequence_offset: String,
    /// The entries read, as they were at the fork ledger, sorted by key.
    pub entries: Vec<Recorded>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Recorded {
    /// LedgerKey, base64.
    pub key: String,
    /// LedgerEntry, base64, with the ledger that last modified it. None if
    /// there is no such entry.
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_until: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Step {
    Transaction {
        /// The hash it had with its signatures, which can be part of what is
        /// hashed: those in authorization entries, and those of the
        /// transaction inside a fee bump.
        hash: String,
        /// For a fee bump, the hash of the transaction inside it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner_hash: Option<String>,
        /// TransactionEnvelope without signatures, base64.
        envelope: String,
        /// Its size with signatures, which its fee depends on.
        size: u32,
        close_time: u64,
        /// The seed of the host's random numbers, hex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prng_seed: Option<String>,
        /// Accounts and contracts that acted without their signature.
        impersonated: Vec<String>,
    },
    /// Entries changed directly, not by a transaction.
    Write { entries: Vec<Recorded> },
    /// Empty ledgers, up to this one.
    Close { ledger: u32, time: u64 },
}

/// What one transaction did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Outcome {
    pub hash: String,
    pub ledger: u32,
    /// TransactionResultMetaV1 without diagnostic events, base64: the
    /// result, return value, events, entry changes and fees.
    pub meta: String,
}

/// The hashes a receipt records, hex. Each is the SHA-256 of that part of
/// the bundle as compact JSON, fields in the order the bundle has them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hashes {
    pub state: String,
    pub transactions: String,
    pub results: String,
}

impl Bundle {
    pub fn hashes(&self) -> Result<Hashes> {
        Ok(Hashes {
            state: json_hash(&self.state)?,
            transactions: json_hash(&self.transactions)?,
            results: json_hash(&self.results)?,
        })
    }

    /// Repeats the steps on the recorded state. Nothing is read from a
    /// network; an entry the bundle does not hold is an error.
    pub fn replay(&self) -> Result<Replay> {
        let mut entries = Vec::new();
        for recorded in &self.state.entries {
            entries.push(recorded.decode(Mark::Exact)?);
        }
        let copy = Arc::new(MainnetCopy::recorded(self.state.fork_ledger, entries));
        let offset: i64 = self.state.sequence_offset.parse()?;
        let network_id = Sha256::digest(self.state.network_passphrase.as_bytes()).into();
        let mut header = LedgerHeader::from_xdr_base64(&self.state.header, XDR_LIMITS)
            .context("decoding the fork ledger's header")?;
        if header.ledger_seq != self.state.fork_ledger {
            bail!("the bundle's header is not the fork ledger's");
        }
        if header.ledger_version != crate::host_protocol() {
            bail!(
                "the bundle was made on protocol {}; this Twin replays protocol {} only",
                header.ledger_version,
                crate::host_protocol()
            );
        }
        let mut overlay = Overlay::new();
        let modules = Modules::new()?;
        let mut outcomes = Vec::new();
        let mut reads = BTreeSet::new();
        for step in &self.transactions {
            let parent_hash = chain::xdr_hash(&header)?;
            match step {
                Step::Write { entries } => {
                    for recorded in entries {
                        let (key, entry) = recorded.decode(Mark::Local)?;
                        overlay.insert(key, entry);
                    }
                }
                Step::Close { ledger, time } => {
                    let view = View::new(overlay.clone(), copy.clone(), false)
                        .with_sequence_offset(offset);
                    let live_state_size = Settings::load(&view)?.live_state_size;
                    let (entry, _) =
                        chain::close_empty(&header, parent_hash, *ledger, *time, live_state_size)?;
                    header = entry.header;
                }
                Step::Transaction {
                    hash,
                    inner_hash,
                    envelope,
                    size,
                    close_time,
                    prng_seed,
                    impersonated,
                } => {
                    let envelope = TransactionEnvelope::from_xdr_base64(envelope, XDR_LIMITS)
                        .context("decoding a transaction")?;
                    let mut frame = Frame::new(envelope, network_id)?;
                    frame.size = *size;
                    frame.hash = bytes32(hash)?;
                    frame.inner_hash = bytes32(inner_hash.as_ref().unwrap_or(hash))?;
                    let view = View::new(overlay.clone(), copy.clone(), false)
                        .with_sequence_offset(offset);
                    view.record_reads();
                    let settings = Settings::load(&view)?;
                    let signers = replayed_signers(&frame, impersonated)?;
                    let cx = validate::Context {
                        view: &view,
                        settings: &settings,
                        ledger_seq: header.ledger_seq + 1,
                        close_time: *close_time,
                        base_fee: header.base_fee,
                        base_reserve: header.base_reserve,
                        pool_flags: apply::pool_flags(&header),
                        impersonating: &signers.accounts,
                    };
                    let checked = match validate::check(&frame, &cx) {
                        Ok(Ok(checked)) => checked,
                        Ok(Err(rejection)) => bail!(
                            "transaction {hash} was rejected: {}",
                            rejection.result.result.name()
                        ),
                        Err(e) => return Err(view.take_failure().unwrap_or(e)),
                    };
                    let impersonation = Impersonation::new(crate::random_key()?, signers);
                    let seed = prng_seed.as_deref().map(bytes32).transpose()?;
                    let closed = apply::apply(
                        &frame,
                        &checked,
                        &view,
                        &settings,
                        Closing {
                            parent: &header,
                            parent_hash,
                            close_time: *close_time,
                            network_id,
                            modules: &modules,
                            impersonation: Some(&impersonation),
                            placement: Some(Placement {
                                base_fee: header.base_fee.into(),
                                prng_seed: seed.unwrap_or_default(),
                                id_pool: header.id_pool,
                            }),
                        },
                    )
                    .map_err(|e| view.take_failure().unwrap_or(e))?;
                    reads.extend(view.take_reads());
                    for (key, entry) in closed.writes {
                        overlay.insert(key, entry);
                    }
                    outcomes.push(Outcome::of(
                        &closed.ledger.close_meta,
                        header.ledger_seq + 1,
                    )?);
                    header = closed.ledger.header;
                }
            }
        }
        Ok(Replay { outcomes, reads })
    }

    /// What a reader should know the rehearsal assumed.
    pub fn assumptions(&self) -> Result<Assumptions> {
        let mut impersonated = BTreeSet::new();
        let mut written = Vec::new();
        let mut absent = Vec::new();
        let mut traded = BTreeSet::new();
        for recorded in &self.state.entries {
            let (key, entry) = recorded.decode(Mark::Exact)?;
            if taken_as_absent(&key, &entry) {
                absent.push(describe_key(&key));
            }
        }
        for step in &self.transactions {
            match step {
                Step::Transaction {
                    impersonated: i,
                    envelope,
                    ..
                } => {
                    impersonated.extend(i.iter().cloned());
                    let envelope = TransactionEnvelope::from_xdr_base64(envelope, XDR_LIMITS)
                        .context("decoding a transaction")?;
                    // The hash, which depends on the network, is not needed.
                    for op in Frame::new(envelope, [0; 32])?.operations() {
                        for (sent, received) in classic::trades(&op.body) {
                            traded.insert(books::describe(&(received.clone(), sent.clone())));
                        }
                    }
                }
                Step::Write { entries } => {
                    for e in entries {
                        let key = describe_key(&LedgerKey::from_xdr_base64(&e.key, XDR_LIMITS)?);
                        if !written.contains(&key) {
                            written.push(key);
                        }
                    }
                }
                Step::Close { .. } => {}
            }
        }
        Ok(Assumptions {
            impersonated,
            written,
            absent,
            books: traded,
        })
    }
}

/// What a rehearsal assumed, beyond what its transactions say.
pub struct Assumptions {
    /// Accounts and contracts that acted without their signature.
    pub impersonated: BTreeSet<String>,
    /// Entries written directly, not by a transaction.
    pub written: Vec<String>,
    /// Temporary entries the network did not have when Twin looked. They may
    /// have been there at the fork and expired in between.
    pub absent: Vec<String>,
    /// The order books its transactions may have traded on. A replay takes
    /// the offers in the bundle as all there were.
    pub books: BTreeSet<String>,
}

fn taken_as_absent(key: &LedgerKey, entry: &Option<StoredEntry>) -> bool {
    entry.is_none() && expires_unseen(key)
}

/// What a replay gave.
pub struct Replay {
    pub outcomes: Vec<Outcome>,
    /// Every key the transactions read.
    reads: BTreeSet<LedgerKey>,
}

impl Recorded {
    pub(crate) fn of(key: &LedgerKey, stored: Option<&StoredEntry>) -> Result<Self> {
        Ok(Self {
            key: key.to_xdr_base64(XDR_LIMITS)?,
            entry: stored
                .map(|s| s.entry.to_xdr_base64(XDR_LIMITS))
                .transpose()?,
            live_until: stored.and_then(|s| s.live_until),
        })
    }

    pub fn decode(&self, mark: Mark) -> Result<(LedgerKey, Option<StoredEntry>)> {
        let key = LedgerKey::from_xdr_base64(&self.key, XDR_LIMITS).context("decoding a key")?;
        let entry = self
            .entry
            .as_deref()
            .map(|e| LedgerEntry::from_xdr_base64(e, XDR_LIMITS))
            .transpose()
            .context("decoding an entry")?;
        if entry.as_ref().is_some_and(|e| e.to_key() != key) {
            bail!("an entry recorded under another entry's key");
        }
        let stored = entry.map(|entry| StoredEntry {
            entry: Arc::new(entry),
            live_until: self.live_until,
            mark,
        });
        Ok((key, stored))
    }
}

impl Outcome {
    /// The one transaction in a ledger Twin closed.
    fn of(close_meta: &str, ledger: u32) -> Result<Self> {
        let mut applied = applied(close_meta)?;
        if let TransactionMeta::V4(meta) = &mut applied.tx_apply_processing {
            // They report what the host spent, which depends on how many
            // signatures it checked.
            meta.diagnostic_events = VecM::default();
        }
        Ok(Self {
            hash: hex::encode(applied.result.transaction_hash.0),
            ledger,
            meta: applied.to_xdr_base64(XDR_LIMITS)?,
        })
    }

    /// What differs from `recorded`, in words.
    pub fn differences(&self, recorded: &Outcome) -> Result<Vec<String>> {
        if self == recorded {
            return Ok(Vec::new());
        }
        if (&self.hash, self.ledger) != (&recorded.hash, recorded.ledger) {
            return Ok(vec!["another transaction or ledger".into()]);
        }
        let (mut all, fees) = crate::conformance::compare(&self.decode()?, &recorded.decode()?)?;
        all.extend(fees.into_iter().map(|f| format!("fee {f}")));
        if all.is_empty() {
            all.push("the order of its changes".into());
        }
        Ok(all)
    }

    pub fn decode(&self) -> Result<TransactionResultMetaV1> {
        TransactionResultMetaV1::from_xdr_base64(&self.meta, XDR_LIMITS)
            .context("decoding a result")
    }
}

/// The one transaction in a ledger Twin closed, from its LedgerCloseMeta.
pub(crate) fn applied(close_meta: &str) -> Result<TransactionResultMetaV1> {
    match LedgerCloseMeta::from_xdr_base64(close_meta, XDR_LIMITS)? {
        LedgerCloseMeta::V2(m) => m.tx_processing.iter().next().cloned(),
        _ => None,
    }
    .ok_or_else(|| anyhow!("internal error: no transaction in the ledger"))
}

impl Twin {
    /// twin_bundle: what Twin did since the fork, for anyone to replay.
    pub fn bundle(&self) -> Result<Bundle> {
        let (journal, chain) = {
            let _writer = self.writer.lock().unwrap();
            let journal = self.journal.read().unwrap().clone();
            (journal, self.chain().clone())
        };
        let mut transactions: Vec<Step> = Vec::new();
        let mut results = Vec::new();
        for event in &journal {
            match &**event {
                Event::Write(entries) => {
                    let entries = entries.iter().map(|(k, e)| Recorded::of(k, e.as_ref()));
                    transactions.push(Step::Write {
                        entries: entries.collect::<Result<_>>()?,
                    });
                }
                Event::Close { ledger, time } => {
                    let close = Step::Close {
                        ledger: *ledger,
                        time: *time,
                    };
                    // Only the last of several empty ledgers matters.
                    match transactions.last_mut() {
                        Some(last @ Step::Close { .. }) => *last = close,
                        _ => transactions.push(close),
                    }
                }
                Event::Transaction {
                    hash,
                    prng_seed,
                    impersonated,
                    unproven,
                } => {
                    if let Some(pair) = unproven.first() {
                        bail!(
                            "transaction {} needed the offers of {}, and Twin could not prove \
                             which offers there were at the fork ledger, so a bundle of it would \
                             prove nothing",
                            hex::encode(hash),
                            books::describe(pair)
                        );
                    }
                    let record = chain
                        .tx(hash)
                        .and_then(|t| Some((t, chain.ledger(t.ledger)?)));
                    let (tx, ledger) = record
                        .ok_or_else(|| anyhow!("internal error: a transaction is missing"))?;
                    let envelope = TransactionEnvelope::from_xdr(&tx.envelope, XDR_LIMITS)?;
                    let frame = Frame::new(envelope.clone(), self.network_id)?;
                    let unsigned = without_signatures(envelope, &impersonated.contracts)
                        .with_context(|| format!("transaction {}", hex::encode(hash)))?;
                    transactions.push(Step::Transaction {
                        hash: hex::encode(hash),
                        inner_hash: frame
                            .fee_bump
                            .is_some()
                            .then(|| hex::encode(frame.inner_hash)),
                        envelope: unsigned.to_xdr_base64(XDR_LIMITS)?,
                        size: frame.size,
                        close_time: tx.close_time,
                        prng_seed: prng_seed.map(hex::encode),
                        impersonated: impersonated.iter().map(|a| a.to_string()).collect(),
                    });
                    results.push(Outcome::of(&ledger.close_meta, tx.ledger)?);
                }
            }
        }
        if results.is_empty() {
            bail!("Twin has applied no transactions since the fork, so there is nothing to bundle");
        }
        let entries = self.copy.entries()?;
        let recorded = entries
            .iter()
            .map(|(k, s)| Recorded::of(k, s.entry.as_ref()));
        let mut bundle = Bundle {
            twin_version: env!("CARGO_PKG_VERSION").to_string(),
            state: State {
                network_passphrase: self.passphrase.clone(),
                fork_ledger: self.fork.sequence,
                header: self.fork.header_xdr.clone(),
                sequence_offset: self.config.sequence_offset.to_string(),
                entries: recorded.collect::<Result<_>>()?,
            },
            transactions,
            results,
        };

        // Replay it once here, so a bundle that does not reproduce is never
        // handed out, and to learn which entries the transactions read.
        let replay = bundle.replay().context("replaying the bundle")?;
        for (ours, theirs) in bundle.results.iter().zip(&replay.outcomes) {
            if ours != theirs {
                bail!(
                    "transaction {} does not give the same result when replayed without its \
                     signatures, so it cannot be bundled. It differs in: {}",
                    ours.hash,
                    theirs.differences(ours)?.join("; ")
                );
            }
        }
        let read = |key: &LedgerKey| replay.reads.contains(key);
        if let Some((key, _)) = entries
            .iter()
            .find(|(k, s)| read(k) && s.mark == Mark::Unverified && !taken_as_absent(k, &s.entry))
        {
            bail!(
                "Twin cannot prove what {} held at the fork ledger, so a bundle of it would prove \
                 nothing. Run Twin without --no-follow, or with --strict.",
                describe_key(key)
            );
        }
        let keep = |recorded: &Recorded| {
            LedgerKey::from_xdr_base64(&recorded.key, XDR_LIMITS).is_ok_and(|key| read(&key))
        };
        bundle.state.entries.retain(keep);
        for step in &mut bundle.transactions {
            if let Step::Write { entries } = step {
                entries.retain(keep);
            }
        }
        bundle
            .transactions
            .retain(|s| !matches!(s, Step::Write { entries } if entries.is_empty()));
        Ok(bundle)
    }
}

/// The accounts and contracts whose authorization a transaction needs.
pub(crate) fn signers(frame: &Frame) -> Actors {
    let mut actors = Actors::default();
    actors.accounts.extend([frame.source(), frame.fee_source()]);
    for op in frame.operations() {
        actors.accounts.insert(frame.op_source(op));
        let OperationBody::InvokeHostFunction(call) = &op.body else {
            continue;
        };
        for entry in call.auth.iter() {
            let credentials = match &entry.credentials {
                SorobanCredentials::SourceAccount => continue,
                SorobanCredentials::Address(c) | SorobanCredentials::AddressV2(c) => c,
                SorobanCredentials::AddressWithDelegates(c) => &c.address_credentials,
            };
            match &credentials.address {
                ScAddress::Account(a) => actors.insert(Actor::Account(a.clone())),
                ScAddress::Contract(c) => actors.insert(Actor::Contract(c.clone())),
                _ => continue,
            };
        }
    }
    actors
}

/// Who a replay acts as: every account that had to sign, as a bundle holds no
/// signatures, and only those contracts that Twin was impersonating.
fn replayed_signers(frame: &Frame, impersonated: &[String]) -> Result<Actors> {
    let impersonated = impersonated
        .iter()
        .map(|a| a.parse())
        .collect::<Result<Actors>>()
        .context("reading who a transaction acted as")?;
    Ok(Actors {
        accounts: signers(frame).accounts,
        contracts: impersonated.contracts,
    })
}

/// The envelope with every signature removed, if it can be replayed so.
fn without_signatures(
    envelope: TransactionEnvelope,
    impersonated: &BTreeSet<ContractId>,
) -> Result<TransactionEnvelope> {
    Ok(match envelope {
        TransactionEnvelope::Tx(mut e) => {
            strip(&mut e.tx, impersonated)?;
            e.signatures = VecM::default();
            TransactionEnvelope::Tx(e)
        }
        TransactionEnvelope::TxFeeBump(mut e) => {
            let FeeBumpTransactionInnerTx::Tx(inner) = &mut e.tx.inner_tx;
            strip(&mut inner.tx, impersonated)?;
            inner.signatures = VecM::default();
            e.signatures = VecM::default();
            TransactionEnvelope::TxFeeBump(e)
        }
        TransactionEnvelope::TxV0(_) => bail!("internal error: a V0 envelope was recorded"),
    })
}

fn strip(tx: &mut Transaction, impersonated: &BTreeSet<ContractId>) -> Result<()> {
    if matches!(&tx.cond, Preconditions::V2(c) if !c.extra_signers.is_empty()) {
        bail!("it names extra signers, and bundles hold no signatures to satisfy them");
    }
    let mut operations = tx.operations.to_vec();
    for op in &mut operations {
        let OperationBody::InvokeHostFunction(call) = &mut op.body else {
            continue;
        };
        let mut auth = call.auth.to_vec();
        for entry in &mut auth {
            let credentials = match &mut entry.credentials {
                SorobanCredentials::SourceAccount => continue,
                SorobanCredentials::Address(c) | SorobanCredentials::AddressV2(c) => c,
                SorobanCredentials::AddressWithDelegates(_) => {
                    bail!("a delegate signs for an account in it, which bundles do not support yet")
                }
            };
            let replayable = match &credentials.address {
                ScAddress::Account(_) => true,
                ScAddress::Contract(c) => impersonated.contains(c),
                _ => false,
            };
            if !replayable {
                bail!(
                    "the contract {} authorizes it and checks signatures itself, which a bundle \
                     does not hold",
                    credentials.address
                );
            }
            credentials.signature = ScVal::Void;
        }
        call.auth = auth.try_into()?;
    }
    tx.operations = operations.try_into()?;
    Ok(())
}

fn bytes32(hex: impl AsRef<str>) -> Result<[u8; 32]> {
    let bytes = hex::decode(hex.as_ref())?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("{:?} is not 32 bytes", hex.as_ref()))
}

fn json_hash(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(sha256(&serde_json::to_vec(value)?)))
}

/// How a bundle's entries compare with what the network holds now.
#[derive(Debug, Default)]
pub struct StateCheck {
    /// Not changed since the fork, and equal.
    pub equal: usize,
    /// Changed since the fork or not there now, so the network no longer says
    /// what they held.
    pub unknown: usize,
    /// Not what the network held at the fork.
    pub different: Vec<String>,
    /// Whether the recorded header is the fork ledger's. None if upstream no
    /// longer has that ledger; public endpoints keep about a week.
    pub header: Option<bool>,
}

impl State {
    /// Compares the recorded entries with `upstream`'s.
    pub fn check(&self, upstream: &crate::upstream::Upstream) -> Result<StateCheck> {
        let network = upstream.network()?;
        if network.passphrase != self.network_passphrase {
            bail!(
                "the bundle is from {:?}, but {} serves {:?}",
                self.network_passphrase,
                upstream.url(),
                network.passphrase
            );
        }
        let mut check = StateCheck::default();
        if upstream.health()?.oldest_ledger <= self.fork_ledger {
            let theirs = upstream.ledger(self.fork_ledger)?.hash;
            let header = LedgerHeader::from_xdr_base64(&self.header, XDR_LIMITS)?;
            check.header = Some(theirs == hex::encode(chain::xdr_hash(&header)?));
        }
        for chunk in self.entries.chunks(crate::upstream::MAX_KEYS_PER_CALL) {
            let keys: Vec<String> = chunk.iter().map(|e| e.key.clone()).collect();
            let reply = upstream.ledger_entries(&keys)?;
            let mut now = std::collections::HashMap::new();
            for raw in reply.entries.iter().flatten() {
                let (key, entry) = crate::state::decode(raw)?;
                now.insert(key, entry);
            }
            for recorded in chunk {
                let (key, then) = recorded.decode(Mark::Exact)?;
                match compare(then.as_ref(), now.get(&key), self.fork_ledger) {
                    Some(true) => check.equal += 1,
                    Some(false) => check.different.push(describe_key(&key)),
                    None => check.unknown += 1,
                }
            }
        }
        Ok(check)
    }
}

/// Whether an entry recorded at `fork` is what the network held then, given
/// what it holds now. None if that does not say: an entry that is not there
/// now may have been removed since.
fn compare(then: Option<&StoredEntry>, now: Option<&StoredEntry>, fork: u32) -> Option<bool> {
    let now = now.filter(|now| now.entry.last_modified_ledger_seq <= fork)?;
    Some(then.is_some_and(|then| {
        // A TTL can be extended without changing the entry, never reduced.
        then.entry == now.entry && then.live_until <= now.live_until
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{AccountId, LedgerEntryData, LedgerEntryExt};
    use std::str::FromStr;

    fn entry(balance: i64, modified: u32) -> StoredEntry {
        let id = AccountId::from_str("GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN");
        StoredEntry {
            entry: Arc::new(LedgerEntry {
                last_modified_ledger_seq: modified,
                data: LedgerEntryData::Account(crate::cheats::new_account(id.unwrap(), balance, 1)),
                ext: LedgerEntryExt::V0,
            }),
            live_until: None,
            mark: Mark::Exact,
        }
    }

    #[test]
    fn compares_only_entries_the_network_has_not_changed_since() {
        let fork = 100;
        let (then, altered) = (entry(7, 90), entry(8, 90));
        assert_eq!(compare(Some(&then), Some(&then), fork), Some(true));
        assert_eq!(compare(Some(&altered), Some(&then), fork), Some(false));
        // Recorded as missing, but it was there before the fork.
        assert_eq!(compare(None, Some(&then), fork), Some(false));
        // Changed, created or removed since.
        assert_eq!(compare(Some(&then), Some(&entry(9, 101)), fork), None);
        assert_eq!(compare(None, Some(&entry(9, 101)), fork), None);
        assert_eq!(compare(Some(&then), None, fork), None);
        assert_eq!(compare(None, None, fork), None);
    }

    #[test]
    fn refuses_an_entry_under_another_key() {
        let stored = entry(7, 90);
        let mut recorded = Recorded::of(&stored.entry.to_key(), Some(&stored)).unwrap();
        assert!(recorded.decode(Mark::Exact).is_ok());
        recorded.key = crate::network::setting_keys()[0]
            .to_xdr_base64(XDR_LIMITS)
            .unwrap();
        assert!(recorded.decode(Mark::Exact).is_err());
    }
}
