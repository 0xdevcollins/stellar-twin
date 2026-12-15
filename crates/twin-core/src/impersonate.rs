//! Impersonation: a chosen account acts on Twin without its keys.
//!
//! A transaction's own signatures are checked in apply::validate, which
//! counts an impersonated account's signature weight as reached.
//!
//! Soroban auth entries with Address credentials are different: the host
//! itself verifies a signature against the account's signers. So Twin signs
//! those entries with a random key of its own, and for that one call hands
//! the host the account with that key added as a signer of weight 255. The
//! host then runs its normal enforcing checks (signature, nonce, expiry and
//! the invocation tree), and Twin removes the key from anything the host
//! writes back, so it never reaches stored state.
//!
//! Recording-mode simulation already counts one signature check for each
//! account that authorizes, so the resources it returns cover this.

use anyhow::{anyhow, Result};
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1Ext, AccountId, Hash, HashIdPreimage,
    HashIdPreimageSorobanAuthorization, HashIdPreimageSorobanAuthorizationWithAddress, LedgerEntry,
    LedgerEntryData, Limits, ScAddress, ScBytes, ScMap, ScMapEntry, ScSymbol, ScVal, ScVec, Signer,
    SignerKey, SorobanAddressCredentials, SorobanAuthorizationEntry, SorobanCredentials,
    SponsorshipDescriptor, Uint256, WriteXdr,
};
use std::collections::BTreeSet;

/// The weight Twin's signer gets: the most a threshold can ask for.
const WEIGHT: u32 = 255;

/// The accounts impersonated for one transaction, and Twin's signing key.
#[derive(Clone)]
pub struct Impersonation {
    key: SigningKey,
    accounts: BTreeSet<AccountId>,
}

impl Impersonation {
    pub fn new(key: SigningKey, accounts: BTreeSet<AccountId>) -> Self {
        Self { key, accounts }
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn covers(&self, account: &AccountId) -> bool {
        self.accounts.contains(account)
    }

    fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// Signs, with Twin's key, the auth entries whose credentials name an
    /// impersonated account. An entry with no expiry yet (as simulation
    /// returns it) expires at `ledger_seq`. Returns None when no entry
    /// names an impersonated account.
    pub fn sign(
        &self,
        network_id: [u8; 32],
        ledger_seq: u32,
        entries: &[SorobanAuthorizationEntry],
    ) -> Result<Option<Vec<SorobanAuthorizationEntry>>> {
        let mut signed = entries.to_vec();
        let mut any = false;
        for entry in &mut signed {
            let invocation = entry.root_invocation.clone();
            let (creds, with_address) = match &mut entry.credentials {
                SorobanCredentials::SourceAccount => continue,
                SorobanCredentials::Address(c) => (c, false),
                SorobanCredentials::AddressV2(c) => (c, true),
                SorobanCredentials::AddressWithDelegates(c) => (&mut c.address_credentials, true),
            };
            let ScAddress::Account(account) = &creds.address else {
                continue;
            };
            if !self.covers(account) {
                continue;
            }
            any = true;
            if creds.signature_expiration_ledger == 0 {
                creds.signature_expiration_ledger = ledger_seq;
            }
            let preimage = preimage(network_id, creds, with_address, invocation);
            let payload: [u8; 32] = Sha256::digest(preimage.to_xdr(Limits::none())?).into();
            let signature = self.key.sign(&payload).to_bytes();
            creds.signature = signature_val(self.public_key(), signature)?;
        }
        Ok(any.then_some(signed))
    }

    /// The account entry with Twin's signer added, when `entry` is an
    /// impersonated account. None for any other entry.
    pub fn with_signer(&self, entry: &LedgerEntry) -> Result<Option<LedgerEntry>> {
        let LedgerEntryData::Account(account) = &entry.data else {
            return Ok(None);
        };
        if !self.covers(&account.account_id) {
            return Ok(None);
        }
        let mut account = account.clone();
        let key = SignerKey::Ed25519(Uint256(self.public_key()));
        let mut signers = account.signers.to_vec();
        if signers.iter().any(|s| s.key == key) {
            return Ok(None);
        }
        signers.push(Signer {
            key,
            weight: WEIGHT,
        });
        account.signers = signers.try_into().map_err(|_| {
            anyhow!(
                "Twin cannot impersonate {} in Soroban auth: the account already has the most \
                 signers an account can have (20), and Twin needs to add one for the call",
                ScAddress::Account(account.account_id.clone())
            )
        })?;
        if let Some(sponsors) = sponsor_ids(&mut account) {
            let mut ids = sponsors.to_vec();
            ids.push(SponsorshipDescriptor(None));
            *sponsors = ids.try_into().map_err(|_| anyhow!("too many signers"))?;
        }
        Ok(Some(LedgerEntry {
            data: LedgerEntryData::Account(account),
            ..entry.clone()
        }))
    }

    /// Removes Twin's signer from an account entry. Returns whether it was
    /// there.
    pub fn strip(&self, entry: &mut LedgerEntry) -> bool {
        let LedgerEntryData::Account(account) = &mut entry.data else {
            return false;
        };
        let key = SignerKey::Ed25519(Uint256(self.public_key()));
        let Some(at) = account.signers.iter().position(|s| s.key == key) else {
            return false;
        };
        let mut signers = account.signers.to_vec();
        signers.remove(at);
        account.signers = signers.try_into().expect("fewer signers than before");
        if let Some(sponsors) = sponsor_ids(account) {
            let mut ids = sponsors.to_vec();
            if at < ids.len() {
                ids.remove(at);
            }
            *sponsors = ids.try_into().expect("fewer ids than before");
        }
        true
    }
}

fn preimage(
    network_id: [u8; 32],
    creds: &SorobanAddressCredentials,
    with_address: bool,
    invocation: soroban_env_host::xdr::SorobanAuthorizedInvocation,
) -> HashIdPreimage {
    if with_address {
        HashIdPreimage::SorobanAuthorizationWithAddress(
            HashIdPreimageSorobanAuthorizationWithAddress {
                network_id: Hash(network_id),
                nonce: creds.nonce,
                signature_expiration_ledger: creds.signature_expiration_ledger,
                address: creds.address.clone(),
                invocation,
            },
        )
    } else {
        HashIdPreimage::SorobanAuthorization(HashIdPreimageSorobanAuthorization {
            network_id: Hash(network_id),
            nonce: creds.nonce,
            signature_expiration_ledger: creds.signature_expiration_ledger,
            invocation,
        })
    }
}

/// The signature value the account contract expects: a vector of
/// `{public_key, signature}` maps, keys in sorted order.
fn signature_val(public_key: [u8; 32], signature: [u8; 64]) -> Result<ScVal> {
    let entry = ScMap(
        vec![
            ScMapEntry {
                key: ScVal::Symbol(ScSymbol("public_key".try_into()?)),
                val: ScVal::Bytes(ScBytes(public_key.to_vec().try_into()?)),
            },
            ScMapEntry {
                key: ScVal::Symbol(ScSymbol("signature".try_into()?)),
                val: ScVal::Bytes(ScBytes(signature.to_vec().try_into()?)),
            },
        ]
        .try_into()?,
    );
    Ok(ScVal::Vec(Some(ScVec(
        vec![ScVal::Map(Some(entry))].try_into()?,
    ))))
}

/// The per-signer sponsorship list, which runs parallel to `signers` when
/// the account has one.
fn sponsor_ids(
    account: &mut AccountEntry,
) -> Option<&mut soroban_env_host::xdr::VecM<SponsorshipDescriptor, 20>> {
    match &mut account.ext {
        AccountEntryExt::V1(v1) => match &mut v1.ext {
            AccountEntryExtensionV1Ext::V2(v2) => Some(&mut v2.signer_sponsoring_i_ds),
            AccountEntryExtensionV1Ext::V0 => None,
        },
        AccountEntryExt::V0 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};
    use soroban_env_host::xdr::{
        ContractId, InvokeContractArgs, LedgerEntryExt, PublicKey, SequenceNumber,
        SorobanAuthorizedFunction, SorobanAuthorizedInvocation, String32, Thresholds,
    };

    fn account(id: AccountId, signers: Vec<Signer>) -> LedgerEntry {
        LedgerEntry {
            last_modified_ledger_seq: 1,
            data: LedgerEntryData::Account(AccountEntry {
                account_id: id,
                balance: 1,
                seq_num: SequenceNumber(1),
                num_sub_entries: 0,
                inflation_dest: None,
                flags: 0,
                home_domain: String32::default(),
                thresholds: Thresholds([1, 255, 255, 255]),
                signers: signers.try_into().unwrap(),
                ext: AccountEntryExt::V0,
            }),
            ext: LedgerEntryExt::V0,
        }
    }

    fn id(n: u8) -> AccountId {
        AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([n; 32])))
    }

    fn entry(address: AccountId) -> SorobanAuthorizationEntry {
        SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: ScAddress::Account(address),
                nonce: 7,
                signature_expiration_ledger: 0,
                signature: ScVal::Void,
            }),
            root_invocation: SorobanAuthorizedInvocation {
                function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                    contract_address: ScAddress::Contract(ContractId(Hash([9; 32]))),
                    function_name: ScSymbol("transfer".try_into().unwrap()),
                    args: Default::default(),
                }),
                sub_invocations: Default::default(),
            },
        }
    }

    #[test]
    fn signs_only_impersonated_entries() {
        let key = SigningKey::from_bytes(&[3; 32]);
        let accounts = BTreeSet::from([id(1)]);
        let imp = Impersonation::new(key.clone(), accounts);
        let entries = [entry(id(1)), entry(id(2))];
        let signed = imp.sign([5; 32], 100, &entries).unwrap().unwrap();
        let SorobanCredentials::Address(c) = &signed[0].credentials else {
            panic!()
        };
        assert_eq!(c.signature_expiration_ledger, 100);
        // The signature verifies against the payload the host computes.
        let payload: [u8; 32] = Sha256::digest(
            preimage([5; 32], c, false, signed[0].root_invocation.clone())
                .to_xdr(Limits::none())
                .unwrap(),
        )
        .into();
        let ScVal::Vec(Some(sigs)) = &c.signature else {
            panic!()
        };
        let ScVal::Map(Some(m)) = &sigs[0] else {
            panic!()
        };
        let ScVal::Bytes(sig) = &m[1].val else {
            panic!()
        };
        let sig = Signature::from_slice(sig.as_slice()).unwrap();
        key.verifying_key().verify(&payload, &sig).unwrap();
        // The other entry is untouched.
        assert_eq!(signed[1], entries[1]);
        assert!(imp.sign([5; 32], 100, &entries[1..]).unwrap().is_none());
    }

    #[test]
    fn adds_and_strips_the_signer() {
        let key = SigningKey::from_bytes(&[3; 32]);
        let accounts = BTreeSet::from([id(1)]);
        let imp = Impersonation::new(key.clone(), accounts);
        let original = account(id(1), vec![]);
        let mut injected = imp.with_signer(&original).unwrap().unwrap();
        let LedgerEntryData::Account(a) = &injected.data else {
            panic!()
        };
        assert_eq!(a.signers.len(), 1);
        assert_eq!(a.signers[0].weight, 255);
        assert!(imp.strip(&mut injected));
        assert_eq!(injected, original);
        assert!(imp.with_signer(&account(id(2), vec![])).unwrap().is_none());
    }

    #[test]
    fn refuses_a_full_account() {
        let key = SigningKey::from_bytes(&[3; 32]);
        let accounts = BTreeSet::from([id(1)]);
        let imp = Impersonation::new(key.clone(), accounts);
        let signers = (0..20)
            .map(|n| Signer {
                key: SignerKey::Ed25519(Uint256([n; 32])),
                weight: 1,
            })
            .collect();
        let err = imp.with_signer(&account(id(1), signers)).unwrap_err();
        assert!(format!("{err}").contains("most signers"));
    }
}
