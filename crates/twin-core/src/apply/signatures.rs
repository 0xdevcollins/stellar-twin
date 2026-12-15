//! Transaction signature checking, as stellar-core's SignatureChecker does
//! it (src/transactions/SignatureChecker.cpp at protocol 30).

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use soroban_env_host::xdr::{AccountEntry, DecoratedSignature, Signer, SignerKey, Uint256};

/// stellar-core stops verifying ed25519 signatures for one transaction after
/// this many.
const VERIFY_BUDGET: u32 = 1000;

/// Checks signatures for one transaction hash, remembering which signatures
/// were used, so unused ones can be reported as stellar-core does.
pub struct SignatureChecker<'a> {
    contents_hash: [u8; 32],
    signatures: &'a [DecoratedSignature],
    used: Vec<bool>,
    verifications: u32,
    /// The ed25519 keys whose signatures matched, for the real-key check.
    matched_keys: Vec<[u8; 32]>,
}

impl<'a> SignatureChecker<'a> {
    pub fn new(contents_hash: [u8; 32], signatures: &'a [DecoratedSignature]) -> Self {
        Self {
            contents_hash,
            signatures,
            used: vec![false; signatures.len()],
            verifications: 0,
            matched_keys: Vec::new(),
        }
    }

    /// Whether `signers` reach `needed` weight. As in stellar-core, a match is
    /// needed even when `needed` is 0, and each signer counts once.
    pub fn check(&mut self, signers: &[Signer], needed: u32) -> bool {
        let mut total: u32 = 0;
        let weight = |s: &Signer| s.weight.min(u32::from(u8::MAX));

        for s in signers {
            if let SignerKey::PreAuthTx(Uint256(h)) = &s.key {
                if *h == self.contents_hash {
                    total += weight(s);
                    if total >= needed {
                        return true;
                    }
                }
            }
        }

        // Hash-x, then ed25519, then signed-payload signers, each in turn
        // against every signature, in envelope order.
        for kind in 0..3 {
            let mut remaining: Vec<&Signer> = signers
                .iter()
                .filter(|s| {
                    matches!(
                        (kind, &s.key),
                        (0, SignerKey::HashX(_))
                            | (1, SignerKey::Ed25519(_))
                            | (2, SignerKey::Ed25519SignedPayload(_))
                    )
                })
                .collect();
            for i in 0..self.signatures.len() {
                let sig = &self.signatures[i];
                let found = remaining.iter().position(|s| self.verify(sig, &s.key));
                if let Some(at) = found {
                    self.used[i] = true;
                    total += weight(remaining[at]);
                    if total >= needed {
                        return true;
                    }
                    remaining.remove(at);
                }
            }
            if kind == 1 && self.verifications >= VERIFY_BUDGET {
                return false;
            }
        }
        false
    }

    /// Whether every signature in the envelope was used by some check.
    pub fn all_used(&self) -> bool {
        self.used.iter().all(|u| *u)
    }

    pub fn matched_keys(&self) -> &[[u8; 32]] {
        &self.matched_keys
    }

    fn verify(&mut self, sig: &DecoratedSignature, key: &SignerKey) -> bool {
        match key {
            SignerKey::HashX(Uint256(x)) => {
                sig.hint.0 == x[28..] && Sha256::digest(sig.signature.as_slice())[..] == x[..]
            }
            SignerKey::Ed25519(Uint256(k)) => {
                if sig.hint.0 != k[28..] || self.verifications >= VERIFY_BUDGET {
                    return false;
                }
                self.verifications += 1;
                let ok = ed25519_verify(k, &self.contents_hash, sig.signature.as_slice());
                if ok {
                    self.matched_keys.push(*k);
                }
                ok
            }
            SignerKey::Ed25519SignedPayload(p) => {
                let Uint256(k) = &p.ed25519;
                if sig.hint.0 != signed_payload_hint(k, p.payload.as_slice())
                    || self.verifications >= VERIFY_BUDGET
                {
                    return false;
                }
                self.verifications += 1;
                let ok = ed25519_verify(k, p.payload.as_slice(), sig.signature.as_slice());
                if ok {
                    self.matched_keys.push(*k);
                }
                ok
            }
            SignerKey::PreAuthTx(_) => false,
        }
    }
}

fn ed25519_verify(key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(key) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(signature) else {
        return false;
    };
    key.verify(message, &signature).is_ok()
}

/// The hint of a signed-payload signer: the key's last four bytes XORed with
/// the payload's last four (a shorter payload is zero-padded on the right).
fn signed_payload_hint(key: &[u8; 32], payload: &[u8]) -> [u8; 4] {
    let mut p = [0u8; 4];
    if payload.len() >= 4 {
        p.copy_from_slice(&payload[payload.len() - 4..]);
    } else {
        p[..payload.len()].copy_from_slice(payload);
    }
    let mut hint = [0u8; 4];
    for i in 0..4 {
        hint[i] = key[28 + i] ^ p[i];
    }
    hint
}

/// An account's signers as stellar-core lists them: the master key first,
/// unless its weight is 0, then the extra signers in ledger order.
pub fn account_signers(account: &AccountEntry) -> Vec<Signer> {
    let mut signers = Vec::with_capacity(account.signers.len() + 1);
    let master = account.thresholds.0[0];
    if master != 0 {
        let soroban_env_host::xdr::AccountId(
            soroban_env_host::xdr::PublicKey::PublicKeyTypeEd25519(k),
        ) = &account.account_id;
        signers.push(Signer {
            key: SignerKey::Ed25519(k.clone()),
            weight: u32::from(master),
        });
    }
    signers.extend(account.signers.iter().cloned());
    signers
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer as _, SigningKey};
    use soroban_env_host::xdr::{BytesM, Signature as XdrSignature, SignatureHint};

    fn sign(key: &SigningKey, hash: &[u8; 32]) -> DecoratedSignature {
        let public = key.verifying_key().to_bytes();
        DecoratedSignature {
            hint: SignatureHint(public[28..].try_into().unwrap()),
            signature: XdrSignature(BytesM::try_from(key.sign(hash).to_bytes().to_vec()).unwrap()),
        }
    }

    fn ed(key: &SigningKey, weight: u32) -> Signer {
        Signer {
            key: SignerKey::Ed25519(Uint256(key.verifying_key().to_bytes())),
            weight,
        }
    }

    #[test]
    fn weights_add_up_and_unused_signatures_show() {
        let hash = [7u8; 32];
        let a = SigningKey::from_bytes(&[1u8; 32]);
        let b = SigningKey::from_bytes(&[2u8; 32]);
        let sigs = [sign(&a, &hash), sign(&b, &hash)];

        let mut checker = SignatureChecker::new(hash, &sigs);
        assert!(!checker.check(&[ed(&a, 1)], 2));
        assert!(checker.check(&[ed(&a, 1), ed(&b, 1)], 2));
        assert!(checker.all_used());

        // One signer is enough, so stellar-core stops before using the
        // second signature.
        let mut checker = SignatureChecker::new(hash, &sigs);
        assert!(checker.check(&[ed(&a, 1), ed(&b, 1)], 1));
        assert!(!checker.all_used());
    }

    #[test]
    fn a_signature_over_another_hash_does_not_count() {
        let a = SigningKey::from_bytes(&[1u8; 32]);
        let sigs = [sign(&a, &[9u8; 32])];
        let mut checker = SignatureChecker::new([7u8; 32], &sigs);
        assert!(!checker.check(&[ed(&a, 1)], 0));
    }
}
