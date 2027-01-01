//! Offers, path payments and trades with a liquidity pool.

use super::*;

/// What one offer's seller can trade with: 1,000 USD and lumens to match,
/// with `offers` already counted in its entries.
fn add_maker(world: &mut World, n: u8, offers: &[OfferEntry]) {
    let (mut buying, mut selling) = (0, 0);
    for o in offers {
        selling += o.amount;
        buying += o.amount * i64::from(o.price.n) / i64::from(o.price.d);
    }
    let mut a = account(n, 1_000 * XLM);
    a.num_sub_entries = 1 + offers.len() as u32;
    a.ext = AccountEntryExt::V1(AccountEntryExtensionV1 {
        liabilities: Liabilities { buying, selling: 0 },
        ext: AccountEntryExtensionV1Ext::V0,
    });
    world.set_account(a);
    let mut l = line(n, &usd(), 1_000 * XLM, 10_000 * XLM, 1);
    l.ext = TrustLineEntryExt::V1(TrustLineEntryV1 {
        liabilities: Liabilities { buying: 0, selling },
        ext: TrustLineEntryV1Ext::V0,
    });
    world.set_line(l);
}

/// An offer of USD for lumens; `price` is in lumens for one USD.
fn sells_usd(n: u8, offer_id: i64, amount: i64, price: (i32, i32)) -> OfferEntry {
    OfferEntry {
        seller_id: id(n),
        offer_id,
        selling: usd(),
        buying: Asset::Native,
        amount,
        price: Price {
            n: price.0,
            d: price.1,
        },
        flags: 0,
        ext: OfferEntryExt::V0,
    }
}

fn on_network(o: &OfferEntry) -> LedgerEntry {
    LedgerEntry {
        last_modified_ledger_seq: 900,
        data: LedgerEntryData::Offer(o.clone()),
        ext: LedgerEntryExt::V0,
    }
}

/// Account 2 sells USD for lumens in `offers`, which the network has;
/// account 1 can hold USD.
fn market(offers: &[OfferEntry]) -> World {
    let mut world = World::new();
    add_maker(&mut world, 2, offers);
    world.network = offers.iter().map(on_network).collect();
    world.set_line(line(1, &usd(), 0, 1_000 * XLM, 1));
    world.edit_account(1, |a| a.num_sub_entries = 1);
    world
}

fn add_pool(world: &mut World, xlm: i64, usd: i64) {
    let id = pool_id();
    world.set(
        LedgerKey::LiquidityPool(LedgerKeyLiquidityPool {
            liquidity_pool_id: id.clone(),
        }),
        LedgerEntryData::LiquidityPool(LiquidityPoolEntry {
            liquidity_pool_id: id,
            body: LiquidityPoolEntryBody::LiquidityPoolConstantProduct(
                LiquidityPoolEntryConstantProduct {
                    params: pool_parameters(),
                    reserve_a: xlm,
                    reserve_b: usd,
                    total_pool_shares: 1_000 * XLM,
                    pool_shares_trust_line_count: 1,
                },
            ),
        }),
        LedgerEntryExt::V0,
    );
}

fn sell(selling: Asset, buying: Asset, amount: i64, price: (i32, i32), id: i64) -> Operation {
    op(OperationBody::ManageSellOffer(ManageSellOfferOp {
        selling,
        buying,
        amount,
        price: Price {
            n: price.0,
            d: price.1,
        },
        offer_id: id,
    }))
}

fn receive_usd(dest_amount: i64, send_max: i64) -> Operation {
    op(OperationBody::PathPaymentStrictReceive(
        PathPaymentStrictReceiveOp {
            send_asset: Asset::Native,
            send_max,
            destination: muxed(1),
            dest_asset: usd(),
            dest_amount,
            path: Default::default(),
        },
    ))
}

fn send_xlm(send_amount: i64, dest_min: i64) -> Operation {
    op(OperationBody::PathPaymentStrictSend(
        PathPaymentStrictSendOp {
            send_asset: Asset::Native,
            send_amount,
            destination: muxed(1),
            dest_asset: usd(),
            dest_min,
            path: Default::default(),
        },
    ))
}

fn by_1(op: Operation) -> TransactionEnvelope {
    signed(tx(1, vec![op]), &[1])
}

fn manage(out: &Out) -> ManageSellOfferResult {
    match &out.ops()[0] {
        OperationResult::OpInner(OperationResultTr::ManageSellOffer(r)) => r.clone(),
        other => panic!("{other:?}"),
    }
}

fn success(out: &Out) -> ManageOfferSuccessResult {
    match manage(out) {
        ManageSellOfferResult::Success(s) => s,
        other => panic!("{other:?}"),
    }
}

fn received(out: &Out) -> PathPaymentStrictReceiveResult {
    match &out.ops()[0] {
        OperationResult::OpInner(OperationResultTr::PathPaymentStrictReceive(r)) => r.clone(),
        other => panic!("{other:?}"),
    }
}

/// Each offer taken: its ID, the USD it sold and the lumens it was paid.
fn taken(atoms: &[ClaimAtom]) -> Vec<(i64, i64, i64)> {
    let each = atoms.iter().map(|a| match a {
        ClaimAtom::OrderBook(o) => (o.offer_id, o.amount_sold, o.amount_bought),
        other => panic!("{other:?}"),
    });
    each.collect()
}

fn offer_left(out: &Out, n: u8, offer_id: i64) -> Option<i64> {
    let entry = out.written(&classic::offer_key(&id(n), offer_id)).unwrap();
    entry.map(|e| match e.data {
        LedgerEntryData::Offer(o) => o.amount,
        _ => unreachable!(),
    })
}

#[test]
fn an_offer_rests_on_an_empty_book() {
    let world = market(&[]);
    let out = run(
        &world,
        by_1(sell(Asset::Native, usd(), 10 * XLM, (2, 1), 0)),
    );
    let s = success(&out);
    assert!(s.offers_claimed.is_empty());
    let ManageOfferSuccessResultOffer::Created(offer) = s.offer else {
        panic!("{:?}", s.offer)
    };
    assert_eq!((offer.offer_id, offer.amount), (1, 10 * XLM));
    // The ledger has given out one offer ID.
    assert_eq!(out.closed().ledger.header.id_pool, 1);
    // What the offer may trade is set aside.
    let seller = out.account(1);
    assert_eq!(seller.num_sub_entries, 2);
    let AccountEntryExt::V1(ext) = seller.ext else {
        panic!("no liabilities")
    };
    assert_eq!(ext.liabilities.selling, 10 * XLM);
    let TrustLineEntryExt::V1(ext) = out.line(1, &usd()).ext else {
        panic!("no liabilities")
    };
    assert_eq!(ext.liabilities.buying, 20 * XLM);
}

#[test]
fn a_taker_gets_the_cheapest_offers_first_then_the_oldest() {
    let mut world = market(&[
        sells_usd(2, 5, 10 * XLM, (1, 1)),
        sells_usd(2, 4, 10 * XLM, (1, 1)),
        sells_usd(2, 3, 10 * XLM, (1, 2)),
        sells_usd(2, 9, 10 * XLM, (3, 1)),
    ]);
    // One of them was made on this Twin.
    let local = world.network.remove(1);
    world.set(local.to_key(), local.data, local.ext);
    let out = run(&world, by_1(receive_usd(25 * XLM, 100 * XLM)));
    let PathPaymentStrictReceiveResult::Success(s) = received(&out) else {
        panic!("{:?}", received(&out))
    };
    assert_eq!(
        taken(&s.offers),
        [
            (3, 10 * XLM, 5 * XLM),
            (4, 10 * XLM, 10 * XLM),
            (5, 5 * XLM, 5 * XLM)
        ]
    );
    assert_eq!(offer_left(&out, 2, 3), None);
    assert_eq!(offer_left(&out, 2, 4), None);
    assert_eq!(offer_left(&out, 2, 5), Some(5 * XLM));
    assert!(out.written(&classic::offer_key(&id(2), 9)).is_none());
    assert_eq!(out.line(1, &usd()).balance, 25 * XLM);
    assert_eq!(out.account(1).balance, 80 * XLM - 100);
    let maker = out.account(2);
    assert_eq!((maker.balance, maker.num_sub_entries), (1_020 * XLM, 3));
    // Two transfers for each offer, and the payment itself.
    assert_eq!(out.events().len(), 7);

    // One stroop less than it costs is not enough.
    let out = run(&world, by_1(receive_usd(25 * XLM, 20 * XLM - 1)));
    assert_eq!(received(&out), PathPaymentStrictReceiveResult::OverSendmax);
    // Nor are the offers, for more than there is.
    let out = run(&world, by_1(receive_usd(41 * XLM, 100 * XLM)));
    assert_eq!(received(&out), PathPaymentStrictReceiveResult::TooFewOffers);
}

#[test]
fn an_offer_trades_up_to_its_price_and_rests_with_what_is_left() {
    let world = market(&[
        sells_usd(2, 3, 10 * XLM, (1, 2)),
        sells_usd(2, 4, 10 * XLM, (1, 1)),
        sells_usd(2, 9, 10 * XLM, (3, 1)),
    ]);
    // At least 1 USD for each lumen.
    let wants = |passive: bool| {
        if passive {
            op(OperationBody::CreatePassiveSellOffer(
                CreatePassiveSellOfferOp {
                    selling: Asset::Native,
                    buying: usd(),
                    amount: 30 * XLM,
                    price: Price { n: 1, d: 1 },
                },
            ))
        } else {
            sell(Asset::Native, usd(), 30 * XLM, (1, 1), 0)
        }
    };
    let out = run(&world, by_1(wants(false)));
    let s = success(&out);
    let ids: Vec<i64> = taken(&s.offers_claimed).iter().map(|t| t.0).collect();
    assert_eq!(ids, [3, 4]);
    let ManageOfferSuccessResultOffer::Created(offer) = s.offer else {
        panic!("{:?}", s.offer)
    };
    assert_eq!((offer.amount, offer.flags), (15 * XLM, 0));

    // A passive offer leaves one at its own price alone.
    let out = run(&world, by_1(wants(true)));
    let s = success(&out);
    assert_eq!(taken(&s.offers_claimed), [(3, 10 * XLM, 5 * XLM)]);
    let ManageOfferSuccessResultOffer::Created(offer) = s.offer else {
        panic!("{:?}", s.offer)
    };
    assert_eq!((offer.amount, offer.flags), (25 * XLM, 1));
}

#[test]
fn a_buy_offer_buys_no_more_than_it_asks_for() {
    let world = market(&[sells_usd(2, 3, 10 * XLM, (1, 2))]);
    let out = run(
        &world,
        by_1(op(OperationBody::ManageBuyOffer(ManageBuyOfferOp {
            selling: Asset::Native,
            buying: usd(),
            buy_amount: 4 * XLM,
            price: Price { n: 1, d: 1 },
            offer_id: 0,
        }))),
    );
    let OperationResult::OpInner(OperationResultTr::ManageBuyOffer(ManageBuyOfferResult::Success(
        s,
    ))) = &out.ops()[0]
    else {
        panic!("{:?}", out.ops())
    };
    assert_eq!(taken(&s.offers_claimed), [(3, 4 * XLM, 2 * XLM)]);
    assert_eq!(s.offer, ManageOfferSuccessResultOffer::Deleted);
    assert_eq!(out.account(1).num_sub_entries, 1);
}

#[test]
fn an_offer_can_be_changed_and_deleted_by_its_seller_only() {
    let world = market(&[sells_usd(2, 3, 10 * XLM, (1, 1))]);
    let change = |n: u8, amount| {
        let mut t = tx(n, vec![sell(usd(), Asset::Native, amount, (2, 1), 3)]);
        t.source_account = muxed(n);
        signed(t, &[n])
    };
    let out = run(&world, change(2, 7 * XLM));
    assert!(matches!(
        success(&out).offer,
        ManageOfferSuccessResultOffer::Updated(_)
    ));
    assert_eq!(offer_left(&out, 2, 3), Some(7 * XLM));
    assert_eq!(out.account(2).num_sub_entries, 2);

    let out = run(&world, change(2, 0));
    assert_eq!(success(&out).offer, ManageOfferSuccessResultOffer::Deleted);
    assert_eq!(offer_left(&out, 2, 3), None);
    let seller = out.account(2);
    assert_eq!(seller.num_sub_entries, 1);
    let AccountEntryExt::V1(ext) = seller.ext else {
        panic!("no liabilities")
    };
    assert_eq!(ext.liabilities, Liabilities::default());

    let mut world = world;
    world.overlay.insert(classic::offer_key(&id(1), 3), None);
    let out = run(&world, change(1, 0));
    assert_eq!(manage(&out), ManageSellOfferResult::NotFound);
}

#[test]
fn nobody_trades_with_themselves() {
    let world = market(&[sells_usd(2, 3, 10 * XLM, (1, 1))]);
    let own = signed(
        tx(2, vec![sell(Asset::Native, usd(), XLM, (1, 1), 0)]),
        &[2],
    );
    assert_eq!(manage(&run(&world, own)), ManageSellOfferResult::CrossSelf);
}

#[test]
fn a_path_payment_takes_the_better_of_the_pool_and_the_book() {
    // 1000 * 9.97 / 1009.97 USD for 10 lumens, rounded down.
    const FROM_POOL: i64 = 98_715_803;
    let sent = |out: &Out| match &out.ops()[0] {
        OperationResult::OpInner(OperationResultTr::PathPaymentStrictSend(
            PathPaymentStrictSendResult::Success(s),
        )) => s.clone(),
        other => panic!("{other:?}"),
    };
    // The book asks 1.1 lumens for a USD: the pool is better.
    let mut world = market(&[sells_usd(2, 3, 100 * XLM, (11, 10))]);
    add_pool(&mut world, 1_000 * XLM, 1_000 * XLM);
    let out = run(&world, by_1(send_xlm(10 * XLM, 1)));
    let s = sent(&out);
    assert_eq!(s.last.amount, FROM_POOL);
    assert!(matches!(
        s.offers.as_slice(),
        [ClaimAtom::LiquidityPool(a)] if a.amount_sold == FROM_POOL && a.amount_bought == 10 * XLM
    ));
    assert!(out.written(&classic::offer_key(&id(2), 3)).is_none());
    // Too little arrives.
    let out = run(&world, by_1(send_xlm(10 * XLM, FROM_POOL + 1)));
    assert_eq!(
        out.ops(),
        [OperationResult::OpInner(
            OperationResultTr::PathPaymentStrictSend(PathPaymentStrictSendResult::UnderDestmin)
        )]
    );

    // The book asks one for one: the book is better.
    let mut world = market(&[sells_usd(2, 3, 100 * XLM, (1, 1))]);
    add_pool(&mut world, 1_000 * XLM, 1_000 * XLM);
    let out = run(&world, by_1(send_xlm(10 * XLM, 1)));
    let s = sent(&out);
    assert_eq!(taken(&s.offers), [(3, 10 * XLM, 10 * XLM)]);
    // An offer trades with other offers only.
    let out = run(&world, by_1(sell(Asset::Native, usd(), XLM, (1, 1), 0)));
    assert_eq!(taken(&success(&out).offers_claimed), [(3, XLM, XLM)]);
}

#[test]
fn a_record_without_its_order_book_says_so() {
    let world = market(&[]);
    let view = world.view();
    let unrecorded = MainnetCopy::recorded(LEDGER, []).with_books(crate::books::Source::Unrecorded);
    let view = View::new(view.overlay().clone(), Arc::new(unrecorded), false);
    let why = view.book(&(usd(), Asset::Native)).unwrap_err();
    assert!(why.to_string().contains("not in the network's records"));
}

/// The best offers on a list can all be gone by the time Twin reads them.
/// The ones after them still trade.
#[test]
fn a_taker_looks_past_offers_that_are_gone() {
    let mut world = market(&[sells_usd(2, 900, 10 * XLM, (1, 1))]);
    world.gone = (1..=60)
        .map(|n| sells_usd(2, n, 10 * XLM, (1, 2)))
        .collect();
    let out = run(&world, by_1(receive_usd(XLM, XLM)));
    let PathPaymentStrictReceiveResult::Success(s) = received(&out) else {
        panic!("{:?}", received(&out))
    };
    assert_eq!(taken(&s.offers), [(900, XLM, XLM)]);
}
