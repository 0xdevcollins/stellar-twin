//! The three Soroban operations, applied as stellar-core 30 applies them
//! (InvokeHostFunctionOpFrame, ExtendFootprintTTLOpFrame and
//! RestoreFootprintOpFrame on the parallel apply path).
//!
//! One difference from stellar-core, invisible to results and fees: Twin
//! has no hot archive. A persistent entry mainnet has evicted is one Twin
//! cannot read, so Twin treats it as absent.

use super::fees::{self, archived_indices, is_persistent, is_soroban_entry};
use super::modules::Modules;
use super::validate::diag_error;
use super::working::{changes, ttl_entry, ttl_key, Working};
use crate::chain::sha256;
use crate::cheats::instance_key;
use crate::impersonate::{code_hash, Impersonation};
use crate::network::Settings;
use crate::platform::Instant;
use crate::state::StoredEntry;
use crate::trace::Recorder;
use crate::XDR_LIMITS;
use anyhow::Result;
use soroban_env_host::budget::Budget;
use soroban_env_host::e2e_invoke::{self, entry_size_for_rent, TtlLedgerEntryMeta};
use soroban_env_host::fees::{compute_rent_fee, LedgerEntryRentChange};
use soroban_env_host::xdr::{
    AccountId, ContractCodeEntry, ContractDataDurability, ContractEvent, ContractEventBody,
    ContractEventType, ContractEventV0, DiagnosticEvent, ExtendFootprintTtlOp,
    ExtendFootprintTtlResult, ExtensionPoint, Hash, InvokeHostFunctionOp, InvokeHostFunctionResult,
    InvokeHostFunctionSuccessPreImage, LedgerEntry, LedgerEntryChange, LedgerEntryData, LedgerKey,
    OperationResult, OperationResultTr, ReadXdr, RestoreFootprintResult, ScBytes, ScError,
    ScErrorCode, ScErrorType, ScString, ScSymbol, ScVal, SorobanAuthorizationEntry,
    SorobanTransactionData, WriteXdr,
};
use soroban_env_host::{LedgerInfo, ModuleCache};
use std::collections::{BTreeSet, HashMap, HashSet};

/// What an operation needs besides the state.
pub struct OpContext<'a> {
    pub settings: &'a Settings,
    /// The ledger being applied.
    pub ledger_info: LedgerInfo,
    pub data: &'a SorobanTransactionData,
    pub tx_size: u32,
    pub is_restore: bool,
    pub prng_seed: [u8; 32],
    pub modules: &'a Modules,
    /// Accounts acting without their keys (crate::impersonate).
    pub impersonation: Option<&'a Impersonation>,
    /// Records the host's call frames for twin_trace.
    pub recorder: &'a Recorder,
}

/// The refundable part of the resource fee: what rent and events used, out
/// of what the transaction offered (stellar-core's RefundableFeeTracker).
pub struct Refundable {
    pub max: i64,
    pub rent: i64,
    pub events_bytes: u32,
    pub consumed: i64,
}

impl Refundable {
    pub fn new(max: i64) -> Self {
        Self {
            max,
            rent: 0,
            events_bytes: 0,
            consumed: 0,
        }
    }

    fn consume(
        &mut self,
        cx: &OpContext,
        events_bytes: u32,
        rent: i64,
        diag: &mut Vec<DiagnosticEvent>,
    ) -> bool {
        self.events_bytes += events_bytes;
        self.rent += rent;
        if self.max < self.rent {
            // stellar-core leaves the "{} > {}" in its message unformatted.
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "refundable resource fee was not sufficient to cover the ledger storage rent: {} > {}",
                &[self.rent as u64, self.max as u64],
            ));
            return false;
        }
        let (_, events_fee) = fees::resource_fee(
            cx.settings,
            cx.data,
            cx.is_restore,
            cx.tx_size,
            self.events_bytes,
        );
        self.consumed = self.rent + events_fee;
        if self.max < self.consumed {
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "refundable resource fee was not sufficient to cover the events fee after paying for ledger storage rent: {} > {}",
                &[events_fee as u64, (self.max - self.rent) as u64],
            ));
            return false;
        }
        true
    }

    /// A failed transaction is refunded everything refundable.
    pub fn reset(&mut self) {
        self.rent = 0;
        self.events_bytes = 0;
        self.consumed = 0;
    }

    pub fn refund(&self) -> i64 {
        self.max - self.consumed
    }
}

pub enum OpOutcome {
    Success {
        result: OperationResult,
        changes: Vec<LedgerEntryChange>,
        events: Vec<ContractEvent>,
        return_value: Option<ScVal>,
    },
    Failed(OperationResult),
    /// The host hit an internal error; stellar-core fails the transaction
    /// with txINTERNAL_ERROR.
    InternalError,
}

fn invoke_failed(code: InvokeHostFunctionResult) -> Result<OpOutcome> {
    Ok(OpOutcome::Failed(OperationResult::OpInner(
        OperationResultTr::InvokeHostFunction(code),
    )))
}

fn xdr_len(v: &impl WriteXdr) -> Result<u32> {
    Ok(v.to_xdr(XDR_LIMITS)?.len() as u32)
}

/// Fails if an entry is over the network's size limits
/// (validateContractLedgerEntry). `size` is the whole entry's XDR size.
fn entry_too_large(
    key: &LedgerKey,
    size: u32,
    s: &Settings,
    diag: &mut Vec<DiagnosticEvent>,
) -> bool {
    let (max, message) = match key {
        LedgerKey::ContractCode(_) => (
            s.max_contract_size,
            "Wasm size exceeds network config maximum contract size",
        ),
        LedgerKey::ContractData(_) => (
            s.max_contract_data_entry_size,
            "ContractData size exceeds network config maximum size",
        ),
        _ => return false,
    };
    if size > max {
        diag.push(diag_error(
            ScErrorType::Budget,
            ScErrorCode::ExceededLimit,
            message,
            &[u64::from(size), u64::from(max)],
        ));
        return true;
    }
    false
}

fn archived_error(key: &LedgerKey) -> DiagnosticEvent {
    let mut event = diag_error(ScErrorType::Value, ScErrorCode::InvalidInput, "", &[]);
    let (message, args): (&str, Vec<ScVal>) = match key {
        LedgerKey::ContractCode(c) => (
            "trying to access an archived contract code entry",
            vec![ScVal::Bytes(ScBytes(
                c.hash.0.to_vec().try_into().unwrap_or_default(),
            ))],
        ),
        LedgerKey::ContractData(d) => (
            "trying to access an archived contract data entry",
            vec![ScVal::Address(d.contract.clone()), d.key.clone()],
        ),
        _ => ("trying to access an archived entry", vec![]),
    };
    let mut data = vec![ScVal::String(ScString(
        message.try_into().unwrap_or_default(),
    ))];
    data.extend(args);
    let ContractEventBody::V0(body) = &mut event.event.body;
    {
        body.data = ScVal::Vec(Some(data.try_into().unwrap_or_default()));
    }
    event
}

fn budget_for(s: &Settings, instructions: u64, memory: u64) -> Result<Budget> {
    Ok(Budget::try_from_configs(
        instructions,
        memory,
        s.config.cpu_cost_params.clone(),
        s.config.memory_cost_params.clone(),
    )?)
}

/// What stellar-core counts in its `core_metrics` diagnostic events.
#[derive(Default)]
struct Metrics {
    read_entry: u64,
    write_entry: u64,
    ledger_read_byte: u64,
    ledger_write_byte: u64,
    read_key_byte: u64,
    write_key_byte: u64,
    read_data_byte: u64,
    write_data_byte: u64,
    read_code_byte: u64,
    write_code_byte: u64,
    emit_event: u64,
    emit_event_byte: u64,
    cpu_insn: u64,
    mem_byte: u64,
    invoke_time_nsecs: u64,
    max_rw_key_byte: u64,
    max_rw_data_byte: u64,
    max_rw_code_byte: u64,
    max_emit_event_byte: u64,
}

impl Metrics {
    fn note_read(&mut self, key: &LedgerKey, key_size: u32, entry_size: u32) {
        self.read_entry += 1;
        self.read_key_byte += u64::from(key_size);
        self.max_rw_key_byte = self.max_rw_key_byte.max(u64::from(key_size));
        self.note_entry(key, entry_size, false);
    }

    fn note_write(&mut self, key: &LedgerKey, key_size: u32, entry_size: u32) {
        self.write_entry += 1;
        self.write_key_byte += u64::from(key_size);
        self.max_rw_key_byte = self.max_rw_key_byte.max(u64::from(key_size));
        self.note_entry(key, entry_size, true);
    }

    fn note_entry(&mut self, key: &LedgerKey, size: u32, write: bool) {
        let size = u64::from(size);
        match (key, write) {
            (LedgerKey::ContractData(_), false) => self.read_data_byte += size,
            (LedgerKey::ContractData(_), true) => self.write_data_byte += size,
            (LedgerKey::ContractCode(_), false) => self.read_code_byte += size,
            (LedgerKey::ContractCode(_), true) => self.write_code_byte += size,
            _ => {}
        }
        match key {
            LedgerKey::ContractData(_) => self.max_rw_data_byte = self.max_rw_data_byte.max(size),
            LedgerKey::ContractCode(_) => self.max_rw_code_byte = self.max_rw_code_byte.max(size),
            _ => {}
        }
    }

    fn events(&self, success: bool) -> Vec<DiagnosticEvent> {
        let rows = [
            ("read_entry", self.read_entry),
            ("write_entry", self.write_entry),
            ("ledger_read_byte", self.ledger_read_byte),
            ("ledger_write_byte", self.ledger_write_byte),
            ("read_key_byte", self.read_key_byte),
            ("write_key_byte", self.write_key_byte),
            ("read_data_byte", self.read_data_byte),
            ("write_data_byte", self.write_data_byte),
            ("read_code_byte", self.read_code_byte),
            ("write_code_byte", self.write_code_byte),
            ("emit_event", self.emit_event),
            ("emit_event_byte", self.emit_event_byte),
            ("cpu_insn", self.cpu_insn),
            ("mem_byte", self.mem_byte),
            ("invoke_time_nsecs", self.invoke_time_nsecs),
            ("max_rw_key_byte", self.max_rw_key_byte),
            ("max_rw_data_byte", self.max_rw_data_byte),
            ("max_rw_code_byte", self.max_rw_code_byte),
            ("max_emit_event_byte", self.max_emit_event_byte),
        ];
        rows.iter()
            .map(|(name, value)| DiagnosticEvent {
                in_successful_contract_call: success,
                event: ContractEvent {
                    ext: ExtensionPoint::V0,
                    contract_id: None,
                    type_: ContractEventType::Diagnostic,
                    body: ContractEventBody::V0(ContractEventV0 {
                        topics: vec![
                            ScVal::Symbol(ScSymbol("core_metrics".try_into().unwrap())),
                            ScVal::Symbol(ScSymbol((*name).try_into().unwrap())),
                        ]
                        .try_into()
                        .unwrap(),
                        data: ScVal::U64(*value),
                    }),
                },
            })
            .collect()
    }
}

/// InvokeHostFunction. Writes go to `w`; the caller keeps them only on
/// success.
pub fn invoke(
    cx: &OpContext,
    op: &InvokeHostFunctionOp,
    source: &AccountId,
    w: &mut Working,
    refundable: &mut Refundable,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<OpOutcome> {
    let mut metrics = Metrics::default();
    let outcome = invoke_inner(cx, op, source, w, refundable, diag, &mut metrics)?;
    let success = matches!(outcome, OpOutcome::Success { .. });
    diag.extend(metrics.events(success));
    Ok(outcome)
}

fn invoke_inner(
    cx: &OpContext,
    op: &InvokeHostFunctionOp,
    source: &AccountId,
    w: &mut Working,
    refundable: &mut Refundable,
    diag: &mut Vec<DiagnosticEvent>,
    metrics: &mut Metrics,
) -> Result<OpOutcome> {
    use InvokeHostFunctionResult as R;
    let s = cx.settings;
    let resources = &cx.data.resources;
    let fp = &resources.footprint;
    let seq = cx.ledger_info.sequence_number;
    let restored_live_until = seq + s.config.min_persistent_entry_ttl - 1;
    let marked: HashSet<u32> = archived_indices(cx.data).iter().copied().collect();

    let keys: Vec<LedgerKey> = fp
        .read_only
        .iter()
        .chain(fp.read_write.iter())
        .cloned()
        .collect();
    let read_only_count = fp.read_only.len();
    let before = w.get_many(&keys)?;
    let size_budget = budget_for(s, u64::MAX, u64::MAX)?;

    // The host's inputs, read-only keys first, one item per key.
    let mut inputs: Vec<(Option<Vec<u8>>, Option<TtlLedgerEntryMeta>)> = Vec::new();
    let mut restored_indices: Vec<u32> = Vec::new();
    // Entries restored from expiry here, with their TTL before the restore.
    let mut restored: HashMap<LedgerKey, (LedgerEntry, u32)> = HashMap::new();
    let mut read_bytes: u32 = 0;
    let mut meter_read = |bytes: u32, metrics: &mut Metrics, diag: &mut Vec<DiagnosticEvent>| {
        read_bytes += bytes;
        metrics.ledger_read_byte = u64::from(read_bytes);
        if read_bytes > resources.disk_read_bytes {
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "operation byte-read resources exceeds amount specified",
                &[u64::from(read_bytes), u64::from(resources.disk_read_bytes)],
            ));
            return false;
        }
        true
    };

    for (i, key) in keys.iter().enumerate() {
        let read_only = i < read_only_count;
        let rw_index = i.saturating_sub(read_only_count) as u32;
        let key_size = xdr_len(key)?;
        let stored = before[i].as_ref();

        if !is_soroban_entry(key) {
            // A classic entry (account or trustline): read from disk.
            let xdr = stored.map(|e| e.entry.to_xdr(XDR_LIMITS)).transpose()?;
            let size = xdr.as_ref().map_or(0, |x| x.len() as u32);
            metrics.note_read(key, key_size, size);
            // An impersonated account goes to the host with Twin's signer
            // added; reads are metered on the stored entry.
            let injected = match (cx.impersonation, stored) {
                (Some(imp), Some(e)) => imp.with_signer(&e.entry)?,
                _ => None,
            };
            let xdr = match injected {
                Some(entry) => Some(entry.to_xdr(XDR_LIMITS)?),
                None => xdr,
            };
            inputs.push((xdr, None));
            if !meter_read(size, metrics, diag) {
                return invoke_failed(R::ResourceLimitExceeded);
            }
            continue;
        }

        let Some((entry, live_until)) = stored.and_then(|e| e.live_until.map(|l| (e, l))) else {
            inputs.push((None, None));
            continue;
        };
        if live_until >= seq {
            if let LedgerEntryData::ContractCode(code) = &entry.entry.data {
                cx.modules
                    .ensure(&code.hash, &code.code, cx.ledger_info.protocol_version);
            }
            let xdr = entry.entry.to_xdr(XDR_LIMITS)?;
            let size = xdr.len() as u32;
            metrics.note_read(key, key_size, size);
            if entry_too_large(key, size, s, diag) {
                return invoke_failed(R::ResourceLimitExceeded);
            }
            let size_for_rent = entry_size_for_rent(&size_budget, &entry.entry, size)?;
            inputs.push((
                Some(xdr),
                Some(TtlLedgerEntryMeta {
                    live_until_ledger: live_until,
                    entry_size_for_rent: size_for_rent,
                }),
            ));
            continue;
        }
        if !is_persistent(key) {
            // An expired temporary entry is gone, as far as the host knows.
            inputs.push((None, None));
            continue;
        }
        // An archived persistent entry: restored if the transaction marked
        // it, an error otherwise.
        if read_only || !marked.contains(&rw_index) {
            diag.push(archived_error(key));
            return invoke_failed(R::EntryArchived);
        }
        let xdr = entry.entry.to_xdr(XDR_LIMITS)?;
        let size = xdr.len() as u32;
        if entry_too_large(key, size, s, diag) {
            return invoke_failed(R::ResourceLimitExceeded);
        }
        metrics.note_read(key, key_size, size);
        if !meter_read(size, metrics, diag) {
            return invoke_failed(R::ResourceLimitExceeded);
        }
        w.put_entry(
            key.clone(),
            (*entry.entry).clone(),
            Some(restored_live_until),
        );
        restored.insert(key.clone(), ((*entry.entry).clone(), live_until));
        let size_for_rent = entry_size_for_rent(&size_budget, &entry.entry, size)?;
        inputs.push((
            Some(xdr),
            Some(TtlLedgerEntryMeta {
                live_until_ledger: restored_live_until,
                entry_size_for_rent: size_for_rent,
            }),
        ));
        restored_indices.push(rw_index);
    }

    let budget = budget_for(
        s,
        u64::from(resources.instructions),
        u64::from(s.config.tx_memory_limit),
    )?;
    let host_fn = op.host_function.to_xdr(XDR_LIMITS)?;
    let resources_xdr = resources.to_xdr(XDR_LIMITS)?;
    let source_xdr = source.to_xdr(XDR_LIMITS)?;
    let signed = match cx.impersonation {
        Some(imp) => imp.sign(cx.ledger_info.network_id, seq, &op.auth)?,
        None => None,
    };
    let auth = signed
        .as_deref()
        .unwrap_or(&op.auth)
        .iter()
        .map(|a| a.to_xdr(XDR_LIMITS))
        .collect::<Result<Vec<_>, _>>()?;
    let modules = match cx.impersonation {
        Some(imp) => acting_modules(cx, imp, &op.auth, &keys, &before)?,
        None => None,
    };
    let mut host_diag = Vec::new();
    let started = Instant::now();
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e2e_invoke::invoke_host_function(
            &budget,
            true,
            host_fn,
            resources_xdr,
            &restored_indices,
            source_xdr,
            auth.into_iter(),
            cx.ledger_info.clone(),
            inputs.into_iter(),
            cx.prng_seed.to_vec(),
            &mut host_diag,
            Some(cx.recorder.hook()),
            Some(modules.unwrap_or_else(|| cx.modules.cache())),
        )
    }));
    metrics.invoke_time_nsecs = started.elapsed().as_nanos() as u64;
    metrics.cpu_insn = budget.get_cpu_insns_consumed().unwrap_or_default();
    metrics.mem_byte = budget.get_mem_bytes_consumed().unwrap_or_default();
    diag.extend(host_diag);

    let Ok(out) = out else {
        return Ok(OpOutcome::InternalError);
    };
    let error = match out {
        Ok(res) => match res.encoded_invoke_result {
            Ok(value) => {
                return finish_invoke(
                    cx,
                    w,
                    refundable,
                    diag,
                    metrics,
                    &keys,
                    read_only_count,
                    &before,
                    &restored,
                    res.ledger_changes,
                    res.encoded_contract_events,
                    value,
                )
            }
            Err(e) => e,
        },
        Err(e) => e,
    };

    // The call failed. stellar-core adds a host_fn_failed event, then sorts
    // the failure by what ran out.
    let sc_error: ScError = error
        .error
        .try_into()
        .unwrap_or(ScError::Context(ScErrorCode::InternalError));
    diag.push(DiagnosticEvent {
        in_successful_contract_call: false,
        event: ContractEvent {
            ext: ExtensionPoint::V0,
            contract_id: None,
            type_: ContractEventType::Diagnostic,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: vec![
                    ScVal::Symbol(ScSymbol("host_fn_failed".try_into().unwrap())),
                    ScVal::Error(sc_error),
                ]
                .try_into()
                .unwrap(),
                data: ScVal::Void,
            }),
        },
    });
    if error.error.is_code(ScErrorCode::InternalError)
        && !error.error.is_type(ScErrorType::Contract)
    {
        return Ok(OpOutcome::InternalError);
    }
    if metrics.cpu_insn > u64::from(resources.instructions) {
        diag.push(diag_error(
            ScErrorType::Budget,
            ScErrorCode::ExceededLimit,
            "operation instructions exceeds amount specified",
            &[metrics.cpu_insn, u64::from(resources.instructions)],
        ));
        return invoke_failed(R::ResourceLimitExceeded);
    }
    if metrics.mem_byte > u64::from(s.config.tx_memory_limit) {
        diag.push(diag_error(
            ScErrorType::Budget,
            ScErrorCode::ExceededLimit,
            "operation memory usage exceeds network config limit",
            &[metrics.mem_byte, u64::from(s.config.tx_memory_limit)],
        ));
        return invoke_failed(R::ResourceLimitExceeded);
    }
    invoke_failed(R::Trapped)
}

/// The compiled contracts for a call that impersonated contracts authorize.
/// None if none does.
fn acting_modules(
    cx: &OpContext,
    imp: &Impersonation,
    auth: &[SorobanAuthorizationEntry],
    keys: &[LedgerKey],
    before: &[Option<StoredEntry>],
) -> Result<Option<ModuleCache>> {
    // A contract the footprint leaves out, or that cannot authorize, is for
    // the host to report.
    let acting: BTreeSet<Hash> = imp
        .contracts_in(auth)
        .iter()
        .filter_map(|contract| {
            let at = keys.iter().position(|k| *k == instance_key(contract))?;
            code_hash(contract, before[at].as_ref().map(|e| &*e.entry)).ok()
        })
        .collect();
    if acting.is_empty() {
        return Ok(None);
    }
    // Code that this transaction restores is not among the compiled contracts
    // on mainnet: the host compiles it and charges for that. Twin leaves the
    // host to it, except for the code it has to change.
    let live = |e: &StoredEntry| e.live_until >= Some(cx.ledger_info.sequence_number);
    let codes: Vec<&ContractCodeEntry> = before
        .iter()
        .flatten()
        .filter_map(|e| match &e.entry.data {
            LedgerEntryData::ContractCode(code) if live(e) || acting.contains(&code.hash) => {
                Some(code)
            }
            _ => None,
        })
        .collect();
    Modules::acting(imp, &codes, &acting, cx.ledger_info.protocol_version).map(Some)
}

#[allow(clippy::too_many_arguments)]
fn finish_invoke(
    cx: &OpContext,
    w: &mut Working,
    refundable: &mut Refundable,
    diag: &mut Vec<DiagnosticEvent>,
    metrics: &mut Metrics,
    keys: &[LedgerKey],
    read_only_count: usize,
    before: &[Option<StoredEntry>],
    restored: &HashMap<LedgerKey, (LedgerEntry, u32)>,
    ledger_changes: Vec<e2e_invoke::LedgerEntryChange>,
    encoded_events: Vec<Vec<u8>>,
    return_value: Vec<u8>,
) -> Result<OpOutcome> {
    use InvokeHostFunctionResult as R;
    let s = cx.settings;
    let resources = &cx.data.resources;
    let seq = cx.ledger_info.sequence_number;

    let rent_changes = e2e_invoke::extract_rent_changes(&ledger_changes);
    let rent_fee = compute_rent_fee(&rent_changes, s.rent_fee_configuration(), seq);

    // What the host wrote: new values of read-write entries, and TTLs it
    // extended (stellar-core's extract_ledger_effects).
    let mut new_values: HashMap<LedgerKey, LedgerEntry> = HashMap::new();
    let mut new_ttls: HashMap<[u8; 32], u32> = HashMap::new();
    let mut write_bytes: u32 = 0;
    for change in &ledger_changes {
        if let (false, Some(value)) = (change.read_only, &change.encoded_new_value) {
            let mut entry = LedgerEntry::from_xdr(value, XDR_LIMITS)?;
            // Twin's signer never reaches stored state, nor the byte count.
            let size = match cx.impersonation {
                Some(imp) if imp.strip(&mut entry) => xdr_len(&entry)?,
                _ => value.len() as u32,
            };
            let key = entry.to_key();
            if entry_too_large(&key, size, s, diag) {
                return invoke_failed(R::ResourceLimitExceeded);
            }
            write_bytes += size;
            metrics.ledger_write_byte = u64::from(write_bytes);
            metrics.note_write(&key, xdr_len(&key)?, size);
            if write_bytes > resources.write_bytes {
                diag.push(diag_error(
                    ScErrorType::Budget,
                    ScErrorCode::ExceededLimit,
                    "operation byte-write resources exceeds amount specified",
                    &[u64::from(write_bytes), u64::from(resources.write_bytes)],
                ));
                return invoke_failed(R::ResourceLimitExceeded);
            }
            new_values.insert(key, entry);
        }
        if let Some(ttl) = &change.ttl_change {
            if ttl.new_live_until_ledger > ttl.old_live_until_ledger {
                let hash: [u8; 32] = ttl.key_hash.as_slice().try_into()?;
                new_ttls.insert(hash, ttl.new_live_until_ledger);
            }
        }
    }

    // Write back, and record the meta, key by key in footprint order.
    let mut meta = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        let read_only = i < read_only_count;
        let LedgerKey::Ttl(ttl_k) = ttl_key(key)? else {
            unreachable!()
        };
        let current = w.get(key)?;
        let new_ttl = new_ttls.get(&ttl_k.key_hash.0).copied();
        let after: Option<(LedgerEntry, Option<u32>)> = match new_values.remove(key) {
            Some(mut entry) => {
                entry.last_modified_ledger_seq = seq;
                let live_until = new_ttl.or(current.as_ref().and_then(|c| c.live_until));
                Some((entry, live_until))
            }
            None if !read_only => None,
            None => current
                .as_ref()
                .map(|c| ((*c.entry).clone(), new_ttl.or(c.live_until))),
        };
        let data_written = !read_only;
        let ttl_written = new_ttl.is_some() || restored.contains_key(key);
        match &after {
            Some((entry, live_until)) => {
                if data_written || ttl_written {
                    w.put_entry(key.clone(), entry.clone(), *live_until);
                }
            }
            None => {
                if current.is_some() {
                    w.delete(key.clone());
                }
            }
        }

        let prior = before[i].as_ref();
        let prior_entry = prior.map(|p| (*p.entry).clone());
        let after_entry = after.as_ref().map(|(e, _)| e.clone());
        if data_written {
            meta.extend(match restored.get(key) {
                Some((original, _)) => restored_changes(key, original, after_entry.as_ref(), seq),
                None => changes(key, prior_entry.as_ref(), after_entry.as_ref()),
            });
        }
        if !is_soroban_entry(key) {
            continue;
        }
        let ttl_before = match prior {
            Some(p) => p
                .live_until
                .map(|l| ttl_entry(key, l, p.entry.last_modified_ledger_seq))
                .transpose()?,
            None => None,
        };
        let ttl_after = match &after {
            Some((_, Some(l))) => Some(ttl_entry(key, *l, seq)?),
            _ => None,
        };
        let created_or_deleted = ttl_before.is_some() != ttl_after.is_some();
        if let Some((_, old_live_until)) = restored.get(key) {
            let restored_ttl = ttl_entry(key, seq + s.config.min_persistent_entry_ttl - 1, seq)?;
            let ttl_k = LedgerKey::Ttl(ttl_k.clone());
            match &ttl_after {
                Some(t) if *t == restored_ttl => meta.push(LedgerEntryChange::Restored(t.clone())),
                Some(t) => meta.extend([
                    LedgerEntryChange::Restored(ttl_entry(key, *old_live_until, seq)?),
                    LedgerEntryChange::Updated(t.clone()),
                ]),
                None => meta.extend([
                    LedgerEntryChange::Restored(restored_ttl),
                    LedgerEntryChange::Removed(ttl_k),
                ]),
            }
        } else if new_ttl.is_some() || created_or_deleted {
            meta.extend(changes(
                &LedgerKey::Ttl(ttl_k.clone()),
                ttl_before.as_ref(),
                ttl_after.as_ref(),
            ));
        }
    }

    // Events, then the return value, against the network's size limit.
    let max_events = s.events.tx_max_contract_events_size_bytes;
    let mut emitted: u32 = 0;
    let mut events = Vec::with_capacity(encoded_events.len());
    for buf in &encoded_events {
        emitted += buf.len() as u32;
        metrics.emit_event += 1;
        metrics.emit_event_byte = u64::from(emitted);
        metrics.max_emit_event_byte = metrics.max_emit_event_byte.max(buf.len() as u64);
        if emitted > max_events {
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "total events size exceeds network config maximum",
                &[u64::from(emitted), u64::from(max_events)],
            ));
            return invoke_failed(R::ResourceLimitExceeded);
        }
        events.push(ContractEvent::from_xdr(buf, XDR_LIMITS)?);
    }
    emitted += return_value.len() as u32;
    metrics.emit_event_byte = u64::from(emitted);
    if emitted > max_events {
        diag.push(diag_error(
            ScErrorType::Budget,
            ScErrorCode::ExceededLimit,
            "return value pushes events size above network config maximum",
            &[u64::from(emitted), u64::from(max_events)],
        ));
        return invoke_failed(R::ResourceLimitExceeded);
    }
    if !refundable.consume(cx, emitted, rent_fee, diag) {
        return invoke_failed(R::InsufficientRefundableFee);
    }

    let return_value = ScVal::from_xdr(&return_value, XDR_LIMITS)?;
    let preimage = InvokeHostFunctionSuccessPreImage {
        return_value: return_value.clone(),
        events: events.clone().try_into()?,
    };
    Ok(OpOutcome::Success {
        result: OperationResult::OpInner(OperationResultTr::InvokeHostFunction(R::Success(Hash(
            sha256(&preimage.to_xdr(XDR_LIMITS)?),
        )))),
        changes: meta,
        events,
        return_value: Some(return_value),
    })
}

/// Meta for an entry restored from expiry in this transaction: RESTORED in
/// place of STATE, stamped with this ledger.
fn restored_changes(
    key: &LedgerKey,
    original: &LedgerEntry,
    after: Option<&LedgerEntry>,
    seq: u32,
) -> Vec<LedgerEntryChange> {
    let mut restored = original.clone();
    restored.last_modified_ledger_seq = seq;
    match after {
        Some(a) if a.data == original.data => vec![LedgerEntryChange::Restored(a.clone())],
        Some(a) => vec![
            LedgerEntryChange::Restored(restored),
            LedgerEntryChange::Updated(a.clone()),
        ],
        None => vec![
            LedgerEntryChange::Restored(restored),
            LedgerEntryChange::Removed(key.clone()),
        ],
    }
}

fn rent_change(
    s: &Settings,
    key: &LedgerKey,
    entry: &LedgerEntry,
    old_live_until: Option<u32>,
    new_live_until: u32,
) -> Result<LedgerEntryRentChange> {
    let size = xdr_len(entry)?;
    let size = entry_size_for_rent(&budget_for(s, u64::MAX, u64::MAX)?, entry, size)?;
    let temporary = matches!(
        key,
        LedgerKey::ContractData(d) if d.durability == ContractDataDurability::Temporary
    );
    Ok(LedgerEntryRentChange {
        is_persistent: !temporary,
        is_code_entry: matches!(key, LedgerKey::ContractCode(_)),
        old_size_bytes: if old_live_until.is_some() { size } else { 0 },
        new_size_bytes: size,
        old_live_until_ledger: old_live_until.unwrap_or(0),
        new_live_until_ledger: new_live_until,
    })
}

/// ExtendFootprintTTL: extends every live read-only entry's TTL to
/// `extend_to` ledgers from now.
pub fn extend(
    cx: &OpContext,
    op: &ExtendFootprintTtlOp,
    w: &mut Working,
    refundable: &mut Refundable,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<OpOutcome> {
    let failed = |r| {
        Ok(OpOutcome::Failed(OperationResult::OpInner(
            OperationResultTr::ExtendFootprintTtl(r),
        )))
    };
    let seq = cx.ledger_info.sequence_number;
    let new_live_until = seq.saturating_add(op.extend_to);
    let keys: Vec<LedgerKey> = cx.data.resources.footprint.read_only.to_vec();
    let current = w.get_many(&keys)?;
    let mut rent_changes = Vec::new();
    let mut meta = Vec::new();
    for (key, stored) in keys.iter().zip(current) {
        let Some(stored) = stored else { continue };
        let Some(live_until) = stored.live_until else {
            continue;
        };
        if live_until < seq || live_until >= new_live_until {
            continue;
        }
        let size = xdr_len(&*stored.entry)?;
        if entry_too_large(key, size, cx.settings, diag) {
            return failed(ExtendFootprintTtlResult::ResourceLimitExceeded);
        }
        rent_changes.push(rent_change(
            cx.settings,
            key,
            &stored.entry,
            Some(live_until),
            new_live_until,
        )?);
        meta.extend(changes(
            &ttl_key(key)?,
            Some(&ttl_entry(
                key,
                live_until,
                stored.entry.last_modified_ledger_seq,
            )?),
            Some(&ttl_entry(key, new_live_until, seq)?),
        ));
        w.put_entry(key.clone(), (*stored.entry).clone(), Some(new_live_until));
    }
    let rent = compute_rent_fee(&rent_changes, cx.settings.rent_fee_configuration(), seq);
    if !refundable.consume(cx, 0, rent, diag) {
        return failed(ExtendFootprintTtlResult::InsufficientRefundableFee);
    }
    Ok(OpOutcome::Success {
        result: OperationResult::OpInner(OperationResultTr::ExtendFootprintTtl(
            ExtendFootprintTtlResult::Success,
        )),
        changes: meta,
        events: Vec::new(),
        return_value: None,
    })
}

/// RestoreFootprint: makes every expired read-write entry live again for
/// the minimum persistent TTL.
pub fn restore(
    cx: &OpContext,
    w: &mut Working,
    refundable: &mut Refundable,
    diag: &mut Vec<DiagnosticEvent>,
) -> Result<OpOutcome> {
    use RestoreFootprintResult as R;
    let failed = |r| {
        Ok(OpOutcome::Failed(OperationResult::OpInner(
            OperationResultTr::RestoreFootprint(r),
        )))
    };
    let s = cx.settings;
    let resources = &cx.data.resources;
    let seq = cx.ledger_info.sequence_number;
    let restored_live_until = seq + s.config.min_persistent_entry_ttl - 1;
    let keys: Vec<LedgerKey> = resources.footprint.read_write.to_vec();
    let current = w.get_many(&keys)?;
    let (mut read_bytes, mut write_bytes) = (0u32, 0u32);
    let mut rent_changes = Vec::new();
    let mut meta = Vec::new();
    for (key, stored) in keys.iter().zip(current) {
        let Some(stored) = stored else { continue };
        let Some(live_until) = stored.live_until else {
            continue;
        };
        if live_until >= seq {
            continue;
        }
        let size = xdr_len(&*stored.entry)?;
        read_bytes += size;
        if read_bytes > resources.disk_read_bytes {
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "operation byte-read resources exceeds amount specified",
                &[u64::from(read_bytes), u64::from(resources.disk_read_bytes)],
            ));
            return failed(R::ResourceLimitExceeded);
        }
        write_bytes += size;
        if entry_too_large(key, size, s, diag) {
            return failed(R::ResourceLimitExceeded);
        }
        if write_bytes > resources.write_bytes {
            diag.push(diag_error(
                ScErrorType::Budget,
                ScErrorCode::ExceededLimit,
                "operation byte-write resources exceeds amount specified",
                &[u64::from(write_bytes), u64::from(resources.write_bytes)],
            ));
            return failed(R::ResourceLimitExceeded);
        }
        rent_changes.push(rent_change(
            s,
            key,
            &stored.entry,
            None,
            restored_live_until,
        )?);
        // The entry itself is not rewritten; it keeps its lastModified.
        meta.push(LedgerEntryChange::Restored((*stored.entry).clone()));
        meta.push(LedgerEntryChange::Restored(ttl_entry(
            key,
            restored_live_until,
            seq,
        )?));
        w.put_entry(
            key.clone(),
            (*stored.entry).clone(),
            Some(restored_live_until),
        );
    }
    let rent = compute_rent_fee(&rent_changes, s.rent_fee_configuration(), seq);
    if !refundable.consume(cx, 0, rent, diag) {
        return failed(R::InsufficientRefundableFee);
    }
    Ok(OpOutcome::Success {
        result: OperationResult::OpInner(OperationResultTr::RestoreFootprint(R::Success)),
        changes: meta,
        events: Vec::new(),
        return_value: None,
    })
}
