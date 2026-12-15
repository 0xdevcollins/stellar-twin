//! twin_trace: what a transaction did, call by call.
//!
//! The calls, their arguments, return values, events and errors come from
//! the host's diagnostic events, which Twin records for every transaction.
//! The host's trace hook adds what those events cannot say: the exact
//! nesting, whether each call returned or failed, and the CPU instructions
//! and memory each one used. Auth comes from the envelope, fees and the
//! network's own resource counters from the result and meta.

use crate::chain::TxRecord;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use soroban_env_host::budget::AsBudget;
use soroban_env_host::xdr::{
    ContractEvent, ContractEventBody, ContractEventType, ContractId, DiagnosticEvent, Hash,
    HostFunction, Int128Parts, OperationBody, ReadXdr, ScAddress, ScVal, SorobanAuthorizationEntry,
    SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials,
    SorobanTransactionMetaExt, TransactionEnvelope, TransactionExt, TransactionMeta,
    TransactionResult, UInt128Parts,
};
use soroban_env_host::{Host, TraceEvent, TraceHook};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;

/// One host call frame: how deep it ran and what it used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameCost {
    /// 0 for the host function itself, 1 for the contract it calls, ...
    pub depth: u32,
    pub cpu_insns: u64,
    pub mem_bytes: u64,
}

#[derive(Default)]
struct Recording {
    frames: Vec<FrameCost>,
    open: Vec<(usize, u64, u64)>,
}

/// Records frames through the host's trace hook. The hook only reads the
/// budget, so it changes no metering.
#[derive(Clone, Default)]
pub struct Recorder(Rc<RefCell<Recording>>);

impl Recorder {
    pub fn hook(&self) -> TraceHook {
        let recording = self.0.clone();
        Rc::new(move |host: &Host, event: TraceEvent| {
            match event {
                TraceEvent::PushCtx(..) => {
                    let (cpu, mem) = usage(host);
                    let mut r = recording.borrow_mut();
                    let at = r.frames.len();
                    let depth = r.open.len() as u32;
                    r.frames.push(FrameCost {
                        depth,
                        ..Default::default()
                    });
                    r.open.push((at, cpu, mem));
                }
                TraceEvent::PopCtx(..) => {
                    let (cpu, mem) = usage(host);
                    let mut r = recording.borrow_mut();
                    if let Some((at, cpu0, mem0)) = r.open.pop() {
                        let frame = &mut r.frames[at];
                        frame.cpu_insns = cpu.saturating_sub(cpu0);
                        frame.mem_bytes = mem.saturating_sub(mem0);
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }

    /// The frames, in the order they were entered.
    pub fn take(&self) -> Vec<FrameCost> {
        std::mem::take(&mut self.0.borrow_mut().frames)
    }
}

fn usage(host: &Host) -> (u64, u64) {
    let budget = host.as_budget();
    (
        budget.get_cpu_insns_consumed().unwrap_or_default(),
        budget.get_mem_bytes_consumed().unwrap_or_default(),
    )
}

/// One contract call in the tree.
#[derive(Default)]
struct Call {
    contract: ContractId,
    function: String,
    args: Vec<ScVal>,
    returned: Option<ScVal>,
    parent: Option<usize>,
    cost: Option<FrameCost>,
    events: Vec<ContractEvent>,
    /// Errors and logs the host recorded while this call ran.
    notes: Vec<DiagnosticEvent>,
}

/// Names for contracts, where Twin knows one (a Stellar asset's code).
pub type Names<'a> = &'a dyn Fn(&ContractId) -> Option<String>;

/// The trace of a transaction Twin applied.
pub fn build(record: &TxRecord, names: Names) -> Result<Value> {
    let envelope = TransactionEnvelope::from_xdr(&record.envelope, crate::XDR_LIMITS)?;
    let result = TransactionResult::from_xdr(&record.result, crate::XDR_LIMITS)?;
    let meta = TransactionMeta::from_xdr(&record.meta, crate::XDR_LIMITS)?;
    let diagnostics = record
        .diagnostic_events
        .iter()
        .map(|e| DiagnosticEvent::from_xdr(e, crate::XDR_LIMITS))
        .collect::<Result<Vec<_>, _>>()?;

    let tx = match &envelope {
        TransactionEnvelope::Tx(e) => e.tx.clone(),
        TransactionEnvelope::TxFeeBump(e) => match &e.tx.inner_tx {
            soroban_env_host::xdr::FeeBumpTransactionInnerTx::Tx(inner) => inner.tx.clone(),
        },
        TransactionEnvelope::TxV0(_) => return Err(anyhow!("not a Soroban transaction")),
    };
    let max_fee = match &envelope {
        TransactionEnvelope::TxFeeBump(e) => e.tx.fee,
        _ => i64::from(tx.fee),
    };
    let op = tx
        .operations
        .first()
        .ok_or_else(|| anyhow!("no operations"))?;
    let (host_function, auth) = match &op.body {
        OperationBody::InvokeHostFunction(f) => (Some(&f.host_function), f.auth.as_slice()),
        _ => (None, &[][..]),
    };

    let (calls, metrics, loose) = calls(&diagnostics, &record.frames);
    let root_cost = record.frames.first().filter(|f| f.depth == 0);

    // Fees.
    let resource_fee = match &tx.ext {
        TransactionExt::V1(data) => Some(data),
        TransactionExt::V0 => None,
    };
    let mut fees = json!({
        "maxFee": max_fee.to_string(),
        "charged": result.fee_charged.to_string(),
    });
    if let Some(data) = resource_fee {
        fees["resourceFeeDeclared"] = json!(data.resource_fee.to_string());
        fees["resources"] = json!({
            "instructions": data.resources.instructions,
            "diskReadBytes": data.resources.disk_read_bytes,
            "writeBytes": data.resources.write_bytes,
            "readOnlyEntries": data.resources.footprint.read_only.len(),
            "readWriteEntries": data.resources.footprint.read_write.len(),
        });
    }
    let mut return_value = None;
    if let TransactionMeta::V4(v4) = &meta {
        if let Some(soroban) = &v4.soroban_meta {
            return_value = soroban.return_value.clone();
            if let SorobanTransactionMetaExt::V1(ext) = &soroban.ext {
                let non_refundable = ext.total_non_refundable_resource_fee_charged;
                let refundable = ext.total_refundable_resource_fee_charged;
                fees["nonRefundableResourceFee"] = json!(non_refundable.to_string());
                fees["refundableResourceFee"] = json!(refundable.to_string());
                fees["rentFee"] = json!(ext.rent_fee_charged.to_string());
                fees["inclusionFee"] =
                    json!((result.fee_charged - non_refundable - refundable).to_string());
                if let Some(data) = resource_fee {
                    fees["refunded"] =
                        json!((data.resource_fee - non_refundable - refundable).to_string());
                }
            }
        }
    }

    let tree: Vec<Value> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.parent.is_none())
        .map(|(i, _)| call_json(&calls, i))
        .collect::<Result<_>>()?;
    let auth_json = auth
        .iter()
        .map(auth_entry_json)
        .collect::<Result<Vec<_>>>()?;

    let mut text = String::new();
    let status = if record.successful {
        "SUCCESS"
    } else {
        "FAILED"
    };
    let _ = writeln!(
        text,
        "{status}  tx {}  ledger {}",
        hex::encode(record.hash),
        record.ledger
    );
    if let Some(f) = host_function {
        let cost = root_cost
            .map(|c| {
                format!(
                    "   [cpu {} · mem {}]",
                    thousands(c.cpu_insns),
                    thousands(c.mem_bytes)
                )
            })
            .unwrap_or_default();
        let _ = writeln!(text, "{}{cost}", host_function_name(f));
    }
    for (i, c) in calls.iter().enumerate() {
        if c.parent.is_none() {
            write_call(&mut text, &calls, i, 1, names);
        }
    }
    for note in &loose {
        let _ = writeln!(text, "  {}", note_text(note));
    }
    if !auth.is_empty() {
        let _ = writeln!(text, "auth");
        for entry in auth {
            let _ = writeln!(text, "  {}", auth_text(entry, names));
        }
    }
    let _ = writeln!(text, "fees (stroops)");
    let _ = writeln!(text, "  {}", fees_text(&fees));
    if let Some(cpu) = metrics.iter().find(|(k, _)| k == "cpu_insn") {
        let declared = resource_fee.map(|d| d.resources.instructions);
        let _ = writeln!(
            text,
            "  cpu {} of {} declared instructions",
            thousands(cpu.1),
            declared.map_or("?".into(), |d| thousands(u64::from(d)))
        );
    }

    Ok(json!({
        "hash": hex::encode(record.hash),
        "ledger": record.ledger,
        "status": status,
        "hostFunction": host_function.map(host_function_name),
        "returnValue": return_value.map(|v| serde_json::to_value(&v)).transpose()?,
        "cpuInsns": root_cost.map(|f| f.cpu_insns),
        "memBytes": root_cost.map(|f| f.mem_bytes),
        "calls": tree,
        "auth": auth_json,
        "fees": fees,
        "metrics": metrics.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        "diagnostics": loose.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>()?,
        "text": text,
    }))
}

/// The call tree from the diagnostic events, with nesting and costs from
/// the trace hook's frames when they line up with the calls. Also returns
/// the core_metrics counters, and events that belong to no call.
fn calls(
    diagnostics: &[DiagnosticEvent],
    frames: &[FrameCost],
) -> (Vec<Call>, Vec<(String, u64)>, Vec<DiagnosticEvent>) {
    let mut calls: Vec<Call> = Vec::new();
    let mut metrics = Vec::new();
    let mut loose = Vec::new();
    let mut current: Option<usize> = None;
    for d in diagnostics {
        let ContractEventBody::V0(body) = &d.event.body;
        let first = body.topics.first().and_then(symbol);
        match (d.event.type_, first.as_deref()) {
            (ContractEventType::Diagnostic, Some("fn_call")) => {
                let contract = match body.topics.get(1) {
                    Some(ScVal::Bytes(b)) => b
                        .as_slice()
                        .try_into()
                        .map(|h: [u8; 32]| ContractId(Hash(h)))
                        .unwrap_or_default(),
                    _ => ContractId::default(),
                };
                let function = body.topics.get(2).and_then(symbol).unwrap_or_default();
                let args = match &body.data {
                    ScVal::Void => vec![],
                    ScVal::Vec(Some(v)) => v.to_vec(),
                    other => vec![other.clone()],
                };
                calls.push(Call {
                    contract,
                    function,
                    args,
                    parent: current,
                    ..Default::default()
                });
                current = Some(calls.len() - 1);
            }
            (ContractEventType::Diagnostic, Some("fn_return")) => {
                let function = body.topics.get(1).and_then(symbol).unwrap_or_default();
                // The innermost open call of that function returned; calls
                // inside it that never returned failed.
                let mut at = current;
                while let Some(i) = at {
                    if calls[i].function == function
                        && Some(&calls[i].contract) == d.event.contract_id.as_ref()
                        && calls[i].returned.is_none()
                    {
                        break;
                    }
                    at = calls[i].parent;
                }
                if let Some(i) = at {
                    calls[i].returned = Some(body.data.clone());
                    current = calls[i].parent;
                }
            }
            (ContractEventType::Diagnostic, Some("core_metrics")) => {
                if let (Some(name), ScVal::U64(v)) =
                    (body.topics.get(1).and_then(symbol), &body.data)
                {
                    metrics.push((name, *v));
                }
            }
            (ContractEventType::Contract, _) => match current {
                Some(i) => calls[i].events.push(d.event.clone()),
                None => loose.push(d.clone()),
            },
            _ => match current {
                Some(i) => calls[i].notes.push(d.clone()),
                None => loose.push(d.clone()),
            },
        }
    }

    // The trace hook's frames, in the order entered: the host function's
    // own frame, then one per call. When they line up, they give the exact
    // nesting and each call's cost.
    let offset = match frames.first() {
        Some(f) if f.depth == 0 && frames.len() == calls.len() + 1 => Some(1),
        _ if frames.len() == calls.len() && !calls.is_empty() => Some(0),
        _ => None,
    };
    if let Some(offset) = offset {
        for (i, call) in calls.iter_mut().enumerate() {
            let at = i + offset;
            let depth = frames[at].depth;
            call.parent = (offset..at)
                .rev()
                .find(|&j| frames[j].depth + 1 == depth)
                .map(|j| j - offset);
            call.cost = Some(frames[at].clone());
        }
    }
    (calls, metrics, loose)
}

fn symbol(v: &ScVal) -> Option<String> {
    match v {
        ScVal::Symbol(s) => Some(s.to_utf8_string_lossy()),
        _ => None,
    }
}

/// A call that returned succeeded; one that failed has no fn_return.
fn call_ok(call: &Call) -> bool {
    call.returned.is_some()
}

fn call_json(calls: &[Call], i: usize) -> Result<Value> {
    let c = &calls[i];
    let children = calls
        .iter()
        .enumerate()
        .filter(|(_, k)| k.parent == Some(i))
        .map(|(j, _)| call_json(calls, j))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "contract": ScAddress::Contract(c.contract.clone()).to_string(),
        "function": c.function,
        "args": c.args.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>()?,
        "returned": c.returned.as_ref().map(serde_json::to_value).transpose()?,
        "ok": call_ok(c),
        "cpuInsns": c.cost.as_ref().map(|f| f.cpu_insns),
        "memBytes": c.cost.as_ref().map(|f| f.mem_bytes),
        "events": c.events.iter().map(event_json).collect::<Result<Vec<_>>>()?,
        "diagnostics": c.notes.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>()?,
        "calls": children,
    }))
}

fn event_json(e: &ContractEvent) -> Result<Value> {
    let ContractEventBody::V0(body) = &e.body;
    Ok(json!({
        "contract": e.contract_id.as_ref().map(|c| ScAddress::Contract(c.clone()).to_string()),
        "topics": body.topics.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>()?,
        "data": serde_json::to_value(&body.data)?,
    }))
}

fn auth_entry_json(entry: &SorobanAuthorizationEntry) -> Result<Value> {
    let (kind, creds) = match &entry.credentials {
        SorobanCredentials::SourceAccount => ("source_account", None),
        SorobanCredentials::Address(c) => ("address", Some(c)),
        SorobanCredentials::AddressV2(c) => ("address_v2", Some(c)),
        SorobanCredentials::AddressWithDelegates(c) => {
            ("address_with_delegates", Some(&c.address_credentials))
        }
    };
    Ok(json!({
        "credentials": kind,
        "address": creds.map(|c| c.address.to_string()),
        "nonce": creds.map(|c| c.nonce.to_string()),
        "signatureExpirationLedger": creds.map(|c| c.signature_expiration_ledger),
        "invocation": invocation_json(&entry.root_invocation)?,
    }))
}

fn invocation_json(inv: &SorobanAuthorizedInvocation) -> Result<Value> {
    let subs = inv
        .sub_invocations
        .iter()
        .map(invocation_json)
        .collect::<Result<Vec<_>>>()?;
    Ok(match &inv.function {
        SorobanAuthorizedFunction::ContractFn(args) => json!({
            "contract": args.contract_address.to_string(),
            "function": args.function_name.to_utf8_string_lossy(),
            "args": args.args.iter().map(serde_json::to_value).collect::<Result<Vec<_>, _>>()?,
            "subInvocations": subs,
        }),
        other => json!({
            "function": serde_json::to_value(other)?,
            "subInvocations": subs,
        }),
    })
}

fn host_function_name(f: &HostFunction) -> String {
    match f {
        HostFunction::InvokeContract(_) => "invoke_contract".into(),
        HostFunction::CreateContract(_) => "create_contract".into(),
        HostFunction::CreateContractV2(_) => "create_contract".into(),
        HostFunction::UploadContractWasm(_) => "upload_contract_wasm".into(),
        #[allow(unreachable_patterns)]
        other => other.name().to_string(),
    }
}

impl crate::Twin {
    /// The trace of a transaction Twin applied, by its hash (hex). None if
    /// Twin has no such transaction.
    pub fn trace(&self, hash: &str) -> Result<Option<Value>> {
        let bytes: [u8; 32] = hex::decode(hash)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| anyhow!("expected a transaction hash: 64 hex characters"))?;
        let Some(record) = self.chain().tx(&bytes).cloned() else {
            return Ok(None);
        };
        let view = self.view();
        let known = RefCell::new(std::collections::HashMap::new());
        let names = |id: &ContractId| -> Option<String> {
            known
                .borrow_mut()
                .entry(id.clone())
                .or_insert_with(|| asset_code(&view, id))
                .clone()
        };
        let mut trace = build(&record, &names)?;
        trace["names"] = known
            .into_inner()
            .into_iter()
            .filter_map(|(id, name)| Some((ScAddress::Contract(id).to_string(), name?.into())))
            .collect::<serde_json::Map<_, _>>()
            .into();
        Ok(Some(trace))
    }
}

/// The asset code of a Stellar asset contract, read from its metadata.
fn asset_code(view: &crate::state::View, id: &ContractId) -> Option<String> {
    use soroban_env_host::xdr::{ContractExecutable, LedgerEntryData};
    let entry = view.get(&crate::cheats::instance_key(id)).ok()??;
    let LedgerEntryData::ContractData(data) = &entry.entry.data else {
        return None;
    };
    let ScVal::ContractInstance(instance) = &data.val else {
        return None;
    };
    if instance.executable != ContractExecutable::StellarAsset {
        return None;
    }
    let storage = instance.storage.as_ref()?;
    let metadata = storage
        .iter()
        .find(|e| symbol(&e.key).as_deref() == Some("METADATA"))?;
    let ScVal::Map(Some(fields)) = &metadata.val else {
        return None;
    };
    let code = fields.iter().find_map(|f| match (&f.key, &f.val) {
        (k, ScVal::String(s)) if symbol(k).as_deref() == Some("symbol") => {
            Some(s.to_utf8_string_lossy())
        }
        _ => None,
    })?;
    Some(if code == "native" { "XLM".into() } else { code })
}

// The text form.

fn write_call(out: &mut String, calls: &[Call], i: usize, depth: usize, names: Names) {
    let c = &calls[i];
    let pad = "  ".repeat(depth);
    let mark = if call_ok(c) { "✓" } else { "✗" };
    let args = c
        .args
        .iter()
        .map(|a| short(a, names))
        .collect::<Vec<_>>()
        .join(", ");
    let ret = match &c.returned {
        Some(v) => format!(" → {}", short(v, names)),
        None => " → failed".into(),
    };
    let cost = c
        .cost
        .as_ref()
        .map(|f| {
            format!(
                "   [cpu {} · mem {}]",
                thousands(f.cpu_insns),
                thousands(f.mem_bytes)
            )
        })
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "{pad}{mark} {}.{}({args}){ret}{cost}",
        contract_name(&c.contract, names),
        c.function
    );
    for e in &c.events {
        let ContractEventBody::V0(body) = &e.body;
        let topics = body
            .topics
            .iter()
            .map(|t| short(t, names))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "{pad}    event [{topics}] = {}",
            short(&body.data, names)
        );
    }
    for note in &c.notes {
        let _ = writeln!(out, "{pad}    {}", note_text(note));
    }
    for (j, k) in calls.iter().enumerate() {
        if k.parent == Some(i) {
            write_call(out, calls, j, depth + 1, names);
        }
    }
}

fn note_text(d: &DiagnosticEvent) -> String {
    let ContractEventBody::V0(body) = &d.event.body;
    let topics = body
        .topics
        .iter()
        .map(|t| short(t, &|_| None))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{topics}: {}", short(&body.data, &|_| None))
}

fn auth_text(entry: &SorobanAuthorizationEntry, names: Names) -> String {
    let who = match &entry.credentials {
        SorobanCredentials::SourceAccount => "transaction source".to_string(),
        SorobanCredentials::Address(c)
        | SorobanCredentials::AddressV2(c)
        | SorobanCredentials::AddressWithDelegates(
            soroban_env_host::xdr::SorobanAddressCredentialsWithDelegates {
                address_credentials: c,
                ..
            },
        ) => short_address(&c.address, names),
    };
    let what = match &entry.root_invocation.function {
        SorobanAuthorizedFunction::ContractFn(args) => {
            let name = match &args.contract_address {
                ScAddress::Contract(id) => contract_name(id, names),
                other => short_address(other, names),
            };
            format!("{name}.{}", args.function_name.to_utf8_string_lossy())
        }
        _ => "create contract".into(),
    };
    let subs = entry.root_invocation.sub_invocations.len();
    if subs == 0 {
        format!("{who} authorized {what}")
    } else {
        format!("{who} authorized {what} and {subs} call(s) under it")
    }
}

fn fees_text(fees: &Value) -> String {
    let get = |k: &str| {
        fees.get(k)
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string()
    };
    let mut parts = vec![format!("charged {}", get("charged"))];
    if fees.get("inclusionFee").is_some() {
        parts.push(format!("inclusion {}", get("inclusionFee")));
        parts.push(format!(
            "resources {} non-refundable + {} refundable (rent {})",
            get("nonRefundableResourceFee"),
            get("refundableResourceFee"),
            get("rentFee")
        ));
        parts.push(format!("refunded {}", get("refunded")));
    }
    parts.join(" · ")
}

fn contract_name(id: &ContractId, names: Names) -> String {
    names(id).unwrap_or_else(|| abbreviate(&ScAddress::Contract(id.clone()).to_string()))
}

fn short_address(a: &ScAddress, names: Names) -> String {
    match a {
        ScAddress::Contract(id) => contract_name(id, names),
        other => abbreviate(&other.to_string()),
    }
}

fn abbreviate(s: &str) -> String {
    if s.len() > 12 {
        format!("{}…{}", &s[..4], &s[s.len() - 4..])
    } else {
        s.to_string()
    }
}

/// A value, short enough for one line.
pub(crate) fn short(v: &ScVal, names: Names) -> String {
    match v {
        ScVal::Void => "()".into(),
        ScVal::Bool(b) => b.to_string(),
        ScVal::U32(n) => n.to_string(),
        ScVal::I32(n) => n.to_string(),
        ScVal::U64(n) => n.to_string(),
        ScVal::I64(n) => n.to_string(),
        ScVal::Timepoint(t) => format!("t{}", t.0),
        ScVal::Duration(d) => format!("{}s", d.0),
        ScVal::U128(UInt128Parts { hi, lo }) => {
            ((u128::from(*hi) << 64) | u128::from(*lo)).to_string()
        }
        ScVal::I128(Int128Parts { hi, lo }) => {
            (((i128::from(*hi)) << 64) | i128::from(*lo)).to_string()
        }
        ScVal::Symbol(s) => s.to_utf8_string_lossy(),
        ScVal::String(s) => format!("{:?}", s.to_utf8_string_lossy()),
        ScVal::Bytes(b) if b.len() <= 8 => format!("0x{}", hex::encode(b.as_slice())),
        ScVal::Bytes(b) => format!("0x{}…({} bytes)", hex::encode(&b[..4]), b.len()),
        ScVal::Address(a) => short_address(a, names),
        ScVal::Vec(Some(items)) => {
            let shown: Vec<String> = items.iter().take(6).map(|i| short(i, names)).collect();
            let more = if items.len() > 6 { ", …" } else { "" };
            format!("[{}{more}]", shown.join(", "))
        }
        ScVal::Map(Some(entries)) => {
            let shown: Vec<String> = entries
                .iter()
                .take(6)
                .map(|e| format!("{}: {}", short(&e.key, names), short(&e.val, names)))
                .collect();
            let more = if entries.len() > 6 { ", …" } else { "" };
            format!("{{{}{more}}}", shown.join(", "))
        }
        ScVal::Error(e) => format!("Error({e:?})"),
        other => other.discriminant().name().to_string(),
    }
}

fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut groups = Vec::new();
    let mut end = digits.len();
    while end > 3 {
        groups.push(&digits[end - 3..end]);
        end -= 3;
    }
    groups.push(&digits[..end]);
    groups.reverse();
    groups.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_env_host::xdr::{ContractEventV0, ExtensionPoint, ScBytes, ScSymbol};

    fn diag(
        type_: ContractEventType,
        contract: Option<u8>,
        topics: Vec<ScVal>,
        data: ScVal,
    ) -> DiagnosticEvent {
        DiagnosticEvent {
            in_successful_contract_call: true,
            event: ContractEvent {
                ext: ExtensionPoint::V0,
                contract_id: contract.map(|c| ContractId(Hash([c; 32]))),
                type_,
                body: ContractEventBody::V0(ContractEventV0 {
                    topics: topics.try_into().unwrap(),
                    data,
                }),
            },
        }
    }

    fn sym(s: &str) -> ScVal {
        ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
    }

    fn fn_call(contract: u8, f: &str, data: ScVal) -> DiagnosticEvent {
        let id = ScVal::Bytes(ScBytes(vec![contract; 32].try_into().unwrap()));
        diag(
            ContractEventType::Diagnostic,
            None,
            vec![sym("fn_call"), id, sym(f)],
            data,
        )
    }

    fn fn_return(contract: u8, f: &str, data: ScVal) -> DiagnosticEvent {
        diag(
            ContractEventType::Diagnostic,
            Some(contract),
            vec![sym("fn_return"), sym(f)],
            data,
        )
    }

    #[test]
    fn builds_the_tree_from_events() {
        let events = vec![
            fn_call(
                1,
                "swap",
                ScVal::Vec(Some(vec![ScVal::U32(1), ScVal::U32(2)].try_into().unwrap())),
            ),
            fn_call(2, "transfer", ScVal::U32(5)),
            diag(
                ContractEventType::Contract,
                Some(2),
                vec![sym("transfer")],
                ScVal::U32(5),
            ),
            fn_return(2, "transfer", ScVal::Void),
            fn_call(3, "balance", ScVal::Void),
            fn_return(3, "balance", ScVal::U32(9)),
            fn_return(1, "swap", ScVal::Bool(true)),
            diag(
                ContractEventType::Diagnostic,
                None,
                vec![sym("core_metrics"), sym("cpu_insn")],
                ScVal::U64(77),
            ),
        ];
        let (calls, metrics, loose) = calls(&events, &[]);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].args.len(), 2);
        assert_eq!(calls[1].args, vec![ScVal::U32(5)]);
        assert_eq!(calls[2].args, vec![]);
        assert_eq!(calls[1].parent, Some(0));
        assert_eq!(calls[2].parent, Some(0));
        assert_eq!(calls[1].events.len(), 1);
        assert_eq!(calls[0].returned, Some(ScVal::Bool(true)));
        assert_eq!(metrics, vec![("cpu_insn".to_string(), 77)]);
        assert!(loose.is_empty());
    }

    #[test]
    fn frames_fix_nesting_after_a_failed_call() {
        // swap calls a (which fails, caught by try_call), then b. Without
        // frames, b would look like a's child.
        let events = vec![
            fn_call(1, "swap", ScVal::Void),
            fn_call(2, "a", ScVal::Void),
            fn_call(3, "b", ScVal::Void),
            fn_return(3, "b", ScVal::Void),
            fn_return(1, "swap", ScVal::Void),
        ];
        let frame = |depth| FrameCost {
            depth,
            cpu_insns: 10,
            mem_bytes: 1,
        };
        let frames = [frame(0), frame(1), frame(2), frame(2)];
        let (calls, _, _) = calls(&events, &frames);
        assert_eq!(calls[1].parent, Some(0));
        assert_eq!(calls[2].parent, Some(0));
        assert!(!call_ok(&calls[1]));
        assert!(call_ok(&calls[2]));
    }

    #[test]
    fn formats_values_and_numbers() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        let big = ScVal::I128(Int128Parts {
            hi: -1,
            lo: u64::MAX - 4,
        });
        assert_eq!(short(&big, &|_| None), "-5");
    }
}
