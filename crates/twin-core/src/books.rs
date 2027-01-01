//! Order books as they were at the fork.
//!
//! A book is a list of offers, best first. Which offers there are comes from
//! Horizon (crate::horizon), which only knows the present; the offers the
//! network changed after the fork come from the follower (crate::follow),
//! which knows what each was before. What an offer holds is not kept here: it
//! is read like any other entry when something trades with it.

use crate::cheats::asset_name;
use crate::horizon::{Horizon, Listed};
use crate::state::{MainnetCopy, View};
use anyhow::{bail, Context, Result};
use soroban_env_host::xdr::{
    AccountId, Asset, LedgerEntryData, LedgerKey, LedgerKeyLiquidityPool, LedgerKeyOffer, PoolId,
    Price, PublicKey, TrustLineAsset, Uint256,
};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// How long to wait for Horizon to reach the fork ledger. It is usually a
/// second or two behind Stellar RPC.
const ATTEMPTS: u32 = 15;
const PAUSE: Duration = Duration::from_secs(1);

/// Every offer that sells one asset for another, best first.
#[derive(Debug, Clone, PartialEq)]
pub struct Book {
    pub offers: Vec<Listed>,
    /// These are all the offers there were at the fork, and no others.
    pub proven: bool,
    /// The last ledger Horizon listed them at. None if nobody asked it.
    pub listed_at: Option<u32>,
}

/// Which of two offers a taker gets first: the cheaper, then the older.
/// Like stellar-core, this compares prices as floating-point numbers.
pub fn better(a: (&Price, i64), b: (&Price, i64)) -> Ordering {
    let value = |p: &Price| f64::from(p.n) / f64::from(p.d);
    value(a.0).total_cmp(&value(b.0)).then(a.1.cmp(&b.1))
}

/// The asset sold, and the one it is sold for.
pub type Pair = (Asset, Asset);

/// Where the lists of offers come from.
pub enum Source {
    /// Nowhere: nothing can trade.
    Nowhere,
    /// A file, which holds those an earlier Twin read. Any other is served
    /// as empty, like an entry the file does not hold.
    File,
    Horizon(Box<Horizon>),
    /// The entries of a copy that holds everything its transactions read.
    Recorded,
    /// A record that does not say which offers there were.
    Unrecorded,
}

/// The order books read so far.
pub struct Books {
    pub source: Source,
    read: RwLock<HashMap<Pair, Arc<Book>>>,
}

impl Books {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            read: RwLock::new(HashMap::new()),
        }
    }

    pub fn restore(&self, kept: impl IntoIterator<Item = (Pair, Book)>) {
        let kept = kept.into_iter().map(|(pair, book)| (pair, Arc::new(book)));
        self.read.write().unwrap().extend(kept);
    }

    /// Every book read so far, in the order of their assets. One that an
    /// offline Twin served as empty was not read.
    pub fn kept(&self) -> Vec<(Pair, Arc<Book>)> {
        let read = self.read.read().unwrap();
        let mut all: Vec<_> = read
            .iter()
            .filter(|(_, book)| book.proven || book.listed_at.is_some())
            .map(|(pair, book)| (pair.clone(), book.clone()))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    pub fn known(&self, pair: &Pair) -> Option<Arc<Book>> {
        self.read.read().unwrap().get(pair).cloned()
    }

    /// Keeps the first book read for a pair, like the first value of an
    /// entry, unless it was not proven.
    fn keep(&self, pair: &Pair, book: Book) -> Arc<Book> {
        let mut read = self.read.write().unwrap();
        match read.get(pair) {
            Some(kept) if kept.proven => kept.clone(),
            _ => {
                let book = Arc::new(book);
                read.insert(pair.clone(), book.clone());
                book
            }
        }
    }
}

impl MainnetCopy {
    /// The offers that sold `pair.0` for `pair.1` at the fork.
    pub fn book(&self, pair: &Pair) -> Result<Arc<Book>> {
        if let Some(book) = self.books().known(pair) {
            return self.settle_book(pair, book);
        }
        let book = match &self.books().source {
            Source::Nowhere => bail!("{}", no_source()),
            Source::Unrecorded => bail!("its order book is not in the network's records"),
            Source::Recorded => Book {
                offers: self.recorded_offers(|sells, buys, _| (sells, buys) == (&pair.0, &pair.1)),
                proven: true,
                listed_at: None,
            },
            Source::File => {
                tracing::warn!("an order book is not in the cache, so it is served as empty");
                self.count_not_cached();
                Book {
                    offers: Vec::new(),
                    proven: false,
                    listed_at: None,
                }
            }
            Source::Horizon(horizon) => self
                .read_book(horizon, pair)
                .with_context(|| format!("reading the order book from {}", horizon.url()))?,
        };
        let book = self.books().keep(pair, book);
        self.changed();
        Ok(book)
    }

    /// `book`, or what it was at the fork if it was read before the follower
    /// had caught up and that can be told now.
    fn settle_book(&self, pair: &Pair, book: Arc<Book>) -> Result<Arc<Book>> {
        match book.listed_at {
            Some(at) if !book.proven && self.history().through() >= at => {
                let book = self.at_fork(pair, book.offers.clone(), at)?;
                let book = self.books().keep(pair, book);
                self.changed();
                Ok(book)
            }
            _ => Ok(book),
        }
    }

    fn read_book(&self, horizon: &Horizon, pair: &Pair) -> Result<Book> {
        let fork = self.fork_ledger();
        let mut attempt = 0;
        let listing = loop {
            let listing = horizon.offers(&pair.0, &pair.1)?;
            if listing.read_at.0 >= fork {
                break listing;
            }
            attempt += 1;
            if attempt == ATTEMPTS {
                bail!(
                    "it is at ledger {}, and the fork is at ledger {fork}",
                    listing.read_at.0
                );
            }
            std::thread::sleep(PAUSE);
        };
        self.history().wait_for(listing.read_at.1);
        self.at_fork(pair, listing.offers, listing.read_at.1)
    }

    /// The book at the fork, from a list of its offers that was read until
    /// ledger `listed_at`.
    fn at_fork(&self, pair: &Pair, listed: Vec<Listed>, listed_at: u32) -> Result<Book> {
        // An offer nobody changed between the fork and the last page is on
        // the list as it was. Of the others, the follower knows what they
        // were, once it has read as far.
        let history = self.history();
        let proven = history.through() >= listed_at;
        let mut offers = history.offers(pair)?;
        let mut seen: BTreeSet<i64> = offers.iter().map(|o| o.id).collect();
        for offer in listed {
            let unchanged = offer.last_modified <= self.fork_ledger();
            if (unchanged || !proven) && seen.insert(offer.id) {
                offers.push(offer);
            }
        }
        offers.sort_by(|a, b| better((&a.price, a.id), (&b.price, b.id)));
        Ok(Book {
            offers,
            proven,
            listed_at: Some(listed_at),
        })
    }

    /// The offers among the entries of a recorded copy.
    fn recorded_offers(&self, wanted: impl Fn(&Asset, &Asset, &AccountId) -> bool) -> Vec<Listed> {
        let mut offers = Vec::new();
        self.each_held(|entry| {
            if let LedgerEntryData::Offer(o) = &entry.data {
                if wanted(&o.selling, &o.buying, &o.seller_id) {
                    offers.push(Listed {
                        id: o.offer_id,
                        seller: o.seller_id.clone(),
                        price: o.price.clone(),
                        last_modified: entry.last_modified_ledger_seq,
                    });
                }
            }
        });
        offers.sort_by(|a, b| better((&a.price, a.id), (&b.price, b.id)));
        offers
    }

    /// The offers `account` may have had at the fork: all it has now, or all
    /// that are recorded. The caller checks that none is missing.
    pub fn offers_by(&self, account: &AccountId) -> Result<Vec<LedgerKey>> {
        Ok(match &self.books().source {
            Source::Horizon(horizon) => horizon.offers_by(account)?,
            _ => self.recorded_offers(|_, _, seller| seller == account),
        }
        .iter()
        .map(Listed::key)
        .collect())
    }

    /// The same for the liquidity pools it had shares of.
    pub fn pools_of(&self, account: &AccountId) -> Result<Vec<PoolId>> {
        if let Source::Horizon(horizon) = &self.books().source {
            return horizon.pools_of(account);
        }
        let mut pools = Vec::new();
        self.each_held(|entry| {
            if let LedgerEntryData::Trustline(t) = &entry.data {
                if let (TrustLineAsset::PoolShare(id), true) = (&t.asset, t.account_id == *account)
                {
                    pools.push(id.clone());
                }
            }
        });
        Ok(pools)
    }

    /// Whether anything can trade on this copy.
    pub fn has_books(&self) -> bool {
        !matches!(self.books().source, Source::Nowhere)
    }
}

/// Why a Twin with no list of offers refuses a trade.
pub fn no_source() -> &'static str {
    "this needs the network's order book, and Twin was given no Horizon to read it from: start \
     it with --horizon <URL>"
}

/// An order book in words.
pub fn describe((selling, buying): &Pair) -> String {
    format!("{} for {}", asset_name(selling), asset_name(buying))
}

/// The least key of an offer: every offer's key follows it, before any key of
/// another kind.
pub fn first_offer() -> LedgerKey {
    LedgerKey::Offer(LedgerKeyOffer {
        seller_id: AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([0; 32]))),
        offer_id: i64::MIN,
    })
}

pub fn pool_key(id: &PoolId) -> LedgerKey {
    LedgerKey::LiquidityPool(LedgerKeyLiquidityPool {
        liquidity_pool_id: id.clone(),
    })
}

impl View {
    /// The offers on the network's book, best first.
    pub fn book(&self, pair: &Pair) -> Result<Arc<Book>> {
        let book = self.copy().book(pair)?;
        if book.proven {
            return Ok(book);
        }
        if self.is_strict() {
            bail!(
                "Twin cannot prove which offers there were at the fork ledger {}, and --strict \
                 refuses to guess",
                self.copy().fork_ledger()
            );
        }
        self.note_unproven(pair);
        Ok(book)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::follow::{tests::ledger, ForkHistory};
    use crate::upstream::Upstream;
    use soroban_env_host::xdr::{
        LedgerEntry, LedgerEntryChange, LedgerEntryExt, OfferEntry, OfferEntryExt,
    };

    #[test]
    fn the_cheaper_offer_is_better_then_the_older() {
        let price = |n, d| Price { n, d };
        assert_eq!(better((&price(1, 2), 9), (&price(2, 3), 1)), Ordering::Less);
        assert_eq!(
            better((&price(1, 2), 9), (&price(2, 4), 1)),
            Ordering::Greater
        );
        // Different prices that are the same floating-point number: stellar-
        // core takes the older offer, though it is the dearer by a hair.
        let (a, b) = (price(i32::MAX, 1), price(i32::MAX, 1));
        assert_eq!(better((&a, 2), (&b, 1)), Ordering::Greater);
    }

    #[test]
    fn a_first_book_is_kept() {
        let books = Books::new(Source::Recorded);
        let pair = (Asset::Native, Asset::Native);
        let book = |proven| Book {
            offers: Vec::new(),
            proven,
            listed_at: None,
        };
        assert!(books.known(&pair).is_none());
        // One that is not proven makes way for one that is.
        assert!(!books.keep(&pair, book(false)).proven);
        assert!(books.kept().is_empty());
        assert!(books.keep(&pair, book(true)).proven);
        assert!(books.keep(&pair, book(false)).proven);
        assert_eq!(books.kept().len(), 1);
    }

    /// A list read before the follower had caught up is worked out again once
    /// it has: an offer made since the fork goes, one filled since comes back.
    #[test]
    fn a_book_is_proven_once_the_ledgers_are_read() {
        const FORK: u32 = 100;
        let pair = (Asset::Native, Asset::Native);
        let offer = |id, last_modified| LedgerEntry {
            last_modified_ledger_seq: last_modified,
            data: LedgerEntryData::Offer(OfferEntry {
                seller_id: AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([1; 32]))),
                offer_id: id,
                selling: Asset::Native,
                buying: Asset::Native,
                amount: 1,
                price: Price { n: 1, d: 1 },
                flags: 0,
                ext: OfferEntryExt::V0,
            }),
            ext: LedgerEntryExt::V0,
        };
        let listed = |id, last_modified| match offer(id, last_modified).data {
            LedgerEntryData::Offer(o) => Listed {
                id,
                seller: o.seller_id,
                price: o.price,
                last_modified,
            },
            _ => unreachable!(),
        };
        let history = Arc::new(ForkHistory::new(FORK, false));
        let copy = MainnetCopy::new(Arc::new(Upstream::offline()), history.clone(), false)
            .with_books(Source::File);
        let read_early = Book {
            offers: vec![listed(1, FORK - 1), listed(3, FORK + 2)],
            proven: false,
            listed_at: Some(FORK + 2),
        };
        copy.books().restore([(pair.clone(), read_early)]);
        let ids = || {
            let book = copy.book(&pair).unwrap();
            let ids: Vec<i64> = book.offers.iter().map(|o| o.id).collect();
            (ids, book.proven)
        };
        let filled = offer(2, FORK - 5);
        let filled = vec![
            LedgerEntryChange::State(filled.clone()),
            LedgerEntryChange::Removed(filled.to_key()),
        ];
        history.record(&ledger(FORK + 1, filled)).unwrap();
        assert_eq!(ids(), (vec![1, 3], false));
        let made = vec![LedgerEntryChange::Created(offer(3, FORK + 2))];
        history.record(&ledger(FORK + 2, made)).unwrap();
        assert_eq!(ids(), (vec![1, 2], true));
        assert!(copy.books().kept()[0].1.proven);
    }
}
