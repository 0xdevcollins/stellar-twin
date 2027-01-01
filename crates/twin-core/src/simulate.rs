//! simulateTransaction, run the way Stellar RPC 30.0.1 runs it.
//!
//! The checks, the auth-mode rules, the resource adjustments and the response
//! fields follow stellar-rpc's `simulate_transaction.go` and its preflight
//! library, so that a client sees the same answer from Twin as from mainnet
//! for the same state. Simulation itself is soroban-simulation 30.0.1, the
//! crate Stellar RPC calls.

use crate::cheats::instance_key;
use crate::impersonate::{code_hash, Impersonation};
use crate::platform::on_deep_stack;
use crate::state::View;
use crate::Twin;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use soroban_env_host::e2e_invoke::RecordingInvocationAuthMode;
use soroban_env_host::storage::{EntryWithLiveUntil, SnapshotSource};
use soroban_env_host::xdr::{
    AccountId, FeeBumpTransactionInnerTx, Hash, HostFunction, LedgerEntry, LedgerEntryData,
    LedgerFootprint, LedgerKey, Memo, MuxedAccount, Operation, OperationBody, PublicKey, ReadXdr,
    SorobanAuthorizationEntry, SorobanTransactionData, TransactionEnvelope, TransactionExt,
    WriteXdr,
};
use soroban_env_host::HostError;
use soroban_env_host::{LedgerInfo, DEFAULT_XDR_RW_LIMITS};
use soroban_simulation::simulation::{
    simulate_extend_ttl_op, simulate_invoke_host_function_op, simulate_restore_op,
    InvokeHostFunctionSimulationResult, SimulationAdjustmentConfig,
};
use soroban_simulation::{AutoRestoringSnapshotSource, NetworkConfig};
use std::collections::BTreeSet;
use std::rc::Rc;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulateParams {
    pub transaction: String,
    #[serde(default)]
    pub resource_config: Option<ResourceConfig>,
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default)]
    pub xdr_format: Option<String>,
    #[serde(default)]
    pub use_upgraded_auth: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceConfig {
    #[serde(default)]
    pub instruction_leeway: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthMode {
    Enforce,
    Record,
    RecordAllowNonroot,
}

/// What simulation reads from the envelope. For a fee bump it comes from the
/// inner transaction.
struct Input {
    op: Operation,
    source: AccountId,
    footprint: Option<LedgerFootprint>,
}

/// Runs a simulation on its own thread with a large stack and returns the
/// RPC result object. Problems with the request come back in its `error`
/// field, as Stellar RPC reports them.
pub fn simulate(twin: &Twin, params: &SimulateParams) -> Value {
    let latest = twin.ledger().sequence;
    let outcome = on_deep_stack("twin-simulate", "simulation", || run(twin, params));
    match outcome {
        Ok(v) => v,
        Err(e) => json!({"error": format!("{e:#}"), "latestLedger": latest}),
    }
}

/// Runs `host_function` as `source` in simulation over `view`, for Twin's own
/// use: cheat methods that need to see what a contract reads or returns.
/// Auth is recorded, not enforced.
pub fn call(
    twin: &Twin,
    view: View,
    host_function: HostFunction,
    source: &AccountId,
) -> Result<InvokeHostFunctionSimulationResult> {
    let ledger = twin.ledger();
    let network_id = twin.network_id();
    on_deep_stack("twin-call", "the call", move || {
        let view = Rc::new(view);
        let network_config = NetworkConfig::load_from_snapshot(view.as_ref())
            .map_err(|e| storage_error(&view, ledger.sequence).unwrap_or(e))?;
        let mut ledger_info = LedgerInfo {
            protocol_version: ledger.protocol_version,
            sequence_number: ledger.sequence,
            timestamp: ledger.close_time,
            network_id,
            base_reserve: ledger.base_reserve,
            ..Default::default()
        };
        network_config.fill_config_fields_in_ledger_info(&mut ledger_info);
        let result = simulate_invoke_host_function_op(
            view.clone(),
            &network_config,
            &SimulationAdjustmentConfig::no_adjustments(),
            &ledger_info,
            host_function,
            RecordingInvocationAuthMode::recording(false, false),
            source,
            [0; 32],
            true,
        );
        if let Some(e) = storage_error(&view, ledger.sequence) {
            return Err(e);
        }
        result
    })
}

fn run(twin: &Twin, params: &SimulateParams) -> Result<Value> {
    let ledger = twin.ledger();
    match params.xdr_format.as_deref() {
        None | Some("") | Some("base64") => {}
        Some("json") => {
            return Err(anyhow!(
                "Twin does not support xdrFormat \"json\" yet; ask for base64"
            ))
        }
        Some(other) => {
            return Err(anyhow!(
                "expected 'base64' or 'json' for 'xdrFormat', got '{other}'"
            ))
        }
    }
    let input = read_input(&params.transaction)?;
    let auth_mode = auth_mode_for(&input.op.body, params.auth_mode.as_deref())?;
    match &input.op.body {
        OperationBody::InvokeHostFunction(_) => {}
        OperationBody::ExtendFootprintTtl(_) | OperationBody::RestoreFootprint(_) => {
            if input.footprint.is_none() {
                return Err(anyhow!(
                    "To perform a SimulateTransaction for ExtendFootprintTtl or RestoreFootprint operations, SorobanTransactionData must be provided"
                ));
            }
        }
        other => {
            return Err(anyhow!(
                "Transaction contains unsupported operation type: OperationType{}",
                other.discriminant().name()
            ))
        }
    }

    let view = Rc::new(twin.view());
    let network_config = NetworkConfig::load_from_snapshot(view.as_ref())
        .map_err(|e| storage_error(&view, ledger.sequence).unwrap_or(e))?;
    let mut ledger_info = LedgerInfo {
        protocol_version: ledger.protocol_version,
        sequence_number: ledger.sequence,
        timestamp: ledger.close_time,
        network_id: twin.network_id(),
        base_reserve: ledger.base_reserve,
        ..Default::default()
    };
    network_config.fill_config_fields_in_ledger_info(&mut ledger_info);

    let mut out = Map::new();
    match input.op.body {
        OperationBody::InvokeHostFunction(op) => {
            let mut adjustment = SimulationAdjustmentConfig::default_adjustment();
            let leeway = params
                .resource_config
                .as_ref()
                .map(|c| c.instruction_leeway)
                .unwrap_or_default();
            adjustment.instructions.additive_factor = adjustment
                .instructions
                .additive_factor
                .max(u32::try_from(leeway)?);
            let simulate = |source: Rc<dyn SnapshotSource>, mode| {
                let result = simulate_invoke_host_function_op(
                    source,
                    &network_config,
                    &adjustment,
                    &ledger_info,
                    op.host_function.clone(),
                    mode,
                    &input.source,
                    prng_seed(&params.transaction, ledger.sequence),
                    true,
                );
                match storage_error(&view, ledger.sequence) {
                    Some(e) => Err(e),
                    None => result,
                }
            };
            let imp = twin.impersonation();
            // Enforcing auth for those impersonated: Twin signs their entries
            // and shows the host what accepts them, as sendTransaction does.
            let signed_by_twin = |entries: &[SorobanAuthorizationEntry]| -> Result<Option<_>> {
                let Some(imp) = &imp else { return Ok(None) };
                let Some(signed) = imp.sign(twin.network_id(), ledger.sequence, entries)? else {
                    return Ok(None);
                };
                let source = Impersonated::new(view.clone(), imp.clone(), entries)?;
                Ok(Some((
                    Rc::new(source),
                    RecordingInvocationAuthMode::Enforcing(signed),
                )))
            };
            let mut signer: Option<&Impersonation> = None;
            let result = match auth_mode.unwrap_or(AuthMode::Record) {
                AuthMode::Enforce => match signed_by_twin(&op.auth)? {
                    Some((source, mode)) => {
                        signer = imp.as_ref();
                        simulate(source, mode)?
                    }
                    None => simulate(
                        view.clone(),
                        RecordingInvocationAuthMode::Enforcing(op.auth.to_vec()),
                    )?,
                },
                record => {
                    let root_only = matches!(record, AuthMode::Record);
                    let recorded = simulate(
                        view.clone(),
                        RecordingInvocationAuthMode::recording(root_only, params.use_upgraded_auth),
                    )?;
                    // Recording counts nothing for a contract's check of its
                    // own, so what it returns would not be enough to send.
                    let checked_by_twin = imp.as_ref().is_some_and(|imp| {
                        recorded.invoke_result.is_ok()
                            && !imp.contracts_in(&recorded.auth).is_empty()
                            && imp.covers_all(&recorded.auth)
                    });
                    match checked_by_twin.then(|| signed_by_twin(&recorded.auth)) {
                        Some(signed) => {
                            let (source, mode) = signed?.expect("Twin signs these");
                            signer = imp.as_ref();
                            InvokeHostFunctionSimulationResult {
                                auth: recorded.auth,
                                ..simulate(source, mode)?
                            }
                        }
                        None => recorded,
                    }
                }
            };
            if let Err(e) = &result.invoke_result {
                out.insert("error".into(), json!(format!("HostError: {:?}", e.error)));
            }
            if let Some(data) = &result.transaction_data {
                put_transaction_data(&mut out, data)?;
            }
            if !result.diagnostic_events.is_empty() {
                let events = result
                    .diagnostic_events
                    .iter()
                    .map(|e| e.to_xdr_base64(DEFAULT_XDR_RW_LIMITS))
                    .collect::<Result<Vec<_>, _>>()?;
                out.insert("events".into(), json!(events));
            }
            if let Ok(value) = &result.invoke_result {
                let auth = result
                    .auth
                    .iter()
                    .map(|a| a.to_xdr_base64(DEFAULT_XDR_RW_LIMITS))
                    .collect::<Result<Vec<_>, _>>()?;
                out.insert(
                    "results".into(),
                    json!([{"auth": auth, "xdr": value.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?}]),
                );
            }
            let mut changes = Vec::new();
            for diff in &result.modified_entries {
                let (kind, entry) = match (&diff.state_before, &diff.state_after) {
                    (Some(b), Some(_)) => ("updated", b),
                    (Some(b), None) => ("deleted", b),
                    (None, Some(a)) => ("created", a),
                    (None, None) => continue,
                };
                let encode = |e: &Option<soroban_env_host::xdr::LedgerEntry>| -> Result<Value> {
                    Ok(match e {
                        Some(e) => {
                            let mut e = e.clone();
                            if let Some(imp) = signer {
                                imp.strip(&mut e);
                            }
                            json!(e.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?)
                        }
                        None => Value::Null,
                    })
                };
                changes.push(json!({
                    "type": kind,
                    "key": entry.to_key().to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
                    "before": encode(&diff.state_before)?,
                    "after": encode(&diff.state_after)?,
                }));
            }
            if !changes.is_empty() {
                out.insert("stateChanges".into(), json!(changes));
            }
        }
        OperationBody::ExtendFootprintTtl(op) => {
            let footprint = input.footprint.expect("checked above");
            let keys = unique(footprint.read_only.as_slice());
            let adjustment = SimulationAdjustmentConfig::default_adjustment();
            let restoring = AutoRestoringSnapshotSource::new(view.clone(), &ledger_info)?;
            let extended = simulate_extend_ttl_op(
                &restoring,
                &network_config,
                &adjustment,
                &ledger_info,
                &keys,
                op.extend_to,
            );
            let (data, restore) = match extended {
                Ok(r) => (
                    Some(r.transaction_data),
                    restoring.simulate_restore_keys_op(&network_config, &adjustment, &ledger_info),
                ),
                Err(e) => (None, Err(e)),
            };
            if let Some(e) = storage_error(&view, ledger.sequence) {
                return Err(e);
            }
            if let Err(e) = &restore {
                out.insert("error".into(), json!(format!("{e:#}")));
            }
            if let Some(data) = &data {
                put_transaction_data(&mut out, data)?;
            }
            if let Ok(Some(preamble)) = &restore {
                out.insert(
                    "restorePreamble".into(),
                    json!({
                        "transactionData": preamble.transaction_data.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?,
                        "minResourceFee": preamble.transaction_data.resource_fee.to_string(),
                    }),
                );
            }
        }
        OperationBody::RestoreFootprint(_) => {
            let footprint = input.footprint.expect("checked above");
            let keys = unique(footprint.read_write.as_slice());
            let restored = simulate_restore_op(
                view.as_ref(),
                &network_config,
                &SimulationAdjustmentConfig::default_adjustment(),
                &ledger_info,
                &keys,
            );
            if let Some(e) = storage_error(&view, ledger.sequence) {
                return Err(e);
            }
            match restored {
                Ok(r) => put_transaction_data(&mut out, &r.transaction_data)?,
                Err(e) => {
                    out.insert("error".into(), json!(format!("{e:#}")));
                }
            }
        }
        _ => unreachable!("checked above"),
    }
    out.insert("latestLedger".into(), json!(ledger.sequence));
    Ok(Value::Object(out))
}

fn put_transaction_data(out: &mut Map<String, Value>, data: &SorobanTransactionData) -> Result<()> {
    out.insert(
        "transactionData".into(),
        json!(data.to_xdr_base64(DEFAULT_XDR_RW_LIMITS)?),
    );
    if data.resource_fee != 0 {
        out.insert(
            "minResourceFee".into(),
            json!(data.resource_fee.to_string()),
        );
    }
    Ok(())
}

/// A failed read discards the simulation, as Stellar RPC does: its result
/// would rest on state Twin could not read.
fn storage_error(view: &View, ledger: u32) -> Option<anyhow::Error> {
    view.take_failure()
        .map(|e| anyhow!("could not read the ledger state at ledger {ledger}: {e:#}"))
}

fn read_input(envelope: &str) -> Result<Input> {
    let envelope = TransactionEnvelope::from_xdr_base64(envelope, DEFAULT_XDR_RW_LIMITS)
        .map_err(|_| anyhow!("Could not unmarshal transaction"))?;
    let (source, ops, memo, footprint) = match envelope {
        TransactionEnvelope::TxV0(e) => (
            AccountId(PublicKey::PublicKeyTypeEd25519(e.tx.source_account_ed25519)),
            e.tx.operations.to_vec(),
            e.tx.memo,
            None,
        ),
        TransactionEnvelope::Tx(e) => (
            muxed_to_account(&e.tx.source_account),
            e.tx.operations.to_vec(),
            e.tx.memo,
            soroban_footprint(&e.tx.ext),
        ),
        TransactionEnvelope::TxFeeBump(e) => {
            let FeeBumpTransactionInnerTx::Tx(inner) = e.tx.inner_tx;
            (
                muxed_to_account(&inner.tx.source_account),
                inner.tx.operations.to_vec(),
                inner.tx.memo,
                soroban_footprint(&inner.tx.ext),
            )
        }
    };
    if ops.len() != 1 {
        return Err(anyhow!("Transaction contains more than one operation"));
    }
    if !matches!(memo, Memo::None) {
        return Err(anyhow!(
            "Transaction contains a memo. Soroban transactions do not support memos."
        ));
    }
    let op = ops.into_iter().next().expect("one operation");
    let source = op
        .source_account
        .as_ref()
        .map(muxed_to_account)
        .unwrap_or(source);
    Ok(Input {
        op,
        source,
        footprint,
    })
}

fn soroban_footprint(ext: &TransactionExt) -> Option<LedgerFootprint> {
    match ext {
        TransactionExt::V0 => None,
        TransactionExt::V1(data) => Some(data.resources.footprint.clone()),
    }
}

fn muxed_to_account(m: &MuxedAccount) -> AccountId {
    match m {
        MuxedAccount::Ed25519(k) => AccountId(PublicKey::PublicKeyTypeEd25519(k.clone())),
        MuxedAccount::MuxedEd25519(m) => {
            AccountId(PublicKey::PublicKeyTypeEd25519(m.ed25519.clone()))
        }
    }
}

/// The auth mode to simulate with, following Stellar RPC: enforce when the
/// operation carries auth entries, record when it does not, and never record
/// over entries the caller supplied.
fn auth_mode_for(body: &OperationBody, requested: Option<&str>) -> Result<Option<AuthMode>> {
    let requested = match requested.unwrap_or("") {
        "" => None,
        "enforce" => Some(AuthMode::Enforce),
        "record" => Some(AuthMode::Record),
        "record_allow_nonroot" => Some(AuthMode::RecordAllowNonroot),
        _ => {
            return Err(anyhow!(
            "optional 'authMode' must be one of enforce,record,record_allow_nonroot when included"
        ))
        }
    };
    match body {
        OperationBody::InvokeHostFunction(op) => {
            let has_auth = !op.auth.is_empty();
            match requested {
                None => Ok(Some(if has_auth {
                    AuthMode::Enforce
                } else {
                    AuthMode::Record
                })),
                Some(AuthMode::Record) if has_auth => Err(anyhow!(
                    "cannot set authMode to 'record' with an auth footprint"
                )),
                Some(AuthMode::RecordAllowNonroot) if has_auth => Err(anyhow!(
                    "cannot set authMode to 'record_allow_nonroot' with an auth footprint"
                )),
                Some(m) => Ok(Some(m)),
            }
        }
        OperationBody::ExtendFootprintTtl(_) | OperationBody::RestoreFootprint(_) => {
            if requested.is_some() {
                Err(anyhow!(
                    "cannot set authMode with non-InvokeHostFunction operations"
                ))
            } else {
                Ok(None)
            }
        }
        other => Err(anyhow!(
            "transaction contains unsupported operation type: OperationType{}",
            other.discriminant().name()
        )),
    }
}

/// Each key once, sorted, so the footprint lists each once.
fn unique(keys: &[LedgerKey]) -> Vec<LedgerKey> {
    let mut keys = keys.to_vec();
    keys.sort();
    keys.dedup();
    keys
}

/// Stellar RPC seeds the host's PRNG at random. Twin derives the seed from
/// the transaction and the ledger, so the same simulation gives the same
/// answer twice.
fn prng_seed(envelope: &str, ledger: u32) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(envelope.as_bytes());
    hasher.update(ledger.to_be_bytes());
    hasher.finalize().into()
}

/// The state as the host sees it in a call for those impersonated: an
/// account carries Twin's signer, and a contract's code accepts Twin's
/// signature (crate::impersonate).
struct Impersonated {
    view: Rc<View>,
    imp: Impersonation,
    /// The code of each impersonated contract that `entries` name.
    acting: BTreeSet<Hash>,
}

impl Impersonated {
    fn new(
        view: Rc<View>,
        imp: Impersonation,
        entries: &[SorobanAuthorizationEntry],
    ) -> Result<Self> {
        let contracts: Vec<_> = imp.contracts_in(entries).into_iter().collect();
        let keys: Vec<LedgerKey> = contracts.iter().map(instance_key).collect();
        let found = view.get_many(&keys)?;
        let acting = contracts
            .iter()
            .zip(found)
            .map(|(c, e)| code_hash(c, e.as_ref().map(|e| &*e.entry)))
            .collect::<Result<_>>()?;
        Ok(Self { view, imp, acting })
    }

    fn shown(&self, entry: &LedgerEntry) -> Result<Option<LedgerEntry>> {
        match &entry.data {
            LedgerEntryData::ContractCode(code) if self.acting.contains(&code.hash) => {
                let mut code = code.clone();
                code.code = self.imp.accepting(&code.code)?.try_into()?;
                Ok(Some(LedgerEntry {
                    data: LedgerEntryData::ContractCode(code),
                    ..entry.clone()
                }))
            }
            _ => self.imp.with_signer(entry),
        }
    }
}

impl SnapshotSource for Impersonated {
    fn get(&self, key: &Rc<LedgerKey>) -> Result<Option<EntryWithLiveUntil>, HostError> {
        let found = SnapshotSource::get(self.view.as_ref(), key)?;
        Ok(found.map(|(entry, live_until)| {
            match self.shown(&entry) {
                Ok(Some(shown)) => (Rc::new(shown), live_until),
                // A full account keeps its signers; the host then reports
                // the failed signature check.
                _ => (entry, live_until),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{
        Asset, ContractExecutable, ContractIdPreimage, CreateContractArgs, ExtendFootprintTtlOp,
        ExtensionPoint, HostFunction, InvokeHostFunctionOp, SorobanAuthorizationEntry,
        SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials,
    };

    fn invoke(with_auth: bool) -> OperationBody {
        let auth = if with_auth {
            vec![SorobanAuthorizationEntry {
                credentials: SorobanCredentials::SourceAccount,
                root_invocation: SorobanAuthorizedInvocation {
                    function: SorobanAuthorizedFunction::CreateContractHostFn(CreateContractArgs {
                        contract_id_preimage: ContractIdPreimage::Asset(Asset::Native),
                        executable: ContractExecutable::StellarAsset,
                    }),
                    sub_invocations: Default::default(),
                },
            }]
        } else {
            vec![]
        };
        OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
            host_function: HostFunction::UploadContractWasm(Default::default()),
            auth: auth.try_into().unwrap(),
        })
    }

    #[test]
    fn auth_mode_defaults_follow_stellar_rpc() {
        assert_eq!(
            auth_mode_for(&invoke(true), None).unwrap(),
            Some(AuthMode::Enforce)
        );
        assert_eq!(
            auth_mode_for(&invoke(false), None).unwrap(),
            Some(AuthMode::Record)
        );
        assert_eq!(
            auth_mode_for(&invoke(false), Some("")).unwrap(),
            Some(AuthMode::Record)
        );
    }

    #[test]
    fn recording_over_supplied_auth_is_refused() {
        let err = auth_mode_for(&invoke(true), Some("record")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot set authMode to 'record' with an auth footprint"
        );
        assert!(auth_mode_for(&invoke(true), Some("enforce")).is_ok());
        assert!(auth_mode_for(&invoke(false), Some("bogus")).is_err());
    }

    #[test]
    fn auth_mode_is_refused_for_ttl_operations() {
        let extend = OperationBody::ExtendFootprintTtl(ExtendFootprintTtlOp {
            ext: ExtensionPoint::V0,
            extend_to: 10,
        });
        assert!(auth_mode_for(&extend, None).unwrap().is_none());
        assert!(auth_mode_for(&extend, Some("enforce")).is_err());
    }

    #[test]
    fn envelope_errors_match_stellar_rpc() {
        assert_eq!(
            read_input("not xdr").err().unwrap().to_string(),
            "Could not unmarshal transaction"
        );
    }

    #[test]
    fn prng_seed_is_deterministic() {
        assert_eq!(prng_seed("AAAA", 5), prng_seed("AAAA", 5));
        assert_ne!(prng_seed("AAAA", 5), prng_seed("AAAA", 6));
    }
}
