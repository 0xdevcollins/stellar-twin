//! Twin: a writable copy of a Stellar network, forked at a ledger.
//!
//! This crate holds the state, the upstream fetcher and the execution paths.
//! The JSON-RPC server lives in `stellar-twin-rpc`.

pub mod apply;
pub mod chain;
pub mod cheats;
pub mod events;
pub mod follow;
pub mod impersonate;
pub mod network;
pub mod simulate;
pub mod state;
pub mod trace;
pub mod upstream;

use anyhow::{anyhow, bail, Context, Result};
use chain::Chain;
use follow::ForkHistory;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    AccountId, LedgerEntry, LedgerEntryData, LedgerEntryExt, LedgerHeader,
    LedgerHeaderHistoryEntry, LedgerKey, LedgerKeyAccount, ReadXdr, TransactionEnvelope, WriteXdr,
};
use soroban_env_host::DEFAULT_XDR_RW_LIMITS;
use state::{MainnetCopy, Mark, MarkCounts, Overlay, StoredEntry, View};
use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use upstream::Upstream;

/// The XDR types Twin uses, re-exported so other crates use the same version.
pub use soroban_env_host::xdr;
pub use soroban_env_host::DEFAULT_XDR_RW_LIMITS as XDR_LIMITS;
pub use state::describe_key;

/// The protocol this build's host runs.
pub fn host_protocol() -> u32 {
    soroban_env_host::meta::INTERFACE_VERSION.protocol
}

/// What friendbot gives a new account: 10,000 XLM, as on testnet.
pub const FRIENDBOT_STARTING_BALANCE: i64 = 10_000 * 10_000_000;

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
}

/// Twin's newest ledger. Until Twin closes ledgers of its own, this is the
/// fork ledger as mainnet closed it.
#[derive(Debug, Clone)]
pub struct LedgerState {
    pub sequence: u32,
    pub hash: String,
    pub close_time: u64,
    /// Seconds Twin's clock is ahead of the real one, after twin_warp or
    /// twin_mine moved it.
    pub ahead: u64,
    pub protocol_version: u32,
    pub base_reserve: u32,
    /// LedgerHeader, base64.
    pub header_xdr: String,
    /// LedgerCloseMeta, base64.
    pub metadata_xdr: Arc<String>,
}

impl LedgerState {
    /// The state after Twin closed `ledger`.
    pub fn of(ledger: &chain::ClosedLedger) -> Result<Self> {
        Ok(Self {
            sequence: ledger.sequence,
            hash: hex::encode(ledger.hash),
            close_time: ledger.close_time,
            ahead: ledger.close_time.saturating_sub(real_time()?),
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
        Ok((real_time()? + self.ahead).max(self.close_time))
    }
}

pub struct Twin {
    config: TwinConfig,
    upstream: Arc<Upstream>,
    passphrase: String,
    network_id: [u8; 32],
    fork: LedgerState,
    copy: Arc<MainnetCopy>,
    overlay: RwLock<Overlay>,
    ledger: RwLock<LedgerState>,
    /// Ledgers and transactions Twin closed after the fork.
    chain: RwLock<Chain>,
    /// Contracts compiled so far, as stellar-core keeps them.
    modules: apply::modules::Modules,
    /// Held by whatever changes state (applying a transaction, friendbot,
    /// cheat methods), so changes happen one at a time and in order.
    writer: Mutex<()>,
    /// Saved states for twin_revert.
    snapshots: Mutex<cheats::Snapshots>,
    /// Accounts transactions may act as without their keys.
    impersonating: RwLock<BTreeSet<AccountId>>,
    /// The key Twin signs with for impersonated accounts: random per run.
    impersonation_key: ed25519_dalek::SigningKey,
    /// The dev accounts this Twin was started with.
    dev_accounts: RwLock<Vec<AccountId>>,
}

impl Twin {
    /// Forks the network behind `config.upstream_url` at its latest ledger.
    pub fn fork(config: TwinConfig) -> Result<Self> {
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

        let record = fetch_ledger(&upstream, fork_ledger)?;
        let header =
            LedgerHeaderHistoryEntry::from_xdr_base64(&record.header_xdr, DEFAULT_XDR_RW_LIMITS)
                .context("decoding the fork ledger's header")?;
        let fork = LedgerState {
            sequence: fork_ledger,
            hash: record.hash,
            close_time: header.header.scp_value.close_time.0,
            ahead: 0,
            protocol_version: header.header.ledger_version,
            base_reserve: header.header.base_reserve,
            header_xdr: header.header.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
            metadata_xdr: Arc::new(record.metadata_xdr),
        };
        if fork.protocol_version > host {
            bail!(
                "the fork ledger runs protocol {}, but this Twin's host supports protocol {host}",
                fork.protocol_version
            );
        }

        let history = Arc::new(ForkHistory::new(fork_ledger, config.follow));
        if config.follow {
            follow::start(&history, &config.upstream_url)?;
        }
        let copy = Arc::new(MainnetCopy::new(upstream.clone(), history, config.strict));
        copy.insert_raw(settings.entries.as_deref().unwrap_or_default(), fork_ledger)?;
        let network_id = Sha256::digest(network.passphrase.as_bytes()).into();
        Ok(Self {
            config,
            upstream,
            passphrase: network.passphrase,
            network_id,
            ledger: RwLock::new(fork.clone()),
            fork,
            copy,
            overlay: RwLock::new(Overlay::new()),
            chain: RwLock::new(Chain::default()),
            modules: apply::modules::Modules::new()?,
            writer: Mutex::new(()),
            snapshots: Mutex::new(Default::default()),
            impersonating: RwLock::new(BTreeSet::new()),
            impersonation_key: random_key()?,
            dev_accounts: RwLock::new(Vec::new()),
        })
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

    /// Creates an account holding [`FRIENDBOT_STARTING_BALANCE`], as testnet's
    /// friendbot does. Twin writes the account entry directly; no transaction
    /// is applied.
    pub fn friendbot(&self, address: &str) -> Result<FriendbotOutcome> {
        let account_id = AccountId::from_str(address)
            .map_err(|_| anyhow!("{address:?} is not a Stellar account address (G...)"))?;
        let key = LedgerKey::Account(LedgerKeyAccount {
            account_id: account_id.clone(),
        });
        // Hold the writer lock across the check and the write, so two calls
        // for one address cannot both create it, and a transaction being
        // applied cannot overwrite the new account.
        let _writer = self.writer.lock().unwrap();
        let mut overlay = self.overlay.write().unwrap();
        let existing = View::new(overlay.clone(), self.copy.clone(), false).get(&key)?;
        if existing.is_some() {
            return Ok(FriendbotOutcome::AlreadyFunded);
        }
        let ledger = self.ledger();
        let entry = LedgerEntry {
            last_modified_ledger_seq: ledger.sequence,
            data: LedgerEntryData::Account(cheats::new_account(
                account_id,
                FRIENDBOT_STARTING_BALANCE,
                ledger.sequence,
            )),
            ext: LedgerEntryExt::V0,
        };
        overlay.insert(
            key,
            Some(StoredEntry {
                entry: Arc::new(entry),
                live_until: None,
                mark: Mark::Local,
            }),
        );
        Ok(FriendbotOutcome::Funded)
    }

    /// Checks a transaction and, if it passes, applies it in a new ledger,
    /// as stellar-core would. Twin never forwards a transaction anywhere.
    pub fn send_transaction(&self, envelope: TransactionEnvelope) -> Result<SendOutcome> {
        let frame = apply::frame::Frame::new(envelope, self.network_id)?;
        let hash = frame.hash;
        if let Some(why) = apply::classic::unsupported(&frame) {
            return Ok(SendOutcome::Refused(why));
        }

        let _writer = self.writer.lock().unwrap();
        let latest = self.ledger();
        let parent = LedgerHeader::from_xdr_base64(&latest.header_xdr, DEFAULT_XDR_RW_LIMITS)?;
        let parent_hash: [u8; 32] = hex::decode(&latest.hash)?
            .try_into()
            .map_err(|_| anyhow!("internal error: bad ledger hash"))?;
        let close_time = latest.now()?;
        let view = self.view();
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
            impersonating: &impersonating,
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
        let state = LedgerState::of(&closed.ledger)?;
        self.chain
            .write()
            .unwrap()
            .push(closed.ledger, vec![closed.record]);
        *self.ledger.write().unwrap() = state;
        Ok(SendOutcome::Pending { hash, latest })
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
        } = self.copy.counts()?;
        Ok(json!({
            "forkLedger": self.fork.sequence,
            "latestLedger": self.ledger().sequence,
            "upstream": self.upstream.url(),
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
            "upstreamCalls": self.upstream.calls(),
            "follower": self.copy.history().status(),
        }))
    }

    /// The entries Twin has read that the network changed after the fork.
    pub fn drift(&self) -> Result<Value> {
        self.copy.drift()
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendbotOutcome {
    Funded,
    AlreadyFunded,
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

/// The computer's clock, in Unix seconds.
fn real_time() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

/// A random ed25519 key from the operating system's generator.
fn random_key() -> Result<ed25519_dalek::SigningKey> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|e| anyhow!("no random bytes: {e}"))?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
}
