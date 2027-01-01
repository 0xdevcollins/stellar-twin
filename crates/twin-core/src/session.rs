//! Everything done on a Twin since the fork: what twin_snapshot remembers and
//! twin_revert restores, and what `twin fork --state <file>` keeps on disk
//! (crate::cache) so a Twin continues where it stopped.
//!
//! Not kept on disk: snapshots, and the keys Twin makes for each run (its
//! friendbot's and the one it impersonates with). The transactions are kept
//! as they were sent, with their signatures, so unlike a bundle such a file
//! is not for publishing.

use crate::bundle::{Event, Journal, Recorded};
use crate::chain::{Chain, ClosedLedger, TxRecord};
use crate::impersonate::Actors;
use crate::state::{Mark, Overlay};
use crate::trace::FrameCost;
use crate::{LedgerState, XDR_LIMITS};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use soroban_env_host::xdr::{Asset, LedgerCloseMeta, ReadXdr, WriteXdr};
use std::sync::Arc;

/// Persistent collections throughout, so a copy costs almost nothing.
#[derive(Clone)]
pub(crate) struct Session {
    pub overlay: Overlay,
    pub ledger: LedgerState,
    pub chain: Chain,
    pub journal: Journal,
}

/// A session as JSON.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedSession {
    ledgers: Vec<SavedLedger>,
    transactions: Vec<SavedTransaction>,
    /// Every entry that differs from the network's, or that Twin deleted.
    entries: Vec<Recorded>,
    journal: Vec<SavedEvent>,
    /// The accounts and contracts that act without their keys.
    impersonating: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedLedger {
    /// LedgerCloseMeta, base64. It holds the header and its hash.
    close_meta: String,
    /// The hashes of its transactions.
    transactions: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedTransaction {
    hash: String,
    ledger: u32,
    close_time: u64,
    application_order: u32,
    fee_bump: bool,
    successful: bool,
    envelope: String,
    result: String,
    meta: String,
    diagnostic_events: Vec<String>,
    contract_events: Vec<Vec<String>>,
    transaction_events: Vec<String>,
    /// Depth, CPU instructions and bytes of memory of each call.
    frames: Vec<(u32, u64, u64)>,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum SavedEvent {
    Transaction {
        hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prng_seed: Option<String>,
        impersonated: Vec<String>,
        /// The assets sold and bought on each order book it needed that Twin
        /// could not prove, base64.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unproven: Vec<(String, String)>,
    },
    Write {
        entries: Vec<Recorded>,
    },
    Close {
        ledger: u32,
        time: u64,
    },
}

impl SavedSession {
    pub(crate) fn of(session: &Session, impersonating: &Actors) -> Result<Self> {
        let mut ledgers = Vec::new();
        let mut transactions = Vec::new();
        for ledger in session.chain.ledgers() {
            for hash in &ledger.txs {
                let tx = session.chain.tx(hash);
                transactions.push(SavedTransaction::of(tx.ok_or_else(missing)?));
            }
            ledgers.push(SavedLedger {
                close_meta: ledger.close_meta.to_string(),
                transactions: ledger.txs.iter().map(hex::encode).collect(),
            });
        }
        let recorded = |entries: &mut dyn Iterator<Item = (_, &Option<_>)>| {
            entries
                .map(|(key, entry)| Recorded::of(key, entry.as_ref()))
                .collect::<Result<Vec<_>>>()
        };
        let journal = session.journal.iter().map(|event| {
            Ok(match &**event {
                Event::Transaction {
                    hash,
                    prng_seed,
                    impersonated,
                    unproven,
                } => SavedEvent::Transaction {
                    hash: hex::encode(hash),
                    prng_seed: prng_seed.map(hex::encode),
                    impersonated: impersonated.iter().map(|a| a.to_string()).collect(),
                    unproven: unproven
                        .iter()
                        .map(|(selling, buying)| Ok((asset_xdr(selling)?, asset_xdr(buying)?)))
                        .collect::<Result<_>>()?,
                },
                Event::Write(entries) => SavedEvent::Write {
                    entries: recorded(&mut entries.iter().map(|(k, e)| (k, e)))?,
                },
                Event::Close { ledger, time } => SavedEvent::Close {
                    ledger: *ledger,
                    time: *time,
                },
            })
        });
        Ok(Self {
            ledgers,
            transactions,
            entries: recorded(&mut session.overlay.iter())?,
            journal: journal.collect::<Result<_>>()?,
            impersonating: impersonating.iter().map(|a| a.to_string()).collect(),
        })
    }

    /// The session again, on top of `fork`. Its clock goes on from the last
    /// ledger, as if Twin had not been stopped.
    pub(crate) fn restore(self, fork: &LedgerState) -> Result<(Session, Actors)> {
        let mut records = std::collections::HashMap::new();
        for tx in self.transactions {
            let record = tx.decode()?;
            records.insert(record.hash, record);
        }
        let mut chain = Chain::default();
        let mut latest = fork.clone();
        for saved in self.ledgers {
            let ledger = saved.decode()?;
            if ledger.sequence <= latest.sequence {
                bail!("ledger {} is out of order", ledger.sequence);
            }
            latest = latest.followed_by(&ledger)?;
            let txs = ledger.txs.iter().map(|hash| records.remove(hash));
            let txs = txs.collect::<Option<_>>().ok_or_else(missing)?;
            chain.push(ledger, txs);
        }
        latest.clock_offset = latest.close_time as i64 - crate::platform::real_time()?;

        let journal = self.journal.into_iter().map(|event| {
            Ok(Arc::new(match event {
                SavedEvent::Transaction {
                    hash,
                    prng_seed,
                    impersonated,
                    unproven,
                } => {
                    let hash = bytes32(&hash)?;
                    chain.tx(&hash).ok_or_else(missing)?;
                    Event::Transaction {
                        hash,
                        prng_seed: prng_seed.as_deref().map(bytes32).transpose()?,
                        impersonated: actors(&impersonated)?,
                        unproven: unproven
                            .iter()
                            .map(|(selling, buying)| Ok((asset(selling)?, asset(buying)?)))
                            .collect::<Result<_>>()?,
                    }
                }
                SavedEvent::Write { entries } => Event::Write(decoded(&entries)?),
                SavedEvent::Close { ledger, time } => Event::Close { ledger, time },
            }))
        });
        let journal = journal.collect::<Result<_>>()?;
        let session = Session {
            overlay: decoded(&self.entries)?,
            ledger: latest,
            chain,
            journal,
        };
        Ok((session, actors(&self.impersonating)?))
    }
}

impl SavedLedger {
    fn decode(self) -> Result<ClosedLedger> {
        let LedgerCloseMeta::V2(meta) =
            LedgerCloseMeta::from_xdr_base64(&self.close_meta, XDR_LIMITS)
                .context("decoding a ledger")?
        else {
            bail!("a ledger Twin did not close");
        };
        let header = meta.ledger_header.header;
        Ok(ClosedLedger {
            sequence: header.ledger_seq,
            hash: meta.ledger_header.hash.0,
            close_time: header.scp_value.close_time.0,
            header,
            close_meta: Arc::new(self.close_meta),
            txs: self
                .transactions
                .iter()
                .map(|h| bytes32(h))
                .collect::<Result<_>>()?,
        })
    }
}

impl SavedTransaction {
    fn of(tx: &TxRecord) -> Self {
        let each = |list: &[Vec<u8>]| list.iter().map(|x| STANDARD.encode(x)).collect();
        Self {
            hash: hex::encode(tx.hash),
            ledger: tx.ledger,
            close_time: tx.close_time,
            application_order: tx.application_order,
            fee_bump: tx.fee_bump,
            successful: tx.successful,
            envelope: STANDARD.encode(&tx.envelope),
            result: STANDARD.encode(&tx.result),
            meta: STANDARD.encode(&tx.meta),
            diagnostic_events: each(&tx.diagnostic_events),
            contract_events: tx.contract_events.iter().map(|op| each(op)).collect(),
            transaction_events: each(&tx.transaction_events),
            frames: tx
                .frames
                .iter()
                .map(|f| (f.depth, f.cpu_insns, f.mem_bytes))
                .collect(),
        }
    }

    fn decode(self) -> Result<TxRecord> {
        let one = |x: &String| Ok(STANDARD.decode(x)?);
        let each = |list: &Vec<String>| list.iter().map(one).collect::<Result<Vec<_>>>();
        Ok(TxRecord {
            hash: bytes32(&self.hash)?,
            ledger: self.ledger,
            close_time: self.close_time,
            application_order: self.application_order,
            fee_bump: self.fee_bump,
            successful: self.successful,
            envelope: one(&self.envelope)?,
            result: one(&self.result)?,
            meta: one(&self.meta)?,
            diagnostic_events: each(&self.diagnostic_events)?,
            contract_events: self
                .contract_events
                .iter()
                .map(each)
                .collect::<Result<_>>()?,
            transaction_events: each(&self.transaction_events)?,
            frames: self
                .frames
                .into_iter()
                .map(|(depth, cpu_insns, mem_bytes)| FrameCost {
                    depth,
                    cpu_insns,
                    mem_bytes,
                })
                .collect(),
        })
    }
}

/// Entries Twin wrote itself, which is what a session's all are.
fn decoded<T>(entries: &[Recorded]) -> Result<T>
where
    T: FromIterator<(
        soroban_env_host::xdr::LedgerKey,
        Option<crate::state::StoredEntry>,
    )>,
{
    entries.iter().map(|e| e.decode(Mark::Local)).collect()
}

fn actors(addresses: &[String]) -> Result<Actors> {
    addresses.iter().map(|a| a.parse()).collect()
}

fn asset_xdr(asset: &Asset) -> Result<String> {
    Ok(asset.to_xdr_base64(XDR_LIMITS)?)
}

fn asset(xdr: &str) -> Result<Asset> {
    Asset::from_xdr_base64(xdr, XDR_LIMITS).context("decoding an asset")
}

fn bytes32(text: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(text)?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("{text:?} is not 32 bytes"))
}

fn missing() -> anyhow::Error {
    anyhow!("a transaction is missing")
}
