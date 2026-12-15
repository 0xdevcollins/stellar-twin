//! Cheat methods: change Twin's state directly, without a transaction.
//!
//! None of these exist on a real network. Each one holds the writer lock, so
//! it never interleaves with a transaction being applied, and stamps what it
//! writes with the latest ledger, as if the change had happened in it. They
//! close no ledger and record no meta, except twin_mine and twin_warp, which
//! close empty ledgers.

use crate::bundle::{Event, Journal};
use crate::chain::{self, sha256, Chain, ClosedLedger};
use crate::impersonate::Impersonation;
use crate::network::Settings;
use crate::state::{describe_key, Mark, Overlay, StoredEntry, View};
use crate::{simulate, LedgerState, Twin, XDR_LIMITS};
use anyhow::{anyhow, bail, Context, Result};
use imbl::ordmap::DiffItem;
use serde_json::{json, Value};
use soroban_env_host::xdr::{
    AccountEntry, AccountEntryExt, AccountId, AlphaNum12, AlphaNum4, Asset, AssetCode12,
    AssetCode4, ContractDataDurability, ContractDataEntry, ContractExecutable, ContractId,
    ContractIdPreimage, ExtensionPoint, Hash, HashIdPreimage, HashIdPreimageContractId,
    HostFunction, Int128Parts, InvokeContractArgs, LedgerEntry, LedgerEntryData, LedgerEntryExt,
    LedgerHeader, LedgerKey, LedgerKeyAccount, LedgerKeyContractCode, LedgerKeyContractData,
    LedgerKeyTrustLine, PublicKey, ReadXdr, ScAddress, ScContractInstance, ScMap, ScMapEntry,
    ScSymbol, ScVal, ScVec, SequenceNumber, String32, Thresholds, TrustLineAsset, TrustLineEntry,
    TrustLineEntryExt, Uint256, WriteXdr,
};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::{Arc, MutexGuard};

/// The most ledgers one twin_mine call closes. Each is a real ledger with a
/// header and meta; for a bigger jump, twin_warp skips ahead in one.
pub const MAX_MINE: u32 = 10_000;

/// Functions tokens use to report their total supply.
const SUPPLY_FUNCTIONS: [&str; 3] = ["total_supply", "get_total_supply", "supply"];

/// Seconds per ledger twin_warp assumes when it is given ledgers but no
/// time. Mainnet closes a ledger about every 5 to 6 seconds.
pub const SECONDS_PER_LEDGER: u64 = 5;

const AUTHORIZED_FLAG: u32 = 1;
const TRUSTLINE_CLAWBACK_ENABLED_FLAG: u32 = 4;
const AUTH_CLAWBACK_ENABLED_FLAG: u32 = 8;

/// A copy of everything twin_revert restores.
#[derive(Clone)]
pub(crate) struct Saved {
    overlay: Overlay,
    ledger: LedgerState,
    chain: Chain,
    journal: Journal,
}

#[derive(Default)]
pub(crate) struct Snapshots {
    next: u64,
    saved: BTreeMap<u64, Saved>,
}

impl Snapshots {
    pub(crate) fn count(&self) -> usize {
        self.saved.len()
    }
}

/// Where twin_warp moves the chain to. Absolute values win over relative
/// ones; at least one must be given.
#[derive(Debug, Default, Clone)]
pub struct WarpTo {
    pub ledger: Option<u32>,
    pub time: Option<u64>,
    pub ledgers: Option<u32>,
    pub seconds: Option<u64>,
}

/// Direct writes, made under the writer lock and committed together.
pub(crate) struct Edit<'t> {
    twin: &'t Twin,
    _writer: MutexGuard<'t, ()>,
    overlay: Overlay,
    ledger: LedgerState,
    settings: Option<Settings>,
}

impl<'t> Edit<'t> {
    pub(crate) fn begin(twin: &'t Twin) -> Self {
        let writer = twin.writer.lock().unwrap();
        let overlay = twin.overlay.read().unwrap().clone();
        Self {
            twin,
            _writer: writer,
            overlay,
            ledger: twin.ledger(),
            settings: None,
        }
    }

    /// The state with this edit's writes so far.
    fn view(&self) -> View {
        self.twin.view_over(self.overlay.clone())
    }

    pub(crate) fn ledger(&self) -> &LedgerState {
        &self.ledger
    }

    pub(crate) fn get(&self, key: &LedgerKey) -> Result<Option<StoredEntry>> {
        self.view().get(key)
    }

    fn settings(&mut self) -> Result<&Settings> {
        if self.settings.is_none() {
            self.settings = Some(Settings::load(&self.view())?);
        }
        Ok(self.settings.as_ref().unwrap())
    }

    /// The TTL to give `key`: `requested` if set, else the entry's own TTL if
    /// it is still live, else the network's minimum for a new entry.
    fn live_until(&mut self, key: &LedgerKey, requested: Option<u32>) -> Result<Option<u32>> {
        let durability = match key {
            LedgerKey::ContractCode(_) => ContractDataDurability::Persistent,
            LedgerKey::ContractData(d) => d.durability,
            _ => return Ok(None),
        };
        if requested.is_some() {
            return Ok(requested);
        }
        let seq = self.ledger.sequence;
        if let Some(live) = self.get(key)?.and_then(|e| e.live_until) {
            if live >= seq {
                return Ok(Some(live));
            }
        }
        let archival = &self.settings()?.archival;
        let min = match durability {
            ContractDataDurability::Persistent => archival.min_persistent_ttl,
            ContractDataDurability::Temporary => archival.min_temporary_ttl,
        };
        Ok(Some(seq + min.saturating_sub(1)))
    }

    /// Writes `data`, stamped with the latest ledger.
    pub(crate) fn put(
        &mut self,
        key: LedgerKey,
        data: LedgerEntryData,
        ext: LedgerEntryExt,
        live_until: Option<u32>,
    ) -> Result<StoredEntry> {
        let live_until = self.live_until(&key, live_until)?;
        let stored = StoredEntry {
            entry: Arc::new(LedgerEntry {
                last_modified_ledger_seq: self.ledger.sequence,
                data,
                ext,
            }),
            live_until,
            mark: Mark::Local,
        };
        self.overlay.insert(key, Some(stored.clone()));
        Ok(stored)
    }

    fn remove(&mut self, key: LedgerKey) {
        self.overlay.insert(key, None);
    }

    pub(crate) fn commit(self) {
        let mut overlay = self.twin.overlay.write().unwrap();
        let written: Vec<_> = overlay
            .diff(&self.overlay)
            .filter_map(|change| match change {
                DiffItem::Add(k, v) | DiffItem::Update { new: (k, v), .. } => {
                    Some((k.clone(), v.clone()))
                }
                // An edit never takes a key out of the overlay.
                DiffItem::Remove(..) => None,
            })
            .collect();
        *overlay = self.overlay;
        drop(overlay);
        if !written.is_empty() {
            self.twin.log(Event::Write(written));
        }
    }
}

impl Twin {
    /// The state with `overlay` as Twin's changes.
    pub(crate) fn view_over(&self, overlay: Overlay) -> View {
        View::new(overlay, self.copy.clone(), false)
            .with_sequence_offset(self.config.sequence_offset)
    }

    /// twin_setLedgerEntry: writes any ledger entry as given. `entry` is a
    /// LedgerEntry or LedgerEntryData, base64. Contract data and code keep
    /// their TTL unless `live_until` is set.
    pub fn set_ledger_entry(&self, entry: &str, live_until: Option<u32>) -> Result<Value> {
        let (data, ext) = match LedgerEntry::from_xdr_base64(entry, XDR_LIMITS) {
            Ok(e) => (e.data, e.ext),
            Err(_) => (
                LedgerEntryData::from_xdr_base64(entry, XDR_LIMITS).map_err(|_| {
                    anyhow!("entry must be a LedgerEntry or LedgerEntryData, base64 XDR")
                })?,
                LedgerEntryExt::V0,
            ),
        };
        if matches!(data, LedgerEntryData::Ttl(_)) {
            bail!("set a TTL with liveUntilLedgerSeq on its contract data or code entry");
        }
        let key = key_of(&data)?;
        let mut edit = Edit::begin(self);
        let stored = edit.put(key.clone(), data, ext, live_until)?;
        edit.commit();
        Ok(written(&key, Some(&stored)))
    }

    /// twin_removeLedgerEntry: deletes an entry, as if a transaction had.
    pub fn remove_ledger_entry(&self, key: &str) -> Result<Value> {
        let key = LedgerKey::from_xdr_base64(key, XDR_LIMITS)
            .map_err(|_| anyhow!("key must be a LedgerKey, base64 XDR"))?;
        let mut edit = Edit::begin(self);
        let existed = edit.get(&key)?.is_some();
        edit.remove(key.clone());
        edit.commit();
        Ok(json!({"key": key.to_xdr_base64(XDR_LIMITS)?, "removed": existed}))
    }

    /// twin_setStorage: sets one storage value of a contract. `durability`
    /// is persistent, temporary or instance; `value` None deletes it.
    pub fn set_storage(
        &self,
        contract: &str,
        key: ScVal,
        value: Option<ScVal>,
        durability: &str,
        live_until: Option<u32>,
    ) -> Result<Value> {
        let contract = contract_id(contract)?;
        let mut edit = Edit::begin(self);
        let durability = match durability {
            "persistent" => ContractDataDurability::Persistent,
            "temporary" => ContractDataDurability::Temporary,
            "instance" => {
                let instance_key = instance_key(&contract);
                let stored = edit.get(&instance_key)?.ok_or_else(|| {
                    anyhow!("contract {contract} has no instance on this network")
                })?;
                let mut data = contract_data(&stored)?;
                let ScVal::ContractInstance(instance) = &mut data.val else {
                    bail!("internal error: the instance entry holds no instance");
                };
                let mut map: Vec<ScMapEntry> = instance
                    .storage
                    .as_ref()
                    .map(|m| m.0.to_vec())
                    .unwrap_or_default();
                let at = map.binary_search_by(|e| e.key.cmp(&key));
                match (at, value) {
                    (Ok(i), Some(v)) => map[i].val = v,
                    (Err(i), Some(v)) => map.insert(i, ScMapEntry { key, val: v }),
                    (Ok(i), None) => {
                        map.remove(i);
                    }
                    (Err(_), None) => {}
                }
                instance.storage = Some(ScMap(map.try_into()?));
                let ext = stored.entry.ext.clone();
                let stored = edit.put(
                    instance_key.clone(),
                    LedgerEntryData::ContractData(data),
                    ext,
                    live_until,
                )?;
                edit.commit();
                return Ok(written(&instance_key, Some(&stored)));
            }
            other => bail!("durability must be persistent, temporary or instance, not {other:?}"),
        };
        let data_key = LedgerKey::ContractData(LedgerKeyContractData {
            contract: ScAddress::Contract(contract.clone()),
            key: key.clone(),
            durability,
        });
        let stored = match value {
            Some(val) => Some(edit.put(
                data_key.clone(),
                LedgerEntryData::ContractData(ContractDataEntry {
                    ext: ExtensionPoint::V0,
                    contract: ScAddress::Contract(contract),
                    key,
                    durability,
                    val,
                }),
                LedgerEntryExt::V0,
                live_until,
            )?),
            None => {
                edit.remove(data_key.clone());
                None
            }
        };
        edit.commit();
        Ok(written(&data_key, stored.as_ref()))
    }

    /// twin_setBalance: sets `address`'s balance of `asset` ("native" or
    /// "CODE:ISSUER") to `amount` in stroops. For an account it writes the
    /// account or its trustline, creating either if missing; for a contract,
    /// its balance entry in the asset's contract (SAC).
    pub fn set_balance(&self, address: &str, asset: &str, amount: i128) -> Result<Value> {
        if amount < 0 {
            bail!("amount must not be negative");
        }
        let asset = parse_asset(asset)?;
        let address = ScAddress::from_str(address).map_err(|_| {
            anyhow!("{address:?} is not an account (G...) or contract (C...) address")
        })?;
        let mut edit = Edit::begin(self);
        let issuer_flags = |edit: &Edit| -> Result<u32> {
            let Some(issuer) = issuer_of(&asset) else {
                return Ok(0);
            };
            let entry = edit
                .get(&account_key(issuer))?
                .ok_or_else(|| anyhow!("the issuer {issuer} does not exist"))?;
            Ok(account_of(&entry)?.flags)
        };
        let (key, stored, note) = match &address {
            ScAddress::Account(id) => {
                let amount = i64::try_from(amount)
                    .map_err(|_| anyhow!("an account balance must fit in 64 bits"))?;
                match &asset {
                    Asset::Native => {
                        let key = account_key(id);
                        let (account, ext, note) = match edit.get(&key)? {
                            Some(e) => (account_of(&e)?, e.entry.ext.clone(), "account updated"),
                            None => (
                                new_account(id.clone(), 0, edit.ledger.sequence),
                                LedgerEntryExt::V0,
                                "account created",
                            ),
                        };
                        let account = AccountEntry {
                            balance: amount,
                            ..account
                        };
                        let minimum = minimum_balance(&account, edit.ledger.base_reserve);
                        let note = if amount < minimum {
                            format!(
                                "{note}; the balance is below the account's minimum of {minimum} \
                                 stroops, so payments from it and the XLM contract's balance() \
                                 will fail, as on mainnet"
                            )
                        } else {
                            note.to_string()
                        };
                        let stored =
                            edit.put(key.clone(), LedgerEntryData::Account(account), ext, None)?;
                        (key, stored, note)
                    }
                    credit => {
                        if issuer_of(credit) == Some(id) {
                            bail!("an issuer holds no balance of its own asset");
                        }
                        let key = LedgerKey::Trustline(LedgerKeyTrustLine {
                            account_id: id.clone(),
                            asset: trustline_asset(credit),
                        });
                        match edit.get(&key)? {
                            Some(e) => {
                                let LedgerEntryData::Trustline(mut line) = e.entry.data.clone()
                                else {
                                    bail!("internal error: not a trustline");
                                };
                                let raised = line.limit < amount;
                                line.balance = amount;
                                line.limit = line.limit.max(amount);
                                let ext = e.entry.ext.clone();
                                let stored = edit.put(
                                    key.clone(),
                                    LedgerEntryData::Trustline(line),
                                    ext,
                                    None,
                                )?;
                                let note = if raised {
                                    "trustline updated; its limit was raised to the new balance"
                                } else {
                                    "trustline updated"
                                }
                                .to_string();
                                (key, stored, note)
                            }
                            None => {
                                let account_key = account_key(id);
                                let holder = edit.get(&account_key)?.ok_or_else(|| {
                                    anyhow!("account {id} does not exist; fund it first")
                                })?;
                                let mut account = account_of(&holder)?;
                                account.num_sub_entries += 1;
                                let ext = holder.entry.ext.clone();
                                edit.put(
                                    account_key,
                                    LedgerEntryData::Account(account),
                                    ext,
                                    None,
                                )?;
                                let mut flags = AUTHORIZED_FLAG;
                                if issuer_flags(&edit)? & AUTH_CLAWBACK_ENABLED_FLAG != 0 {
                                    flags |= TRUSTLINE_CLAWBACK_ENABLED_FLAG;
                                }
                                let line = TrustLineEntry {
                                    account_id: id.clone(),
                                    asset: trustline_asset(credit),
                                    balance: amount,
                                    limit: i64::MAX,
                                    flags,
                                    ext: TrustLineEntryExt::V0,
                                };
                                let stored = edit.put(
                                    key.clone(),
                                    LedgerEntryData::Trustline(line),
                                    LedgerEntryExt::V0,
                                    None,
                                )?;
                                (
                                    key,
                                    stored,
                                    "trustline created, authorized, limit at maximum".to_string(),
                                )
                            }
                        }
                    }
                }
            }
            ScAddress::Contract(_) => {
                let sac = asset_contract(self.network_id, &asset)?;
                if edit.get(&instance_key(&sac))?.is_none() {
                    bail!(
                        "the asset's contract {sac} is not deployed on this network; \
                         deploy it first (stellar contract asset deploy)"
                    );
                }
                let key = LedgerKey::ContractData(LedgerKeyContractData {
                    contract: ScAddress::Contract(sac.clone()),
                    key: balance_key(&address),
                    durability: ContractDataDurability::Persistent,
                });
                let (authorized, clawback) = match edit.get(&key)? {
                    Some(e) => balance_flags(&contract_data(&e)?.val).unwrap_or((true, false)),
                    None => (true, issuer_flags(&edit)? & AUTH_CLAWBACK_ENABLED_FLAG != 0),
                };
                let data = ContractDataEntry {
                    ext: ExtensionPoint::V0,
                    contract: ScAddress::Contract(sac),
                    key: balance_key(&address),
                    durability: ContractDataDurability::Persistent,
                    val: balance_value(amount, authorized, clawback)?,
                };
                let stored = edit.put(
                    key.clone(),
                    LedgerEntryData::ContractData(data),
                    LedgerEntryExt::V0,
                    None,
                )?;
                (
                    key,
                    stored,
                    "contract balance written in the asset's contract".to_string(),
                )
            }
            other => bail!("{other:?} cannot hold a balance"),
        };
        edit.commit();
        let mut out = written(&key, Some(&stored));
        out["address"] = json!(address.to_string());
        out["asset"] = json!(asset_name(&asset));
        out["amount"] = json!(amount.to_string());
        out["note"] = json!(note);
        Ok(out)
    }

    /// twin_setCode: makes `contract` run other Wasm, to rehearse an upgrade.
    /// Either `wasm` (uploaded here, as a transaction would) or the hash of
    /// Wasm already on the network.
    pub fn set_code(
        &self,
        contract: &str,
        wasm: Option<Vec<u8>>,
        wasm_hash: Option<[u8; 32]>,
    ) -> Result<Value> {
        let contract = contract_id(contract)?;
        let mut edit = Edit::begin(self);
        let instance_key = instance_key(&contract);
        let stored = edit
            .get(&instance_key)?
            .ok_or_else(|| anyhow!("contract {contract} has no instance on this network"))?;
        let mut data = contract_data(&stored)?;
        let ScVal::ContractInstance(instance) = &mut data.val else {
            bail!("internal error: the instance entry holds no instance");
        };
        let previous = match &instance.executable {
            ContractExecutable::Wasm(h) => h.0,
            ContractExecutable::StellarAsset => {
                bail!("{contract} is a Stellar asset contract, which has no Wasm to replace")
            }
            ContractExecutable::ExternalRef(_) => {
                bail!("{contract} runs code it refers to elsewhere; Twin cannot replace that yet")
            }
        };
        let hash = match (wasm, wasm_hash) {
            (Some(wasm), _) => {
                let hash = sha256(&wasm);
                let code_key = LedgerKey::ContractCode(LedgerKeyContractCode { hash: Hash(hash) });
                if edit.get(&code_key)?.is_none() {
                    // Uploading in simulation runs the host's own checks and
                    // gives the entry the cost inputs a real upload would.
                    let call = simulate::call(
                        self,
                        edit.view(),
                        HostFunction::UploadContractWasm(wasm.try_into()?),
                        &zero_account(),
                    )?;
                    if let Err(e) = &call.invoke_result {
                        bail!("the host rejected the Wasm: {:?}", e.error);
                    }
                    let entry = call
                        .modified_entries
                        .into_iter()
                        .filter_map(|d| d.state_after)
                        .find(|e| matches!(e.data, LedgerEntryData::ContractCode(_)))
                        .ok_or_else(|| anyhow!("internal error: the upload wrote no code"))?;
                    edit.put(code_key, entry.data, entry.ext, None)?;
                }
                hash
            }
            (None, Some(hash)) => {
                let code_key = LedgerKey::ContractCode(LedgerKeyContractCode { hash: Hash(hash) });
                if edit.get(&code_key)?.is_none() {
                    bail!(
                        "no Wasm with hash {} on this network; pass wasm instead",
                        hex::encode(hash)
                    );
                }
                hash
            }
            (None, None) => bail!("pass wasm (base64) or wasmHash (hex)"),
        };
        instance.executable = ContractExecutable::Wasm(Hash(hash));
        let ext = stored.entry.ext.clone();
        edit.put(instance_key, LedgerEntryData::ContractData(data), ext, None)?;
        edit.commit();
        Ok(json!({
            "contract": contract.to_string(),
            "wasmHash": hex::encode(hash),
            "previousWasmHash": hex::encode(previous),
        }))
    }

    /// twin_deal: sets `address`'s balance of a SEP-41 token, best effort.
    /// It finds the storage entry `balance()` reads and overwrites it, then
    /// calls `balance()` again to check, as Foundry's deal does. With
    /// `adjust_supply` it moves the total supply by the same amount when the
    /// token has `total_supply()`.
    pub fn deal(
        &self,
        token: &str,
        address: &str,
        amount: i128,
        adjust_supply: bool,
    ) -> Result<Value> {
        let token = contract_id(token)?;
        let holder = ScAddress::from_str(address).map_err(|_| {
            anyhow!("{address:?} is not an account (G...) or contract (C...) address")
        })?;
        let mut edit = Edit::begin(self);

        let instance = edit
            .get(&instance_key(&token))?
            .ok_or_else(|| anyhow!("contract {token} has no instance on this network"))?;
        if let ScVal::ContractInstance(i) = &contract_data(&instance)?.val {
            if i.executable == ContractExecutable::StellarAsset {
                bail!(
                    "{token} is a Stellar asset contract; use twin_setBalance with the asset \
                     (native or CODE:ISSUER), which always works"
                );
            }
        }

        let balance_call = |overlay: Overlay| -> Result<(i128, Vec<LedgerKey>)> {
            self.read_i128(
                overlay,
                &token,
                "balance",
                vec![ScVal::Address(holder.clone())],
            )
        };
        let (before, keys) =
            balance_call(edit.overlay.clone()).context("calling balance() on the token")?;
        let delta = amount - before;

        let changed = self.overwrite_read(
            &mut edit,
            &token,
            &keys,
            Some(&holder),
            before,
            amount,
            |o| Ok(balance_call(o)?.0),
        )?;
        let Some(changed) = changed else {
            bail!(
                "could not find the storage entry balance() reads for {address}; \
                 set it with twin_setStorage instead"
            );
        };
        let mut out = json!({
            "token": token.to_string(),
            "address": address,
            "previousBalance": before.to_string(),
            "balance": amount.to_string(),
            "entry": changed,
        });

        if adjust_supply && delta != 0 {
            // SEP-41 has no supply function; these are the names tokens use.
            let name = SUPPLY_FUNCTIONS.iter().copied().find(|f| {
                self.read_i128(edit.overlay.clone(), &token, f, vec![])
                    .is_ok()
            });
            let supply_call = |overlay: Overlay| -> Result<(i128, Vec<LedgerKey>)> {
                self.read_i128(overlay, &token, name.unwrap_or("total_supply"), vec![])
            };
            match name.map(|_| supply_call(edit.overlay.clone())) {
                Some(Ok((supply, keys))) => {
                    let target = supply + delta;
                    let found =
                        self.overwrite_read(&mut edit, &token, &keys, None, supply, target, |o| {
                            Ok(supply_call(o)?.0)
                        })?;
                    out["totalSupply"] = match found {
                        Some(entry) => json!({
                            "previous": supply.to_string(),
                            "now": target.to_string(),
                            "entry": entry,
                        }),
                        None => json!({
                            "previous": supply.to_string(),
                            "note": "could not find the entry total_supply() reads; left unchanged",
                        }),
                    };
                }
                _ => {
                    out["totalSupply"] = json!({
                        "note": "the token has no supply function Twin knows; nothing to adjust",
                    });
                }
            }
        }
        edit.commit();
        Ok(out)
    }

    /// Calls a contract function that returns an i128, and returns the value
    /// with every ledger key the call read.
    fn read_i128(
        &self,
        overlay: Overlay,
        contract: &ContractId,
        function: &str,
        args: Vec<ScVal>,
    ) -> Result<(i128, Vec<LedgerKey>)> {
        let call = simulate::call(
            self,
            self.view_over(overlay),
            HostFunction::InvokeContract(InvokeContractArgs {
                contract_address: ScAddress::Contract(contract.clone()),
                function_name: ScSymbol(function.try_into()?),
                args: args.try_into()?,
            }),
            &zero_account(),
        )?;
        let value = call
            .invoke_result
            .map_err(|e| anyhow!("{function}() failed: {:?}", e.error))?;
        let ScVal::I128(parts) = value else {
            bail!("{function}() did not return an i128");
        };
        let fp = call
            .transaction_data
            .map(|d| d.resources.footprint)
            .unwrap_or_default();
        let keys = fp
            .read_only
            .iter()
            .chain(fp.read_write.iter())
            .cloned()
            .collect();
        Ok((i128_of(&parts), keys))
    }

    /// Among the contract's data entries in `keys`, finds the one holding
    /// `current` (as an i128, or one i128 field of a map) and sets it to
    /// `target`, keeping the change only if `check` then reads `target`.
    /// With `holder`, only keys that name the holder are tried, and a
    /// missing entry is tried as a plain i128. The contract's instance
    /// storage is one entry holding many values, so each value is tried.
    #[allow(clippy::too_many_arguments)]
    fn overwrite_read(
        &self,
        edit: &mut Edit,
        contract: &ContractId,
        keys: &[LedgerKey],
        holder: Option<&ScAddress>,
        current: i128,
        target: i128,
        check: impl Fn(Overlay) -> Result<i128>,
    ) -> Result<Option<Value>> {
        let mut tried = BTreeSet::new();
        for key in keys {
            let LedgerKey::ContractData(k) = key else {
                continue;
            };
            if k.contract != ScAddress::Contract(contract.clone()) || !tried.insert(key.clone()) {
                continue;
            }
            let existing = edit.get(key)?;
            let value = existing.as_ref().map(contract_data).transpose()?;
            let candidates = match value.map(|d| d.val) {
                Some(ScVal::ContractInstance(instance)) => {
                    replace_in_instance(&instance, holder, current, target)?
                }
                _ if holder.is_some_and(|h| !mentions(&k.key, h)) => continue,
                Some(val) => replace_i128(&val, current, target)?.into_iter().collect(),
                None if holder.is_some() && current == 0 => vec![i128_val(target)],
                None => continue,
            };
            let live_until = edit.live_until(key, None)?;
            let ext = existing
                .as_ref()
                .map(|e| e.entry.ext.clone())
                .unwrap_or(LedgerEntryExt::V0);
            for val in candidates {
                let mut trial = edit.overlay.clone();
                trial.insert(
                    key.clone(),
                    Some(StoredEntry {
                        entry: Arc::new(LedgerEntry {
                            last_modified_ledger_seq: edit.ledger.sequence,
                            data: LedgerEntryData::ContractData(ContractDataEntry {
                                ext: ExtensionPoint::V0,
                                contract: k.contract.clone(),
                                key: k.key.clone(),
                                durability: k.durability,
                                val,
                            }),
                            ext: ext.clone(),
                        }),
                        live_until,
                        mark: Mark::Local,
                    }),
                );
                if check(trial.clone()).ok() == Some(target) {
                    edit.overlay = trial;
                    return Ok(Some(json!({
                        "key": key.to_xdr_base64(XDR_LIMITS)?,
                        "describe": describe_key(key),
                    })));
                }
            }
        }
        Ok(None)
    }

    /// twin_mine: closes `count` empty ledgers, `interval` seconds apart (by
    /// default, at the current time but at least a second apart).
    pub fn mine(&self, count: u32, interval: Option<u64>) -> Result<Value> {
        if count == 0 || count > MAX_MINE {
            bail!("count must be between 1 and {MAX_MINE}; use twin_warp to skip further ahead");
        }
        let _writer = self.writer.lock().unwrap();
        let live = Settings::load(&self.view())?.live_state_size;
        let mut latest = self.ledger();
        for _ in 0..count {
            let time = match interval {
                Some(i) => latest.close_time + i.max(1),
                None => latest.now()?.max(latest.close_time + 1),
            };
            latest = self.close_empty(latest.sequence + 1, time, live)?;
        }
        Ok(json!({
            "mined": count,
            "latestLedger": latest.sequence,
            "latestLedgerCloseTime": latest.close_time.to_string(),
        }))
    }

    /// twin_warp: closes one empty ledger at a later sequence number and/or
    /// time. Ledgers in between are skipped, so TTLs can run out at once.
    pub fn warp(&self, to: &WarpTo) -> Result<Value> {
        let _writer = self.writer.lock().unwrap();
        let latest = self.ledger();
        let sequence = match (to.ledger, to.ledgers) {
            (Some(l), _) => l,
            (None, Some(n)) => latest
                .sequence
                .checked_add(n)
                .ok_or_else(|| anyhow!("ledger sequence would overflow"))?,
            (None, None) if to.time.is_some() || to.seconds.is_some() => latest.sequence + 1,
            (None, None) => bail!("give ledger, ledgers, time or seconds"),
        };
        if sequence <= latest.sequence {
            bail!(
                "Twin is at ledger {}; warp moves forward only",
                latest.sequence
            );
        }
        let skipped = u64::from(sequence - latest.sequence);
        let time = match (to.time, to.seconds) {
            (Some(t), _) => t,
            (None, Some(s)) => latest.close_time.saturating_add(s),
            (None, None) => latest
                .close_time
                .saturating_add(skipped.saturating_mul(SECONDS_PER_LEDGER)),
        };
        if time <= latest.close_time {
            bail!(
                "the latest ledger closed at {}; warp moves time forward only",
                latest.close_time
            );
        }
        let live = Settings::load(&self.view())?.live_state_size;
        let closed = self.close_empty(sequence, time, live)?;
        Ok(json!({
            "latestLedger": closed.sequence,
            "latestLedgerCloseTime": closed.close_time.to_string(),
            "skippedLedgers": skipped - 1,
        }))
    }

    /// Closes an empty ledger. The caller holds the writer lock.
    fn close_empty(
        &self,
        sequence: u32,
        close_time: u64,
        live_state_size: u64,
    ) -> Result<LedgerState> {
        let latest = self.ledger();
        let parent = LedgerHeader::from_xdr_base64(&latest.header_xdr, XDR_LIMITS)?;
        let parent_hash: [u8; 32] = hex::decode(&latest.hash)?
            .try_into()
            .map_err(|_| anyhow!("internal error: bad ledger hash"))?;
        let (entry, meta) =
            chain::close_empty(&parent, parent_hash, sequence, close_time, live_state_size)?;
        let ledger = ClosedLedger {
            sequence,
            hash: entry.hash.0,
            close_time,
            header: entry.header,
            close_meta: Arc::new(meta.to_xdr_base64(XDR_LIMITS)?),
            txs: Vec::new(),
        };
        let state = LedgerState::of(&ledger, &latest)?;
        self.chain.write().unwrap().push(ledger, Vec::new());
        *self.ledger.write().unwrap() = state.clone();
        self.log(Event::Close {
            ledger: sequence,
            time: close_time,
        });
        Ok(state)
    }

    /// twin_snapshot: saves the whole state (entries, ledgers, transactions)
    /// and returns an id for twin_revert.
    pub fn snapshot(&self) -> Value {
        let _writer = self.writer.lock().unwrap();
        let saved = Saved {
            overlay: self.overlay.read().unwrap().clone(),
            ledger: self.ledger(),
            chain: self.chain.read().unwrap().clone(),
            journal: self.journal.read().unwrap().clone(),
        };
        let mut snapshots = self.snapshots.lock().unwrap();
        snapshots.next += 1;
        let id = snapshots.next;
        let ledger = saved.ledger.sequence;
        snapshots.saved.insert(id, saved);
        json!({"id": id, "ledger": ledger})
    }

    /// twin_revert: restores a snapshot. As in Anvil, the snapshot and any
    /// taken after it are used up; take a new one to revert again.
    pub fn revert(&self, id: u64) -> Result<Value> {
        let _writer = self.writer.lock().unwrap();
        let mut snapshots = self.snapshots.lock().unwrap();
        let saved = snapshots.saved.remove(&id).ok_or_else(|| {
            anyhow!("no snapshot {id}; it may have been used by an earlier revert")
        })?;
        snapshots.saved.split_off(&id);
        let ledger = saved.ledger.sequence;
        *self.overlay.write().unwrap() = saved.overlay;
        *self.chain.write().unwrap() = saved.chain;
        *self.journal.write().unwrap() = saved.journal;
        *self.ledger.write().unwrap() = saved.ledger;
        Ok(json!({"reverted": id, "latestLedger": ledger}))
    }

    /// twin_impersonate: lets transactions act as `address` without its
    /// keys. Only accounts (G...) for now.
    pub fn impersonate(&self, address: &str) -> Result<Value> {
        let id = impersonable(address)?;
        let added = self.impersonating.write().unwrap().insert(id);
        Ok(json!({"address": address, "impersonating": true, "changed": added}))
    }

    pub fn stop_impersonating(&self, address: &str) -> Result<Value> {
        let id = impersonable(address)?;
        let removed = self.impersonating.write().unwrap().remove(&id);
        Ok(json!({"address": address, "impersonating": false, "changed": removed}))
    }

    /// The accounts being impersonated.
    pub fn impersonating(&self) -> BTreeSet<AccountId> {
        self.impersonating.read().unwrap().clone()
    }

    /// What a transaction or simulation needs to act for the impersonated
    /// accounts; None when there are none.
    pub fn impersonation(&self) -> Option<Impersonation> {
        let accounts = self.impersonating();
        (!accounts.is_empty()).then(|| Impersonation::new(self.impersonation_key.clone(), accounts))
    }

    /// Creates accounts holding `balance` stroops, for Twin's dev accounts.
    /// Accounts that already exist, here or on mainnet, are left alone.
    /// Returns the ones created.
    pub fn create_accounts(&self, ids: &[AccountId], balance: i64) -> Result<Vec<AccountId>> {
        let mut edit = Edit::begin(self);
        let keys: Vec<LedgerKey> = ids.iter().map(account_key).collect();
        let found = edit.view().get_many(&keys)?;
        let mut created = Vec::new();
        for ((id, key), existing) in ids.iter().zip(keys).zip(found) {
            if existing.is_some() {
                continue;
            }
            let account = new_account(id.clone(), balance, edit.ledger.sequence);
            edit.put(
                key,
                LedgerEntryData::Account(account),
                LedgerEntryExt::V0,
                None,
            )?;
            created.push(id.clone());
        }
        edit.commit();
        self.dev_accounts
            .write()
            .unwrap()
            .extend(ids.iter().cloned());
        Ok(created)
    }
}

/// A new account as stellar-core creates one: sequence number at the
/// current ledger shifted left 32 bits, master key weight 1.
pub(crate) fn new_account(id: AccountId, balance: i64, ledger: u32) -> AccountEntry {
    AccountEntry {
        account_id: id,
        balance,
        seq_num: SequenceNumber(i64::from(ledger) << 32),
        num_sub_entries: 0,
        inflation_dest: None,
        flags: 0,
        home_domain: String32::default(),
        thresholds: Thresholds([1, 0, 0, 0]),
        signers: Default::default(),
        ext: AccountEntryExt::V0,
    }
}

/// The least XLM `account` must hold: two base reserves plus one per
/// subentry, adjusted for sponsorship, plus selling liabilities.
fn minimum_balance(account: &AccountEntry, base_reserve: u32) -> i64 {
    let (mut selling, mut sponsoring, mut sponsored) = (0i64, 0i64, 0i64);
    if let AccountEntryExt::V1(v1) = &account.ext {
        selling = v1.liabilities.selling;
        if let soroban_env_host::xdr::AccountEntryExtensionV1Ext::V2(v2) = &v1.ext {
            sponsoring = i64::from(v2.num_sponsoring);
            sponsored = i64::from(v2.num_sponsored);
        }
    }
    (2 + i64::from(account.num_sub_entries) + sponsoring - sponsored) * i64::from(base_reserve)
        + selling
}

fn impersonable(address: &str) -> Result<AccountId> {
    if address.starts_with('C') {
        bail!(
            "Twin impersonates accounts (G...) only for now; contract addresses are not \
             supported yet"
        );
    }
    AccountId::from_str(address)
        .map_err(|_| anyhow!("{address:?} is not an account address (G...)"))
}

/// The account no one has the key to, used as the source of Twin's own
/// simulated calls.
fn zero_account() -> AccountId {
    AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([0; 32])))
}

fn written(key: &LedgerKey, stored: Option<&StoredEntry>) -> Value {
    let mut out = json!({
        "key": key.to_xdr_base64(XDR_LIMITS).unwrap_or_default(),
        "describe": describe_key(key),
    });
    match stored {
        Some(s) => {
            out["xdr"] = json!(s.entry.data.to_xdr_base64(XDR_LIMITS).unwrap_or_default());
            out["lastModifiedLedgerSeq"] = json!(s.entry.last_modified_ledger_seq);
            if let Some(l) = s.live_until {
                out["liveUntilLedgerSeq"] = json!(l);
            }
        }
        None => out["removed"] = json!(true),
    }
    out
}

fn key_of(data: &LedgerEntryData) -> Result<LedgerKey> {
    let entry = LedgerEntry {
        last_modified_ledger_seq: 0,
        data: data.clone(),
        ext: LedgerEntryExt::V0,
    };
    Ok(entry.to_key())
}

fn contract_id(s: &str) -> Result<ContractId> {
    ContractId::from_str(s).map_err(|_| anyhow!("{s:?} is not a contract address (C...)"))
}

pub(crate) fn instance_key(contract: &ContractId) -> LedgerKey {
    LedgerKey::ContractData(LedgerKeyContractData {
        contract: ScAddress::Contract(contract.clone()),
        key: ScVal::LedgerKeyContractInstance,
        durability: ContractDataDurability::Persistent,
    })
}

fn account_key(id: &AccountId) -> LedgerKey {
    LedgerKey::Account(LedgerKeyAccount {
        account_id: id.clone(),
    })
}

fn account_of(stored: &StoredEntry) -> Result<AccountEntry> {
    match &stored.entry.data {
        LedgerEntryData::Account(a) => Ok(a.clone()),
        _ => bail!("internal error: not an account entry"),
    }
}

fn contract_data(stored: &StoredEntry) -> Result<ContractDataEntry> {
    match &stored.entry.data {
        LedgerEntryData::ContractData(d) => Ok(d.clone()),
        _ => bail!("internal error: not a contract data entry"),
    }
}

/// "native" (or "XLM"), or "CODE:ISSUER".
pub fn parse_asset(s: &str) -> Result<Asset> {
    if s.eq_ignore_ascii_case("native") || s.eq_ignore_ascii_case("xlm") {
        return Ok(Asset::Native);
    }
    let (code, issuer) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("asset must be native or CODE:ISSUER, not {s:?}"))?;
    let issuer = AccountId::from_str(issuer)
        .map_err(|_| anyhow!("{issuer:?} is not an issuer account (G...)"))?;
    let bytes = code.as_bytes();
    if bytes.is_empty() || bytes.len() > 12 || !bytes.iter().all(u8::is_ascii_alphanumeric) {
        bail!("asset code {code:?} must be 1 to 12 letters or digits");
    }
    Ok(if bytes.len() <= 4 {
        let mut c = [0u8; 4];
        c[..bytes.len()].copy_from_slice(bytes);
        Asset::CreditAlphanum4(AlphaNum4 {
            asset_code: AssetCode4(c),
            issuer,
        })
    } else {
        let mut c = [0u8; 12];
        c[..bytes.len()].copy_from_slice(bytes);
        Asset::CreditAlphanum12(AlphaNum12 {
            asset_code: AssetCode12(c),
            issuer,
        })
    })
}

fn asset_name(asset: &Asset) -> String {
    let code = |c: &[u8]| {
        String::from_utf8_lossy(c)
            .trim_end_matches('\0')
            .to_string()
    };
    match asset {
        Asset::Native => "native".into(),
        Asset::CreditAlphanum4(a) => format!("{}:{}", code(&a.asset_code.0), a.issuer),
        Asset::CreditAlphanum12(a) => format!("{}:{}", code(&a.asset_code.0), a.issuer),
    }
}

fn issuer_of(asset: &Asset) -> Option<&AccountId> {
    match asset {
        Asset::Native => None,
        Asset::CreditAlphanum4(a) => Some(&a.issuer),
        Asset::CreditAlphanum12(a) => Some(&a.issuer),
    }
}

fn trustline_asset(asset: &Asset) -> TrustLineAsset {
    match asset {
        Asset::Native => TrustLineAsset::Native,
        Asset::CreditAlphanum4(a) => TrustLineAsset::CreditAlphanum4(a.clone()),
        Asset::CreditAlphanum12(a) => TrustLineAsset::CreditAlphanum12(a.clone()),
    }
}

/// The address of `asset`'s Stellar asset contract on this network.
pub fn asset_contract(network_id: [u8; 32], asset: &Asset) -> Result<ContractId> {
    let preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
        network_id: Hash(network_id),
        contract_id_preimage: ContractIdPreimage::Asset(asset.clone()),
    });
    Ok(ContractId(Hash(sha256(&preimage.to_xdr(XDR_LIMITS)?))))
}

fn symbol(s: &str) -> ScVal {
    ScVal::Symbol(ScSymbol(s.try_into().expect("short symbol")))
}

/// The Stellar asset contract's key for a balance: `Balance(address)`.
fn balance_key(address: &ScAddress) -> ScVal {
    ScVal::Vec(Some(ScVec(
        vec![symbol("Balance"), ScVal::Address(address.clone())]
            .try_into()
            .expect("two items"),
    )))
}

/// The Stellar asset contract's balance value: a map of amount, authorized
/// and clawback, keys in order.
fn balance_value(amount: i128, authorized: bool, clawback: bool) -> Result<ScVal> {
    Ok(ScVal::Map(Some(ScMap(
        vec![
            ScMapEntry {
                key: symbol("amount"),
                val: i128_val(amount),
            },
            ScMapEntry {
                key: symbol("authorized"),
                val: ScVal::Bool(authorized),
            },
            ScMapEntry {
                key: symbol("clawback"),
                val: ScVal::Bool(clawback),
            },
        ]
        .try_into()?,
    ))))
}

fn balance_flags(val: &ScVal) -> Option<(bool, bool)> {
    let ScVal::Map(Some(map)) = val else {
        return None;
    };
    let flag = |name: &str| {
        map.iter().find_map(|e| match (&e.key, &e.val) {
            (k, ScVal::Bool(b)) if *k == symbol(name) => Some(*b),
            _ => None,
        })
    };
    Some((flag("authorized")?, flag("clawback")?))
}

pub(crate) fn i128_val(v: i128) -> ScVal {
    ScVal::I128(Int128Parts {
        hi: (v >> 64) as i64,
        lo: v as u64,
    })
}

fn i128_of(p: &Int128Parts) -> i128 {
    (i128::from(p.hi) << 64) | i128::from(p.lo)
}

/// `val` with `current` replaced by `target`: if `val` is that i128, or a
/// map with exactly one i128 field equal to it.
fn replace_i128(val: &ScVal, current: i128, target: i128) -> Result<Option<ScVal>> {
    match val {
        ScVal::I128(p) if i128_of(p) == current => Ok(Some(i128_val(target))),
        ScVal::Map(Some(map)) => {
            let hits: Vec<usize> = map
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(&e.val, ScVal::I128(p) if i128_of(p) == current))
                .map(|(i, _)| i)
                .collect();
            if hits.len() != 1 {
                return Ok(None);
            }
            let mut entries = map.0.to_vec();
            entries[hits[0]].val = i128_val(target);
            Ok(Some(ScVal::Map(Some(ScMap(entries.try_into()?)))))
        }
        _ => Ok(None),
    }
}

/// Copies of `instance`, each with one value of its storage that holds
/// `current` set to `target`. With `holder`, only values whose key names it.
fn replace_in_instance(
    instance: &ScContractInstance,
    holder: Option<&ScAddress>,
    current: i128,
    target: i128,
) -> Result<Vec<ScVal>> {
    let mut out = Vec::new();
    let Some(storage) = &instance.storage else {
        return Ok(out);
    };
    for (i, item) in storage.iter().enumerate() {
        if holder.is_some_and(|h| !mentions(&item.key, h)) {
            continue;
        }
        if let Some(val) = replace_i128(&item.val, current, target)? {
            let mut items = storage.0.to_vec();
            items[i].val = val;
            out.push(ScVal::ContractInstance(ScContractInstance {
                executable: instance.executable.clone(),
                storage: Some(ScMap(items.try_into()?)),
            }));
        }
    }
    Ok(out)
}

/// Whether `val` contains `address` anywhere inside it.
fn mentions(val: &ScVal, address: &ScAddress) -> bool {
    match val {
        ScVal::Address(a) => a == address,
        ScVal::Vec(Some(v)) => v.iter().any(|x| mentions(x, address)),
        ScVal::Map(Some(m)) => m
            .iter()
            .any(|e| mentions(&e.key, address) || mentions(&e.val, address)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_assets() {
        assert_eq!(parse_asset("native").unwrap(), Asset::Native);
        let usdc =
            parse_asset("USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN").unwrap();
        assert_eq!(
            asset_name(&usdc),
            "USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN"
        );
        assert!(matches!(
            parse_asset("LONGERCODE:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN")
                .unwrap(),
            Asset::CreditAlphanum12(_)
        ));
        assert!(parse_asset("USDC").is_err());
        assert!(
            parse_asset("US-DC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN").is_err()
        );
    }

    #[test]
    fn i128_round_trips() {
        for v in [0i128, 1, -1, i128::MAX, i128::MIN, 5_000_000 * 10_000_000] {
            let ScVal::I128(p) = i128_val(v) else {
                panic!()
            };
            assert_eq!(i128_of(&p), v);
        }
    }

    #[test]
    fn replaces_a_balance_in_place() {
        assert_eq!(replace_i128(&i128_val(7), 7, 9).unwrap(), Some(i128_val(9)));
        assert_eq!(replace_i128(&i128_val(7), 8, 9).unwrap(), None);
        let sac = balance_value(7, true, false).unwrap();
        assert_eq!(
            replace_i128(&sac, 7, 9).unwrap(),
            Some(balance_value(9, true, false).unwrap())
        );
        assert_eq!(balance_flags(&sac), Some((true, false)));
    }

    #[test]
    fn replaces_a_supply_in_instance_storage() {
        let instance = |supply: i128| ScContractInstance {
            executable: ContractExecutable::StellarAsset,
            storage: Some(ScMap(
                [("Cap", 7), ("Decimals", 3), ("TotalSupply", supply)]
                    .map(|(k, v)| ScMapEntry {
                        key: symbol(k),
                        val: i128_val(v),
                    })
                    .to_vec()
                    .try_into()
                    .unwrap(),
            )),
        };
        // Both values that hold 7 are offered; the caller tries each.
        let found = replace_in_instance(&instance(7), None, 7, 9).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[1], ScVal::ContractInstance(instance(9)));
        let holder = ScAddress::Account(zero_account());
        assert!(replace_in_instance(&instance(7), Some(&holder), 7, 9)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn finds_addresses_in_keys() {
        let a = ScAddress::from_str("GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN")
            .unwrap();
        assert!(mentions(&balance_key(&a), &a));
        assert!(!mentions(&symbol("Balance"), &a));
    }
}
