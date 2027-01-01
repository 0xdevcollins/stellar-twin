//! Checking and applying classic transactions on an in-memory ledger.

use super::frame::Frame;
use super::modules::Modules;
use super::validate::{self, account_key, Context};
use super::{apply, classic, Closed, Closing};
use crate::horizon::Listed;
use crate::network::Settings;
use crate::state::{MainnetCopy, Mark, Overlay, StoredEntry, View};
use ed25519_dalek::{Signer as _, SigningKey};
use soroban_env_host::xdr::*;
use std::collections::BTreeSet;
use std::sync::Arc;

mod accounts;
mod balances;
mod trading;

const NETWORK: [u8; 32] = [7; 32];
const LEDGER: u32 = 1_000;
const CLOSE: u64 = 1_700_000_000;
const BASE_FEE: u32 = 100;
const RESERVE: u32 = 5_000_000;
const SEQ: i64 = (990 << 32) + 7;
const XLM: i64 = 10_000_000;

// Accounts: 1 and 2 hold funds, 3 issues USD, 4 does not exist, 5
// sponsors, 6 issues an asset but does not exist.
fn key(n: u8) -> SigningKey {
    SigningKey::from_bytes(&[n; 32])
}

fn id(n: u8) -> AccountId {
    AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
        key(n).verifying_key().to_bytes(),
    )))
}

fn muxed(n: u8) -> MuxedAccount {
    MuxedAccount::Ed25519(Uint256(key(n).verifying_key().to_bytes()))
}

fn asset(issuer: u8) -> Asset {
    Asset::CreditAlphanum4(AlphaNum4 {
        asset_code: AssetCode4(*b"USD\0"),
        issuer: id(issuer),
    })
}

fn usd() -> Asset {
    asset(3)
}

fn tl_key(n: u8, a: &Asset) -> LedgerKey {
    classic::trustline_key(&id(n), a)
}

fn settings() -> Settings {
    Settings {
        config: Default::default(),
        compute: Default::default(),
        ledger_cost: Default::default(),
        ledger_cost_ext: Default::default(),
        events: Default::default(),
        bandwidth: Default::default(),
        archival: Default::default(),
        max_contract_size: 0,
        max_contract_data_key_size: 0,
        max_contract_data_entry_size: 0,
        frozen_keys: Vec::new(),
        freeze_bypass_txs: Vec::new(),
        live_state_size: 0,
    }
}

fn account(n: u8, balance: i64) -> AccountEntry {
    AccountEntry {
        account_id: id(n),
        balance,
        seq_num: SequenceNumber(SEQ),
        num_sub_entries: 0,
        inflation_dest: None,
        flags: 0,
        home_domain: Default::default(),
        thresholds: Thresholds([1, 0, 0, 0]),
        signers: Default::default(),
        ext: AccountEntryExt::V0,
    }
}

fn line(n: u8, a: &Asset, balance: i64, limit: i64, flags: u32) -> TrustLineEntry {
    let LedgerKey::Trustline(k) = tl_key(n, a) else {
        unreachable!()
    };
    TrustLineEntry {
        account_id: id(n),
        asset: k.asset,
        balance,
        limit,
        flags,
        ext: TrustLineEntryExt::V0,
    }
}

/// The ledger before the transaction. Every account, trustline and pool key
/// the tests can read is in the overlay, absent if not set. Reading any other
/// is an error.
struct World {
    overlay: Overlay,
    /// Entries of the copy underneath, as if the network had them.
    network: Vec<LedgerEntry>,
    /// Offers that a list names, and the network no longer has.
    gone: Vec<OfferEntry>,
    /// What Twin adds to the sequence numbers of accounts it copies.
    offset: i64,
}

impl World {
    /// Accounts 1 and 2 with 100 XLM each, and the USD issuer 3.
    fn new() -> Self {
        let mut w = World {
            overlay: Overlay::new(),
            network: Vec::new(),
            gone: Vec::new(),
            offset: 0,
        };
        w.set_account(account(1, 100 * XLM));
        w.set_account(account(2, 100 * XLM));
        w.set_account(account(3, 100 * XLM));
        w
    }

    fn set(&mut self, key: LedgerKey, data: LedgerEntryData, ext: LedgerEntryExt) {
        let entry = LedgerEntry {
            last_modified_ledger_seq: 900,
            data,
            ext,
        };
        self.overlay.insert(
            key,
            Some(StoredEntry {
                entry: Arc::new(entry),
                live_until: None,
                mark: Mark::Exact,
            }),
        );
    }

    fn set_account(&mut self, a: AccountEntry) {
        let key = account_key(&a.account_id);
        self.set(key, LedgerEntryData::Account(a), LedgerEntryExt::V0);
    }

    fn set_line(&mut self, l: TrustLineEntry) {
        let key = LedgerKey::Trustline(LedgerKeyTrustLine {
            account_id: l.account_id.clone(),
            asset: l.asset.clone(),
        });
        self.set(key, LedgerEntryData::Trustline(l), LedgerEntryExt::V0);
    }

    fn edit_account(&mut self, n: u8, f: impl FnOnce(&mut AccountEntry)) {
        let key = account_key(&id(n));
        let mut a = match &self.overlay.get(&key).unwrap().as_ref().unwrap().entry.data {
            LedgerEntryData::Account(a) => a.clone(),
            _ => unreachable!(),
        };
        f(&mut a);
        self.set_account(a);
    }

    fn view(&self) -> View {
        let mut overlay = self.overlay.clone();
        let pool = pool_id();
        let mut keys = vec![LedgerKey::LiquidityPool(LedgerKeyLiquidityPool {
            liquidity_pool_id: pool.clone(),
        })];
        for n in 1..=9 {
            keys.extend([account_key(&id(n)), share_key(n, &pool)]);
            keys.extend([3, 6].map(|issuer| tl_key(n, &asset(issuer))));
        }
        for k in keys {
            if !overlay.contains_key(&k) {
                overlay.insert(k, None);
            }
        }
        let network = self.network.iter().map(|e| {
            let stored = StoredEntry {
                entry: Arc::new(e.clone()),
                live_until: None,
                mark: Mark::Exact,
            };
            (e.to_key(), Some(stored))
        });
        let gone = self.gone.iter();
        let gone = gone.map(|o| (classic::offer_key(&o.seller_id, o.offer_id), None));
        let copy = MainnetCopy::recorded(LEDGER, network.chain(gone));
        if let Some(first) = self.gone.first() {
            let pair = (first.selling.clone(), first.buying.clone());
            let mut book = (*copy.book(&pair).unwrap()).clone();
            let listed = self.gone.iter().map(|o| Listed {
                id: o.offer_id,
                seller: o.seller_id.clone(),
                price: o.price.clone(),
                last_modified: LEDGER,
            });
            book.offers = listed.chain(book.offers).collect();
            book.proven = false;
            copy.books().restore([(pair, book)]);
        }
        View::new(overlay, Arc::new(copy), false).with_sequence_offset(self.offset)
    }

    /// The ledger after a transaction, for another account's next one.
    fn after(&self, out: &Out) -> World {
        let mut overlay = self.overlay.clone();
        for (key, entry) in &out.closed().writes {
            overlay.insert(key.clone(), entry.clone());
        }
        World {
            overlay,
            network: self.network.clone(),
            gone: self.gone.clone(),
            offset: self.offset,
        }
    }
}

/// The pool that trades lumens and USD.
fn pool_parameters() -> LiquidityPoolConstantProductParameters {
    LiquidityPoolConstantProductParameters {
        asset_a: Asset::Native,
        asset_b: usd(),
        fee: 30,
    }
}

fn pool_id() -> PoolId {
    let parameters = LiquidityPoolParameters::LiquidityPoolConstantProduct(pool_parameters());
    let xdr = parameters.to_xdr(Limits::none()).unwrap();
    PoolId(Hash(crate::chain::sha256(&xdr)))
}

fn share_key(n: u8, pool: &PoolId) -> LedgerKey {
    LedgerKey::Trustline(LedgerKeyTrustLine {
        account_id: id(n),
        asset: TrustLineAsset::PoolShare(pool.clone()),
    })
}

fn op(body: OperationBody) -> Operation {
    Operation {
        source_account: None,
        body,
    }
}

fn pay(to: u8, a: Asset, amount: i64) -> Operation {
    op(OperationBody::Payment(PaymentOp {
        destination: muxed(to),
        asset: a,
        amount,
    }))
}

fn create(to: u8, starting_balance: i64) -> Operation {
    op(OperationBody::CreateAccount(CreateAccountOp {
        destination: id(to),
        starting_balance,
    }))
}

fn trust(a: &Asset, limit: i64) -> Operation {
    let line = match a {
        Asset::CreditAlphanum4(a) => ChangeTrustAsset::CreditAlphanum4(a.clone()),
        Asset::CreditAlphanum12(a) => ChangeTrustAsset::CreditAlphanum12(a.clone()),
        Asset::Native => ChangeTrustAsset::Native,
    };
    op(OperationBody::ChangeTrust(ChangeTrustOp { line, limit }))
}

fn from(n: u8, mut o: Operation) -> Operation {
    o.source_account = Some(muxed(n));
    o
}

fn tx(source: u8, ops: Vec<Operation>) -> Transaction {
    Transaction {
        source_account: muxed(source),
        fee: BASE_FEE * ops.len() as u32,
        seq_num: SequenceNumber(SEQ + 1),
        cond: Preconditions::None,
        memo: Memo::None,
        operations: ops.try_into().unwrap(),
        ext: TransactionExt::V0,
    }
}

fn sign(n: u8, hash: &[u8; 32]) -> DecoratedSignature {
    let k = key(n);
    let public = k.verifying_key().to_bytes();
    DecoratedSignature {
        hint: SignatureHint(public[28..].try_into().unwrap()),
        signature: Signature(k.sign(hash).to_bytes().to_vec().try_into().unwrap()),
    }
}

fn signed(t: Transaction, signers: &[u8]) -> TransactionEnvelope {
    let unsigned = TransactionEnvelope::Tx(TransactionV1Envelope {
        tx: t.clone(),
        signatures: Default::default(),
    });
    let hash = Frame::new(unsigned, NETWORK).unwrap().hash;
    let signatures: Vec<_> = signers.iter().map(|n| sign(*n, &hash)).collect();
    TransactionEnvelope::Tx(TransactionV1Envelope {
        tx: t,
        signatures: signatures.try_into().unwrap(),
    })
}

fn fee_bump(
    inner: TransactionEnvelope,
    source: u8,
    fee: i64,
    signers: &[u8],
) -> TransactionEnvelope {
    let TransactionEnvelope::Tx(inner) = inner else {
        unreachable!()
    };
    let t = FeeBumpTransaction {
        fee_source: muxed(source),
        fee,
        inner_tx: FeeBumpTransactionInnerTx::Tx(inner),
        ext: FeeBumpTransactionExt::V0,
    };
    let unsigned = TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope {
        tx: t.clone(),
        signatures: Default::default(),
    });
    let hash = Frame::new(unsigned, NETWORK).unwrap().hash;
    let signatures: Vec<_> = signers.iter().map(|n| sign(*n, &hash)).collect();
    TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope {
        tx: t,
        signatures: signatures.try_into().unwrap(),
    })
}

enum Out {
    Rejected(TransactionResult),
    Applied(Box<Closed>),
}

impl Out {
    fn result(&self) -> TransactionResult {
        match self {
            Out::Rejected(r) => r.clone(),
            Out::Applied(c) => {
                TransactionResult::from_xdr(&c.record.result, Limits::none()).unwrap()
            }
        }
    }

    fn closed(&self) -> &Closed {
        match self {
            Out::Applied(c) => c,
            Out::Rejected(r) => panic!("rejected: {r:?}"),
        }
    }

    fn meta(&self) -> TransactionMetaV4 {
        let TransactionMeta::V4(m) =
            TransactionMeta::from_xdr(&self.closed().record.meta, Limits::none()).unwrap()
        else {
            panic!("expected v4 meta")
        };
        m
    }

    /// The entry as the ledger wrote it: `Some(None)` if deleted, `None` if
    /// not written.
    fn written(&self, key: &LedgerKey) -> Option<Option<LedgerEntry>> {
        self.closed()
            .writes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_ref().map(|e| (*e.entry).clone()))
    }

    fn account(&self, n: u8) -> AccountEntry {
        match self.written(&account_key(&id(n))).flatten().unwrap().data {
            LedgerEntryData::Account(a) => a,
            _ => unreachable!(),
        }
    }

    fn line(&self, n: u8, a: &Asset) -> TrustLineEntry {
        match self.written(&tl_key(n, a)).flatten().unwrap().data {
            LedgerEntryData::Trustline(l) => l,
            _ => unreachable!(),
        }
    }

    /// The operation results of a (possibly fee-bumped) transaction.
    fn ops(&self) -> Vec<OperationResult> {
        inner_ops(&self.result().result)
    }

    fn events(&self) -> Vec<ContractEvent> {
        self.meta()
            .operations
            .iter()
            .flat_map(|m| m.events.to_vec())
            .collect()
    }
}

fn inner_ops(r: &TransactionResultResult) -> Vec<OperationResult> {
    use InnerTransactionResultResult as I;
    match r {
        TransactionResultResult::TxSuccess(r) | TransactionResultResult::TxFailed(r) => r.to_vec(),
        TransactionResultResult::TxFeeBumpInnerSuccess(p)
        | TransactionResultResult::TxFeeBumpInnerFailed(p) => match &p.result.result {
            I::TxSuccess(r) | I::TxFailed(r) => r.to_vec(),
            other => panic!("inner result {other:?}"),
        },
        other => panic!("result {other:?}"),
    }
}

fn run_as(world: &World, env: TransactionEnvelope, impersonating: &[u8]) -> Out {
    try_run(world, env, impersonating).unwrap()
}

fn try_run(world: &World, env: TransactionEnvelope, impersonating: &[u8]) -> anyhow::Result<Out> {
    let view = world.view();
    let settings = settings();
    let frame = Frame::new(env, NETWORK).unwrap();
    let impersonating: BTreeSet<AccountId> = impersonating.iter().map(|n| id(*n)).collect();
    let cx = Context {
        view: &view,
        settings: &settings,
        ledger_seq: LEDGER + 1,
        close_time: CLOSE,
        base_fee: BASE_FEE,
        base_reserve: RESERVE,
        pool_flags: 0,
        impersonating: &impersonating,
    };
    let checked = match validate::check(&frame, &cx)? {
        Ok(c) => c,
        Err(rejection) => return Ok(Out::Rejected(rejection.result)),
    };
    let header = LedgerHeader {
        ledger_version: 23,
        ledger_seq: LEDGER,
        base_fee: BASE_FEE,
        base_reserve: RESERVE,
        ..Default::default()
    };
    let modules = Modules::new().unwrap();
    let closed = apply(
        &frame,
        &checked,
        &view,
        &settings,
        Closing {
            parent: &header,
            parent_hash: [1; 32],
            close_time: CLOSE,
            network_id: NETWORK,
            modules: &modules,
            impersonation: None,
            placement: None,
        },
    )?;
    Ok(Out::Applied(Box::new(closed)))
}

fn run(world: &World, env: TransactionEnvelope) -> Out {
    run_as(world, env, &[])
}

fn ca(r: CreateAccountResult) -> OperationResult {
    OperationResult::OpInner(OperationResultTr::CreateAccount(r))
}

fn pr(r: PaymentResult) -> OperationResult {
    OperationResult::OpInner(OperationResultTr::Payment(r))
}

fn ct(r: ChangeTrustResult) -> OperationResult {
    OperationResult::OpInner(OperationResultTr::ChangeTrust(r))
}

fn topics(e: &ContractEvent) -> Vec<ScVal> {
    let ContractEventBody::V0(b) = &e.body;
    b.topics.to_vec()
}

fn data(e: &ContractEvent) -> ScVal {
    let ContractEventBody::V0(b) = &e.body;
    b.data.clone()
}

fn sym(s: &str) -> ScVal {
    ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
}

fn addr(n: u8) -> ScVal {
    ScVal::Address(ScAddress::Account(id(n)))
}

fn amount(v: i64) -> ScVal {
    ScVal::I128(Int128Parts {
        hi: 0,
        lo: v as u64,
    })
}

fn usd_name() -> ScVal {
    ScVal::String(ScString(format!("USD:{}", id(3)).try_into().unwrap()))
}

fn kinds(changes: &LedgerEntryChanges) -> Vec<&'static str> {
    changes
        .iter()
        .map(|c| match c {
            LedgerEntryChange::State(_) => "state",
            LedgerEntryChange::Updated(_) => "updated",
            LedgerEntryChange::Created(_) => "created",
            LedgerEntryChange::Removed(_) => "removed",
            LedgerEntryChange::Restored(_) => "restored",
        })
        .collect()
}

#[test]
fn create_account_moves_lumens_and_records_meta() {
    let world = World::new();
    let out = run(&world, signed(tx(1, vec![create(4, 20 * XLM)]), &[1]));
    let r = out.result();
    assert_eq!(r.fee_charged, 100);
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Success)]);

    let created = out.account(4);
    assert_eq!(created.balance, 20 * XLM);
    assert_eq!(created.seq_num, SequenceNumber(i64::from(LEDGER + 1) << 32));
    assert_eq!(created.thresholds, Thresholds([1, 0, 0, 0]));
    assert_eq!(created.ext, AccountEntryExt::V0);
    assert_eq!(out.account(1).balance, 100 * XLM - 100 - 20 * XLM);

    let meta = out.meta();
    assert_eq!(kinds(&meta.tx_changes_before), ["state", "updated"]);
    assert_eq!(meta.operations.len(), 1);
    assert_eq!(
        kinds(&meta.operations[0].changes),
        ["state", "updated", "created"]
    );
    let LedgerEntryChange::Updated(src) = &meta.operations[0].changes[1] else {
        unreachable!()
    };
    assert_eq!(src.last_modified_ledger_seq, LEDGER + 1);
    assert!(meta.soroban_meta.is_none());
    assert!(meta.tx_changes_after.is_empty());
    assert!(meta.diagnostic_events.is_empty());
    assert_eq!(meta.events.len(), 1);
    assert_eq!(meta.events[0].stage, TransactionEventStage::BeforeAllTxs);

    let events = out.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].contract_id,
        Some(classic::asset_contract(NETWORK, &Asset::Native).unwrap())
    );
    assert_eq!(
        topics(&events[0]),
        vec![
            sym("transfer"),
            addr(1),
            addr(4),
            ScVal::String(ScString("native".try_into().unwrap()))
        ]
    );
    assert_eq!(data(&events[0]), amount(20 * XLM));

    let record = &out.closed().record;
    assert!(record.successful);
    assert_eq!(record.contract_events.len(), 1);
    assert_eq!(record.contract_events[0].len(), 1);
    assert!(record.diagnostic_events.is_empty());
}

#[test]
fn create_account_failures() {
    let mut world = World::new();
    let out = run(&world, signed(tx(1, vec![create(2, 20 * XLM)]), &[1]));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::AlreadyExist)]);
    assert!(out.meta().operations.is_empty());
    assert!(out.closed().record.contract_events.is_empty());

    let out = run(
        &world,
        signed(tx(1, vec![create(4, 2 * RESERVE as i64 - 1)]), &[1]),
    );
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::LowReserve)]);

    let out = run(&world, signed(tx(1, vec![create(4, 99 * XLM)]), &[1]));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Underfunded)]);

    // Rejected before applying: nothing is charged.
    let out = run(&world, signed(tx(1, vec![create(4, -1)]), &[1]));
    assert!(matches!(out, Out::Rejected(_)));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Malformed)]);
    let out = run(&world, signed(tx(1, vec![create(1, XLM)]), &[1]));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Malformed)]);

    // Selling liabilities and sponsorships count against what is free.
    world.edit_account(1, |a| {
        a.ext = AccountEntryExt::V1(AccountEntryExtensionV1 {
            liabilities: Liabilities {
                buying: 0,
                selling: 50 * XLM,
            },
            ext: AccountEntryExtensionV1Ext::V0,
        })
    });
    let out = run(&world, signed(tx(1, vec![create(4, 49 * XLM)]), &[1]));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Underfunded)]);
    let out = run(&world, signed(tx(1, vec![create(4, 48 * XLM)]), &[1]));
    assert_eq!(out.ops(), vec![ca(CreateAccountResult::Success)]);
}

#[test]
fn native_payment_and_its_failures() {
    let world = World::new();
    let out = run(
        &world,
        signed(tx(1, vec![pay(2, Asset::Native, 10 * XLM)]), &[1]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    assert_eq!(out.account(2).balance, 110 * XLM);
    assert_eq!(out.account(1).balance, 90 * XLM - 100);
    // The destination is credited before the source is debited.
    let meta = out.meta();
    let keys: Vec<_> = meta.operations[0]
        .changes
        .iter()
        .filter_map(|c| match c {
            LedgerEntryChange::State(e) => Some(e.data.clone()),
            _ => None,
        })
        .map(|d| match d {
            LedgerEntryData::Account(a) => a.account_id,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(keys, vec![id(2), id(1)]);

    // Everything above the reserve, after the fee, can be sent.
    let free = 100 * XLM - 100 - 2 * i64::from(RESERVE);
    let out = run(
        &world,
        signed(tx(1, vec![pay(2, Asset::Native, free + 1)]), &[1]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::Underfunded)]);
    let out = run(
        &world,
        signed(tx(1, vec![pay(2, Asset::Native, free)]), &[1]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);

    let out = run(
        &world,
        signed(tx(1, vec![pay(4, Asset::Native, XLM)]), &[1]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::NoDestination)]);

    let out = run(&world, signed(tx(1, vec![pay(2, Asset::Native, 0)]), &[1]));
    assert!(matches!(out, Out::Rejected(_)));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Malformed)]);

    // Paying oneself lumens changes nothing but still emits a transfer.
    let out = run(
        &world,
        signed(tx(1, vec![pay(1, Asset::Native, XLM)]), &[1]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    assert!(out.meta().operations[0].changes.is_empty());
    assert_eq!(topics(&out.events()[0])[0], sym("transfer"));
}

#[test]
fn issuer_mints_and_burns_without_a_trustline() {
    let mut world = World::new();
    world.set_line(line(2, &usd(), 0, 1_000, 1));
    let out = run(&world, signed(tx(3, vec![pay(2, usd(), 50)]), &[3]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    assert_eq!(out.line(2, &usd()).balance, 50);
    // Only the holder's trustline changes; the issuer has none.
    assert_eq!(
        kinds(&out.meta().operations[0].changes),
        ["state", "updated"]
    );
    let e = &out.events()[0];
    assert_eq!(
        e.contract_id,
        Some(classic::asset_contract(NETWORK, &usd()).unwrap())
    );
    assert_eq!(topics(e), vec![sym("mint"), addr(2), usd_name()]);
    assert_eq!(data(e), amount(50));

    world.set_line(line(2, &usd(), 50, 1_000, 1));
    let out = run(&world, signed(tx(2, vec![pay(3, usd(), 20)]), &[2]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    assert_eq!(out.line(2, &usd()).balance, 30);
    let e = &out.events()[0];
    assert_eq!(topics(e), vec![sym("burn"), addr(2), usd_name()]);
    assert_eq!(data(e), amount(20));

    // Paying an issuer back needs no issuer account.
    world.set_line(line(2, &asset(6), 50, 1_000, 1));
    let out = run(&world, signed(tx(2, vec![pay(6, asset(6), 20)]), &[2]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
}

#[test]
fn credit_payment_between_holders_and_its_failures() {
    let mut world = World::new();
    world.set_line(line(1, &usd(), 100, 1_000, 1));
    world.set_line(line(2, &usd(), 0, 1_000, 1));
    let out = run(&world, signed(tx(1, vec![pay(2, usd(), 60)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    assert_eq!(out.line(1, &usd()).balance, 40);
    assert_eq!(out.line(2, &usd()).balance, 60);
    let e = &out.events()[0];
    assert_eq!(
        topics(e),
        vec![sym("transfer"), addr(1), addr(2), usd_name()]
    );

    let out = run(&world, signed(tx(1, vec![pay(2, usd(), 101)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::Underfunded)]);

    world.set_line(line(2, &usd(), 0, 50, 1));
    let out = run(&world, signed(tx(1, vec![pay(2, usd(), 60)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::LineFull)]);

    world.set_line(line(2, &usd(), 0, 1_000, 0));
    let out = run(&world, signed(tx(1, vec![pay(2, usd(), 60)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::NotAuthorized)]);

    world.set_line(line(2, &usd(), 0, 1_000, 1));
    world.set_line(line(1, &usd(), 100, 1_000, 2));
    let out = run(&world, signed(tx(1, vec![pay(2, usd(), 60)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::SrcNotAuthorized)]);

    // Account 4 does not exist; 1 and 2 hold no line to asset 6.
    let out = run(&world, signed(tx(1, vec![pay(4, usd(), 1)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::NoDestination)]);
    let out = run(&world, signed(tx(1, vec![pay(2, asset(6), 1)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::NoTrust)]);
    world.set_line(line(2, &asset(6), 0, 1_000, 1));
    let out = run(&world, signed(tx(1, vec![pay(2, asset(6), 1)]), &[1]));
    assert_eq!(out.ops(), vec![pr(PaymentResult::SrcNoTrust)]);
}

#[test]
fn transfers_carry_the_memo_or_muxed_id() {
    let world = World::new();
    let mut t = tx(1, vec![pay(2, Asset::Native, 10)]);
    t.memo = Memo::Text("hi".try_into().unwrap());
    let out = run(&world, signed(t, &[1]));
    let map = |id: ScVal| {
        ScVal::Map(Some(ScMap(
            vec![
                ScMapEntry {
                    key: sym("amount"),
                    val: amount(10),
                },
                ScMapEntry {
                    key: sym("to_muxed_id"),
                    val: id,
                },
            ]
            .try_into()
            .unwrap(),
        )))
    };
    assert_eq!(
        data(&out.events()[0]),
        map(ScVal::String(ScString("hi".try_into().unwrap())))
    );

    let mut t = tx(1, vec![]);
    let Asset::Native = Asset::Native else {
        unreachable!()
    };
    t.operations = vec![op(OperationBody::Payment(PaymentOp {
        destination: MuxedAccount::MuxedEd25519(MuxedAccountMed25519 {
            id: 77,
            ed25519: Uint256(key(2).verifying_key().to_bytes()),
        }),
        asset: Asset::Native,
        amount: 10,
    }))]
    .try_into()
    .unwrap();
    t.fee = BASE_FEE;
    let out = run(&world, signed(t, &[1]));
    let e = &out.events()[0];
    // The topic drops the muxed ID; the data carries it.
    assert_eq!(topics(e)[2], addr(2));
    assert_eq!(data(e), map(ScVal::U64(77)));
}

#[test]
fn change_trust_creates_updates_and_deletes_lines() {
    let mut world = World::new();
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 1_000)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Success)]);
    let l = out.line(1, &usd());
    assert_eq!((l.balance, l.limit, l.flags), (0, 1_000, 1));
    assert_eq!(out.account(1).num_sub_entries, 1);
    assert_eq!(
        kinds(&out.meta().operations[0].changes),
        ["state", "updated", "created"]
    );
    assert!(out.events().is_empty());
    assert_eq!(
        out.closed().record.contract_events,
        vec![Vec::<Vec<u8>>::new()]
    );

    // An issuer requiring authorization leaves the line unauthorized; one
    // with clawback enabled marks it.
    world.edit_account(3, |a| a.flags = 0x1 | 0x2 | 0x8);
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 1_000)]), &[1]));
    assert_eq!(out.line(1, &usd()).flags, 0x4);
    world.edit_account(3, |a| a.flags = 0x2);
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 1_000)]), &[1]));
    assert_eq!(out.line(1, &usd()).flags, 0x1);

    let out = run(&world, signed(tx(1, vec![trust(&asset(6), 1_000)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::NoIssuer)]);
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 0)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::InvalidLimit)]);

    // Changing the limit touches only the line.
    world.set_line(line(1, &usd(), 50, 1_000, 1));
    world.edit_account(1, |a| a.num_sub_entries = 1);
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 500)]), &[1]));
    assert_eq!(out.line(1, &usd()).limit, 500);
    assert_eq!(
        kinds(&out.meta().operations[0].changes),
        ["state", "updated"]
    );
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 49)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::InvalidLimit)]);

    // A limit of 0 deletes an empty line and frees its reserve.
    world.set_line(line(1, &usd(), 0, 1_000, 1));
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 0)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Success)]);
    assert_eq!(out.written(&tl_key(1, &usd())), Some(None));
    assert_eq!(out.account(1).num_sub_entries, 0);
    assert_eq!(
        kinds(&out.meta().operations[0].changes),
        ["state", "removed", "state", "updated"]
    );

    // Rules checked before applying.
    let out = run(&world, signed(tx(3, vec![trust(&usd(), 1_000)]), &[3]));
    assert!(matches!(out, Out::Rejected(_)));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Malformed)]);
    let out = run(
        &world,
        signed(tx(1, vec![trust(&Asset::Native, 1_000)]), &[1]),
    );
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Malformed)]);
    let out = run(&world, signed(tx(1, vec![trust(&usd(), -1)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Malformed)]);
}

#[test]
fn change_trust_reserve_and_subentry_limits() {
    let mut world = World::new();
    // Exactly the reserve plus the fee: nothing left for a subentry.
    world.set_account(account(1, 2 * i64::from(RESERVE) + 100));
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 1_000)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::LowReserve)]);

    world.set_account(AccountEntry {
        num_sub_entries: 1_000,
        ..account(1, 10_000 * XLM)
    });
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 1_000)]), &[1]));
    assert_eq!(out.ops(), vec![OperationResult::OpTooManySubentries]);
}

#[test]
fn deleting_a_sponsored_line_releases_the_sponsor() {
    let mut world = World::new();
    let v2 = |sponsoring, sponsored| {
        AccountEntryExt::V1(AccountEntryExtensionV1 {
            liabilities: Liabilities {
                buying: 0,
                selling: 0,
            },
            ext: AccountEntryExtensionV1Ext::V2(AccountEntryExtensionV2 {
                num_sponsored: sponsored,
                num_sponsoring: sponsoring,
                signer_sponsoring_i_ds: Default::default(),
                ext: AccountEntryExtensionV2Ext::V0,
            }),
        })
    };
    world.set_account(AccountEntry {
        num_sub_entries: 1,
        ext: v2(0, 1),
        ..account(1, 100 * XLM)
    });
    world.set_account(AccountEntry {
        ext: v2(1, 0),
        ..account(5, 100 * XLM)
    });
    let l = line(1, &usd(), 0, 1_000, 1);
    world.set(
        tl_key(1, &usd()),
        LedgerEntryData::Trustline(l),
        LedgerEntryExt::V1(LedgerEntryExtensionV1 {
            sponsoring_id: SponsorshipDescriptor(Some(id(5))),
            ext: LedgerEntryExtensionV1Ext::V0,
        }),
    );
    let out = run(&world, signed(tx(1, vec![trust(&usd(), 0)]), &[1]));
    assert_eq!(out.ops(), vec![ct(ChangeTrustResult::Success)]);
    let counts = |a: AccountEntry| match a.ext {
        AccountEntryExt::V1(AccountEntryExtensionV1 {
            ext: AccountEntryExtensionV1Ext::V2(v2),
            ..
        }) => (a.num_sub_entries, v2.num_sponsoring, v2.num_sponsored),
        _ => panic!("no v2 extension"),
    };
    assert_eq!(counts(out.account(1)), (0, 0, 0));
    assert_eq!(counts(out.account(5)), (0, 0, 0));
    assert_eq!(
        kinds(&out.meta().operations[0].changes),
        ["state", "removed", "state", "updated", "state", "updated"]
    );
}

#[test]
fn a_failed_operation_fails_the_transaction_but_later_ones_still_run() {
    let world = World::new();
    let t = tx(
        1,
        vec![
            create(4, 20 * XLM),
            pay(2, Asset::Native, 1_000 * XLM),
            pay(2, Asset::Native, XLM),
        ],
    );
    let out = run(&world, signed(t, &[1]));
    assert!(matches!(
        out.result().result,
        TransactionResultResult::TxFailed(_)
    ));
    assert_eq!(
        out.ops(),
        vec![
            ca(CreateAccountResult::Success),
            pr(PaymentResult::Underfunded),
            pr(PaymentResult::Success),
        ]
    );
    assert_eq!(out.result().fee_charged, 300);
    let meta = out.meta();
    assert!(meta.operations.is_empty());
    assert_eq!(kinds(&meta.tx_changes_before), ["state", "updated"]);
    // Only the fee and the sequence number stick.
    assert_eq!(out.written(&account_key(&id(4))), None);
    assert_eq!(out.written(&account_key(&id(2))), None);
    let source = out.account(1);
    assert_eq!(source.balance, 100 * XLM - 300);
    assert_eq!(source.seq_num, SequenceNumber(SEQ + 1));
    assert!(out.closed().record.contract_events.is_empty());
}

#[test]
fn an_operation_can_use_an_account_created_before_it() {
    let world = World::new();
    let t = tx(1, vec![create(4, 20 * XLM), from(4, trust(&usd(), 1_000))]);
    let out = run(&world, signed(t.clone(), &[1, 4]));
    assert_eq!(
        out.ops(),
        vec![
            ca(CreateAccountResult::Success),
            ct(ChangeTrustResult::Success)
        ]
    );
    assert_eq!(out.meta().operations.len(), 2);
    assert_eq!(out.closed().record.contract_events.len(), 2);
    assert_eq!(out.account(4).num_sub_entries, 1);

    // The new account must still sign for its operation.
    let out = run(&world, signed(t, &[1]));
    assert_eq!(
        out.ops(),
        vec![ca(CreateAccountResult::Success), OperationResult::OpBadAuth]
    );
}

#[test]
fn fees_count_every_operation() {
    let world = World::new();
    let two = || vec![pay(2, Asset::Native, 1), pay(2, Asset::Native, 1)];
    let mut t = tx(1, two());
    t.fee = 199;
    let out = run(&world, signed(t, &[1]));
    assert_eq!(
        out.result().result,
        TransactionResultResult::TxInsufficientFee
    );
    assert_eq!(out.result().fee_charged, 200);

    // A bid above the minimum is charged only the base fee per operation.
    let mut t = tx(1, two());
    t.fee = 1_000;
    let out = run(&world, signed(t, &[1]));
    assert_eq!(out.result().fee_charged, 200);

    // Soroban data on a classic transaction is malformed.
    let mut t = tx(1, two());
    t.ext = TransactionExt::V1(SorobanTransactionData {
        ext: SorobanTransactionDataExt::V0,
        resources: Default::default(),
        resource_fee: 0,
    });
    let out = run(&world, signed(t, &[1]));
    assert_eq!(out.result().result, TransactionResultResult::TxMalformed);
    assert_eq!(out.result().fee_charged, 200);
}

#[test]
fn a_fee_bump_counts_one_more_operation() {
    let world = World::new();
    let mut t = tx(1, vec![pay(2, Asset::Native, 1), pay(2, Asset::Native, 1)]);
    t.fee = 400;
    let inner = signed(t, &[1]);

    let out = run(&world, fee_bump(inner.clone(), 2, 299, &[2]));
    assert_eq!(
        out.result().result,
        TransactionResultResult::TxInsufficientFee
    );
    assert_eq!(out.result().fee_charged, 300);

    // 500 over three operations is a lower rate than 400 over two: the
    // result says 600 would do.
    let out = run(&world, fee_bump(inner.clone(), 2, 500, &[2]));
    assert_eq!(
        out.result().result,
        TransactionResultResult::TxInsufficientFee
    );
    assert_eq!(out.result().fee_charged, 600);

    let out = run(&world, fee_bump(inner, 2, 600, &[2]));
    assert!(matches!(
        out.result().result,
        TransactionResultResult::TxFeeBumpInnerSuccess(_)
    ));
    assert_eq!(out.result().fee_charged, 300);
    assert_eq!(out.account(2).balance, 100 * XLM - 300 + 2);
    assert_eq!(out.meta().operations.len(), 2);
}

#[test]
fn signatures_follow_operation_thresholds() {
    let mut world = World::new();
    // Medium threshold 2: the master key's weight 1 is enough for the
    // transaction (low) but not its payment (medium).
    world.edit_account(1, |a| a.thresholds = Thresholds([1, 0, 2, 0]));
    let out = run(&world, signed(tx(1, vec![pay(2, Asset::Native, 1)]), &[1]));
    assert!(matches!(out, Out::Rejected(_)));
    assert_eq!(out.ops(), vec![OperationResult::OpBadAuth]);

    // A second key of weight 1 makes up the medium threshold.
    world.edit_account(1, |a| {
        a.signers = vec![Signer {
            key: SignerKey::Ed25519(Uint256(key(2).verifying_key().to_bytes())),
            weight: 1,
        }]
        .try_into()
        .unwrap()
    });
    let out = run(
        &world,
        signed(tx(1, vec![pay(2, Asset::Native, 1)]), &[1, 2]),
    );
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);

    // A signature nothing needed is extra.
    let out = run(
        &world,
        signed(tx(1, vec![pay(2, Asset::Native, 1)]), &[1, 2, 3]),
    );
    assert_eq!(out.result().result, TransactionResultResult::TxBadAuthExtra);
}

#[test]
fn impersonated_accounts_need_no_signature() {
    let world = World::new();
    let t = || tx(1, vec![pay(2, Asset::Native, XLM)]);
    let out = run(&world, signed(t(), &[]));
    assert_eq!(out.result().result, TransactionResultResult::TxBadAuth);

    let out = run_as(&world, signed(t(), &[]), &[1]);
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);
    // Fees and sequence numbers are unchanged by it.
    assert_eq!(out.result().fee_charged, 100);
    assert_eq!(out.account(1).seq_num, SequenceNumber(SEQ + 1));

    // A signature present is still checked, and one not needed is extra.
    let out = run_as(&world, signed(t(), &[1]), &[1]);
    assert_eq!(out.result().result, TransactionResultResult::TxBadAuthExtra);

    // An impersonated operation source.
    let t2 = || tx(1, vec![from(2, pay(1, Asset::Native, XLM))]);
    let out = run(&world, signed(t2(), &[1]));
    assert_eq!(out.ops(), vec![OperationResult::OpBadAuth]);
    let out = run_as(&world, signed(t2(), &[1]), &[2]);
    assert_eq!(out.ops(), vec![pr(PaymentResult::Success)]);

    // An operation source that does not exist yet.
    let t3 = tx(1, vec![create(4, 20 * XLM), from(4, trust(&usd(), 1))]);
    let out = run_as(&world, signed(t3, &[1]), &[4]);
    assert_eq!(out.ops()[1], ct(ChangeTrustResult::Success));

    // A fee bump's fee source.
    let inner = signed(t(), &[1]);
    let out = run(&world, fee_bump(inner.clone(), 2, 200, &[]));
    assert_eq!(out.result().result, TransactionResultResult::TxBadAuth);
    let out = run_as(&world, fee_bump(inner, 2, 200, &[]), &[2]);
    assert!(matches!(
        out.result().result,
        TransactionResultResult::TxFeeBumpInnerSuccess(_)
    ));
}

#[test]
fn checks_stop_at_the_first_failing_operation() {
    let world = World::new();
    let t = tx(
        1,
        vec![
            pay(2, Asset::Native, 1),
            pay(2, Asset::Native, 0),
            create(1, XLM),
        ],
    );
    let out = run(&world, signed(t, &[1]));
    assert!(matches!(out, Out::Rejected(_)));
    // The ones after it keep the result every operation starts with.
    assert_eq!(
        out.ops(),
        vec![
            pr(PaymentResult::Success),
            pr(PaymentResult::Malformed),
            ca(CreateAccountResult::Success),
        ]
    );
    assert_eq!(out.result().fee_charged, 300);
}

#[test]
fn a_v0_envelope_is_taken_as_v1() {
    let t = tx(1, vec![pay(2, Asset::Native, 1)]);
    let v0 = TransactionEnvelope::TxV0(TransactionV0Envelope {
        tx: TransactionV0 {
            source_account_ed25519: Uint256(key(1).verifying_key().to_bytes()),
            fee: t.fee,
            seq_num: t.seq_num.clone(),
            time_bounds: None,
            memo: Memo::None,
            operations: t.operations.clone(),
            ext: TransactionV0Ext::V0,
        },
        signatures: Default::default(),
    });
    let hash = v0.hash(NETWORK).unwrap();
    let frame = Frame::new(v0, NETWORK).unwrap();
    assert!(matches!(frame.envelope, TransactionEnvelope::Tx(_)));
    assert_eq!(frame.hash, hash);
    assert_eq!(frame.tx, t);
}
