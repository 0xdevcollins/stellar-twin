//! How much two sides trade at a price: stellar-core's exchangeV10, and its
//! constant-product pools. Stellar-core calls what the offer on the book
//! sells "wheat" and what the taker pays for it "sheep"; so does this.

use anyhow::{bail, Result};
use soroban_env_host::xdr::Price;

const MAX: i64 = i64::MAX;
/// The only fee a pool may have, in basis points (LIQUIDITY_POOL_FEE_V18).
pub const POOL_FEE: i32 = 30;
const MAX_BPS: u128 = 10_000;

/// Which side keeps the rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Round {
    Normal,
    StrictReceive,
    StrictSend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exchange {
    pub wheat_received: i64,
    pub sheep_sent: i64,
    /// The offer on the book is not used up.
    pub wheat_stays: bool,
}

fn mul(a: i64, b: i64) -> u128 {
    debug_assert!(a >= 0 && b >= 0);
    (a as u128) * (b as u128)
}

fn fit(value: u128) -> Option<i64> {
    i64::try_from(value).ok()
}

/// `a * b / c`, rounded down or up, if it fits (bigDivide).
pub fn mul_div(a: i64, b: i64, c: i64, up: bool) -> Option<i64> {
    div(mul(a, b), c as u128, up)
}

fn div(value: u128, by: u128, up: bool) -> Option<i64> {
    fit(if up { value.div_ceil(by) } else { value / by })
}

/// `a * b / c` where `a * b` may not fit in 128 bits (hugeDivide).
fn huge_div(a: u128, b: u128, c: u128, up: bool) -> Option<i64> {
    let (q, r) = (b / c, b % c);
    if q > MAX as u128 {
        return None;
    }
    let rest = a * r;
    fit(a * q + if up { rest.div_ceil(c) } else { rest / c })
}

fn overflow<T>(value: Option<T>) -> Result<T> {
    match value {
        Some(v) => Ok(v),
        None => bail!("internal error: an exchange overflowed"),
    }
}

fn offer_value(n: i32, d: i32, max_send: i64, max_receive: i64) -> u128 {
    mul(max_send, n.into()).min(mul(max_receive, d.into()))
}

fn amount_from_value(n: i32, d: i32, max_send: i64, max_receive: i64) -> Result<i64> {
    let receive = (mul(max_receive, d.into()) + (d - 1) as u128).min(mul(MAX, d.into()));
    let value = mul(max_send, n.into()).min(receive);
    overflow(div(value, n as u128, false))
}

/// What is traded between an offer that can send `max_wheat_send` and
/// receive `max_sheep_receive`, and a taker that can send `max_sheep_send`
/// and receive `max_wheat_receive` (exchangeV10WithoutPriceErrorThresholds,
/// as of protocol 29).
pub fn exchange_unchecked(
    price: &Price,
    max_wheat_send: i64,
    max_wheat_receive: i64,
    max_sheep_send: i64,
    max_sheep_receive: i64,
    round: Round,
) -> Result<Exchange> {
    let (n, d) = (price.n, price.d);
    let (wide_n, wide_d) = (i64::from(n), i64::from(d));
    let wheat_value = offer_value(n, d, max_wheat_send, max_sheep_receive);
    let sheep_value = offer_value(d, n, max_sheep_send, max_wheat_receive);
    let wheat_stays = wheat_value > sheep_value;

    let wheat_received;
    let sheep_sent;
    if wheat_stays {
        if round == Round::StrictSend {
            wheat_received = overflow(div(sheep_value, n as u128, false))?;
            sheep_sent = max_sheep_send.min(max_sheep_receive);
        } else if n > d || round == Round::StrictReceive {
            wheat_received = overflow(div(sheep_value, n as u128, false))?;
            sheep_sent = overflow(mul_div(wheat_received, wide_n, wide_d, true))?;
        } else {
            sheep_sent = amount_from_value(d, n, max_sheep_send, max_wheat_receive)?;
            wheat_received = overflow(mul_div(sheep_sent, wide_d, wide_n, false))?;
        }
    } else if n > d {
        wheat_received = amount_from_value(n, d, max_wheat_send, max_sheep_receive)?;
        sheep_sent = overflow(mul_div(wheat_received, wide_n, wide_d, false))?;
    } else {
        sheep_sent = overflow(div(wheat_value, d as u128, false))?;
        wheat_received = overflow(mul_div(sheep_sent, wide_d, wide_n, true))?;
    }
    if !(0..=max_wheat_receive.min(max_wheat_send)).contains(&wheat_received)
        || !(0..=max_sheep_receive.min(max_sheep_send)).contains(&sheep_sent)
    {
        bail!("internal error: an exchange out of bounds");
    }
    Ok(Exchange {
        wheat_received,
        sheep_sent,
        wheat_stays,
    })
}

/// The same, and nothing if rounding would move the price by more than 1%
/// (applyPriceErrorThresholds).
pub fn exchange(
    price: &Price,
    max_wheat_send: i64,
    max_wheat_receive: i64,
    max_sheep_send: i64,
    max_sheep_receive: i64,
    round: Round,
) -> Result<Exchange> {
    let mut x = exchange_unchecked(
        price,
        max_wheat_send,
        max_wheat_receive,
        max_sheep_send,
        max_sheep_receive,
        round,
    )?;
    if x.wheat_received > 0 && x.sheep_sent > 0 {
        let wheat = mul(x.wheat_received, price.n.into());
        let sheep = mul(x.sheep_sent, price.d.into());
        if (x.wheat_stays && sheep < wheat) || (!x.wheat_stays && sheep > wheat) {
            bail!("internal error: an exchange favored the wrong side");
        }
        // Paying more than the price is fine for a path payment.
        let favors_wheat = round != Round::Normal && sheep > wheat;
        if !favors_wheat && 100 * wheat.abs_diff(sheep) > wheat {
            if round != Round::Normal {
                bail!("internal error: an exchange exceeded the price error bound");
            }
            (x.wheat_received, x.sheep_sent) = (0, 0);
        }
    } else if round == Round::StrictSend {
        if x.sheep_sent == 0 {
            bail!("internal error: a path payment sent nothing");
        }
    } else {
        (x.wheat_received, x.sheep_sent) = (0, 0);
    }
    Ok(x)
}

/// The most an offer can be for, given what its seller can send and receive
/// (adjustOffer).
pub fn adjust_offer(price: &Price, max_wheat_send: i64, max_sheep_receive: i64) -> Result<i64> {
    let x = exchange(
        price,
        max_wheat_send,
        MAX,
        MAX,
        max_sheep_receive,
        Round::Normal,
    )?;
    Ok(x.wheat_received)
}

/// What an offer of `amount` at `price` commits its seller to buy and sell.
pub fn offer_liabilities(price: &Price, amount: i64) -> Result<(i64, i64)> {
    let x = exchange_unchecked(price, amount, MAX, MAX, MAX, Round::Normal)?;
    Ok((x.sheep_sent, x.wheat_received))
}

/// `a > b` and `a >= b` for prices.
pub fn above(a: &Price, b: &Price) -> bool {
    mul(a.n.into(), b.d.into()) > mul(a.d.into(), b.n.into())
}

pub fn at_least(a: &Price, b: &Price) -> bool {
    mul(a.n.into(), b.d.into()) >= mul(a.d.into(), b.n.into())
}

/// What a pool takes and gives (exchangeWithPool): (to the pool, from it).
/// None if it cannot. A strict send is limited by `max_to_pool`, a strict
/// receive by `max_from_pool`.
pub fn with_pool(
    reserves_to: i64,
    max_to_pool: i64,
    reserves_from: i64,
    max_from_pool: i64,
    round: Round,
) -> Option<(i64, i64)> {
    let kept = MAX_BPS - POOL_FEE as u128;
    match round {
        Round::Normal => None,
        Round::StrictSend => {
            if max_to_pool > MAX - reserves_to {
                return None;
            }
            let denominator = MAX_BPS * reserves_to as u128 + kept * max_to_pool as u128;
            let given = huge_div(kept, mul(reserves_from, max_to_pool), denominator, false)?;
            (given != 0).then_some((max_to_pool, given))
        }
        Round::StrictReceive => {
            if max_from_pool >= reserves_from {
                return None;
            }
            let denominator = (reserves_from - max_from_pool) as u128 * kept;
            let taken = huge_div(MAX_BPS, mul(reserves_to, max_from_pool), denominator, true)?;
            (taken <= MAX - reserves_to).then_some((taken, max_from_pool))
        }
    }
}

/// The largest whole number whose square is at most `a * b`.
pub fn square_root(a: i64, b: i64) -> i64 {
    mul(a, b).isqrt() as i64
}

/// Whether the pool gives a better price than the offers did.
pub fn pool_is_better(pool: (i64, i64), sheep_sent: i64, wheat_received: i64) -> bool {
    mul(pool.0, wheat_received) <= mul(pool.1, sheep_sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(n: i32, d: i32) -> Price {
        Price { n, d }
    }

    /// Cases worked out in stellar-core's OfferExchange.cpp comments and
    /// ExchangeTests: what is traded, and who keeps the rounding.
    #[test]
    fn rounds_in_favor_of_the_offer_that_stays() {
        let normal = |p, a, b, c, d| {
            let x = exchange(&p, a, b, c, d, Round::Normal).unwrap();
            (x.wheat_received, x.sheep_sent, x.wheat_stays)
        };
        // The same size on both sides: nothing stays.
        assert_eq!(
            normal(price(3, 2), 1000, MAX, 1500, MAX),
            (1000, 1500, false)
        );
        // The taker runs out: it pays 1501 for 1000 at most.
        assert_eq!(
            normal(price(3, 2), 3000, MAX, 1501, MAX),
            (1000, 1500, true)
        );
        // Too small to trade within 1% of the price.
        assert_eq!(normal(price(3, 2), 1, MAX, MAX, MAX), (0, 0, false));
    }

    #[test]
    fn a_strict_send_spends_everything() {
        let x = exchange(&price(3, 2), 3000, MAX, 1501, MAX, Round::StrictSend).unwrap();
        assert_eq!((x.sheep_sent, x.wheat_received), (1501, 1000));
    }

    #[test]
    fn pools_keep_their_product_and_a_fee() {
        // 1000 in, of which 997 count: 997 * 10^6 / (10^6 + 997).
        let sent = with_pool(1_000_000, 1000, 1_000_000, MAX, Round::StrictSend);
        assert_eq!(sent, Some((1000, 996)));
        let received = with_pool(1_000_000, MAX, 1_000_000, 996, Round::StrictReceive);
        assert_eq!(received, Some((1000, 996)));
        assert_eq!(
            with_pool(1_000_000, MAX, 996, 996, Round::StrictReceive),
            None
        );
        assert_eq!(with_pool(MAX, 1, 1_000_000, MAX, Round::StrictSend), None);
    }

    #[test]
    fn large_amounts_do_not_overflow() {
        let most = MAX / 2;
        let (sent, _) = with_pool(most, most, most, MAX, Round::StrictSend).unwrap();
        assert_eq!(sent, most);
        assert_eq!(square_root(MAX, MAX), MAX);
        assert_eq!(square_root(3, 5), 3);
        assert_eq!(offer_liabilities(&price(1, 1), MAX).unwrap(), (MAX, MAX));
    }
}
