//! Claimable balances, what an issuer can do, and liquidity pools.

use super::*;

/// The issuer can revoke and claw back; accounts 1 and 2 hold 500 USD each.
fn world() -> World {
    let mut w = World::new();
    w.edit_account(3, |a| a.flags = 0x2 | 0x8);
    for n in [1, 2] {
        w.set_line(line(n, &usd(), 500 * XLM, 1_000 * XLM, 0x1 | 0x4));
        w.edit_account(n, |a| a.num_sub_entries = 1);
    }
    w
}

fn give(amount: i64, to: u8, predicate: ClaimPredicate) -> Operation {
    let claimant = Claimant::ClaimantTypeV0(ClaimantV0 {
        destination: id(to),
        predicate,
    });
    op(OperationBody::CreateClaimableBalance(
        CreateClaimableBalanceOp {
            asset: usd(),
            amount,
            claimants: vec![claimant].try_into().unwrap(),
        },
    ))
}

fn given(out: &Out) -> ClaimableBalanceId {
    match &out.ops()[0] {
        OperationResult::OpInner(OperationResultTr::CreateClaimableBalance(
            CreateClaimableBalanceResult::Success(id),
        )) => id.clone(),
        other => panic!("{other:?}"),
    }
}

fn claim(id: &ClaimableBalanceId) -> Operation {
    op(OperationBody::ClaimClaimableBalance(
        ClaimClaimableBalanceOp {
            balance_id: id.clone(),
        },
    ))
}

fn flags(clear: u32, set: u32) -> Operation {
    op(OperationBody::SetTrustLineFlags(SetTrustLineFlagsOp {
        trustor: id(1),
        asset: usd(),
        clear_flags: clear,
        set_flags: set,
    }))
}

fn inner(r: OperationResultTr) -> Vec<OperationResult> {
    vec![OperationResult::OpInner(r)]
}

#[test]
fn a_balance_waits_for_its_claimant() {
    let before = world();
    let in_time = ClaimPredicate::BeforeRelativeTime(100);
    let out = run(
        &before,
        signed(tx(1, vec![give(5 * XLM, 2, in_time)]), &[1]),
    );
    let balance = given(&out);
    assert_eq!(out.line(1, &usd()).balance, 495 * XLM);
    let key = LedgerKey::ClaimableBalance(LedgerKeyClaimableBalance {
        balance_id: balance.clone(),
    });
    let Some(Some(LedgerEntry {
        data: LedgerEntryData::ClaimableBalance(entry),
        ext: LedgerEntryExt::V1(sponsored),
        ..
    })) = out.written(&key)
    else {
        panic!("no sponsored balance")
    };
    assert_eq!(sponsored.sponsoring_id.0, Some(id(1)));
    // The time it can be claimed within is kept as a date.
    let Claimant::ClaimantTypeV0(c) = &entry.claimants[0];
    assert_eq!(
        c.predicate,
        ClaimPredicate::BeforeAbsoluteTime(CLOSE as i64 + 100)
    );

    let after = before.after(&out);
    let out = run(&after, signed(tx(3, vec![claim(&balance)]), &[3]));
    let cannot = OperationResultTr::ClaimClaimableBalance(ClaimClaimableBalanceResult::CannotClaim);
    assert_eq!(out.ops(), inner(cannot));
    let out = run(&after, signed(tx(2, vec![claim(&balance)]), &[2]));
    assert!(out.closed().record.successful);
    assert_eq!(out.line(2, &usd()).balance, 505 * XLM);
    assert_eq!(out.written(&key), Some(None));

    // Or its issuer takes it back.
    let back = op(OperationBody::ClawbackClaimableBalance(
        ClawbackClaimableBalanceOp {
            balance_id: balance,
        },
    ));
    let out = run(&after, signed(tx(3, vec![back]), &[3]));
    assert!(out.closed().record.successful);
    assert_eq!(out.written(&key), Some(None));
    assert_eq!(topics(&out.events()[0])[0], sym("clawback"));
}

#[test]
fn an_issuer_claws_back_what_it_may() {
    let clawback = |amount| {
        let back = op(OperationBody::Clawback(ClawbackOp {
            asset: usd(),
            from: muxed(1),
            amount,
        }));
        signed(tx(3, vec![back]), &[3])
    };
    let out = run(&world(), clawback(200 * XLM));
    assert!(out.closed().record.successful);
    assert_eq!(out.line(1, &usd()).balance, 300 * XLM);
    let out = run(&world(), clawback(501 * XLM));
    let short = OperationResultTr::Clawback(ClawbackResult::Underfunded);
    assert_eq!(out.ops(), inner(short));
    let mut w = world();
    w.set_line(line(1, &usd(), 500 * XLM, 1_000 * XLM, 1));
    let out = run(&w, clawback(1));
    let not = OperationResultTr::Clawback(ClawbackResult::NotClawbackEnabled);
    assert_eq!(out.ops(), inner(not));
}

fn sell_usd() -> Operation {
    op(OperationBody::ManageSellOffer(ManageSellOfferOp {
        selling: usd(),
        buying: Asset::Native,
        amount: 10 * XLM,
        price: Price { n: 1, d: 1 },
        offer_id: 0,
    }))
}

#[test]
fn losing_authorization_takes_an_account_s_offers_off_the_book() {
    let before = world();
    let out = run(&before, signed(tx(1, vec![sell_usd()]), &[1]));
    assert!(out.closed().record.successful);
    let offer = classic::offer_key(&id(1), 1);
    let selling = before.after(&out);

    let out = run(&selling, signed(tx(3, vec![flags(0x1, 0)]), &[3]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    assert_eq!(out.written(&offer), Some(None));
    assert_eq!(out.line(1, &usd()).flags, 0x4);
    assert_eq!(out.account(1).num_sub_entries, 1);
    assert_eq!(topics(&out.events()[0])[0], sym("set_authorized"));

    // Keeping its liabilities keeps its offers.
    let out = run(&selling, signed(tx(3, vec![flags(0x1, 0x2)]), &[3]));
    assert!(out.closed().record.successful);
    assert!(out.written(&offer).is_none());

    // If the list of its offers is not complete, Twin stops rather than
    // leave one on the book.
    let mut unlisted = selling;
    unlisted.overlay.insert(offer, None);
    let env = signed(tx(3, vec![flags(0x1, 0)]), &[3]);
    let why = try_run(&unlisted, env, &[]).err().unwrap();
    assert!(why.to_string().contains("could not list every offer"));
}

#[test]
fn a_pool_takes_deposits_and_gives_them_back() {
    let before = world();
    let pool = pool_id();
    let join = op(OperationBody::ChangeTrust(ChangeTrustOp {
        line: ChangeTrustAsset::PoolShare(LiquidityPoolParameters::LiquidityPoolConstantProduct(
            pool_parameters(),
        )),
        limit: i64::MAX,
    }));
    let deposit = op(OperationBody::LiquidityPoolDeposit(
        LiquidityPoolDepositOp {
            liquidity_pool_id: pool.clone(),
            max_amount_a: 10 * XLM,
            max_amount_b: 40 * XLM,
            min_price: Price { n: 1, d: 5 },
            max_price: Price { n: 1, d: 1 },
        },
    ));
    let withdraw = op(OperationBody::LiquidityPoolWithdraw(
        LiquidityPoolWithdrawOp {
            liquidity_pool_id: pool.clone(),
            amount: 5 * XLM,
            min_amount_a: 1,
            min_amount_b: 1,
        },
    ));
    let out = run(&before, signed(tx(1, vec![join, deposit, withdraw]), &[1]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    let pool_key = LedgerKey::LiquidityPool(LedgerKeyLiquidityPool {
        liquidity_pool_id: pool.clone(),
    });
    let reserves = |out: &Out| match out.written(&pool_key).flatten().map(|e| e.data) {
        Some(LedgerEntryData::LiquidityPool(p)) => {
            let LiquidityPoolEntryBody::LiquidityPoolConstantProduct(cp) = p.body;
            (cp.reserve_a, cp.reserve_b, cp.total_pool_shares)
        }
        _ => panic!("no pool"),
    };
    // The root of 10 * 40 is 20 shares; a quarter of them was given back.
    assert_eq!(reserves(&out), (75_000_000, 30 * XLM, 15 * XLM));
    assert_eq!(out.line(1, &usd()).balance, 470 * XLM);
    // A pool share counts as two reserves.
    assert_eq!(out.account(1).num_sub_entries, 3);

    // Losing authorization turns the shares into balances to claim.
    let joined = before.after(&out);
    let out = run(&joined, signed(tx(3, vec![flags(0x1, 0)]), &[3]));
    assert!(out.closed().record.successful, "{:?}", out.result());
    assert_eq!(out.written(&share_key(1, &pool)), Some(None));
    assert_eq!(out.written(&pool_key), Some(None));
    let balances: Vec<i64> = out
        .closed()
        .writes
        .iter()
        .filter_map(|(_, e)| match &e.as_ref()?.entry.data {
            LedgerEntryData::ClaimableBalance(b) => Some(b.amount),
            _ => None,
        })
        .collect();
    assert_eq!(balances.len(), 2);
    assert_eq!(balances.iter().sum::<i64>(), 75_000_000 + 30 * XLM);
}
