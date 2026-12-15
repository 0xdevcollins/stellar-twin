//! The twin_* cheat methods: parameters in, Twin's answer out.
//!
//! Contract values (storage keys and values) are accepted as base64 XDR
//! strings or as the JSON the stellar CLI prints (`stellar xdr decode
//! --type ScVal`), so scripts can write `{"symbol": "Admin"}`.

use crate::{parse, RpcError};
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use stellar_twin_core::cheats::WarpTo;
use stellar_twin_core::xdr::{ReadXdr, ScVal};
use stellar_twin_core::{Twin, XDR_LIMITS};

/// Runs cheat method `method`, or returns None if there is no such method.
pub fn dispatch(twin: &Twin, method: &str, params: Value) -> Option<Result<Value, RpcError>> {
    let failed = |e: anyhow::Error| RpcError::invalid_params(format!("{e:#}"));
    Some(match method {
        "twin_setLedgerEntry" => (|| {
            let p: SetLedgerEntry = parse(params)?;
            twin.set_ledger_entry(&p.xdr, p.live_until_ledger_seq)
                .map_err(failed)
        })(),
        "twin_removeLedgerEntry" => (|| {
            let p: KeyParams = parse(params)?;
            twin.remove_ledger_entry(&p.key).map_err(failed)
        })(),
        "twin_setStorage" => (|| {
            let p: SetStorage = parse(params)?;
            let key = sc_val(&p.key, "key")?;
            let value = match &p.value {
                Value::Null => None,
                v => Some(sc_val(v, "value")?),
            };
            twin.set_storage(
                &p.contract,
                key,
                value,
                p.durability.as_deref().unwrap_or("persistent"),
                p.live_until_ledger_seq,
            )
            .map_err(failed)
        })(),
        "twin_setBalance" => (|| {
            let p: SetBalance = parse(params)?;
            let amount = amount(&p.amount)?;
            twin.set_balance(&p.address, p.asset.as_deref().unwrap_or("native"), amount)
                .map_err(failed)
        })(),
        "twin_deal" => (|| {
            let p: Deal = parse(params)?;
            let amount = amount(&p.amount)?;
            twin.deal(&p.token, &p.address, amount, p.adjust_supply)
                .map_err(failed)
        })(),
        "twin_setCode" => (|| {
            let p: SetCode = parse(params)?;
            let wasm = p
                .wasm
                .as_deref()
                .map(|w| base64::engine::general_purpose::STANDARD.decode(w))
                .transpose()
                .map_err(|_| RpcError::invalid_params("wasm must be base64"))?;
            let hash = p
                .wasm_hash
                .as_deref()
                .map(|h| {
                    hex::decode(h)
                        .ok()
                        .and_then(|b| <[u8; 32]>::try_from(b).ok())
                        .ok_or_else(|| RpcError::invalid_params("wasmHash must be 32 bytes, hex"))
                })
                .transpose()?;
            twin.set_code(&p.contract, wasm, hash).map_err(failed)
        })(),
        "twin_mine" => (|| {
            let p: Mine = parse(params)?;
            twin.mine(p.count.unwrap_or(1), p.interval).map_err(failed)
        })(),
        "twin_warp" => (|| {
            let p: Warp = parse(params)?;
            twin.warp(&WarpTo {
                ledger: p.ledger,
                time: p.time,
                ledgers: p.ledgers,
                seconds: p.seconds,
            })
            .map_err(failed)
        })(),
        "twin_snapshot" => Ok(twin.snapshot()),
        "twin_revert" => (|| {
            let p: Revert = parse(params)?;
            let id = match &p.id {
                Value::Number(n) => n.as_u64(),
                Value::String(s) => s.parse().ok(),
                _ => None,
            }
            .ok_or_else(|| RpcError::invalid_params("id must be a snapshot id"))?;
            twin.revert(id).map_err(failed)
        })(),
        "twin_impersonate" => (|| {
            let p: AddressParams = parse(params)?;
            twin.impersonate(&p.address).map_err(failed)
        })(),
        "twin_stopImpersonating" => (|| {
            let p: AddressParams = parse(params)?;
            twin.stop_impersonating(&p.address).map_err(failed)
        })(),
        "twin_trace" => (|| {
            #[derive(Deserialize)]
            struct P {
                hash: String,
            }
            let p: P = parse(params)?;
            match twin.trace(&p.hash).map_err(failed)? {
                Some(trace) => Ok(trace),
                None => Err(RpcError::invalid_params(format!(
                    "Twin has no transaction {}; twin_trace covers transactions sent to this Twin",
                    p.hash
                ))),
            }
        })(),
        "twin_bundle" => twin
            .bundle()
            .map_err(failed)
            .and_then(|b| serde_json::to_value(b).map_err(|e| RpcError::internal(e.to_string()))),
        "twin_drift" => twin
            .drift()
            .map_err(|e| RpcError::internal(format!("{e:#}"))),
        "twin_accounts" => Ok(Value::Array(
            twin.dev_accounts()
                .iter()
                .map(|a| Value::String(a.to_string()))
                .collect(),
        )),
        _ => return None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetLedgerEntry {
    xdr: String,
    #[serde(default)]
    live_until_ledger_seq: Option<u32>,
}

#[derive(Deserialize)]
struct KeyParams {
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetStorage {
    contract: String,
    key: Value,
    #[serde(default)]
    value: Value,
    #[serde(default)]
    durability: Option<String>,
    #[serde(default)]
    live_until_ledger_seq: Option<u32>,
}

#[derive(Deserialize)]
struct SetBalance {
    address: String,
    #[serde(default)]
    asset: Option<String>,
    amount: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Deal {
    token: String,
    address: String,
    amount: Value,
    #[serde(default)]
    adjust_supply: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetCode {
    contract: String,
    #[serde(default)]
    wasm: Option<String>,
    #[serde(default)]
    wasm_hash: Option<String>,
}

#[derive(Deserialize)]
struct Mine {
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct Warp {
    #[serde(default)]
    ledger: Option<u32>,
    #[serde(default)]
    time: Option<u64>,
    #[serde(default)]
    ledgers: Option<u32>,
    #[serde(default)]
    seconds: Option<u64>,
}

#[derive(Deserialize)]
struct Revert {
    id: Value,
}

#[derive(Deserialize)]
struct AddressParams {
    address: String,
}

/// An amount in the asset's smallest unit (stroops for XLM), as a string or
/// a JSON integer.
fn amount(v: &Value) -> Result<i128, RpcError> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_i64().map(i128::from),
        _ => None,
    }
    .ok_or_else(|| {
        RpcError::invalid_params(
            "amount must be an integer in the smallest unit, e.g. \"10000000\"",
        )
    })
}

/// A contract value from base64 XDR or from the stellar CLI's JSON.
fn sc_val(v: &Value, what: &str) -> Result<ScVal, RpcError> {
    match v {
        Value::String(s) => ScVal::from_xdr_base64(s, XDR_LIMITS).map_err(|_| {
            RpcError::invalid_params(format!("{what}: not a base64 ScVal; JSON works too"))
        }),
        other => serde_json::from_value(other.clone()).map_err(|e| {
            RpcError::invalid_params(format!(
                "{what}: not an ScVal ({e}); write it as `stellar xdr decode --type ScVal` prints it"
            ))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stellar_twin_core::xdr::{Int128Parts, ScSymbol, WriteXdr};

    #[test]
    fn reads_values_as_json_or_xdr() {
        let symbol = ScVal::Symbol(ScSymbol("Admin".try_into().unwrap()));
        assert_eq!(sc_val(&json!({"symbol": "Admin"}), "key").unwrap(), symbol);
        let b64 = symbol.to_xdr_base64(XDR_LIMITS).unwrap();
        assert_eq!(sc_val(&json!(b64), "key").unwrap(), symbol);
        let big = sc_val(&json!({"i128": "50000000000000"}), "value").unwrap();
        assert_eq!(
            big,
            ScVal::I128(Int128Parts {
                hi: 0,
                lo: 50_000_000_000_000
            })
        );
    }

    #[test]
    fn reads_amounts() {
        assert_eq!(
            amount(&json!("50000000000000")).unwrap(),
            50_000_000_000_000
        );
        assert_eq!(amount(&json!(7)).unwrap(), 7);
        assert!(amount(&json!("1.5")).is_err());
    }
}
