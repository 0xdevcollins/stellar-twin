//! Twin's friendbot. Like testnet's, it sends a transaction: one that
//! creates the account, or for a contract a transfer of XLM. The account it
//! sends from is Twin's own, with a key made fresh for each run.

use crate::apply::frame::Frame;
use crate::apply::validate::account_key;
use crate::cheats::{self, Edit};
use crate::simulate::{simulate, SimulateParams};
use crate::{SendOutcome, Twin, XDR_LIMITS};
use anyhow::{anyhow, bail, Result};
use ed25519_dalek::{Signer, SigningKey};
use soroban_env_host::xdr::{
    AccountId, Asset, ContractId, CreateAccountOp, DecoratedSignature, HostFunction,
    InvokeContractArgs, InvokeHostFunctionOp, LedgerEntryData, LedgerEntryExt, Memo, MuxedAccount,
    Operation, OperationBody, Preconditions, PublicKey, ReadXdr, ScAddress, ScSymbol, ScVal,
    SequenceNumber, Signature, SignatureHint, SorobanAuthorizationEntry, SorobanTransactionData,
    Transaction, TransactionEnvelope, TransactionExt, TransactionV1Envelope, Uint256, VecM,
    WriteXdr,
};
use std::str::FromStr;

/// What friendbot gives: 10,000 XLM, as on testnet.
pub const STARTING_BALANCE: i64 = 10_000 * 10_000_000;

/// What friendbot's own account is filled up to: a billion XLM.
const FUNDS: i64 = 1_000_000_000 * 10_000_000;

/// The most friendbot bids for a transaction, besides its resource fee. It
/// pays the base fee, as everyone does on Twin.
const MAX_INCLUSION_FEE: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FriendbotOutcome {
    /// Funded by the transaction with this hash.
    Funded([u8; 32]),
    AlreadyFunded,
}

impl Twin {
    /// Gives a new account, or any contract, 10,000 XLM.
    pub fn friendbot(&self, address: &str) -> Result<FriendbotOutcome> {
        let to = ScAddress::from_str(address)
            .ok()
            .filter(|a| matches!(a, ScAddress::Account(_) | ScAddress::Contract(_)))
            .ok_or_else(|| {
                anyhow!("{address:?} is not an account (G...) or contract (C...) address")
            })?;
        // One at a time: each transaction needs the sequence number the last
        // one left.
        let key = self.friendbot_key.lock().unwrap();
        let source = AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
            key.verifying_key().to_bytes(),
        )));
        let sequence = self.fill_friendbot(&source)?;
        let mut tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(key.verifying_key().to_bytes())),
            fee: MAX_INCLUSION_FEE,
            seq_num: SequenceNumber(sequence + 1),
            cond: Preconditions::None,
            memo: Memo::None,
            operations: VecM::default(),
            ext: TransactionExt::V0,
        };
        match to {
            ScAddress::Account(destination) => {
                if self.view().get(&account_key(&destination))?.is_some() {
                    return Ok(FriendbotOutcome::AlreadyFunded);
                }
                tx.operations = one(OperationBody::CreateAccount(CreateAccountOp {
                    destination,
                    starting_balance: STARTING_BALANCE,
                }))?;
            }
            to => self.prepare_transfer(&mut tx, source, to)?,
        }

        let mut envelope = TransactionV1Envelope {
            tx,
            signatures: VecM::default(),
        };
        let hash = Frame::new(TransactionEnvelope::Tx(envelope.clone()), self.network_id)?.hash;
        envelope.signatures = vec![sign(&key, &hash)?].try_into()?;
        match self.send_transaction(TransactionEnvelope::Tx(envelope))? {
            SendOutcome::Pending { hash, .. } => match self.chain().tx(&hash) {
                Some(record) if record.successful => Ok(FriendbotOutcome::Funded(hash)),
                _ => bail!("friendbot's transaction {} failed", hex::encode(hash)),
            },
            SendOutcome::Rejected { result, .. } => {
                bail!(
                    "friendbot's transaction was rejected: {}",
                    result.result.name()
                )
            }
            SendOutcome::Refused(why) => bail!(why),
        }
    }

    /// Writes friendbot's account if it is not there or is running low, and
    /// returns its sequence number.
    fn fill_friendbot(&self, id: &AccountId) -> Result<i64> {
        let mut edit = Edit::begin(self);
        let existing = edit.get(&account_key(id))?;
        let mut account = match existing.as_ref().map(|e| &e.entry.data) {
            Some(LedgerEntryData::Account(a)) if a.balance > FUNDS / 2 => return Ok(a.seq_num.0),
            Some(LedgerEntryData::Account(a)) => a.clone(),
            _ => cheats::new_account(id.clone(), 0, edit.ledger().sequence),
        };
        account.balance = FUNDS;
        let sequence = account.seq_num.0;
        edit.put(
            account_key(id),
            LedgerEntryData::Account(account),
            LedgerEntryExt::V0,
            None,
        )?;
        edit.commit();
        Ok(sequence)
    }

    /// Makes `tx` a transfer of XLM from friendbot to `to`, simulated for its
    /// resources as any client would.
    fn prepare_transfer(&self, tx: &mut Transaction, from: AccountId, to: ScAddress) -> Result<()> {
        let xlm: ContractId = cheats::asset_contract(self.network_id, &Asset::Native)?;
        let mut call = InvokeHostFunctionOp {
            host_function: HostFunction::InvokeContract(InvokeContractArgs {
                contract_address: ScAddress::Contract(xlm),
                function_name: ScSymbol("transfer".try_into()?),
                args: vec![
                    ScVal::Address(ScAddress::Account(from)),
                    ScVal::Address(to),
                    cheats::i128_val(STARTING_BALANCE.into()),
                ]
                .try_into()?,
            }),
            auth: VecM::default(),
        };
        tx.operations = one(OperationBody::InvokeHostFunction(call.clone()))?;
        let unsigned = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx: tx.clone(),
            signatures: VecM::default(),
        });
        let reply = simulate(
            self,
            &SimulateParams {
                transaction: unsigned.to_xdr_base64(XDR_LIMITS)?,
                resource_config: None,
                auth_mode: None,
                xdr_format: None,
                use_upgraded_auth: false,
            },
        );
        if let Some(error) = reply["error"].as_str() {
            bail!("simulating friendbot's transfer: {error}");
        }
        let field = |v: &serde_json::Value, what: &str| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow!("internal error: no {what} from simulation"))
        };
        call.auth = reply["results"][0]["auth"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                let entry = field(a, "auth")?;
                Ok(SorobanAuthorizationEntry::from_xdr_base64(
                    entry, XDR_LIMITS,
                )?)
            })
            .collect::<Result<Vec<_>>>()?
            .try_into()?;
        let data = field(&reply["transactionData"], "transaction data")?;
        let resource_fee: u32 = field(&reply["minResourceFee"], "resource fee")?.parse()?;
        tx.operations = one(OperationBody::InvokeHostFunction(call))?;
        tx.ext = TransactionExt::V1(SorobanTransactionData::from_xdr_base64(data, XDR_LIMITS)?);
        tx.fee = MAX_INCLUSION_FEE.saturating_add(resource_fee);
        Ok(())
    }
}

fn one(body: OperationBody) -> Result<VecM<Operation, 100>> {
    Ok(vec![Operation {
        source_account: None,
        body,
    }]
    .try_into()?)
}

fn sign(key: &SigningKey, hash: &[u8; 32]) -> Result<DecoratedSignature> {
    let public = key.verifying_key().to_bytes();
    Ok(DecoratedSignature {
        hint: SignatureHint(public[28..].try_into()?),
        signature: Signature(key.sign(hash).to_bytes().to_vec().try_into()?),
    })
}
