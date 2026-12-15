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
use crate::state::{MainnetCopy, Mark};
use anyhow::Result;
use soroban_env_host::xdr::{
    AccountId, LedgerEntryData, OperationBody, Preconditions, PublicKey, ScAddress, ScVal,
    SignerKey, SorobanAuthorizationEntry, SorobanCredentials, SorobanDelegateSignature, Uint256,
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

/// Returns why the transaction is refused, if mainnet could accept it too.
///
/// Copied accounts have higher sequence numbers on Twin, so mainnet normally
/// rejects a transaction made for one. But a transaction can name the lowest
/// sequence number it accepts (minSeqNum), and then any from there up to its
/// own is valid, mainnet's included.
pub fn replayable(
    frame: &Frame,
    impersonating: &BTreeSet<AccountId>,
    copy: &MainnetCopy,
    offset: i64,
) -> Result<Option<String>> {
    let Preconditions::V2(cond) = &frame.tx.cond else {
        return Ok(None);
    };
    let Some(min) = cond.min_seq_num.as_ref().filter(|min| min.0 < offset) else {
        return Ok(None);
    };
    // Without the account's own signatures, mainnet rejects it anyway.
    if impersonating.contains(&frame.source()) {
        return Ok(None);
    }
    // An account Twin only has not heard of, as when it is offline, may
    // still exist.
    let found = copy.get_many(&[account_key(&frame.source())])?;
    if found[0].entry.is_none() && found[0].mark != Mark::Unverified {
        return Ok(None);
    }
    Ok(Some(format!(
        "Twin refused this transaction: its minimum sequence number, {}, is low enough for \
         mainnet to accept the transaction too. Twin adds {offset} to the sequence numbers of \
         accounts it copies; set a minimum at or above that.",
        min.0
    )))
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

    /// An unsigned transaction from account 1 that accepts sequence
    /// numbers from `min` up.
    fn from_min_sequence(min: i64) -> Frame {
        use soroban_env_host::xdr::{
            BumpSequenceOp, Duration, Memo, MuxedAccount, Operation, PreconditionsV2,
            SequenceNumber, Transaction, TransactionEnvelope, TransactionExt,
            TransactionV1Envelope,
        };
        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256([1; 32])),
            fee: 100,
            seq_num: SequenceNumber(i64::MAX),
            cond: Preconditions::V2(PreconditionsV2 {
                time_bounds: None,
                ledger_bounds: None,
                min_seq_num: Some(SequenceNumber(min)),
                min_seq_age: Duration(0),
                min_seq_ledger_gap: 0,
                extra_signers: Default::default(),
            }),
            memo: Memo::None,
            operations: vec![Operation {
                source_account: None,
                body: OperationBody::BumpSequence(BumpSequenceOp {
                    bump_to: SequenceNumber(0),
                }),
            }]
            .try_into()
            .unwrap(),
            ext: TransactionExt::V0,
        };
        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: Default::default(),
        });
        Frame::new(envelope, [0; 32]).unwrap()
    }

    #[test]
    fn refuses_a_minimum_sequence_mainnet_would_accept() {
        let offset = crate::state::SEQUENCE_OFFSET;
        let entry = crate::state::StoredEntry {
            entry: std::sync::Arc::new(soroban_env_host::xdr::LedgerEntry {
                last_modified_ledger_seq: 1,
                data: LedgerEntryData::Account(crate::cheats::new_account(account(&[1; 32]), 1, 1)),
                ext: Default::default(),
            }),
            live_until: None,
            mark: crate::state::Mark::Exact,
        };
        let key = account_key(&account(&[1; 32]));
        let on_mainnet = MainnetCopy::recorded(1, [(key.clone(), Some(entry))]);
        let nobody = BTreeSet::new();
        let refused = |min, acting: &BTreeSet<AccountId>, copy: &MainnetCopy| {
            replayable(&from_min_sequence(min), acting, copy, offset)
                .unwrap()
                .is_some()
        };
        assert!(refused(0, &nobody, &on_mainnet));
        assert!(refused(offset - 1, &nobody, &on_mainnet));
        assert!(!refused(offset, &nobody, &on_mainnet));
        // Mainnet rejects it without the account's signature, or the account.
        let impersonated = BTreeSet::from([account(&[1; 32])]);
        assert!(!refused(0, &impersonated, &on_mainnet));
        let new_account = MainnetCopy::recorded(1, [(key, None)]);
        assert!(!refused(0, &nobody, &new_account));
        // Offline, an account Twin has not heard of may be on mainnet.
        let offline = MainnetCopy::new(
            std::sync::Arc::new(crate::upstream::Upstream::offline()),
            std::sync::Arc::new(crate::follow::ForkHistory::new(1, false)),
            false,
        );
        assert!(refused(0, &nobody, &offline));
    }
}
