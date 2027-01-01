//! Twin: a writable copy of a Stellar network, forked at a ledger.
//!
//! This crate holds the state, the upstream fetcher and the execution paths.
//! The JSON-RPC server lives in `stellar-twin-rpc`.

pub mod apply;
pub mod books;
pub mod bundle;
pub mod cache;
pub mod chain;
pub mod cheats;
pub mod conformance;
pub mod events;
pub mod follow;
pub mod friendbot;
pub mod horizon;
pub mod impersonate;
pub mod network;
mod platform;
pub mod receipt;
pub mod session;
pub mod simulate;
pub mod state;
pub mod trace;
pub mod upstream;

use anyhow::{anyhow, bail, Context, Result};
use books::{Book, Pair, Source};
use chain::Chain;
use follow::ForkHistory;
use horizon::Horizon;
use platform::real_time;
use serde_json::{json, Value};
use session::{SavedSession, Session};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    AccountId, LedgerHeader, LedgerHeaderHistoryEntry, LedgerKey, ReadXdr, TransactionEnvelope,
    WriteXdr,
};
use soroban_env_host::DEFAULT_XDR_RW_LIMITS;
use state::{Kept, MainnetCopy, Mark, MarkCounts, Overlay, Served, StoredEntry, View};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use upstream::{LedgerRecord, NetworkInfo, Upstream};

/// The XDR types Twin uses, re-exported so other crates use the same version.
pub use friendbot::FriendbotOutcome;
pub use soroban_env_host::xdr;
pub use soroban_env_host::DEFAULT_XDR_RW_LIMITS as XDR_LIMITS;
pub use state::describe_key;

/// The protocol this build's host runs.
pub fn host_protocol() -> u32 {
    soroban_env_host::meta::INTERFACE_VERSION.protocol
}

#[derive(Debug, Clone)]
pub struct TwinConfig {
    /// The Stellar RPC endpoint to fork.
    pub upstream_url: String,
    /// Refuse to serve entries Twin cannot prove are exact at the fork.
    pub strict: bool,
    /// Accept signatures from keys that control accounts on mainnet. Off by
    /// default: such a signature, made for Twin, could be replayed on
    /// mainnet.
    pub allow_real_keys: bool,
    /// Added to the sequence number of every account copied from mainnet;
    /// [`state::SEQUENCE_OFFSET`] unless replaying mainnet transactions.
    pub sequence_offset: i64,
    /// Read every ledger the network closes after the fork, so entries it
    /// changes can still be served as they were at the fork.
    pub follow: bool,
    /// Keep what Twin copies from the network in this file. If it exists,
    /// continue the fork it holds instead of making a new one.
    pub cache: Option<PathBuf>,
    /// Keep what Twin copies and what is done on it in this file. If it
    /// exists, continue from it; otherwise start as without it, from `cache`
    /// if that is given, which is then only read.
    pub state: Option<PathBuf>,
    /// Where to read which offers are on the network's order books: a
    /// Horizon. The network's public one if None.
    pub horizon: Option<String>,
    /// Never use the network: serve what `cache` or `state` holds and nothing
    /// else.
    pub offline: bool,
}

/// Twin's newest ledger. Until Twin closes ledgers of its own, this is the
/// fork ledger as mainnet closed it.
#[derive(Debug, Clone)]
pub struct LedgerState {
    pub sequence: u32,
    pub hash: String,
    pub close_time: u64,
    /// What to add to the real time to get the time on Twin's clock, in
    /// seconds. twin_warp and twin_mine move the clock ahead; a fork
    /// continued later is behind.
    pub clock_offset: i64,
    pub protocol_version: u32,
    pub base_reserve: u32,
    /// LedgerHeader, base64.
    pub header_xdr: String,
    /// LedgerCloseMeta, base64.
    pub metadata_xdr: Arc<String>,
}

impl LedgerState {
    /// The state after Twin closed `ledger` on top of `previous`.
    pub fn of(ledger: &chain::ClosedLedger, previous: &LedgerState) -> Result<Self> {
        let state = previous.followed_by(ledger)?;
        Ok(Self {
            // Only ever moved ahead: a ledger that took a second to close
            // must not set the clock back by one.
            clock_offset: previous
                .clock_offset
                .max(ledger.close_time as i64 - real_time()?),
            ..state
        })
    }

    /// The same, with the clock as it was.
    fn followed_by(&self, ledger: &chain::ClosedLedger) -> Result<Self> {
        Ok(Self {
            sequence: ledger.sequence,
            hash: hex::encode(ledger.hash),
            close_time: ledger.close_time,
            clock_offset: self.clock_offset,
            protocol_version: ledger.header.ledger_version,
            base_reserve: ledger.header.base_reserve,
            header_xdr: ledger.header.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
            metadata_xdr: ledger.close_meta.clone(),
        })
    }

    /// The time on Twin's clock now, never before this ledger's.
    ///
    /// stellar-core closes a ledger every few seconds, each later than the
    /// last. Twin closes one per transaction, as fast as they come, so
    /// ledgers within a second share its time: moving the clock on for each
    /// would soon expire transactions made with the usual 30 second limit.
    pub fn now(&self) -> Result<u64> {
        let now = real_time()? + self.clock_offset;
        Ok(u64::try_from(now).unwrap_or(0).max(self.close_time))
    }
}

pub struct Twin {
    config: TwinConfig,
    upstream: Arc<Upstream>,
    passphrase: String,
    network_id: [u8; 32],
    fork: LedgerState,
    copy: Arc<MainnetCopy>,
    /// Keeps `copy` on disk, and what is done here, if asked to.
    cache: Option<Arc<cache::Cache>>,
    overlay: RwLock<Overlay>,
    ledger: RwLock<LedgerState>,
    /// Ledgers and transactions Twin closed after the fork.
    chain: RwLock<Chain>,
    /// Everything that changed the state since the fork, for twin_bundle.
    journal: RwLock<bundle::Journal>,
    /// Contracts compiled so far, as stellar-core keeps them.
    modules: apply::modules::Modules,
    /// Held by whatever changes state (applying a transaction, friendbot,
    /// cheat methods), so changes happen one at a time and in order.
    writer: Mutex<()>,
    /// Saved states for twin_revert.
    snapshots: Mutex<cheats::Snapshots>,
    /// Accounts transactions may act as without their keys.
    impersonating: RwLock<impersonate::Actors>,
    /// The key Twin signs with for those it impersonates: random per run.
    impersonation_key: ed25519_dalek::SigningKey,
    /// The key of friendbot's account: random per run.
    friendbot_key: Mutex<ed25519_dalek::SigningKey>,
    /// The dev accounts this Twin was started with.
    dev_accounts: RwLock<Vec<AccountId>>,
}

impl Twin {
    /// Forks the network behind `config.upstream_url` at its latest ledger,
    /// or continues the one that `config.state` or `config.cache` holds.
    pub fn fork(config: TwinConfig) -> Result<Self> {
        let load = |path: &Option<PathBuf>| match path {
            Some(path) => cache::load(path),
            None => Ok(None),
        };
        let loaded = match load(&config.state)? {
            Some(loaded) if loaded.session.is_none() => bail!(
                "{} holds a fork but nothing that was done on it. To start from it, pass it as \
                 --cache, and give --state a new file",
                config.state.as_deref().unwrap_or(Path::new("")).display()
            ),
            Some(loaded) => Some(loaded),
            None => match load(&config.cache)? {
                Some(loaded) if loaded.session.is_some() => bail!(
                    "{} also holds what was done on a Twin: continue it with --state",
                    config.cache.as_deref().unwrap_or(Path::new("")).display()
                ),
                loaded => loaded,
            },
        };
        let start = match loaded {
            Some(loaded) => Start::resume(&config, loaded)?,
            None if config.offline => bail!(
                "an offline Twin needs a file that an earlier run filled{}",
                match config.cache.as_ref().or(config.state.as_ref()) {
                    Some(path) => format!(", and there is no {}", path.display()),
                    None => String::new(),
                }
            ),
            None => Start::new(&config)?,
        };
        Self::begin(config, start)
    }

    /// Continues the fork in `file`, the bytes of a cache file, where there is
    /// no disk to read one from: in a web page.
    pub fn from_cache(config: TwinConfig, file: &[u8]) -> Result<Self> {
        let loaded = cache::read(file, "this file")?;
        let start = Start::resume(&config, loaded)?;
        Self::begin(config, start)
    }

    fn begin(config: TwinConfig, start: Start) -> Result<Self> {
        let Start {
            upstream,
            passphrase,
            record,
            entries,
            books,
            resumed,
            session,
        } = start;

        let header =
            LedgerHeaderHistoryEntry::from_xdr_base64(&record.header_xdr, DEFAULT_XDR_RW_LIMITS)
                .context("decoding the fork ledger's header")?;
        let close_time = header.header.scp_value.close_time.0;
        let fork = LedgerState {
            sequence: record.sequence,
            hash: record.hash.clone(),
            close_time,
            // A fork continued later goes on from the fork ledger's time, not
            // today's. Prices in it would otherwise be stale.
            clock_offset: if resumed {
                close_time as i64 - real_time()?
            } else {
                0
            },
            protocol_version: header.header.ledger_version,
            base_reserve: header.header.base_reserve,
            header_xdr: header.header.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
            metadata_xdr: Arc::new(record.metadata_xdr.clone()),
        };
        let host = host_protocol();
        if fork.protocol_version > host {
            bail!(
                "the fork ledger runs protocol {}, but this Twin's host supports protocol {host}",
                fork.protocol_version
            );
        }

        let follow = config.follow && !config.offline;
        let history = Arc::new(ForkHistory::new(fork.sequence, follow));
        if follow {
            follow::start(&history, &config.upstream_url)?;
        }
        let source = if config.offline {
            Source::File
        } else {
            let url = config.horizon.as_deref();
            match url.or_else(|| horizon::default_url(&passphrase)) {
                Some(url) => Source::Horizon(Box::new(Horizon::new(url, &passphrase)?)),
                None => Source::Nowhere,
            }
        };
        let copy = MainnetCopy::new(upstream.clone(), history, config.strict).with_books(source);
        let copy = Arc::new(copy);
        copy.restore(entries);
        copy.books().restore(books);
        let (session, impersonating) = match session {
            Some(saved) => saved
                .restore(&fork)
                .context("reading what was done on the Twin")?,
            None => (
                Session {
                    overlay: Overlay::new(),
                    ledger: fork.clone(),
                    chain: Chain::default(),
                    journal: Default::default(),
                },
                Default::default(),
            ),
        };
        let file = match (&config.state, &config.cache) {
            (Some(path), _) => Some((path, Some((session.clone(), impersonating.clone())))),
            (None, Some(path)) if !config.offline => Some((path, None)),
            _ => None,
        };
        let cache = file
            .map(|(path, session)| {
                let (path, passphrase) = (path.clone(), passphrase.clone());
                cache::Cache::start(path, passphrase, record, copy.clone(), session)
            })
            .transpose()?;
        let network_id = Sha256::digest(passphrase.as_bytes()).into();
        Ok(Self {
            config,
            upstream,
            passphrase,
            network_id,
            ledger: RwLock::new(session.ledger),
            fork,
            copy,
            cache,
            overlay: RwLock::new(session.overlay),
            chain: RwLock::new(session.chain),
            journal: RwLock::new(session.journal),
            modules: apply::modules::Modules::new()?,
            writer: Mutex::new(()),
            snapshots: Mutex::new(Default::default()),
            impersonating: RwLock::new(impersonating),
            impersonation_key: random_key()?,
            friendbot_key: Mutex::new(random_key()?),
            dev_accounts: RwLock::new(Vec::new()),
        })
    }

    /// What was done since the fork, as it is now.
    fn session(&self) -> Session {
        Session {
            overlay: self.overlay.read().unwrap().clone(),
            ledger: self.ledger(),
            chain: self.chain.read().unwrap().clone(),
            journal: self.journal.read().unwrap().clone(),
        }
    }

    /// Has a change kept on disk, if Twin was asked to. The caller holds the
    /// writer lock.
    fn keep(&self) {
        if let Some(cache) = &self.cache {
            cache.note(|| (self.session(), self.impersonating()));
        }
    }

    /// Writes the file Twin keeps now, if any, instead of within a second.
    pub fn save_cache(&self) -> Result<()> {
        self.cache.as_ref().map_or(Ok(()), |cache| cache.save())
    }

    pub fn passphrase(&self) -> &str {
        &self.passphrase
    }

    pub fn network_id(&self) -> [u8; 32] {
        self.network_id
    }

    pub fn upstream_url(&self) -> &str {
        self.upstream.url()
    }

    pub fn fork_ledger(&self) -> &LedgerState {
        &self.fork
    }

    pub fn ledger(&self) -> LedgerState {
        self.ledger.read().unwrap().clone()
    }

    /// The ledgers and transactions Twin closed after the fork.
    pub fn chain(&self) -> RwLockReadGuard<'_, Chain> {
        self.chain.read().unwrap()
    }

    pub fn upstream(&self) -> &Upstream {
        &self.upstream
    }

    /// A frozen view of the state as it is now.
    pub fn view(&self) -> View {
        View::new(
            self.overlay.read().unwrap().clone(),
            self.copy.clone(),
            self.config.strict,
        )
        .with_sequence_offset(self.config.sequence_offset)
    }

    pub fn config(&self) -> &TwinConfig {
        &self.config
    }

    pub fn dev_accounts(&self) -> Vec<AccountId> {
        self.dev_accounts.read().unwrap().clone()
    }

    /// Reads entries through the layers, fetching what Twin has not seen.
    pub fn ledger_entries(&self, keys: &[LedgerKey]) -> Result<Vec<Option<StoredEntry>>> {
        self.view().get_many(keys)
    }

    /// Checks a transaction and, if it passes, applies it in a new ledger,
    /// as stellar-core would. Twin never forwards a transaction anywhere.
    pub fn send_transaction(&self, envelope: TransactionEnvelope) -> Result<SendOutcome> {
        let frame = apply::frame::Frame::new(envelope, self.network_id)?;
        let hash = frame.hash;
        let mut ops = frame.operations().iter();
        if !self.copy.has_books() && ops.any(|op| !apply::classic::trades(&op.body).is_empty()) {
            return Ok(SendOutcome::Refused(books::no_source().into()));
        }

        let _writer = self.writer.lock().unwrap();
        let latest = self.ledger();
        let parent = LedgerHeader::from_xdr_base64(&latest.header_xdr, DEFAULT_XDR_RW_LIMITS)?;
        let parent_hash: [u8; 32] = hex::decode(&latest.hash)?
            .try_into()
            .map_err(|_| anyhow!("internal error: bad ledger hash"))?;
        let close_time = latest.now()?;
        let view = self.view();
        if frame.is_classic() {
            let ops = frame.operations().iter();
            let reads = ops.flat_map(|op| apply::classic::reads(op, &frame.op_source(op)));
            view.warm(reads.collect())?;
        }
        let settings = network::Settings::load(&view)?;
        let impersonating = self.impersonating();
        let impersonation = self.impersonation();
        let cx = apply::validate::Context {
            view: &view,
            settings: &settings,
            ledger_seq: latest.sequence + 1,
            close_time,
            base_fee: parent.base_fee,
            base_reserve: parent.base_reserve,
            pool_flags: apply::pool_flags(&parent),
            impersonating: &impersonating.accounts,
        };
        let checked = match apply::validate::check(&frame, &cx) {
            Ok(Ok(c)) => c,
            Ok(Err(rejection)) => {
                return Ok(SendOutcome::Rejected {
                    hash,
                    result: rejection.result,
                    diagnostics: rejection.diagnostics,
                    latest,
                })
            }
            Err(e) => return Err(view.take_failure().unwrap_or(e)),
        };
        if let Some(why) = apply::realkeys::replayable(
            &frame,
            &impersonating.accounts,
            &self.copy,
            self.config.sequence_offset,
        )? {
            return Ok(SendOutcome::Refused(why));
        }
        if !self.config.allow_real_keys {
            if let Some(why) = apply::realkeys::check(&frame, &checked.signer_keys, &self.copy)? {
                return Ok(SendOutcome::Refused(why));
            }
        }

        let closed = apply::apply(
            &frame,
            &checked,
            &view,
            &settings,
            apply::Closing {
                parent: &parent,
                parent_hash,
                close_time,
                network_id: self.network_id,
                modules: &self.modules,
                impersonation: impersonation.as_ref(),
                placement: None,
            },
        )
        .map_err(|e| view.take_failure().unwrap_or(e))?;

        // Commit: state first, then the chain, then the latest ledger, so a
        // reader that sees the new ledger finds everything in it.
        {
            let mut overlay = self.overlay.write().unwrap();
            for (key, value) in closed.writes {
                overlay.insert(key, value);
            }
        }
        let state = LedgerState::of(&closed.ledger, &latest)?;
        self.chain
            .write()
            .unwrap()
            .push(closed.ledger, vec![closed.record]);
        *self.ledger.write().unwrap() = state;
        let unproven = view.take_unproven();
        for pair in &unproven {
            tracing::warn!(
                "transaction {} needed the offers of {}, and Twin cannot prove which there were \
                 at the fork: it may have traded at another price",
                hex::encode(hash),
                books::describe(pair)
            );
        }
        self.log(bundle::Event::Transaction {
            hash,
            prng_seed: closed.prng_seed,
            unproven,
            impersonated: bundle::signers(&frame)
                .iter()
                .filter(|a| impersonating.contains(a))
                .collect(),
        });
        Ok(SendOutcome::Pending { hash, latest })
    }

    /// Adds to the journal, once the state has changed. The caller holds the
    /// writer lock.
    fn log(&self, event: bundle::Event) {
        self.journal.write().unwrap().push_back(Arc::new(event));
        self.keep();
    }

    /// The fork ledger, upstream, and how many entries carry each mark.
    pub fn info(&self) -> Result<Value> {
        let local = self
            .overlay
            .read()
            .unwrap()
            .values()
            .filter(|v| v.is_some())
            .count();
        let MarkCounts {
            exact,
            recovered,
            unverified,
            absent,
            not_cached,
        } = self.copy.counts()?;
        let journal = self.journal.read().unwrap().clone();
        let unproven: BTreeSet<&Pair> = journal
            .iter()
            .filter_map(|event| match &**event {
                bundle::Event::Transaction { unproven, .. } => Some(unproven),
                _ => None,
            })
            .flatten()
            .collect();
        Ok(json!({
            "forkLedger": self.fork.sequence,
            "latestLedger": self.ledger().sequence,
            "upstream": (!self.config.offline).then(|| self.upstream.url()),
            "horizon": match &self.copy.books().source {
                Source::Horizon(h) => Some(h.url()),
                _ => None,
            },
            "cache": self.config.cache,
            "state": self.config.state,
            "offline": self.config.offline,
            "networkPassphrase": self.passphrase,
            "protocolVersion": self.fork.protocol_version,
            "hostProtocolVersion": host_protocol(),
            "strict": self.config.strict,
            "allowRealKeys": self.config.allow_real_keys,
            "sequenceOffset": self.config.sequence_offset.to_string(),
            "ledgersClosed": self.chain().ledgers().len(),
            "impersonating": self
                .impersonating()
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>(),
            "snapshots": self.snapshots.lock().unwrap().count(),
            "marks": {
                "exact": exact,
                "recovered": recovered,
                "unverified": unverified,
                "local": local,
            },
            "absentKeys": absent,
            "notInCache": not_cached,
            "unprovenBooks": unproven.into_iter().map(books::describe).collect::<Vec<_>>(),
            "upstreamCalls": self.upstream.calls(),
            "follower": self.copy.history().status(),
        }))
    }

    /// The entries Twin has read that the network changed after the fork.
    pub fn drift(&self) -> Result<Value> {
        self.copy.drift()
    }
}

/// Where a fork starts from.
struct Start {
    upstream: Arc<Upstream>,
    passphrase: String,
    /// The fork ledger.
    record: LedgerRecord,
    /// What is known of the fork already.
    entries: Vec<Kept>,
    books: Vec<(Pair, Book)>,
    /// It is a fork an earlier Twin made.
    resumed: bool,
    /// What was done on it.
    session: Option<SavedSession>,
}

impl Start {
    /// A new fork, at the network's latest ledger.
    fn new(config: &TwinConfig) -> Result<Self> {
        let (upstream, network) = connect(config)?;
        // The network settings are read first, in one call, and the ledger
        // that call read them at becomes the fork ledger. Every setting is
        // then exact by construction.
        let setting_keys: Vec<String> = network::setting_keys()
            .iter()
            .map(|key| key.to_xdr_base64(DEFAULT_XDR_RW_LIMITS))
            .collect::<Result<_, _>>()?;
        let settings = upstream
            .ledger_entries(&setting_keys)
            .context("reading the network settings")?;
        let fork_ledger = settings.latest_ledger;
        let entries = settings
            .entries
            .iter()
            .flatten()
            .map(|raw| {
                let (key, mut entry) = state::decode(raw)?;
                entry.mark = Mark::Exact;
                Ok(Kept {
                    key,
                    served: Served {
                        entry: Some(entry),
                        mark: Mark::Exact,
                    },
                    read_at: fork_ledger,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            record: fetch_ledger(&upstream, fork_ledger)?,
            upstream,
            passphrase: network.passphrase,
            entries,
            books: Vec::new(),
            resumed: false,
            session: None,
        })
    }

    /// The fork a cache holds.
    fn resume(config: &TwinConfig, loaded: cache::Loaded) -> Result<Self> {
        let upstream = if config.offline {
            Arc::new(Upstream::offline())
        } else {
            let (upstream, network) = connect(config)?;
            if network.passphrase != loaded.network_passphrase {
                bail!(
                    "the cache holds a fork of {:?}, but {} serves {:?}",
                    loaded.network_passphrase,
                    config.upstream_url,
                    network.passphrase
                );
            }
            upstream
        };
        Ok(Self {
            upstream,
            passphrase: loaded.network_passphrase,
            record: loaded.fork,
            entries: loaded.entries,
            books: loaded.books,
            resumed: true,
            session: loaded.session,
        })
    }
}

/// The upstream to copy from, if this Twin's host can run its protocol.
fn connect(config: &TwinConfig) -> Result<(Arc<Upstream>, NetworkInfo)> {
    let upstream = Arc::new(Upstream::new(&config.upstream_url)?);
    let network = upstream.network().context("reading the upstream network")?;
    let host = host_protocol();
    if network.protocol_version > host {
        bail!(
            "upstream runs protocol {}, but this Twin's host supports protocol {host}; \
             Twin will not run old rules on a newer network, so update Twin",
            network.protocol_version
        );
    }
    Ok((upstream, network))
}

/// What became of a transaction sent to Twin.
pub enum SendOutcome {
    /// Applied in a new ledger. `latest` is the ledger before it, which
    /// Stellar RPC reports as the latest when it accepts a transaction.
    Pending { hash: [u8; 32], latest: LedgerState },
    /// stellar-core would reject it; nothing was applied or charged.
    Rejected {
        hash: [u8; 32],
        result: xdr::TransactionResult,
        diagnostics: Vec<xdr::DiagnosticEvent>,
        latest: LedgerState,
    },
    /// Twin will not apply it, for a reason of Twin's own.
    Refused(String),
}

/// Upstream may not serve a ledger the moment it closes, so ask a few times.
fn fetch_ledger(upstream: &Upstream, sequence: u32) -> Result<upstream::LedgerRecord> {
    let mut last = None;
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        match upstream.ledger(sequence) {
            Ok(r) => return Ok(r),
            Err(e) => last = Some(e),
        }
    }
    Err(last
        .unwrap()
        .context(format!("reading fork ledger {sequence}")))
}

/// A random ed25519 key.
fn random_key() -> Result<ed25519_dalek::SigningKey> {
    let mut seed = [0u8; 32];
    platform::fill_random(&mut seed)?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(close_time: u64, clock_offset: i64) -> LedgerState {
        LedgerState {
            sequence: 1,
            hash: String::new(),
            close_time,
            clock_offset,
            protocol_version: host_protocol(),
            base_reserve: 1,
            header_xdr: String::new(),
            metadata_xdr: Default::default(),
        }
    }

    fn close(close_time: u64, previous: &LedgerState) -> LedgerState {
        let header = LedgerHeader {
            ledger_version: host_protocol(),
            ..Default::default()
        };
        let ledger = chain::ClosedLedger {
            sequence: 2,
            hash: [0; 32],
            close_time,
            header,
            close_meta: Default::default(),
            txs: Vec::new(),
        };
        LedgerState::of(&ledger, previous).unwrap()
    }

    #[test]
    fn the_clock_of_a_resumed_fork_goes_on_from_the_fork() {
        let week = 7 * 24 * 3600;
        let then = real_time().unwrap() - week;
        let fork = at(then as u64, -week);
        let now = fork.now().unwrap();
        assert!((then..then + 5).contains(&(now as i64)), "{now}");
        // A ledger that closed a second ago does not set the clock back.
        assert_eq!(close(then as u64 - 1, &fork).clock_offset, -week);
        // twin_warp moves it ahead.
        let warped = close(then as u64 + 1000, &fork);
        assert!((-week + 990..=-week + 1000).contains(&warped.clock_offset));
    }

    #[test]
    fn the_clock_of_a_new_fork_is_the_real_one() {
        let real = real_time().unwrap();
        let fork = at(real as u64 - 5, 0);
        assert_eq!(close(real as u64 - 1, &fork).clock_offset, 0);
        assert!(fork.now().unwrap() as i64 >= real);
    }
}
