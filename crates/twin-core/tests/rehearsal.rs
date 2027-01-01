//! Transactions on the recorded fork of `make demo`, so with no network: one
//! that a contract authorizes, and what is left of it when Twin stops.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use stellar_twin_core::apply::frame::Frame;
use stellar_twin_core::bundle::{Bundle, Step};
use stellar_twin_core::cache::load;
use stellar_twin_core::cheats::instance_key;
use stellar_twin_core::impersonate::code_hash;
use stellar_twin_core::simulate::simulate;
use stellar_twin_core::state::{StoredEntry, SEQUENCE_OFFSET};
use stellar_twin_core::xdr::{
    AccountId, AlphaNum4, Asset, AssetCode4, HostFunction, Int128Parts, InvokeContractArgs,
    InvokeHostFunctionOp, LedgerEntryData, LedgerKey, LedgerKeyAccount, LedgerKeyContractCode,
    Limits, Memo, Operation, OperationBody, PathPaymentStrictSendOp, Preconditions, PublicKey,
    ReadXdr, ScAddress, ScSymbol, ScVal, SequenceNumber, SetOptionsOp, Signer, SignerKey,
    SorobanAuthorizationEntry, SorobanTransactionData, Transaction, TransactionEnvelope,
    TransactionExt, TransactionMeta, TransactionResult, TransactionV1Envelope, Uint256, WriteXdr,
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

/// What the simulation of a contract call returns: the authorizations it
/// needs, its resources and its resource fee.
fn simulated(
    twin: &Twin,
    envelope: &TransactionEnvelope,
) -> (Vec<SorobanAuthorizationEntry>, SorobanTransactionData, u32) {
    let params = json!({"transaction": envelope.to_xdr_base64(Limits::none()).unwrap()});
    let answer = simulate(twin, &serde_json::from_value(params).unwrap());
    assert_eq!(answer["error"], Value::Null);
    let auth = answer["results"][0]["auth"].as_array().unwrap();
    let auth: Vec<_> = auth
        .iter()
        .map(|a| SorobanAuthorizationEntry::from_xdr_base64(a.as_str().unwrap(), Limits::none()))
        .collect::<Result<_, _>>()
        .unwrap();
    let data = answer["transactionData"].as_str().unwrap();
    let data = SorobanTransactionData::from_xdr_base64(data, Limits::none()).unwrap();
    let fee = answer["minResourceFee"].as_str().unwrap().parse().unwrap();
    (auth, data, fee)
}

/// What a wallet does: simulate, then send what the simulation returned.
fn rehearse(twin: &Twin) -> ([u8; 32], String) {
    let envelope = transfer(twin, 100, vec![], TransactionExt::V0);
    let (auth, data, fee) = simulated(twin, &envelope);
    assert_eq!(auth.len(), 1);
    let ext = TransactionExt::V1(data);
    send(twin, transfer(twin, fee + 100, auth, ext))
}

/// Sends a transaction. Returns its hash and how it ended.
fn send(twin: &Twin, envelope: TransactionEnvelope) -> ([u8; 32], String) {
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

/// The entry of `contract`'s instance, and of the code it runs.
fn instance_and_code(twin: &Twin, contract: &str) -> [(LedgerKey, StoredEntry); 2] {
    let read = |key: LedgerKey| {
        let found = twin.ledger_entries(std::slice::from_ref(&key)).unwrap();
        (key, found[0].clone().unwrap())
    };
    let contract = contract.parse().unwrap();
    let instance = read(instance_key(&contract));
    let hash = code_hash(&contract, Some(&instance.1.entry)).unwrap();
    let code = read(LedgerKey::ContractCode(LedgerKeyContractCode { hash }));
    [instance, code]
}

/// The call restores the contract's code first, if that has been archived.
#[test]
fn a_contract_acts_when_its_code_was_archived() {
    let twin = fork(config());
    twin.impersonate(POOL).unwrap();
    let before = instance_and_code(&twin, POOL);
    let expires = before.iter().filter_map(|(_, e)| e.live_until).max();
    twin.warp(&stellar_twin_core::cheats::WarpTo {
        ledger: expires.map(|l| l + 1),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(rehearse(&twin).1, "TxSuccess");
    // The code is live again, and the contract's own.
    let after = instance_and_code(&twin, POOL);
    assert!(after[1].1.live_until > before[1].1.live_until);
    assert_eq!(after[1].1.entry.data, before[1].1.entry.data);
}

/// A signer that stands for one transaction goes when that transaction runs,
/// also if it calls a contract and another account pays for it.
#[test]
fn a_contract_call_uses_up_the_one_time_signer_of_its_source() {
    let twin = fork(config());
    let caller = ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
        ed25519_dalek::SigningKey::from_bytes(&[9; 32])
            .verifying_key()
            .to_bytes(),
    ))))
    .to_string();
    twin.friendbot(&caller).unwrap();
    twin.impersonate(&caller).unwrap();
    let caller_id: AccountId = caller.parse().unwrap();
    let from_caller = |body, later: i64, fee, ext| {
        let mut envelope = from_sender(&twin, fee, body, ext);
        let TransactionEnvelope::Tx(v1) = &mut envelope else {
            unreachable!()
        };
        v1.tx.seq_num.0 += later;
        let mut operation = v1.tx.operations[0].clone();
        operation.source_account = Some(caller_id.clone().into());
        v1.tx.operations = vec![operation].try_into().unwrap();
        envelope
    };
    let args = [
        ScVal::Address(caller.parse().unwrap()),
        ScVal::Address(SENDER.parse().unwrap()),
        ScVal::I128(Int128Parts { hi: 0, lo: 5 }),
    ];
    let call = |auth: Vec<SorobanAuthorizationEntry>| {
        OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
            host_function: HostFunction::InvokeContract(InvokeContractArgs {
                contract_address: ScAddress::Contract(XLM.parse().unwrap()),
                function_name: ScSymbol("transfer".try_into().unwrap()),
                args: args.to_vec().try_into().unwrap(),
            }),
            auth: auth.try_into().unwrap(),
        })
    };
    let (auth, mut data, fee) = simulated(
        &twin,
        &from_caller(call(vec![]), 0, 100, TransactionExt::V0),
    );
    // The signer makes the caller's account entry larger.
    data.resources.disk_read_bytes += 200;
    data.resources.write_bytes += 200;
    data.resource_fee += 1_000_000;
    let call = from_caller(call(auth), 1, fee + 1_000_100, TransactionExt::V1(data));
    let hash = Frame::new(call.clone(), twin.network_id()).unwrap().hash;
    let add_signer = OperationBody::SetOptions(SetOptionsOp {
        inflation_dest: None,
        clear_flags: None,
        set_flags: None,
        master_weight: None,
        low_threshold: None,
        med_threshold: None,
        high_threshold: None,
        home_domain: None,
        signer: Some(Signer {
            key: SignerKey::PreAuthTx(Uint256(hash)),
            weight: 1,
        }),
    });
    let signers = || {
        let key = LedgerKey::Account(LedgerKeyAccount {
            account_id: caller_id.clone(),
        });
        let found = twin.ledger_entries(&[key]).unwrap();
        match &found[0].as_ref().unwrap().entry.data {
            LedgerEntryData::Account(a) => (a.signers.len(), a.num_sub_entries),
            _ => unreachable!(),
        }
    };
    let add_signer = from_caller(add_signer, 0, 100, TransactionExt::V0);
    assert_eq!(send(&twin, add_signer).1, "TxSuccess");
    assert_eq!(signers(), (1, 1));
    assert_eq!(send(&twin, call).1, "TxSuccess");
    assert_eq!(signers(), (0, 0));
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
    // It holds signed transactions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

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

/// The sender buys USDC for 1 XLM.
fn swap(twin: &Twin) -> TransactionEnvelope {
    let issuer: AccountId = USDC_ISSUER.parse().unwrap();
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
    from_sender(twin, 100, swap, TransactionExt::V0)
}

/// The recording has no order books. A trade then finds no offers, and what
/// it did cannot be passed on as proof of anything.
#[test]
fn a_trade_without_a_known_order_book_cannot_be_bundled() {
    let twin = fork(config());
    let missing = || twin.info().unwrap()["notInCache"].as_u64().unwrap();
    let before = missing();
    let sent = twin.send_transaction(swap(&twin));
    assert!(matches!(sent.unwrap(), SendOutcome::Pending { .. }));
    assert!(missing() > before);
    let refusal = twin.bundle().err().unwrap().to_string();
    let book = format!("USDC:{USDC_ISSUER} for native");
    assert!(refusal.contains(&book), "{refusal}");
    assert_eq!(twin.info().unwrap()["unprovenBooks"], json!([book]));
}

/// What an offline Twin never read says nothing about the network, so a state
/// file leaves it out, and a later Twin asks the network for it.
#[test]
fn a_state_file_leaves_out_what_was_never_read() {
    let folder = Folder::new("never-read");
    let state = folder.file("twin.json.gz");
    let twin = fork(with_state(&state));
    let key = LedgerKey::Account(LedgerKeyAccount {
        account_id: AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([5; 32]))),
    });
    assert!(twin.ledger_entries(std::slice::from_ref(&key)).unwrap()[0].is_none());
    twin.save_cache().unwrap();
    drop(twin);
    let saved = load(&state).unwrap().unwrap();
    assert!(!saved.entries.is_empty());
    assert!(saved.entries.iter().all(|kept| kept.key != key));
}

/// A reader of a bundle is told which order books it asks them to believe.
#[test]
fn a_bundle_names_the_order_books_it_trades_on() {
    let twin = fork(config());
    let receipt = include_str!("../../../receipts/blend-liquidation.json");
    let mut bundle: Bundle = serde_json::from_str(receipt).unwrap();
    assert!(bundle.assumptions().unwrap().books.is_empty());
    for step in &mut bundle.transactions {
        if let Step::Transaction { envelope, .. } = step {
            *envelope = swap(&twin).to_xdr_base64(Limits::none()).unwrap();
        }
    }
    let books = bundle.assumptions().unwrap().books;
    let book = format!("USDC:{USDC_ISSUER} for native");
    assert_eq!(books.into_iter().collect::<Vec<_>>(), [book]);
}
