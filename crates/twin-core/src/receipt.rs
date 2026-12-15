//! Receipts: a bundle's hashes, as the receipts contract
//! (`contracts/receipts`) stores them.

use crate::bundle::Hashes;
use crate::upstream::Upstream;
use crate::XDR_LIMITS;
use anyhow::{anyhow, bail, Context, Result};
use soroban_env_host::xdr::{
    ContractDataDurability, ContractId, LedgerEntryData, LedgerKey, LedgerKeyContractData,
    ScAddress, ScMap, ScSymbol, ScVal, ScVec, WriteXdr,
};
use std::str::FromStr;

/// A receipt read from the contract, and who posted it when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Where its poster says the bundle is.
    pub bundle: String,
    pub fork_ledger: u32,
    pub hashes: Hashes,
    pub twin_version: String,
    pub poster: String,
    pub ledger: u32,
}

/// Reads receipt `id` of `contract` from the network `rpc` serves.
pub fn read(rpc: &Upstream, contract: &str, id: u32) -> Result<Receipt> {
    let contract = ContractId::from_str(contract)
        .map_err(|_| anyhow!("{contract:?} is not a contract address (C...)"))?;
    let key = LedgerKey::ContractData(LedgerKeyContractData {
        contract: ScAddress::Contract(contract.clone()),
        key: ScVal::Vec(Some(ScVec(
            vec![symbol("Receipt")?, ScVal::U32(id)].try_into()?,
        ))),
        durability: ContractDataDurability::Persistent,
    });
    let reply = rpc.ledger_entries(&[key.to_xdr_base64(XDR_LIMITS)?])?;
    let Some(raw) = reply.entries.iter().flatten().next() else {
        bail!("{} has no receipt {id} in contract {contract}", rpc.url());
    };
    let (_, stored) = crate::state::decode(raw)?;
    let LedgerEntryData::ContractData(data) = &stored.entry.data else {
        bail!("{} returned an entry that is not contract data", rpc.url());
    };
    of(&data.val).with_context(|| format!("receipt {id} in contract {contract}"))
}

fn symbol(name: &str) -> Result<ScVal> {
    Ok(ScVal::Symbol(ScSymbol(name.try_into()?)))
}

/// Decodes the contract's `Posted` value.
fn of(value: &ScVal) -> Result<Receipt> {
    let receipt = field(value, "receipt")?;
    let text = |name| match field(receipt, name)? {
        ScVal::String(s) => Ok(s.to_utf8_string()?),
        _ => Err(anyhow!("{name} is not a string")),
    };
    let hash = |name| match field(receipt, name)? {
        ScVal::Bytes(b) => Ok(hex::encode(b.as_slice())),
        _ => Err(anyhow!("{name} is not bytes")),
    };
    let number = |value, name| match field(value, name)? {
        ScVal::U32(n) => Ok(*n),
        _ => Err(anyhow!("{name} is not a u32")),
    };
    Ok(Receipt {
        bundle: text("bundle")?,
        fork_ledger: number(receipt, "fork_ledger")?,
        hashes: Hashes {
            state: hash("state")?,
            transactions: hash("transactions")?,
            results: hash("results")?,
        },
        twin_version: text("twin_version")?,
        poster: match field(value, "poster")? {
            ScVal::Address(a) => a.to_string(),
            _ => bail!("poster is not an address"),
        },
        ledger: number(value, "ledger")?,
    })
}

fn field<'a>(value: &'a ScVal, name: &str) -> Result<&'a ScVal> {
    let ScVal::Map(Some(ScMap(map))) = value else {
        bail!("not a map");
    };
    map.iter()
        .find(|e| matches!(&e.key, ScVal::Symbol(s) if s.0.as_slice() == name.as_bytes()))
        .map(|e| &e.val)
        .ok_or_else(|| anyhow!("no {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{ScBytes, ScMapEntry, ScString};

    fn map(fields: Vec<(&str, ScVal)>) -> ScVal {
        let entry = |(name, val)| ScMapEntry {
            key: symbol(name).unwrap(),
            val,
        };
        let entries: Vec<_> = fields.into_iter().map(entry).collect();
        ScVal::Map(Some(ScMap(entries.try_into().unwrap())))
    }

    #[test]
    fn decodes_what_the_contract_stores() {
        let text = |s: &str| ScVal::String(ScString(s.try_into().unwrap()));
        let hash = |n| ScVal::Bytes(ScBytes(vec![n; 32].try_into().unwrap()));
        let poster = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
        let posted = |receipt| {
            map(vec![
                ("ledger", ScVal::U32(7)),
                (
                    "poster",
                    ScVal::Address(ScAddress::from_str(poster).unwrap()),
                ),
                ("receipt", receipt),
            ])
        };
        let value = posted(map(vec![
            ("bundle", text("https://example.com/b.json")),
            ("fork_ledger", ScVal::U32(66)),
            ("results", hash(3)),
            ("state", hash(1)),
            ("transactions", hash(2)),
            ("twin_version", text("0.1.0")),
        ]));
        assert_eq!(
            of(&value).unwrap(),
            Receipt {
                bundle: "https://example.com/b.json".into(),
                fork_ledger: 66,
                hashes: Hashes {
                    state: "01".repeat(32),
                    transactions: "02".repeat(32),
                    results: "03".repeat(32),
                },
                twin_version: "0.1.0".into(),
                poster: poster.into(),
                ledger: 7,
            }
        );
        assert!(of(&posted(map(vec![]))).is_err());
        assert!(of(&ScVal::Void).is_err());
    }
}
