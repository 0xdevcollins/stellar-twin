//! The real-key check.
//!
//! Twin uses mainnet's network passphrase, so a signature made for Twin is
//! a valid mainnet signature. The sequence-number offset stops a whole
//! transaction from being replayed on mainnet, but a Soroban authorization
//! entry carries no sequence number: one signed for Twin by a real key
//! could be submitted on mainnet before it expires. So unless Twin runs
//! with `--allow-real-keys`, it refuses any transaction signed by a key
//! that controls a mainnet account: the key's own account exists on
//! mainnet, or the key is a mainnet signer of the account it signs for.

use super::frame::Frame;
use super::validate::account_key;
use crate::state::MainnetCopy;
use anyhow::Result;
use soroban_env_host::xdr::{
    AccountId, LedgerEntryData, OperationBody, PublicKey, ScAddress, ScVal, SignerKey,
    SorobanAuthorizationEntry, SorobanCredentials, SorobanDelegateSignature, Uint256,
};
use std::collections::BTreeSet;

/// Returns why the transaction is refused, if a real key signed it.
pub fn check(
    frame: &Frame,
    signer_keys: &[[u8; 32]],
    copy: &MainnetCopy,
) -> Result<Option<String>> {
    // Accounts that signatures were made for, and the keys that signed.
    let mut signed_for: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut keys: BTreeSet<[u8; 32]> = signer_keys.iter().copied().collect();
    for id in [frame.source(), frame.fee_source()] {
        signed_for.insert(ed25519(&id));
    }
    for op in frame.operations() {
        signed_for.insert(ed25519(&frame.op_source(op)));
        if let OperationBody::InvokeHostFunction(f) = &op.body {
            for entry in f.auth.iter() {
                auth_keys(entry, &mut signed_for, &mut keys);
            }
        }
    }
    if keys.is_empty() {
        return Ok(None);
    }

    let lookup: Vec<[u8; 32]> = keys.iter().chain(signed_for.iter()).copied().collect();
    let ledger_keys: Vec<_> = lookup.iter().map(|k| account_key(&account(k))).collect();
    let found = copy.get_many(&ledger_keys)?;
    let on_mainnet = |k: &[u8; 32]| {
        lookup
            .iter()
            .position(|l| l == k)
            .and_then(|i| found[i].entry.as_ref())
            .map(|e| e.entry.clone())
    };

    for key in &keys {
        if on_mainnet(key).is_some() {
            return Ok(Some(refusal(key, None)));
        }
        for owner in &signed_for {
            let Some(entry) = on_mainnet(owner) else {
                continue;
            };
            let LedgerEntryData::Account(acc) = &entry.data else {
                continue;
            };
            let is_signer = acc.signers.iter().any(|s| match &s.key {
                SignerKey::Ed25519(Uint256(k)) => k == key,
                SignerKey::Ed25519SignedPayload(p) => p.ed25519.0 == *key,
                _ => false,
            });
            if is_signer {
                return Ok(Some(refusal(key, Some(owner))));
            }
        }
    }
    Ok(None)
}

fn refusal(key: &[u8; 32], owner: Option<&[u8; 32]>) -> String {
    let key_str = account(key).to_string();
    let whose = match owner {
        Some(o) => format!("a signer of mainnet account {}", account(o)),
        None => "the key of an account that exists on mainnet".to_string(),
    };
    format!(
        "Twin refused this transaction: it is signed by {key_str}, {whose}. \
         Twin uses mainnet's network passphrase, so signatures made for Twin could be \
         replayed on mainnet. Sign with a key that has no mainnet account (for example one \
         from `stellar keys generate`, funded by Twin's friendbot), or restart Twin with \
         --allow-real-keys if you accept that risk."
    )
}

fn ed25519(id: &AccountId) -> [u8; 32] {
    let AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(k))) = id;
    *k
}

fn account(key: &[u8; 32]) -> AccountId {
    AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(*key)))
}

/// The keys in a Soroban authorization entry's signatures, and the
/// accounts they sign for.
fn auth_keys(
    entry: &SorobanAuthorizationEntry,
    signed_for: &mut BTreeSet<[u8; 32]>,
    keys: &mut BTreeSet<[u8; 32]>,
) {
    let mut credentials = Vec::new();
    match &entry.credentials {
        SorobanCredentials::SourceAccount => {}
        SorobanCredentials::Address(c) | SorobanCredentials::AddressV2(c) => {
            credentials.push((c.address.clone(), c.signature.clone()))
        }
        SorobanCredentials::AddressWithDelegates(d) => {
            let c = &d.address_credentials;
            credentials.push((c.address.clone(), c.signature.clone()));
            collect_delegates(&d.delegates, &mut credentials);
        }
    }
    for (address, signature) in credentials {
        let ScAddress::Account(id) = &address else {
            // A contract account checks its own signatures; Twin cannot
            // tell which keys are real.
            continue;
        };
        signed_for.insert(ed25519(id));
        public_keys(&signature, keys);
    }
}

fn collect_delegates(delegates: &[SorobanDelegateSignature], out: &mut Vec<(ScAddress, ScVal)>) {
    for d in delegates {
        out.push((d.address.clone(), d.signature.clone()));
        collect_delegates(&d.nested_delegates, out);
    }
}

/// Every 32-byte `public_key` in an account signature value: a vector of
/// maps `{public_key, signature}`.
fn public_keys(value: &ScVal, keys: &mut BTreeSet<[u8; 32]>) {
    match value {
        ScVal::Vec(Some(items)) => items.iter().for_each(|v| public_keys(v, keys)),
        ScVal::Map(Some(map)) => {
            for e in map.iter() {
                if let (ScVal::Symbol(s), ScVal::Bytes(b)) = (&e.key, &e.val) {
                    if s.0.as_slice() == b"public_key" {
                        if let Ok(k) = <[u8; 32]>::try_from(b.0.as_slice()) {
                            keys.insert(k);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{
        ScBytes, ScMap, ScMapEntry, ScSymbol, SorobanAddressCredentials, SorobanAuthorizedFunction,
        SorobanAuthorizedInvocation, SorobanCredentials, SorobanDelegateSignature,
    };

    fn account_signature(key: [u8; 32]) -> ScVal {
        let entry = |k: &str, v: ScVal| ScMapEntry {
            key: ScVal::Symbol(ScSymbol(k.try_into().unwrap())),
            val: v,
        };
        let map = ScMap(
            vec![
                entry(
                    "public_key",
                    ScVal::Bytes(ScBytes(key.to_vec().try_into().unwrap())),
                ),
                entry(
                    "signature",
                    ScVal::Bytes(ScBytes(vec![0; 64].try_into().unwrap())),
                ),
            ]
            .try_into()
            .unwrap(),
        );
        ScVal::Vec(Some(vec![ScVal::Map(Some(map))].try_into().unwrap()))
    }

    fn credentials(owner: [u8; 32], signer: [u8; 32]) -> SorobanAddressCredentials {
        SorobanAddressCredentials {
            address: ScAddress::Account(account(&owner)),
            nonce: 1,
            signature_expiration_ledger: 100,
            signature: account_signature(signer),
        }
    }

    fn entry(credentials: SorobanCredentials) -> SorobanAuthorizationEntry {
        SorobanAuthorizationEntry {
            credentials,
            root_invocation: SorobanAuthorizedInvocation {
                function: SorobanAuthorizedFunction::CreateContractHostFn(
                    soroban_env_host::xdr::CreateContractArgs {
                        contract_id_preimage: soroban_env_host::xdr::ContractIdPreimage::Asset(
                            soroban_env_host::xdr::Asset::Native,
                        ),
                        executable: soroban_env_host::xdr::ContractExecutable::StellarAsset,
                    },
                ),
                sub_invocations: Default::default(),
            },
        }
    }

    #[test]
    fn finds_keys_in_address_credentials() {
        let mut signed_for = BTreeSet::new();
        let mut keys = BTreeSet::new();
        auth_keys(
            &entry(SorobanCredentials::Address(credentials([1; 32], [2; 32]))),
            &mut signed_for,
            &mut keys,
        );
        assert_eq!(signed_for, BTreeSet::from([[1; 32]]));
        assert_eq!(keys, BTreeSet::from([[2; 32]]));
    }

    #[test]
    fn finds_keys_in_nested_delegates() {
        let delegate =
            |owner: [u8; 32], signer: [u8; 32], nested: Vec<SorobanDelegateSignature>| {
                SorobanDelegateSignature {
                    address: ScAddress::Account(account(&owner)),
                    signature: account_signature(signer),
                    nested_delegates: nested.try_into().unwrap(),
                }
            };
        let creds = soroban_env_host::xdr::SorobanAddressCredentialsWithDelegates {
            address_credentials: credentials([1; 32], [2; 32]),
            delegates: vec![delegate(
                [3; 32],
                [4; 32],
                vec![delegate([5; 32], [6; 32], vec![])],
            )]
            .try_into()
            .unwrap(),
        };
        let mut signed_for = BTreeSet::new();
        let mut keys = BTreeSet::new();
        auth_keys(
            &entry(SorobanCredentials::AddressWithDelegates(creds)),
            &mut signed_for,
            &mut keys,
        );
        assert_eq!(signed_for, BTreeSet::from([[1; 32], [3; 32], [5; 32]]));
        assert_eq!(keys, BTreeSet::from([[2; 32], [4; 32], [6; 32]]));
    }

    #[test]
    fn source_account_credentials_carry_no_keys() {
        let mut signed_for = BTreeSet::new();
        let mut keys = BTreeSet::new();
        auth_keys(
            &entry(SorobanCredentials::SourceAccount),
            &mut signed_for,
            &mut keys,
        );
        assert!(signed_for.is_empty() && keys.is_empty());
    }
}
