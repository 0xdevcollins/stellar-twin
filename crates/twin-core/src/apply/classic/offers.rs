//! Trading: offers, path payments and payments. Stellar-core calls what the
//! taker sends "sheep" and what it receives "wheat"; so does this.

use super::entries::{offer, offer_key, offer_mut, pool, pool_mut, trustline_liabilities};
use super::entries::{trustline, trustline_key};
use super::exchange::{
    above, adjust_offer, at_least, exchange, exchange_unchecked, offer_liabilities, pool_is_better,
    with_pool, Round,
};
use super::tracked::{new_entry, require, Holding, Step, Tracked};
use super::{events, pools, sponsorship, Done, Op};
use crate::apply::frame::account_of;
use crate::apply::validate::{account_key, asset_valid};
use anyhow::{anyhow, bail, Result};
use soroban_env_host::xdr::{
    AccountId, Asset, ClaimAtom, ClaimLiquidityAtom, ClaimOfferAtom, LedgerEntry, LedgerEntryData,
    ManageBuyOfferOp, ManageBuyOfferResult, ManageOfferSuccessResult,
    ManageOfferSuccessResultOffer, ManageSellOfferOp, ManageSellOfferResult, MuxedAccount,
    OfferEntry, OfferEntryExt, OperationResult, OperationResultTr, PathPaymentStrictReceiveOp,
    PathPaymentStrictReceiveResult, PathPaymentStrictReceiveResultSuccess, PathPaymentStrictSendOp,
    PathPaymentStrictSendResult, PathPaymentStrictSendResultSuccess, PaymentOp, PaymentResult,
    Price, SimplePaymentResult,
};

const MAX: i64 = i64::MAX;
/// The most offers one operation may take (MAX_OFFERS_TO_CROSS).
const MAX_OFFERS: usize = 1000;
/// The flag of an offer that does not take others at its own price.
const PASSIVE: u32 = 0x1;
/// The header flag that stops trades with liquidity pools.
const TRADING_DISABLED: u32 = 0x1;

/// What `holding` can sell (canSellAtMost).
fn can_sell(holding: &Option<Holding>, base_reserve: u32) -> Result<i64> {
    Ok(match holding {
        Some(h) if h.maintains_liabilities()? => h.available(base_reserve)?.max(0),
        _ => 0,
    })
}

/// What `holding` can be paid (canBuyAtMost).
fn can_buy(holding: &Option<Holding>) -> Result<i64> {
    Ok(match holding {
        Some(h) => h.room()?.max(0),
        None => 0,
    })
}

/// Reserves what an offer commits its seller to buy and sell, or (with
/// `release`) lets go of it.
fn commit(st: &mut Tracked, o: &OfferEntry, release: bool) -> Result<()> {
    let base_reserve = st.env.base_reserve;
    let (buying, selling) = offer_liabilities(&o.price, o.amount)?;
    let sign = if release { -1 } else { 1 };
    for (asset, buying, selling) in [
        (&o.buying, sign * buying, 0),
        (&o.selling, 0, sign * selling),
    ] {
        let mut holding = st.must_hold(&o.seller_id, asset)?;
        if !holding.add_liabilities(buying, selling, base_reserve)? {
            bail!("internal error: an offer's liabilities do not fit its seller's balance");
        }
        st.put_holding(&holding);
    }
    Ok(())
}

/// Takes an offer off the book.
fn remove(st: &mut Tracked, entry: &LedgerEntry) -> Result<()> {
    let o = offer(entry)?;
    st.load(&entry.to_key())?;
    commit(st, o, true)?;
    st.must_load_account(&o.seller_id)?;
    sponsorship::remove_entry(st, entry, &o.seller_id)
}

/// Takes every offer of `account`'s that buys or sells `asset` off the book.
pub fn remove_all(st: &mut Tracked, account: &AccountId, asset: &Asset) -> Result<()> {
    let entry = st.must_load(&trustline_key(account, asset))?;
    let held = trustline_liabilities(trustline(&entry)?);
    if held == (0, 0) {
        return Ok(());
    }
    let offers = st.working().offers_of(account, asset)?;
    // An offer always shows in what its seller's balances are committed to,
    // so the offers must add up to that.
    let mut found = (0i64, 0i64);
    for entry in &offers {
        let o = offer(entry)?;
        let (buying, selling) = offer_liabilities(&o.price, o.amount)?;
        if o.buying == *asset {
            found.0 = found.0.saturating_add(buying);
        } else {
            found.1 = found.1.saturating_add(selling);
        }
    }
    if found != held {
        bail!(
            "Twin could not list every offer {account} had at the fork, so it cannot take this \
             authorization away"
        );
    }
    for entry in &offers {
        remove(st, entry)?;
    }
    Ok(())
}

/// One side of a trade, as the taker sees it.
#[derive(Debug, Clone, Copy, Default)]
struct Traded {
    sheep_sent: i64,
    wheat_received: i64,
}

/// How far the taker got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// It sent or received all it could.
    Done,
    /// The offers ran out.
    Partial,
    BadPrice,
    CrossSelf,
    TooMany,
}

struct Converted {
    reach: Reach,
    traded: Traded,
    atoms: Vec<ClaimAtom>,
}

/// What a taker sends and wants.
struct Want<'w> {
    sheep: &'w Asset,
    max_sheep: i64,
    wheat: &'w Asset,
    max_wheat: i64,
    round: Round,
    taker: &'w AccountId,
    /// The price a manage-offer operation stops at, and whether it stops at
    /// that price itself.
    limit: Option<(Price, bool)>,
}

/// Trades with one offer (crossOfferV10). What was traded, whether the
/// offer could have traded more, and whether it is gone.
fn cross(
    st: &mut Tracked,
    entry: &LedgerEntry,
    want: &Want,
    left: (i64, i64),
    atoms: &mut Vec<ClaimAtom>,
) -> Result<(Traded, bool, bool)> {
    let base_reserve = st.env.base_reserve;
    let (max_sheep, max_wheat) = left;
    let key = entry.to_key();
    let mut entry = st.must_load(&key)?;
    let o = offer_mut(&mut entry)?;
    commit(st, o, true)?;
    let mut wheat = Some(st.must_hold(&o.seller_id, &o.selling)?);
    let mut sheep = Some(st.must_hold(&o.seller_id, &o.buying)?);
    o.amount = adjust_offer(
        &o.price,
        o.amount.min(can_sell(&wheat, base_reserve)?),
        can_buy(&sheep)?,
    )?;
    let x = exchange(
        &o.price,
        o.amount.min(can_sell(&wheat, base_reserve)?),
        max_wheat,
        max_sheep,
        can_buy(&sheep)?,
        want.round,
    )?;
    for (holding, delta) in [(&mut sheep, x.sheep_sent), (&mut wheat, -x.wheat_received)] {
        let holding = holding
            .as_mut()
            .ok_or_else(|| anyhow!("internal error: an offer without a balance"))?;
        if delta != 0 && !holding.add(delta, base_reserve)? {
            bail!("internal error: an offer traded more than its seller's balance allows");
        }
        st.put_holding(holding);
    }
    o.amount = if x.wheat_stays {
        adjust_offer(
            &o.price,
            (o.amount - x.wheat_received).min(can_sell(&wheat, base_reserve)?),
            can_buy(&sheep)?,
        )?
    } else {
        0
    };
    atoms.push(ClaimAtom::OrderBook(ClaimOfferAtom {
        seller_id: o.seller_id.clone(),
        offer_id: o.offer_id,
        asset_sold: o.selling.clone(),
        amount_sold: x.wheat_received,
        asset_bought: o.buying.clone(),
        amount_bought: x.sheep_sent,
    }));
    let seller = o.seller_id.clone();
    let gone = o.amount == 0;
    if gone {
        st.must_load_account(&seller)?;
        sponsorship::remove_entry(st, &entry, &seller)?;
    } else {
        commit(st, offer(&entry)?, false)?;
        st.put(&key, &entry);
    }
    let traded = Traded {
        sheep_sent: x.sheep_sent,
        wheat_received: x.wheat_received,
    };
    Ok((traded, x.wheat_stays, gone))
}

/// Trades with the best offers on the book, one after another
/// (convertWithOffers).
fn with_offers(st: &mut Tracked, want: &Want, max_offers: usize) -> Result<Converted> {
    let mut out = Converted {
        reach: Reach::Partial,
        traded: Traded::default(),
        atoms: Vec::new(),
    };
    let (mut max_sheep, mut max_wheat) = (want.max_sheep, want.max_wheat);
    if max_sheep <= 0 || max_wheat <= 0 {
        out.reach = Reach::Done;
        return Ok(out);
    }
    if max_offers == 0 {
        out.reach = Reach::TooMany;
        return Ok(out);
    }
    while let Some(entry) = st.working().best_offer(want.wheat, want.sheep)? {
        let o = offer(&entry)?;
        if let Some((limit, passive)) = &want.limit {
            if above(&o.price, limit) || (*passive && at_least(&o.price, limit)) {
                out.reach = Reach::BadPrice;
                return Ok(out);
            }
        }
        if o.seller_id == *want.taker {
            out.reach = Reach::CrossSelf;
            return Ok(out);
        }
        if frozen(st, o) {
            remove(st, &entry)?;
            continue;
        }
        if out.atoms.len() >= max_offers {
            out.reach = Reach::TooMany;
            return Ok(out);
        }
        let (traded, wheat_stays, gone) =
            cross(st, &entry, want, (max_sheep, max_wheat), &mut out.atoms)?;
        out.traded.sheep_sent += traded.sheep_sent;
        out.traded.wheat_received += traded.wheat_received;
        max_sheep -= traded.sheep_sent;
        max_wheat -= traded.wheat_received;
        if wheat_stays || max_sheep <= 0 || max_wheat <= 0 {
            out.reach = Reach::Done;
            return Ok(out);
        }
        if !gone {
            break;
        }
    }
    Ok(out)
}

/// Whether an offer needs a frozen entry to trade (offerAccessesFrozenKey).
fn frozen(st: &Tracked, o: &OfferEntry) -> bool {
    if st.env.frozen.is_empty() {
        return false;
    }
    [&o.selling, &o.buying].into_iter().any(|asset| {
        st.env.is_frozen(&match asset {
            Asset::Native => account_key(&o.seller_id),
            asset => trustline_key(&o.seller_id, asset),
        })
    })
}

/// Trades with the liquidity pool if it gives a better price than the
/// offers, and with the offers otherwise (convertWithOffersAndPools).
fn convert(st: &mut Tracked, want: &Want, max_offers: &mut usize) -> Result<Converted> {
    let pool_id = pools::pool_of(want.sheep, want.wheat)?;
    let key = pools::key(&pool_id);
    let closed = st.env.pool_flags & TRADING_DISABLED != 0;
    let entry = match want.round {
        Round::Normal => None,
        _ if closed => None,
        _ => st.peek(&key)?,
    };
    let mut offered = None;
    if let Some(entry) = &entry {
        let cp = pool(entry)?;
        let (to, from) = if *want.sheep == cp.params.asset_a {
            (cp.reserve_a, cp.reserve_b)
        } else {
            (cp.reserve_b, cp.reserve_a)
        };
        if to > 0 && from > 0 {
            offered = with_pool(to, want.max_sheep, from, want.max_wheat, want.round);
        }
    }
    let Some((to_pool, from_pool)) = offered else {
        let book = with_offers(st, want, *max_offers)?;
        *max_offers -= book.atoms.len();
        return Ok(book);
    };
    let mut attempt = st.fork();
    let book = with_offers(&mut attempt, want, *max_offers)?;
    *max_offers -= book.atoms.len();
    let Traded {
        sheep_sent,
        wheat_received,
    } = book.traded;
    if book.reach == Reach::Done
        && !pool_is_better((to_pool, from_pool), sheep_sent, wheat_received)
    {
        *st = attempt;
        return Ok(book);
    }
    let mut entry = st.must_load(&key)?;
    let cp = pool_mut(&mut entry)?;
    if *want.sheep == cp.params.asset_a {
        cp.reserve_a += to_pool;
        cp.reserve_b -= from_pool;
    } else {
        cp.reserve_b += to_pool;
        cp.reserve_a -= from_pool;
    }
    st.put(&key, &entry);
    Ok(Converted {
        reach: Reach::Done,
        traded: Traded {
            sheep_sent: to_pool,
            wheat_received: from_pool,
        },
        atoms: vec![ClaimAtom::LiquidityPool(ClaimLiquidityAtom {
            liquidity_pool_id: pool_id,
            asset_sold: want.wheat.clone(),
            amount_sold: from_pool,
            asset_bought: want.sheep.clone(),
            amount_bought: to_pool,
        })],
    })
}

/// What a manage-offer operation asks for, whichever of the three it is.
pub struct Terms<'t> {
    sheep: &'t Asset,
    wheat: &'t Asset,
    offer_id: i64,
    /// Of sheep, in wheat.
    price: Price,
    amount: Amount,
    passive: bool,
}

#[derive(Clone, Copy)]
enum Amount {
    Sell(i64),
    Buy(i64),
}

impl<'t> Terms<'t> {
    pub fn sell(op: &'t ManageSellOfferOp) -> Self {
        Self {
            sheep: &op.selling,
            wheat: &op.buying,
            offer_id: op.offer_id,
            price: op.price.clone(),
            amount: Amount::Sell(op.amount),
            passive: false,
        }
    }

    pub fn buy(op: &'t ManageBuyOfferOp) -> Self {
        Self {
            sheep: &op.selling,
            wheat: &op.buying,
            offer_id: op.offer_id,
            price: Price {
                n: op.price.d,
                d: op.price.n,
            },
            amount: Amount::Buy(op.buy_amount),
            passive: false,
        }
    }

    pub fn passive(op: &'t soroban_env_host::xdr::CreatePassiveSellOfferOp) -> Self {
        Self {
            sheep: &op.selling,
            wheat: &op.buying,
            offer_id: 0,
            price: op.price.clone(),
            amount: Amount::Sell(op.amount),
            passive: true,
        }
    }

    fn deletes(&self) -> bool {
        matches!(self.amount, Amount::Sell(0) | Amount::Buy(0))
    }

    pub fn valid(&self) -> bool {
        let (Amount::Sell(amount) | Amount::Buy(amount)) = self.amount;
        asset_valid(self.sheep)
            && asset_valid(self.wheat)
            && self.sheep != self.wheat
            && amount >= 0
            && self.price.n > 0
            && self.price.d > 0
            && self.offer_id >= 0
            && (self.offer_id != 0 || !self.deletes())
    }

    /// The two assets, if the operation trades.
    pub fn pair(&self) -> Option<(&'t Asset, &'t Asset)> {
        (!self.deletes()).then_some((self.sheep, self.wheat))
    }

    pub fn assets(&self) -> [&'t Asset; 2] {
        [self.sheep, self.wheat]
    }

    pub fn offer_id(&self) -> i64 {
        self.offer_id
    }

    /// What the offer would commit its seller to buy and sell if none of it
    /// were traded at once.
    fn liabilities(&self) -> Result<(i64, i64)> {
        match self.amount {
            Amount::Sell(amount) => offer_liabilities(&self.price, amount),
            Amount::Buy(amount) => {
                let x = exchange_unchecked(&self.price, MAX, MAX, MAX, amount, Round::Normal)?;
                Ok((x.sheep_sent, x.wheat_received))
            }
        }
    }

    /// Holds the sheep to send and the wheat to receive to the operation's
    /// amount, after what it traded.
    fn cap(&self, sheep: i64, wheat: i64, traded: Traded) -> (i64, i64) {
        match self.amount {
            Amount::Sell(amount) => (sheep.min(amount - traded.sheep_sent), wheat),
            Amount::Buy(amount) => (sheep, wheat.min(amount - traded.wheat_received)),
        }
    }

    fn entry(&self, seller: &AccountId, amount: i64, flags: u32) -> LedgerEntry {
        new_entry(LedgerEntryData::Offer(OfferEntry {
            seller_id: seller.clone(),
            offer_id: self.offer_id,
            selling: self.sheep.clone(),
            buying: self.wheat.clone(),
            amount,
            price: self.price.clone(),
            flags,
            ext: OfferEntryExt::V0,
        }))
    }
}

/// A sell offer's result as a buy offer's: they have the same codes.
pub fn as_buy(r: ManageSellOfferResult) -> ManageBuyOfferResult {
    use ManageBuyOfferResult as B;
    use ManageSellOfferResult as S;
    match r {
        S::Success(s) => B::Success(s),
        S::Malformed => B::Malformed,
        S::SellNoTrust => B::SellNoTrust,
        S::BuyNoTrust => B::BuyNoTrust,
        S::SellNotAuthorized => B::SellNotAuthorized,
        S::BuyNotAuthorized => B::BuyNotAuthorized,
        S::LineFull => B::LineFull,
        S::Underfunded => B::Underfunded,
        S::CrossSelf => B::CrossSelf,
        S::SellNoIssuer => B::SellNoIssuer,
        S::BuyNoIssuer => B::BuyNoIssuer,
        S::NotFound => B::NotFound,
        S::LowReserve => B::LowReserve,
    }
}

/// Creates, changes or deletes an offer, trading with the offers it meets
/// first (ManageOfferOpFrameBase). `result` makes the operation's result.
pub fn manage(
    terms: &Terms,
    result: fn(ManageSellOfferResult) -> OperationResultTr,
    cx: &Op,
    st: &mut Tracked,
) -> Step<Done> {
    use ManageSellOfferResult as R;
    let source = &cx.source;
    let base_reserve = st.env.base_reserve;
    if !terms.deletes() {
        for (asset, sells, no_trust, not_authorized) in [
            (terms.sheep, true, R::SellNoTrust, R::SellNotAuthorized),
            (terms.wheat, false, R::BuyNoTrust, R::BuyNotAuthorized),
        ] {
            if *asset == Asset::Native {
                continue;
            }
            let Some(holding) = st.peek_holding(source, asset)? else {
                return Err(result(no_trust).into());
            };
            if let (true, Holding::Entry(e)) = (sells, &holding) {
                require(trustline(e)?.balance != 0, result(R::Underfunded))?;
            }
            require(holding.authorized()?, result(not_authorized))?;
        }
    }

    // An offer that is changed leaves the book first; a new one takes its
    // reserve first.
    let creating = terms.offer_id == 0;
    let mut flags = if terms.passive { PASSIVE } else { 0 };
    let mut ext = None;
    if creating {
        let mut entry = terms.entry(source, 0, 0);
        sponsorship::take_reserve(st, &mut entry, source)?
            .map_err(|r| r.or(result(R::LowReserve)))?;
        ext = Some(entry.ext);
    } else {
        let key = offer_key(source, terms.offer_id);
        let Some(entry) = st.load(&key)? else {
            return Err(result(R::NotFound).into());
        };
        commit(st, offer(&entry)?, true)?;
        flags = offer(&entry)?.flags;
        ext.replace(entry.ext);
        st.delete(&key);
    }

    let mut amount = 0;
    let mut atoms = Vec::new();
    if !terms.deletes() {
        let (buying, selling) = terms.liabilities()?;
        let wheat = st.peek_holding(source, terms.wheat)?;
        let sheep = st.peek_holding(source, terms.sheep)?;
        let missing = || anyhow!("internal error: a balance that must exist is missing");
        let room = wheat.as_ref().ok_or_else(missing)?.room()?;
        require(room >= buying, result(R::LineFull))?;
        let available = sheep
            .as_ref()
            .ok_or_else(missing)?
            .available(base_reserve)?;
        require(available >= selling, result(R::Underfunded))?;
        let (max_sheep, max_wheat) = terms.cap(
            can_sell(&sheep, base_reserve)?,
            can_buy(&wheat)?,
            Traded::default(),
        );
        require(max_wheat != 0, result(R::LineFull))?;

        let want = Want {
            sheep: terms.sheep,
            max_sheep,
            wheat: terms.wheat,
            max_wheat,
            round: Round::Normal,
            taker: source,
            limit: Some((
                Price {
                    n: terms.price.d,
                    d: terms.price.n,
                },
                flags & PASSIVE != 0,
            )),
        };
        let book = convert(st, &want, &mut MAX_OFFERS.clone())?;
        let stays = match book.reach {
            Reach::Done => false,
            Reach::Partial | Reach::BadPrice => true,
            Reach::CrossSelf => return Err(result(R::CrossSelf).into()),
            Reach::TooMany => return Err(OperationResult::OpExceededWorkLimit.into()),
        };
        atoms = book.atoms;
        let traded = book.traded;
        if traded.wheat_received > 0
            && !(st.add_to_balance(source, terms.wheat, traded.wheat_received)?
                && st.add_to_balance(source, terms.sheep, -traded.sheep_sent)?)
        {
            return Err(anyhow!("internal error: a trade over the taker's limits").into());
        }
        if stays {
            let (sheep, wheat) = terms.cap(
                can_sell(&st.peek_holding(source, terms.sheep)?, base_reserve)?,
                can_buy(&st.peek_holding(source, terms.wheat)?)?,
                traded,
            );
            amount = adjust_offer(&terms.price, sheep, wheat)?;
        }
    }

    let mut entry = terms.entry(source, amount, flags);
    entry.ext = ext.unwrap_or(entry.ext);
    let effect = if amount > 0 {
        if creating {
            st.carried.id_pool += 1;
            offer_mut(&mut entry)?.offer_id = i64::try_from(st.carried.id_pool)
                .map_err(|_| anyhow!("internal error: no offer IDs left"))?;
        }
        let o = offer(&entry)?.clone();
        st.create(entry);
        commit(st, &o, false)?;
        if creating {
            ManageOfferSuccessResultOffer::Created(o)
        } else {
            ManageOfferSuccessResultOffer::Updated(o)
        }
    } else {
        sponsorship::give_reserve_back(st, &entry, source)?;
        ManageOfferSuccessResultOffer::Deleted
    };
    let mut out = Vec::new();
    events::trades(st.env, &cx.address(), &atoms, &mut out)?;
    Ok(Done {
        result: result(R::Success(ManageOfferSuccessResult {
            offers_claimed: atoms.try_into()?,
            offer: effect,
        })),
        events: out,
    })
}

/// Why a payment failed. Each kind of payment has its own codes for these.
#[derive(Debug, Clone, Copy)]
enum Failure {
    Underfunded,
    SourceNoTrust,
    SourceNotAuthorized,
    NoDestination,
    NoTrust,
    NotAuthorized,
    LineFull,
    TooFewOffers,
    CrossSelf,
    /// The rate was worse than the payment allows.
    BadRate,
}

/// A payment of any kind: how it fails, and its two ends.
struct Path<'p> {
    fail: fn(Failure) -> OperationResultTr,
    send: &'p Asset,
    receive: &'p Asset,
    destination: &'p MuxedAccount,
}

impl Path<'_> {
    fn check_destination(&self, st: &Tracked, direct: bool) -> Step<()> {
        let id = account_of(self.destination);
        // Paying an asset back to its issuer needs no destination account.
        let to_issuer = direct
            && self.send == self.receive
            && super::entries::issuer_of(self.receive) == Some(&id);
        let exists = to_issuer || st.peek(&account_key(&id))?.is_some();
        require(exists, (self.fail)(Failure::NoDestination))
    }

    /// updateDestBalance
    fn credit(&self, st: &mut Tracked, amount: i64) -> Step<()> {
        let id = account_of(self.destination);
        let Some(mut holding) = st.holding(&id, self.receive)? else {
            return Err((self.fail)(Failure::NoTrust).into());
        };
        require(holding.authorized()?, (self.fail)(Failure::NotAuthorized))?;
        let fits = holding.add(amount, st.env.base_reserve)?;
        require(fits, (self.fail)(Failure::LineFull))?;
        st.put_holding(&holding);
        Ok(())
    }

    /// updateSourceBalance
    fn debit(&self, st: &mut Tracked, source: &AccountId, amount: i64) -> Step<()> {
        let Some(mut holding) = st.holding(source, self.send)? else {
            return Err((self.fail)(Failure::SourceNoTrust).into());
        };
        require(
            holding.authorized()?,
            (self.fail)(Failure::SourceNotAuthorized),
        )?;
        let base_reserve = st.env.base_reserve;
        let paid =
            amount <= holding.available(base_reserve)? && holding.add(-amount, base_reserve)?;
        require(paid, (self.fail)(Failure::Underfunded))?;
        st.put_holding(&holding);
        Ok(())
    }

    /// One hop of the path.
    fn hop(&self, st: &mut Tracked, want: &Want, max_offers: &mut usize) -> Step<Converted> {
        let converted = convert(st, want, max_offers)?;
        let Traded {
            sheep_sent,
            wheat_received,
        } = converted.traded;
        match converted.reach {
            Reach::Done => {
                let whole = match want.round {
                    Round::StrictSend => sheep_sent == want.max_sheep,
                    _ => wheat_received == want.max_wheat,
                };
                require(whole, (self.fail)(Failure::TooFewOffers))?;
            }
            Reach::Partial | Reach::BadPrice => {
                return Err((self.fail)(Failure::TooFewOffers).into())
            }
            Reach::CrossSelf => return Err((self.fail)(Failure::CrossSelf).into()),
            Reach::TooMany => return Err(OperationResult::OpExceededWorkLimit.into()),
        }
        Ok(converted)
    }

    fn events(
        &self,
        st: &Tracked,
        cx: &Op,
        atoms: &[ClaimAtom],
        amount: i64,
    ) -> Result<Vec<soroban_env_host::xdr::ContractEvent>> {
        let mut out = Vec::new();
        events::trades(st.env, &cx.address(), atoms, &mut out)?;
        out.push(events::transfer(
            st.env,
            self.receive,
            &cx.address(),
            &events::muxed_address(self.destination),
            amount,
            true,
        )?);
        Ok(out)
    }

    fn last(&self, amount: i64) -> SimplePaymentResult {
        SimplePaymentResult {
            destination: account_of(self.destination),
            asset: self.receive.clone(),
            amount,
        }
    }
}

pub fn check_path(send: &Asset, receive: &Asset, path: &[Asset], a: i64, b: i64) -> bool {
    a > 0 && b > 0 && asset_valid(send) && asset_valid(receive) && path.iter().all(asset_valid)
}

/// A payment, as stellar-core makes it: a path payment with an empty path,
/// crediting the destination before debiting the source. An asset's issuer
/// has no trustline for it; it pays and is paid without one, which mints
/// and burns the asset.
pub fn pay(op: &PaymentOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    let path = Path {
        fail: |f| {
            OperationResultTr::Payment(match f {
                Failure::Underfunded => PaymentResult::Underfunded,
                Failure::SourceNoTrust => PaymentResult::SrcNoTrust,
                Failure::SourceNotAuthorized => PaymentResult::SrcNotAuthorized,
                Failure::NoDestination => PaymentResult::NoDestination,
                Failure::NoTrust => PaymentResult::NoTrust,
                Failure::NotAuthorized => PaymentResult::NotAuthorized,
                Failure::LineFull => PaymentResult::LineFull,
                // A payment makes no trade.
                Failure::TooFewOffers | Failure::CrossSelf | Failure::BadRate => {
                    PaymentResult::Malformed
                }
            })
        },
        send: &op.asset,
        receive: &op.asset,
        destination: &op.destination,
    };
    // Paying oneself lumens changes nothing.
    let to_self = op.asset == Asset::Native && account_of(&op.destination) == cx.source;
    if !to_self {
        path.check_destination(st, true)?;
        path.credit(st, op.amount)?;
        path.debit(st, &cx.source, op.amount)?;
    }
    Ok(Done {
        result: OperationResultTr::Payment(PaymentResult::Success),
        events: path.events(st, cx, &[], op.amount)?,
    })
}

/// Pays an exact amount, sending at most `send_max` for it.
pub fn strict_receive(op: &PathPaymentStrictReceiveOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use PathPaymentStrictReceiveResult as R;
    let path = Path {
        fail: |f| {
            OperationResultTr::PathPaymentStrictReceive(match f {
                Failure::Underfunded => R::Underfunded,
                Failure::SourceNoTrust => R::SrcNoTrust,
                Failure::SourceNotAuthorized => R::SrcNotAuthorized,
                Failure::NoDestination => R::NoDestination,
                Failure::NoTrust => R::NoTrust,
                Failure::NotAuthorized => R::NotAuthorized,
                Failure::LineFull => R::LineFull,
                Failure::TooFewOffers => R::TooFewOffers,
                Failure::CrossSelf => R::OfferCrossSelf,
                Failure::BadRate => R::OverSendmax,
            })
        },
        send: &op.send_asset,
        receive: &op.dest_asset,
        destination: &op.destination,
    };
    path.check_destination(st, op.path.is_empty())?;
    path.credit(st, op.dest_amount)?;
    // From the destination back to the source.
    let mut needed = op.dest_amount;
    let mut wheat = &op.dest_asset;
    let mut max_offers = MAX_OFFERS;
    let mut atoms: Vec<ClaimAtom> = Vec::new();
    for sheep in op.path.iter().rev().chain([&op.send_asset]) {
        if sheep == wheat {
            continue;
        }
        let want = Want {
            sheep,
            max_sheep: MAX,
            wheat,
            max_wheat: needed,
            round: Round::StrictReceive,
            taker: &cx.source,
            limit: None,
        };
        let hop = path.hop(st, &want, &mut max_offers)?;
        needed = hop.traded.sheep_sent;
        wheat = sheep;
        atoms.splice(0..0, hop.atoms);
    }
    require(needed <= op.send_max, (path.fail)(Failure::BadRate))?;
    path.debit(st, &cx.source, needed)?;
    let events = path.events(st, cx, &atoms, op.dest_amount)?;
    Ok(Done {
        result: OperationResultTr::PathPaymentStrictReceive(R::Success(
            PathPaymentStrictReceiveResultSuccess {
                offers: atoms.try_into()?,
                last: path.last(op.dest_amount),
            },
        )),
        events,
    })
}

/// Sends an exact amount, if at least `dest_min` arrives.
pub fn strict_send(op: &PathPaymentStrictSendOp, cx: &Op, st: &mut Tracked) -> Step<Done> {
    use PathPaymentStrictSendResult as R;
    let path = Path {
        fail: |f| {
            OperationResultTr::PathPaymentStrictSend(match f {
                Failure::Underfunded => R::Underfunded,
                Failure::SourceNoTrust => R::SrcNoTrust,
                Failure::SourceNotAuthorized => R::SrcNotAuthorized,
                Failure::NoDestination => R::NoDestination,
                Failure::NoTrust => R::NoTrust,
                Failure::NotAuthorized => R::NotAuthorized,
                Failure::LineFull => R::LineFull,
                Failure::TooFewOffers => R::TooFewOffers,
                Failure::CrossSelf => R::OfferCrossSelf,
                Failure::BadRate => R::UnderDestmin,
            })
        },
        send: &op.send_asset,
        receive: &op.dest_asset,
        destination: &op.destination,
    };
    path.check_destination(st, op.path.is_empty())?;
    path.debit(st, &cx.source, op.send_amount)?;
    let mut held = op.send_amount;
    let mut sheep = &op.send_asset;
    let mut max_offers = MAX_OFFERS;
    let mut atoms: Vec<ClaimAtom> = Vec::new();
    for wheat in op.path.iter().chain([&op.dest_asset]) {
        if sheep == wheat {
            continue;
        }
        let want = Want {
            sheep,
            max_sheep: held,
            wheat,
            max_wheat: MAX,
            round: Round::StrictSend,
            taker: &cx.source,
            limit: None,
        };
        let hop = path.hop(st, &want, &mut max_offers)?;
        held = hop.traded.wheat_received;
        sheep = wheat;
        atoms.extend(hop.atoms);
    }
    require(held >= op.dest_min, (path.fail)(Failure::BadRate))?;
    path.credit(st, held)?;
    let events = path.events(st, cx, &atoms, held)?;
    Ok(Done {
        result: OperationResultTr::PathPaymentStrictSend(R::Success(
            PathPaymentStrictSendResultSuccess {
                offers: atoms.try_into()?,
                last: path.last(held),
            },
        )),
        events,
    })
}
