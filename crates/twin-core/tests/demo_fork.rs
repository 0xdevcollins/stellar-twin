//! The fork of mainnet that `make demo` runs on, continued with no network.
//! It fails if a change means the shipped recording can no longer be read;
//! scripts/record-demo.sh then makes a new one.

use stellar_twin_core::state::{Mark, SEQUENCE_OFFSET};
use stellar_twin_core::xdr::{
    AccountId, ContractDataDurability, LedgerKey, LedgerKeyAccount, LedgerKeyContractData,
    PublicKey, ScVal, Uint256,
};
use stellar_twin_core::{Twin, TwinConfig};

/// Blend Fixed v2.1, the pool the demo liquidates in.
const POOL: &str = "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO";

fn demo() -> Twin {
    Twin::fork(TwinConfig {
        // Nothing listens there: an attempt to use the network would fail.
        upstream_url: "http://127.0.0.1:9".into(),
        strict: false,
        allow_real_keys: false,
        sequence_offset: SEQUENCE_OFFSET,
        follow: true,
        cache: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/../../demo/mainnet.json.gz").into()),
        offline: true,
    })
    .unwrap()
}

#[test]
fn the_recorded_fork_continues_offline() {
    let twin = demo();
    let instance = LedgerKey::ContractData(LedgerKeyContractData {
        contract: POOL.parse().unwrap(),
        key: ScVal::LedgerKeyContractInstance,
        durability: ContractDataDurability::Persistent,
    });
    let nobody = LedgerKey::Account(LedgerKeyAccount {
        account_id: AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([7; 32]))),
    });

    let found = twin.ledger_entries(&[instance, nobody]).unwrap();
    let instance = found[0].as_ref().expect("the pool is in the recording");
    assert!(matches!(instance.mark, Mark::Exact | Mark::Recovered));
    assert!(found[1].is_none());

    let info = twin.info().unwrap();
    assert_eq!(info["offline"], true);
    assert_eq!(info["upstream"], serde_json::Value::Null);
    assert_eq!(info["notInCache"], 1, "what is not recorded is counted");
    assert_eq!(info["latestLedger"], info["forkLedger"]);
    // The recording shows recovery at work: mainnet had moved on.
    assert!(info["marks"]["recovered"].as_u64().unwrap() > 0);
}
