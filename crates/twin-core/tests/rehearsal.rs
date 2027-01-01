//! Transactions on the recorded fork of `make demo`, so with no network: one
//! that a contract authorizes, and what is left of it when Twin stops.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use stellar_twin_core::simulate::simulate;
use stellar_twin_core::state::SEQUENCE_OFFSET;
use stellar_twin_core::xdr::{
    AccountId, AlphaNum4, Asset, AssetCode4, HostFunction, Int128Parts, InvokeContractArgs,
    InvokeHostFunctionOp, LedgerEntryData, LedgerKey, LedgerKeyAccount, Limits, Memo, Operation,
    OperationBody, PathPaymentStrictSendOp, Preconditions, ReadXdr, ScAddress, ScSymbol, ScVal,
    SequenceNumber, SorobanAuthorizationEntry, SorobanTransactionData, Transaction,
    TransactionEnvelope, TransactionExt, TransactionMeta, TransactionResult, TransactionV1Envelope,
    WriteXdr,
};
use stellar_twin_core::{SendOutcome, Twin, TwinConfig};

const RECORDING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../demo/mainnet.json.gz");

/// Blend's main pool. It has no `__check_auth`, and holds XLM.
const POOL: &str = "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO";
const XLM: &str = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";
/// A mainnet account in the recording: the admin of the oracle.
const SENDER: &str = "GCJ2RDQLOVNOYBD2LELEGEVIDZ3LRLPHGANVOFJZXTUQHKHVZX2LMRFB";
const USDC_ISSUER: &str = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";

fn config() -> TwinConfig {
    TwinConfig {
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

fn fork(config: TwinConfig) -> Twin {
    let twin = Twin::fork(config).unwrap();
    // So that the tests need no signature.
    twin.impersonate(SENDER).unwrap();
    twin
}

/// The pool sends the sender 5 XLM.
fn transfer(
    twin: &Twin,
    fee: u32,
    auth: Vec<SorobanAuthorizationEntry>,
    ext: TransactionExt,
) -> TransactionEnvelope {
    let sender: AccountId = SENDER.parse().unwrap();
    let args = [
        ScVal::Address(ScAddress::Contract(POOL.parse().unwrap())),
        ScVal::Address(ScAddress::Account(sender)),
        ScVal::I128(Int128Parts {
            hi: 0,
            lo: 50_000_000,
        }),
    ];
    let call = InvokeHostFunctionOp {
        host_function: HostFunction::InvokeContract(InvokeContractArgs {
            contract_address: ScAddress::Contract(XLM.parse().unwrap()),
            function_name: ScSymbol("transfer".try_into().unwrap()),
            args: args.to_vec().try_into().unwrap(),
        }),
        auth: auth.try_into().unwrap(),
    };
    from_sender(twin, fee, OperationBody::InvokeHostFunction(call), ext)
}

/// The sender's next transaction, unsigned.
fn from_sender(
    twin: &Twin,
    fee: u32,
    body: OperationBody,
    ext: TransactionExt,
) -> TransactionEnvelope {
    let sender: AccountId = SENDER.parse().unwrap();
    let key = LedgerKey::Account(LedgerKeyAccount {
        account_id: sender.clone(),
    });
    let found = twin.ledger_entries(&[key]).unwrap();
    let LedgerEntryData::Account(account) = &found[0].as_ref().unwrap().entry.data else {
        panic!("not an account")
    };
    let operation = Operation {
        source_account: None,
        body,
    };
    TransactionEnvelope::Tx(TransactionV1Envelope {
        tx: Transaction {
            source_account: sender.into(),
            fee,
            seq_num: SequenceNumber(account.seq_num.0 + 1),
            cond: Preconditions::None,
            memo: Memo::None,
            operations: vec![operation].try_into().unwrap(),
            ext,
        },
        signatures: Default::default(),
    })
}

/// What a wallet does: simulate, then send what the simulation returned.
fn rehearse(twin: &Twin) -> ([u8; 32], String) {
    let envelope = transfer(twin, 100, vec![], TransactionExt::V0);
    let params = json!({"transaction": envelope.to_xdr_base64(Limits::none()).unwrap()});
    let answer = simulate(twin, &serde_json::from_value(params).unwrap());
    assert_eq!(answer["error"], Value::Null);
    let auth = answer["results"][0]["auth"].as_array().unwrap();
    let auth: Vec<_> = auth
        .iter()
        .map(|a| SorobanAuthorizationEntry::from_xdr_base64(a.as_str().unwrap(), Limits::none()))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(auth.len(), 1);
    let data = answer["transactionData"].as_str().unwrap();
    let data = SorobanTransactionData::from_xdr_base64(data, Limits::none()).unwrap();
    let fee: u32 = answer["minResourceFee"].as_str().unwrap().parse().unwrap();
    let envelope = transfer(twin, fee + 100, auth, TransactionExt::V1(data));
    let SendOutcome::Pending { hash, .. } = twin.send_transaction(envelope).unwrap() else {
        panic!("not accepted")
    };
    let result = twin.chain().tx(&hash).unwrap().result.clone();
    let result = TransactionResult::from_xdr(result, Limits::none()).unwrap();
    (hash, result.result.name().to_string())
}

#[test]
fn a_contract_acts_without_its_authorization() {
    let twin = fork(config());
    let snapshot = twin.snapshot()["id"].as_u64().unwrap();
    assert_eq!(rehearse(&twin).1, "TxFailed");
    twin.revert(snapshot).unwrap();

    twin.impersonate(POOL).unwrap();
    let (hash, outcome) = rehearse(&twin);
    assert_eq!(outcome, "TxSuccess");

    // No trace of how it was done reaches the state: no code is written.
    let meta = twin.chain().tx(&hash).unwrap().meta.clone();
    let meta = TransactionMeta::from_xdr(meta, Limits::none()).unwrap();
    let TransactionMeta::V4(meta) = meta else {
        panic!("not a V4 meta")
    };
    assert!(!format!("{:?}", meta.operations).contains("ContractCode"));

    twin.stop_impersonating(POOL).unwrap();
    assert_eq!(rehearse(&twin).1, "TxFailed");
}

#[test]
fn refuses_to_act_as_a_contract_that_cannot_authorize() {
    let twin = fork(config());
    let refused = |address: &str| twin.impersonate(address).unwrap_err().to_string();
    assert!(refused(XLM).contains("a Stellar asset contract"));
    let nobody = ScAddress::Contract(Default::default()).to_string();
    assert!(refused(&nobody).contains("no instance"));
    assert!(refused("M").contains("not an account"));
}

/// A folder of its own for each test.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("twin-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn with_state(state: &Path) -> TwinConfig {
    TwinConfig {
        state: Some(state.into()),
        ..config()
    }
}

/// What a state file holds besides the fork.
fn session_in(state: &Path) -> Value {
    let file = flate2::read::GzDecoder::new(std::fs::File::open(state).unwrap());
    let mut file: Value = serde_json::from_reader(file).unwrap();
    let session = file["session"].take();
    assert_eq!(session["transactions"].as_array().unwrap().len(), 2);
    assert_eq!(session["journal"].as_array().unwrap().len(), 4);
    session
}

#[test]
fn a_twin_continues_where_it_stopped() {
    let folder = Folder::new("state");
    let state = folder.file("twin.json.gz");
    let twin = fork(with_state(&state));
    twin.impersonate(POOL).unwrap();
    let (first, _) = rehearse(&twin);
    twin.warp(&stellar_twin_core::cheats::WarpTo {
        seconds: Some(86_400),
        ..Default::default()
    })
    .unwrap();
    twin.set_balance(SENDER, "native", 7_000_000_000).unwrap();
    let (second, outcome) = rehearse(&twin);
    assert_eq!(outcome, "TxSuccess");
    let latest = twin.ledger();
    let trace = twin.trace(&hex::encode(second)).unwrap();
    twin.save_cache().unwrap();
    let kept = session_in(&state);
    drop(twin);

    // Without the file it was first started from: the new one is enough.
    let again = Twin::fork(TwinConfig {
        cache: None,
        ..with_state(&state)
    })
    .unwrap();
    let now = again.ledger();
    assert_eq!((now.sequence, &now.hash), (latest.sequence, &latest.hash));
    assert_eq!(now.header_xdr, latest.header_xdr);
    // Its clock goes on from the last ledger, a day after the fork.
    assert!(now.now().unwrap() - latest.close_time < 60);
    assert_eq!(session_in(&state), kept);
    assert_eq!(again.trace(&hex::encode(second)).unwrap(), trace);
    assert!(again.chain().tx(&first).is_some());
    // Still acting as both, it goes on from there.
    assert_eq!(rehearse(&again).1, "TxSuccess");
    assert_eq!(again.ledger().sequence, latest.sequence + 1);
}

#[test]
fn a_state_file_and_a_cache_are_not_taken_for_each_other() {
    let folder = Folder::new("mixed-up");
    let refused = |config| format!("{:#}", Twin::fork(config).err().unwrap());
    let recording = with_state(Path::new(RECORDING));
    assert!(refused(recording).contains("pass it as --cache"));

    let state = folder.file("twin.json.gz");
    drop(fork(with_state(&state)));
    let as_cache = TwinConfig {
        cache: Some(state),
        ..config()
    };
    assert!(refused(as_cache).contains("continue it with --state"));
}

/// The recording has no order books. A trade then finds no offers, and what
/// it did cannot be passed on as proof of anything.
#[test]
fn a_trade_without_a_known_order_book_cannot_be_bundled() {
    let twin = fork(config());
    let issuer: AccountId = USDC_ISSUER.parse().unwrap();
    let missing = || twin.info().unwrap()["notInCache"].as_u64().unwrap();
    let before = missing();
    let swap = OperationBody::PathPaymentStrictSend(PathPaymentStrictSendOp {
        send_asset: Asset::Native,
        send_amount: 10_000_000,
        destination: issuer.clone().into(),
        dest_asset: Asset::CreditAlphanum4(AlphaNum4 {
            asset_code: AssetCode4(*b"USDC"),
            issuer,
        }),
        dest_min: 1,
        path: Default::default(),
    });
    let sent = twin.send_transaction(from_sender(&twin, 100, swap, TransactionExt::V0));
    assert!(matches!(sent.unwrap(), SendOutcome::Pending { .. }));
    assert!(missing() > before);
    let refusal = twin.bundle().err().unwrap().to_string();
    assert!(refusal.contains("which offers sold USDC:"), "{refusal}");
}
