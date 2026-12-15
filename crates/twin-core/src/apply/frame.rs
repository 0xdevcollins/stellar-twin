//! A submitted transaction envelope, unpacked once into what the checks and
//! the apply path need.

use anyhow::Result;
use soroban_env_host::xdr::{
    AccountId, DecoratedSignature, FeeBumpTransactionInnerTx, MuxedAccount, Operation,
    OperationBody, PublicKey, SorobanTransactionData, Transaction, TransactionEnvelope,
    TransactionExt, TransactionV1Envelope, Uint256,
};

/// The fee-bump wrapper around an inner transaction.
#[derive(Clone, Debug)]
pub struct FeeBump {
    pub fee_source: AccountId,
    pub fee: i64,
    pub signatures: Vec<DecoratedSignature>,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub envelope: TransactionEnvelope,
    /// The hash clients know the transaction by: the fee bump's hash when
    /// there is one.
    pub hash: [u8; 32],
    /// The inner transaction's hash; equal to `hash` without a fee bump.
    pub inner_hash: [u8; 32],
    /// The inner transaction.
    pub tx: Transaction,
    pub signatures: Vec<DecoratedSignature>,
    pub fee_bump: Option<FeeBump>,
    /// The size stellar-core charges for.
    pub size: u32,
}

pub fn account_of(muxed: &MuxedAccount) -> AccountId {
    match muxed {
        MuxedAccount::Ed25519(k) => AccountId(PublicKey::PublicKeyTypeEd25519(k.clone())),
        MuxedAccount::MuxedEd25519(m) => {
            AccountId(PublicKey::PublicKeyTypeEd25519(m.ed25519.clone()))
        }
    }
}

pub fn ed25519_of(account: &AccountId) -> &Uint256 {
    let AccountId(PublicKey::PublicKeyTypeEd25519(k)) = account;
    k
}

impl Frame {
    pub fn new(envelope: TransactionEnvelope, network_id: [u8; 32]) -> Result<Self> {
        // stellar-core's HTTP endpoint turns a V0 envelope into the V1
        // envelope it stands for before checking it (txbridge::convertForV13),
        // and that is the form the ledger records. The hash is the same.
        let envelope = match envelope {
            TransactionEnvelope::TxV0(e) => TransactionEnvelope::Tx(TransactionV1Envelope {
                tx: Transaction::from(e.tx),
                signatures: e.signatures,
            }),
            other => other,
        };
        let hash = envelope.hash(network_id)?;
        let (tx, signatures, fee_bump, inner_hash) = match &envelope {
            TransactionEnvelope::TxV0(_) => unreachable!("converted above"),
            TransactionEnvelope::Tx(e) => (e.tx.clone(), e.signatures.to_vec(), None, hash),
            TransactionEnvelope::TxFeeBump(e) => {
                let FeeBumpTransactionInnerTx::Tx(inner) = &e.tx.inner_tx;
                let inner_hash = inner.tx.hash(network_id)?;
                (
                    inner.tx.clone(),
                    inner.signatures.to_vec(),
                    Some(FeeBump {
                        fee_source: account_of(&e.tx.fee_source),
                        fee: e.tx.fee,
                        signatures: e.signatures.to_vec(),
                    }),
                    inner_hash,
                )
            }
        };
        Ok(Self {
            size: super::fees::tx_size(&envelope)?,
            envelope,
            hash,
            inner_hash,
            tx,
            signatures,
            fee_bump,
        })
    }

    pub fn source(&self) -> AccountId {
        account_of(&self.tx.source_account)
    }

    /// The account that pays the fee: the fee bump's source, or the
    /// transaction's.
    pub fn fee_source(&self) -> AccountId {
        match &self.fee_bump {
            Some(fb) => fb.fee_source.clone(),
            None => self.source(),
        }
    }

    pub fn operations(&self) -> &[Operation] {
        &self.tx.operations
    }

    pub fn op_source(&self, op: &Operation) -> AccountId {
        op.source_account
            .as_ref()
            .map(account_of)
            .unwrap_or_else(|| self.source())
    }

    pub fn soroban_data(&self) -> Option<&SorobanTransactionData> {
        match &self.tx.ext {
            TransactionExt::V1(d) => Some(d),
            TransactionExt::V0 => None,
        }
    }

    /// Whether this is a Soroban transaction: one whose operations are
    /// InvokeHostFunction, ExtendFootprintTtl or RestoreFootprint.
    pub fn is_soroban(&self) -> bool {
        self.operations().iter().any(|op| is_soroban_op(&op.body))
    }

    /// Whether stellar-core treats this as a classic transaction, for fees
    /// and checks: its first operation is not a Soroban one.
    pub fn is_classic(&self) -> bool {
        !self
            .operations()
            .first()
            .is_some_and(|op| is_soroban_op(&op.body))
    }
}

pub fn is_soroban_op(body: &OperationBody) -> bool {
    matches!(
        body,
        OperationBody::InvokeHostFunction(_)
            | OperationBody::ExtendFootprintTtl(_)
            | OperationBody::RestoreFootprint(_)
    )
}
