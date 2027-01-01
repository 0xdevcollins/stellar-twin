//! The state while a ledger is being applied: a frozen view plus what the
//! ledger has written so far, and the meta changes those writes make.
//!
//! Twin keeps an entry's TTL inside the entry (`StoredEntry::live_until`),
//! where stellar-core keeps a separate TTL entry. Meta shows TTL entries as
//! stellar-core does, so they are built here when needed. Twin does not
//! know when mainnet last changed a TTL, so a TTL Twin has not written
//! carries its entry's `lastModifiedLedgerSeq`.

use super::classic::{holding_key, offer_key};
use crate::books::{better, first_offer, pool_key, Pair};
use crate::chain::sha256;
use crate::horizon::Listed;
use crate::state::{Mark, StoredEntry, View};
use crate::XDR_LIMITS;
use anyhow::{bail, Result};
use soroban_env_host::xdr::{
    AccountEntry, AccountId, Asset, Hash, LedgerEntry, LedgerEntryChange, LedgerEntryData,
    LedgerEntryExt, LedgerKey, LedgerKeyTrustLine, LedgerKeyTtl, LiquidityPoolEntryBody,
    OfferEntry, PoolId, TrustLineAsset, TtlEntry, WriteXdr,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// How many of a book's offers to fetch at once, with what their sellers
/// trade from. Most takers need a few.
const OFFERS_AT_ONCE: usize = 25;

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

    /// An account's sequence number without what Twin added to it.
    pub fn network_sequence(&self, account: &AccountEntry) -> Result<i64> {
        self.view.network_sequence(account)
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

    /// Whether Twin has written `key`, in this ledger or before.
    fn is_written(&self, key: &LedgerKey) -> bool {
        self.written.contains_key(key) || self.view.overlay().contains_key(key)
    }

    /// What Twin has written for keys from `first` on that `wanted` accepts
    /// without a break.
    fn local<'s>(
        &'s self,
        first: LedgerKey,
        wanted: impl Fn(&LedgerKey) -> bool + Copy + 's,
    ) -> impl Iterator<Item = &'s LedgerEntry> + 's {
        let now = self
            .written
            .range(first.clone()..)
            .take_while(move |(k, _)| wanted(k));
        let before = self
            .view
            .overlay()
            .range(first..)
            .take_while(move |(k, _)| wanted(k))
            .filter(|(k, _)| !self.written.contains_key(*k));
        let entries = now.map(|(_, e)| e).chain(before.map(|(_, e)| e));
        entries.flatten().map(|e| &*e.entry)
    }

    /// The offers Twin has written.
    fn local_offers(&self) -> impl Iterator<Item = &OfferEntry> {
        let is_offer = |k: &LedgerKey| matches!(k, LedgerKey::Offer(_));
        self.local(first_offer(), is_offer)
            .filter_map(|e| match &e.data {
                LedgerEntryData::Offer(o) => Some(o),
                _ => None,
            })
    }

    /// The best offer that sells `selling` for `buying` (loadBestOffer).
    pub fn best_offer(&self, selling: &Asset, buying: &Asset) -> Result<Option<LedgerEntry>> {
        let pair: Pair = (selling.clone(), buying.clone());
        let book = self.view.book(&pair)?;
        let sells = |o: &OfferEntry| o.selling == *selling && o.buying == *buying;
        let mut best = self
            .local_offers()
            .filter(|o| sells(o))
            .min_by(|a, b| better((&a.price, a.offer_id), (&b.price, b.offer_id)))
            .cloned();
        let mut listed = book
            .offers
            .iter()
            .filter(|o| !self.is_written(&o.key()))
            .peekable();
        'book: while let Some(first) = listed.peek() {
            let read_already = self.view.copy().holds(&first.key());
            let next: Vec<_> = listed.by_ref().take(OFFERS_AT_ONCE).collect();
            if !read_already {
                let used = |o: &&Listed| {
                    let holding = |asset| holding_key(&o.seller, asset);
                    let account = holding(&Asset::Native);
                    [o.key(), account, holding(selling), holding(buying)]
                };
                self.view.warm(next.iter().flat_map(used).collect())?;
            }
            for listed in next {
                // An offer on a list nobody could prove may be gone.
                let Some(stored) = self.get(&listed.key())? else {
                    continue;
                };
                let LedgerEntryData::Offer(o) = &stored.entry.data else {
                    bail!("internal error: not an offer entry");
                };
                if !sells(o) {
                    continue;
                }
                let first = best
                    .as_ref()
                    .is_none_or(|b| better((&o.price, o.offer_id), (&b.price, b.offer_id)).is_lt());
                if first {
                    best = Some(o.clone());
                }
                break 'book;
            }
        }
        match best {
            Some(o) => Ok(self.get(&key_of(&o))?.map(|e| (*e.entry).clone())),
            None => Ok(None),
        }
    }

    /// Every offer of `account`'s that buys or sells `asset`. One may be
    /// missing if the network does not say which offers there were.
    pub fn offers_of(&self, account: &AccountId, asset: &Asset) -> Result<Vec<LedgerEntry>> {
        let mut keys: BTreeSet<LedgerKey> = self
            .local_offers()
            .filter(|o| o.seller_id == *account)
            .map(key_of)
            .collect();
        keys.extend(self.view.copy().offers_by(account)?);
        let keys: Vec<LedgerKey> = keys.into_iter().collect();
        let mut offers = Vec::new();
        for stored in self.get_many(&keys)?.into_iter().flatten() {
            if let LedgerEntryData::Offer(o) = &stored.entry.data {
                if o.buying == *asset || o.selling == *asset {
                    offers.push((*stored.entry).clone());
                }
            }
        }
        Ok(offers)
    }

    /// The liquidity pools with `asset` that `account` may have shares of.
    pub fn pools_with(&self, account: &AccountId, asset: &Asset) -> Result<Vec<PoolId>> {
        let share = |id: &PoolId| {
            LedgerKey::Trustline(LedgerKeyTrustLine {
                account_id: account.clone(),
                asset: TrustLineAsset::PoolShare(id.clone()),
            })
        };
        let first = share(&PoolId(Hash([0; 32])));
        let own = |k: &LedgerKey| {
            matches!(k, LedgerKey::Trustline(LedgerKeyTrustLine {
                account_id, asset: TrustLineAsset::PoolShare(_),
            }) if account_id == account)
        };
        let mut ids: BTreeSet<PoolId> = self
            .local(first, &own)
            .filter_map(|e| match &e.data {
                LedgerEntryData::Trustline(t) => match &t.asset {
                    TrustLineAsset::PoolShare(id) => Some(id.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        ids.extend(self.view.copy().pools_of(account)?);
        let mut pools = Vec::new();
        for id in ids {
            if self.get(&share(&id))?.is_none() {
                continue;
            }
            let pool = self.get(&pool_key(&id))?;
            if let Some(LedgerEntryData::LiquidityPool(p)) = pool.as_ref().map(|p| &p.entry.data) {
                let LiquidityPoolEntryBody::LiquidityPoolConstantProduct(cp) = &p.body;
                if cp.params.asset_a == *asset || cp.params.asset_b == *asset {
                    pools.push(id);
                }
            }
        }
        Ok(pools)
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

fn key_of(o: &OfferEntry) -> LedgerKey {
    offer_key(&o.seller_id, o.offer_id)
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
