//! Transactions on the recorded fork of `make demo`, so with no network: one
//! that a contract authorizes.

use serde_json::{json, Value};
use stellar_twin_core::simulate::simulate;
use stellar_twin_core::state::SEQUENCE_OFFSET;
use stellar_twin_core::xdr::{
    AccountId, HostFunction, Int128Parts, InvokeContractArgs, InvokeHostFunctionOp,
    LedgerEntryData, LedgerKey, LedgerKeyAccount, Limits, Memo, Operation, OperationBody,
    Preconditions, ReadXdr, ScAddress, ScSymbol, ScVal, SequenceNumber, SorobanAuthorizationEntry,
    SorobanTransactionData, Transaction, TransactionEnvelope, TransactionExt, TransactionMeta,
    TransactionResult, TransactionV1Envelope, WriteXdr,
};
use stellar_twin_core::{SendOutcome, Twin, TwinConfig};

const RECORDING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../demo/mainnet.json.gz");

/// Blend's main pool. It has no `__check_auth`, and holds XLM.
const POOL: &str = "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO";
const XLM: &str = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";
/// A mainnet account in the recording: the admin of the oracle.
const SENDER: &str = "GCJ2RDQLOVNOYBD2LELEGEVIDZ3LRLPHGANVOFJZXTUQHKHVZX2LMRFB";

fn config() -> TwinConfig {
    TwinConfig {
        upstream_url: "http://127.0.0.1:9".into(),
        strict: false,
        allow_real_keys: false,
        sequence_offset: SEQUENCE_OFFSET,
        follow: true,
        cache: Some(RECORDING.into()),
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
    let key = LedgerKey::Account(LedgerKeyAccount {
        account_id: sender.clone(),
    });
    let found = twin.ledger_entries(&[key]).unwrap();
    let LedgerEntryData::Account(account) = &found[0].as_ref().unwrap().entry.data else {
        panic!("not an account")
    };
    let args = [
        ScVal::Address(ScAddress::Contract(POOL.parse().unwrap())),
        ScVal::Address(ScAddress::Account(sender.clone())),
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
    let operation = Operation {
        source_account: None,
        body: OperationBody::InvokeHostFunction(call),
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
