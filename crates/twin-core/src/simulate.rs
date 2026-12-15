//! simulateTransaction, run the way Stellar RPC 30.0.1 runs it.
//!
//! The checks, the auth-mode rules, the resource adjustments and the response
//! fields follow stellar-rpc's `simulate_transaction.go` and its preflight
//! library, so that a client sees the same answer from Twin as from mainnet
//! for the same state. Simulation itself is soroban-simulation 30.0.1, the
//! crate Stellar RPC calls.

use crate::impersonate::Impersonation;
use crate::state::View;
use crate::Twin;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use soroban_env_host::e2e_invoke::RecordingInvocationAuthMode;
use soroban_env_host::storage::{EntryWithLiveUntil, SnapshotSource};
use soroban_env_host::xdr::{
    AccountId, FeeBumpTransactionInnerTx, HostFunction, LedgerFootprint, LedgerKey, Memo,
    MuxedAccount, Operation, OperationBody, PublicKey, ReadXdr, SorobanTransactionData,
    TransactionEnvelope, TransactionExt, WriteXdr,
};
use soroban_env_host::HostError;
use soroban_env_host::{LedgerInfo, DEFAULT_XDR_RW_LIMITS};
use soroban_simulation::simulation::{
    simulate_extend_ttl_op, simulate_invoke_host_function_op, simulate_restore_op,
    InvokeHostFunctionSimulationResult, SimulationAdjustmentConfig,
};
use soroban_simulation::{AutoRestoringSnapshotSource, NetworkConfig};
use std::rc::Rc;

/// Simulation runs deep host recursion; Stellar RPC gives it 100 MiB.
const SIMULATION_STACK: usize = 100 * 1024 * 1024;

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
    let outcome = std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("twin-simulate".into())
            .stack_size(SIMULATION_STACK)
            .spawn_scoped(scope, || run(twin, params));
        match handle {
            Ok(h) => h
                .join()
                .unwrap_or_else(|_| Err(anyhow!("simulation panicked"))),
            Err(e) => Err(anyhow!("could not start a simulation thread: {e}")),
        }
    });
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
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("twin-call".into())
            .stack_size(SIMULATION_STACK)
            .spawn_scoped(
                scope,
                move || -> Result<InvokeHostFunctionSimulationResult> {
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
                },
            );
        match handle {
            Ok(h) => h
                .join()
                .unwrap_or_else(|_| Err(anyhow!("the call panicked"))),
            Err(e) => Err(anyhow!("could not start a thread for the call: {e}")),
        }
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
            // Enforcing auth for an impersonated account: Twin signs its
            // entries and shows the host its signer, as sendTransaction does.
            let mut source: Rc<dyn SnapshotSource> = view.clone();
            let mut entries = op.auth.to_vec();
            let mut signer: Option<Impersonation> = None;
            if let (Some(AuthMode::Enforce), Some(imp)) = (auth_mode, twin.impersonation()) {
                if let Some(signed) = imp.sign(twin.network_id(), ledger.sequence, &op.auth)? {
                    entries = signed;
                    source = Rc::new(Impersonated {
                        view: view.clone(),
                        imp: imp.clone(),
                    });
                    signer = Some(imp);
                }
            }
            let mode = match auth_mode.unwrap_or(AuthMode::Record) {
                AuthMode::Enforce => RecordingInvocationAuthMode::Enforcing(entries),
                AuthMode::Record => {
                    RecordingInvocationAuthMode::recording(true, params.use_upgraded_auth)
                }
                AuthMode::RecordAllowNonroot => {
                    RecordingInvocationAuthMode::recording(false, params.use_upgraded_auth)
                }
            };
            let result = simulate_invoke_host_function_op(
                source.clone(),
                &network_config,
                &adjustment,
                &ledger_info,
                op.host_function,
                mode,
                &input.source,
                prng_seed(&params.transaction, ledger.sequence),
                true,
            );
            if let Some(e) = storage_error(&view, ledger.sequence) {
                return Err(e);
            }
            let result = result?;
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
                            if let Some(imp) = &signer {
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

/// The state as the host sees it in a call for an impersonated account:
/// the account carries Twin's signer (crate::impersonate).
struct Impersonated {
    view: Rc<View>,
    imp: Impersonation,
}

impl SnapshotSource for Impersonated {
    fn get(&self, key: &Rc<LedgerKey>) -> Result<Option<EntryWithLiveUntil>, HostError> {
        let found = SnapshotSource::get(self.view.as_ref(), key)?;
        Ok(found.map(|(entry, live_until)| {
            match self.imp.with_signer(&entry) {
                Ok(Some(injected)) => (Rc::new(injected), live_until),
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
