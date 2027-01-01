//! Replays a recorded rehearsal, with no network: a real Blend liquidation on
//! mainnet state, after a 40% price drop (scripts/price-drop.sh). It runs the
//! checks, the host, fees and meta end to end, so a change to any of them
//! that alters a result fails here.

use stellar_twin_core::bundle::{Bundle, Step};
use stellar_twin_core::xdr::{
    ClaimAtom, ManageBuyOfferResult, OperationResult, OperationResultTr,
    PathPaymentStrictReceiveResult, PathPaymentStrictSendResult, ReadXdr, TransactionEnvelope,
    TransactionResultResult,
};
use stellar_twin_core::XDR_LIMITS;

fn liquidation() -> Bundle {
    serde_json::from_str(include_str!("../../../receipts/blend-liquidation.json")).unwrap()
}

#[test]
fn a_recorded_liquidation_replays_to_the_same_results() {
    let bundle = liquidation();
    let replay = bundle.replay().unwrap();
    assert_eq!(replay.outcomes.len(), 3);
    assert_eq!(replay.outcomes, bundle.results);
}

/// Ten transactions of 1 January 2027 on a fork of mainnet: offers, and
/// path payments through its order books and liquidity pools, among others.
/// The bundle has the offers they met, as they were.
#[test]
fn recorded_trades_replay_to_the_same_results() {
    let bundle: Bundle = serde_json::from_str(include_str!("data/trades.json")).unwrap();
    let replay = bundle.replay().unwrap();
    assert_eq!(replay.outcomes.len(), 10);
    assert_eq!(replay.outcomes, bundle.results);
    let (mut offers, mut pools) = (0, 0);
    for outcome in &replay.outcomes {
        let meta = outcome.decode().unwrap();
        let TransactionResultResult::TxSuccess(ops) = meta.result.result.result else {
            continue;
        };
        for op in ops.iter() {
            use OperationResultTr as R;
            let atoms = match op {
                OperationResult::OpInner(R::PathPaymentStrictSend(
                    PathPaymentStrictSendResult::Success(s),
                )) => &s.offers,
                OperationResult::OpInner(R::PathPaymentStrictReceive(
                    PathPaymentStrictReceiveResult::Success(s),
                )) => &s.offers,
                OperationResult::OpInner(R::ManageBuyOffer(ManageBuyOfferResult::Success(s))) => {
                    &s.offers_claimed
                }
                _ => continue,
            };
            for atom in atoms.iter() {
                match atom {
                    ClaimAtom::LiquidityPool(_) => pools += 1,
                    _ => offers += 1,
                }
            }
        }
    }
    assert!(offers > 0 && pools > 0, "{offers} offers, {pools} pools");
}

/// Receipt 1 on testnet names this file and holds these hashes, and a receipt
/// cannot be changed. If this fails, put the file back.
#[test]
fn the_bundle_is_still_the_one_receipt_1_names() {
    let bundle = liquidation();
    let hashes = bundle.hashes().unwrap();
    assert_eq!(bundle.state.fork_ledger, 66006431);
    assert_eq!(bundle.twin_version, "0.1.0");
    assert_eq!(
        hashes.state,
        "021d8d98515fdfdcdac4012eb591db021a001a3b4873f6d08056c78e033fc747"
    );
    assert_eq!(
        hashes.transactions,
        "60a8e9788aa88e6ffff2fea9f44bb1887e1acf1cab74f999395aa735573389b4"
    );
    assert_eq!(
        hashes.results,
        "535343cb6f4a05616db077460b4bed86100ad67fed92ac9f1b9a5546e1ae7569"
    );
}

#[test]
fn bundles_hold_no_signatures() {
    let mut transactions = 0;
    for step in liquidation().transactions {
        let Step::Transaction { envelope, .. } = step else {
            continue;
        };
        let envelope = TransactionEnvelope::from_xdr_base64(envelope, XDR_LIMITS).unwrap();
        let TransactionEnvelope::Tx(envelope) = envelope else {
            panic!("not a plain transaction")
        };
        assert!(envelope.signatures.is_empty());
        transactions += 1;
    }
    assert_eq!(transactions, 3);
}

#[test]
fn a_change_to_any_part_shows() {
    let original = liquidation();
    let hashes = original.hashes().unwrap();

    // Less time passes before the auction is filled.
    let mut sooner = original.clone();
    for step in &mut sooner.transactions {
        if let Step::Close { ledger, .. } = step {
            *ledger -= 100;
        }
    }
    let changed = sooner.hashes().unwrap();
    assert_ne!(changed.transactions, hashes.transactions);
    assert_eq!(changed.state, hashes.state);
    let same = match sooner.replay() {
        Ok(replay) => replay.outcomes == original.results,
        Err(_) => false,
    };
    assert!(!same);

    // An entry goes missing.
    let mut missing = original.clone();
    missing.state.entries.pop();
    assert_ne!(missing.hashes().unwrap().state, hashes.state);
    assert!(missing.replay().is_err());
}
