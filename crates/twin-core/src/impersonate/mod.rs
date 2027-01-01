//! Impersonation: a chosen account or contract acts on Twin without its keys.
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
//! A contract that authorizes something decides for itself, in its
//! `__check_auth`; many admin contracts have none, and authorize only what
//! they call. So for that one call Twin hands the host the contract's own
//! code with a `__check_auth` in front that accepts one signature, a number
//! only this Twin knows, and puts that signature in the entry. The code goes
//! in under its usual hash and never reaches state: with sendTransaction it
//! is only in the compiled modules the host is given, and in simulation only
//! in the copy the host reads.
//!
//! Recording-mode simulation already counts one signature check for each
//! account that authorizes, so the resources it returns cover this. It counts
//! nothing for a contract's check, so Twin simulates again with the entries
//! signed (crate::simulate).

mod wasm;

use anyhow::{anyhow, bail, Result};
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountEntryExtensionV1Ext, AccountId, ContractExecutable,
    ContractId, Hash, HashIdPreimage, HashIdPreimageSorobanAuthorization,
    HashIdPreimageSorobanAuthorizationWithAddress, LedgerEntry, LedgerEntryData, Limits, ScAddress,
    ScBytes, ScMap, ScMapEntry, ScSymbol, ScVal, ScVec, Signer, SignerKey,
    SorobanAddressCredentials, SorobanAuthorizationEntry, SorobanCredentials,
    SponsorshipDescriptor, Uint256, WriteXdr,
};
use soroban_env_host::{U64Small, Val};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// The weight Twin's signer gets: the most a threshold can ask for.
const WEIGHT: u32 = 255;

/// The accounts and contracts that act without their keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Actors {
    pub accounts: BTreeSet<AccountId>,
    pub contracts: BTreeSet<ContractId>,
}

/// One of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    Account(AccountId),
    Contract(ContractId),
}

impl FromStr for Actor {
    type Err = anyhow::Error;

    fn from_str(address: &str) -> Result<Self> {
        if let Ok(account) = AccountId::from_str(address) {
            return Ok(Self::Account(account));
        }
        ContractId::from_str(address)
            .map(Self::Contract)
            .map_err(|_| anyhow!("{address:?} is not an account (G...) or contract (C...) address"))
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Account(a) => a.fmt(f),
            Self::Contract(c) => c.fmt(f),
        }
    }
}

impl Actors {
    /// Returns whether it was not there yet.
    pub fn insert(&mut self, actor: Actor) -> bool {
        match actor {
            Actor::Account(a) => self.accounts.insert(a),
            Actor::Contract(c) => self.contracts.insert(c),
        }
    }

    /// Returns whether it was there.
    pub fn remove(&mut self, actor: &Actor) -> bool {
        match actor {
            Actor::Account(a) => self.accounts.remove(a),
            Actor::Contract(c) => self.contracts.remove(c),
        }
    }

    pub fn contains(&self, actor: &Actor) -> bool {
        match actor {
            Actor::Account(a) => self.accounts.contains(a),
            Actor::Contract(c) => self.contracts.contains(c),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.contracts.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Actor> + '_ {
        let accounts = self.accounts.iter().cloned().map(Actor::Account);
        accounts.chain(self.contracts.iter().cloned().map(Actor::Contract))
    }
}

impl FromIterator<Actor> for Actors {
    fn from_iter<T: IntoIterator<Item = Actor>>(iter: T) -> Self {
        let mut actors = Self::default();
        for actor in iter {
            actors.insert(actor);
        }
        actors
    }
}

/// Who is impersonated for one transaction, and Twin's signing key.
#[derive(Clone)]
pub struct Impersonation {
    key: SigningKey,
    actors: Actors,
}

impl Impersonation {
    pub fn new(key: SigningKey, actors: Actors) -> Self {
        Self { key, actors }
    }

    pub fn covers(&self, account: &AccountId) -> bool {
        self.actors.accounts.contains(account)
    }

    /// The impersonated contracts that `entries` need an authorization from.
    pub fn contracts_in(&self, entries: &[SorobanAuthorizationEntry]) -> BTreeSet<ContractId> {
        let named = entries.iter().filter_map(|e| match signer(e)? {
            ScAddress::Contract(c) => Some(c),
            _ => None,
        });
        named
            .filter(|c| self.actors.contracts.contains(c))
            .cloned()
            .collect()
    }

    /// Whether Twin can sign every one of `entries` that needs a signature.
    pub fn covers_all(&self, entries: &[SorobanAuthorizationEntry]) -> bool {
        entries.iter().filter_map(signer).all(|s| match s {
            ScAddress::Account(a) => self.covers(a),
            ScAddress::Contract(c) => self.actors.contracts.contains(c),
            _ => false,
        })
    }

    /// The number Twin signs with for a contract. It fits the host's small
    /// integers, so the contract's code can compare it as it is.
    fn pass(&self) -> u64 {
        let hash = Sha256::digest(self.key.as_bytes());
        hash[..7].iter().fold(0, |n, b| n << 8 | u64::from(*b))
    }

    /// A contract's code with Twin's check in front of its own.
    pub fn accepting(&self, code: &[u8]) -> Result<Vec<u8>> {
        let pass = U64Small::try_from(self.pass()).map_err(|_| anyhow!("too big a number"))?;
        wasm::accepting(code, Val::from(pass).get_payload())
    }

    fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// Signs, with Twin's key, the auth entries whose credentials name an
    /// impersonated account or contract. An entry with no expiry yet (as simulation
    /// returns it) expires at `ledger_seq`. Returns None when no entry
    /// names one.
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
            let is_contract = match &creds.address {
                ScAddress::Account(a) if self.covers(a) => false,
                ScAddress::Contract(c) if self.actors.contracts.contains(c) => true,
                _ => continue,
            };
            any = true;
            if creds.signature_expiration_ledger == 0 {
                creds.signature_expiration_ledger = ledger_seq;
            }
            if is_contract {
                creds.signature = ScVal::U64(self.pass());
                continue;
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

/// Who signs `entry`, if not the transaction's source.
fn signer(entry: &SorobanAuthorizationEntry) -> Option<&ScAddress> {
    Some(match &entry.credentials {
        SorobanCredentials::SourceAccount => return None,
        SorobanCredentials::Address(c) | SorobanCredentials::AddressV2(c) => &c.address,
        SorobanCredentials::AddressWithDelegates(c) => &c.address_credentials.address,
    })
}

/// The hash of the code `contract` runs, from its instance entry. An error
/// if Twin cannot act as it.
pub fn code_hash(contract: &ContractId, instance: Option<&LedgerEntry>) -> Result<Hash> {
    let Some(LedgerEntryData::ContractData(data)) = instance.map(|e| &e.data) else {
        bail!("contract {contract} has no instance on this network");
    };
    let ScVal::ContractInstance(instance) = &data.val else {
        bail!("internal error: the instance entry holds no instance");
    };
    match &instance.executable {
        ContractExecutable::Wasm(hash) => Ok(hash.clone()),
        ContractExecutable::StellarAsset => bail!(
            "{contract} is a Stellar asset contract, which has no Wasm and never authorizes \
             anything itself"
        ),
        ContractExecutable::ExternalRef(_) => {
            bail!("{contract} runs code it refers to elsewhere; Twin cannot act as it yet")
        }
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

    fn actors(account: u8) -> Actors {
        Actors::from_iter([Actor::Account(id(account))])
    }

    fn entry(address: AccountId) -> SorobanAuthorizationEntry {
        entry_by(ScAddress::Account(address))
    }

    fn entry_by(address: ScAddress) -> SorobanAuthorizationEntry {
        SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address,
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
        let imp = Impersonation::new(key.clone(), actors(1));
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
    fn signs_for_a_contract_with_a_number_of_its_own() {
        let contract = |n: u8| ContractId(Hash([n; 32]));
        let only = Actors::from_iter([Actor::Contract(contract(1))]);
        let imp = Impersonation::new(SigningKey::from_bytes(&[3; 32]), only.clone());
        let entries = [1, 2].map(|n| entry_by(ScAddress::Contract(contract(n))));
        assert_eq!(imp.contracts_in(&entries), BTreeSet::from([contract(1)]));
        assert!(!imp.covers_all(&entries));
        assert!(imp.covers_all(&entries[..1]));

        let signed = imp.sign([5; 32], 100, &entries).unwrap().unwrap();
        let SorobanCredentials::Address(c) = &signed[0].credentials else {
            panic!()
        };
        assert_eq!(c.signature_expiration_ledger, 100);
        let ScVal::U64(pass) = c.signature else {
            panic!()
        };
        // Small enough that the host passes it to the contract as it is.
        assert!(pass < 1 << 56);
        assert_eq!(signed[1], entries[1]);
        let other = Impersonation::new(SigningKey::from_bytes(&[4; 32]), only);
        assert_ne!(pass, other.pass());
    }

    #[test]
    fn reads_both_kinds_of_address() {
        for actor in [
            Actor::Account(id(1)),
            Actor::Contract(ContractId(Hash([1; 32]))),
        ] {
            assert_eq!(actor.to_string().parse::<Actor>().unwrap(), actor);
        }
        assert!("M".parse::<Actor>().is_err());
    }

    #[test]
    fn adds_and_strips_the_signer() {
        let key = SigningKey::from_bytes(&[3; 32]);
        let imp = Impersonation::new(key.clone(), actors(1));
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
        let imp = Impersonation::new(key.clone(), actors(1));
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
