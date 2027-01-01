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

const RECORDING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../demo/mainnet.json.gz");

fn config() -> TwinConfig {
    TwinConfig {
        // Nothing listens there: an attempt to use the network would fail.
        upstream_url: "http://127.0.0.1:9".into(),
        strict: false,
        allow_real_keys: false,
        sequence_offset: SEQUENCE_OFFSET,
        follow: true,
        cache: Some(RECORDING.into()),
        state: None,
        horizon: None,
        offline: true,
    }
}

#[test]
fn the_recorded_fork_continues_offline() {
    let twin = Twin::fork(config()).unwrap();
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

/// As a web page starts one: it has the file's bytes, and no disk.
#[test]
fn the_recorded_fork_starts_from_bytes_too() {
    let in_a_page = TwinConfig {
        cache: None,
        ..config()
    };
    let bytes = std::fs::read(RECORDING).unwrap();
    let twin = Twin::from_cache(in_a_page.clone(), &bytes).unwrap();
    let from_disk = Twin::fork(config()).unwrap();
    assert_eq!(twin.fork_ledger().hash, from_disk.fork_ledger().hash);
    let (info, expected) = (twin.info().unwrap(), from_disk.info().unwrap());
    assert_eq!(info["marks"], expected["marks"]);
    assert_eq!(info["absentKeys"], expected["absentKeys"]);
    assert_eq!(info["cache"], serde_json::Value::Null);

    let cut_short = Twin::from_cache(in_a_page, &bytes[..1000]).err().unwrap();
    assert!(format!("{cut_short:#}").contains("this file is not a Twin cache"));
}
