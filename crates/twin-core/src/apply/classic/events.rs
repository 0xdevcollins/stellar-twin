//! The CAP-67 events stellar-core emits for classic operations
//! (OpEventManager).

use super::entries::issuer_of;
use super::Env;
use crate::chain::sha256;
use crate::XDR_LIMITS;
use anyhow::Result;
use soroban_env_host::xdr::{
    AccountId, Asset, ClaimAtom, ContractEvent, ContractEventBody, ContractEventType,
    ContractEventV0, ContractId, ContractIdPreimage, ExtensionPoint, Hash, HashIdPreimage,
    HashIdPreimageContractId, Int128Parts, Memo, MuxedAccount, MuxedEd25519Account, PublicKey,
    ScAddress, ScBytes, ScMap, ScMapEntry, ScString, ScSymbol, ScVal, WriteXdr,
};

/// The Stellar Asset Contract of `asset`, which its events are attributed
/// to.
pub fn asset_contract(network_id: [u8; 32], asset: &Asset) -> Result<ContractId> {
    let preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
        network_id: Hash(network_id),
        contract_id_preimage: ContractIdPreimage::Asset(asset.clone()),
    });
    Ok(ContractId(Hash(sha256(&preimage.to_xdr(XDR_LIMITS)?))))
}

/// The asset's SEP-11 name: `native`, or its code and issuer.
fn sep11(asset: &Asset) -> String {
    let (code, issuer): (&[u8], _) = match asset {
        Asset::Native => return "native".to_string(),
        Asset::CreditAlphanum4(a) => (&a.asset_code.0, &a.issuer),
        Asset::CreditAlphanum12(a) => (&a.asset_code.0, &a.issuer),
    };
    let code: Vec<u8> = code.iter().copied().take_while(|b| *b != 0).collect();
    format!("{}:{issuer}", String::from_utf8_lossy(&code))
}

fn name(asset: &Asset) -> Result<ScVal> {
    Ok(ScVal::String(ScString(sep11(asset).try_into()?)))
}

pub fn muxed_address(account: &MuxedAccount) -> ScAddress {
    match account {
        MuxedAccount::Ed25519(k) => {
            ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(k.clone())))
        }
        MuxedAccount::MuxedEd25519(m) => ScAddress::MuxedAccount(MuxedEd25519Account {
            id: m.id,
            ed25519: m.ed25519.clone(),
        }),
    }
}

/// The address as an event topic shows it: without a muxed ID.
fn topic_address(address: &ScAddress) -> ScVal {
    ScVal::Address(match address {
        ScAddress::MuxedAccount(m) => ScAddress::Account(AccountId(
            PublicKey::PublicKeyTypeEd25519(m.ed25519.clone()),
        )),
        other => other.clone(),
    })
}

fn is_account(address: &ScAddress, id: &AccountId) -> bool {
    match address {
        ScAddress::Account(a) => a == id,
        ScAddress::MuxedAccount(m) => {
            AccountId(PublicKey::PublicKeyTypeEd25519(m.ed25519.clone())) == *id
        }
        _ => false,
    }
}

fn amount_val(amount: i64) -> ScVal {
    ScVal::I128(Int128Parts {
        hi: if amount < 0 { -1 } else { 0 },
        lo: amount as u64,
    })
}

pub fn symbol(s: &str) -> Result<ScVal> {
    Ok(ScVal::Symbol(ScSymbol(s.try_into()?)))
}

/// What a transfer or mint carries (getPossibleMuxedData): the amount, or,
/// when the recipient is a muxed account or the transaction has a memo, a
/// map of the amount and the muxed ID or memo.
fn transfer_data(to: &ScAddress, amount: i64, memo: &Memo) -> Result<ScVal> {
    let id = match (to, memo) {
        (ScAddress::MuxedAccount(m), _) => ScVal::U64(m.id),
        (ScAddress::Account(_), Memo::Text(t)) => ScVal::String(ScString(t.to_vec().try_into()?)),
        (ScAddress::Account(_), Memo::Id(id)) => ScVal::U64(*id),
        (ScAddress::Account(_), Memo::Hash(h) | Memo::Return(h)) => {
            ScVal::Bytes(ScBytes(h.0.to_vec().try_into()?))
        }
        _ => return Ok(amount_val(amount)),
    };
    let entries = vec![
        ScMapEntry {
            key: symbol("amount")?,
            val: amount_val(amount),
        },
        ScMapEntry {
            key: symbol("to_muxed_id")?,
            val: id,
        },
    ];
    Ok(ScVal::Map(Some(ScMap(entries.try_into()?))))
}

/// The event for `amount` of `asset` moving from one address to another
/// (eventForTransferWithIssuerCheck): a mint when the issuer pays, a burn
/// when the issuer is paid, a transfer otherwise. It carries the muxed ID or
/// memo only if `named`.
pub fn transfer(
    env: &Env,
    asset: &Asset,
    from: &ScAddress,
    to: &ScAddress,
    amount: i64,
    named: bool,
) -> Result<ContractEvent> {
    let data = if named {
        transfer_data(to, amount, env.memo)?
    } else {
        amount_val(amount)
    };
    let issuer = issuer_of(asset);
    let from_issuer = issuer.is_some_and(|i| is_account(from, i));
    let to_issuer = issuer.is_some_and(|i| is_account(to, i));
    let name = name(asset)?;
    let (topics, data) = if from_issuer && !to_issuer {
        (vec![symbol("mint")?, topic_address(to), name], data)
    } else if to_issuer && !from_issuer {
        (
            vec![symbol("burn")?, topic_address(from), name],
            amount_val(amount),
        )
    } else {
        (
            vec![
                symbol("transfer")?,
                topic_address(from),
                topic_address(to),
                name,
            ],
            data,
        )
    };
    event(env, asset, topics, data)
}

/// The issuer taking `amount` of `asset` back from an address.
pub fn clawback(env: &Env, asset: &Asset, from: &ScAddress, amount: i64) -> Result<ContractEvent> {
    let topics = vec![symbol("clawback")?, topic_address(from), name(asset)?];
    event(env, asset, topics, amount_val(amount))
}

/// What a pool held for the asset's own issuer, which nobody holds now.
pub fn burn(env: &Env, asset: &Asset, from: &ScAddress, amount: i64) -> Result<ContractEvent> {
    let topics = vec![symbol("burn")?, topic_address(from), name(asset)?];
    event(env, asset, topics, amount_val(amount))
}

/// The issuer allowing an account to use its trustline, or no longer.
pub fn set_authorized(
    env: &Env,
    asset: &Asset,
    account: &AccountId,
    authorized: bool,
) -> Result<ContractEvent> {
    let account = ScVal::Address(ScAddress::Account(account.clone()));
    let topics = vec![symbol("set_authorized")?, account, name(asset)?];
    event(env, asset, topics, ScVal::Bool(authorized))
}

fn event(env: &Env, asset: &Asset, topics: Vec<ScVal>, data: ScVal) -> Result<ContractEvent> {
    Ok(ContractEvent {
        ext: ExtensionPoint::V0,
        contract_id: Some(asset_contract(env.network_id, asset)?),
        type_: ContractEventType::Contract,
        body: ContractEventBody::V0(ContractEventV0 {
            topics: topics.try_into()?,
            data,
        }),
    })
}

/// The two transfers of each trade an operation made (eventsForClaimAtoms).
pub fn trades(
    env: &Env,
    source: &ScAddress,
    atoms: &[ClaimAtom],
    out: &mut Vec<ContractEvent>,
) -> Result<()> {
    for atom in atoms {
        let (other, sold, amount_sold, bought, amount_bought) = match atom {
            ClaimAtom::OrderBook(a) => (
                ScAddress::Account(a.seller_id.clone()),
                &a.asset_sold,
                a.amount_sold,
                &a.asset_bought,
                a.amount_bought,
            ),
            ClaimAtom::LiquidityPool(a) => (
                ScAddress::LiquidityPool(a.liquidity_pool_id.clone()),
                &a.asset_sold,
                a.amount_sold,
                &a.asset_bought,
                a.amount_bought,
            ),
            // Only before protocol 18.
            ClaimAtom::V0(_) => continue,
        };
        out.push(transfer(env, bought, source, &other, amount_bought, false)?);
        out.push(transfer(env, sold, &other, source, amount_sold, false)?);
    }
    Ok(())
}
