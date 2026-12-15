//! The network's Soroban settings, read from its config-setting ledger
//! entries the same way the network reads them.
//!
//! Fees and resource limits all come from here, so a Twin forked from
//! mainnet charges mainnet's fees and enforces mainnet's limits.

use crate::state::View;
use anyhow::{bail, Context, Result};
use soroban_env_host::fees::{FeeConfiguration, RentFeeConfiguration};
use soroban_env_host::xdr::{
    ConfigSettingContractBandwidthV0, ConfigSettingContractComputeV0,
    ConfigSettingContractEventsV0, ConfigSettingContractLedgerCostExtV0,
    ConfigSettingContractLedgerCostV0, ConfigSettingEntry, ConfigSettingId, Hash, LedgerEntryData,
    LedgerKey, LedgerKeyConfigSetting, StateArchivalSettings,
};
use soroban_env_host::LedgerInfo;
use soroban_simulation::NetworkConfig;

/// Every setting Twin's execution paths read.
#[derive(Debug)]
pub struct Settings {
    /// Fee and rent configuration, cost parameters and TTL bounds, computed
    /// by the same crate Stellar RPC uses.
    pub config: NetworkConfig,
    pub compute: ConfigSettingContractComputeV0,
    pub ledger_cost: ConfigSettingContractLedgerCostV0,
    pub ledger_cost_ext: ConfigSettingContractLedgerCostExtV0,
    pub events: ConfigSettingContractEventsV0,
    pub bandwidth: ConfigSettingContractBandwidthV0,
    pub archival: StateArchivalSettings,
    pub max_contract_size: u32,
    pub max_contract_data_key_size: u32,
    pub max_contract_data_entry_size: u32,
    /// Ledger keys no transaction may touch, encoded as XDR.
    pub frozen_keys: Vec<Vec<u8>>,
    /// Transactions allowed to touch frozen keys anyway.
    pub freeze_bypass_txs: Vec<Hash>,
    /// The average of the live Soroban state sizes the network sampled, in
    /// bytes. Rent fees depend on it, and ledger close meta reports it.
    pub live_state_size: u64,
}

macro_rules! setting {
    ($entries:ident, $variant:ident) => {
        match take($entries, ConfigSettingId::$variant)? {
            ConfigSettingEntry::$variant(s) => s,
            _ => bail!(
                "the {} setting has an unexpected type",
                stringify!($variant)
            ),
        }
    };
}

fn take(
    entries: &[(ConfigSettingId, ConfigSettingEntry)],
    id: ConfigSettingId,
) -> Result<ConfigSettingEntry> {
    entries
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, e)| e.clone())
        .with_context(|| format!("the network has no {id:?} setting"))
}

pub fn setting_key(id: ConfigSettingId) -> LedgerKey {
    LedgerKey::ConfigSetting(LedgerKeyConfigSetting {
        config_setting_id: id,
    })
}

/// The keys of every network setting.
pub fn setting_keys() -> Vec<LedgerKey> {
    ConfigSettingId::VARIANTS.map(setting_key).to_vec()
}

impl Settings {
    /// Reads every setting through `view`, in one batch.
    pub fn load(view: &View) -> Result<Self> {
        let ids = ConfigSettingId::VARIANTS;
        let found = view.get_many(&setting_keys())?;
        let mut entries = Vec::new();
        for (id, slot) in ids.iter().zip(found) {
            if let Some(stored) = slot {
                match &stored.entry.data {
                    LedgerEntryData::ConfigSetting(s) => entries.push((*id, s.clone())),
                    _ => bail!("the {id:?} setting entry is not a config setting"),
                }
            }
        }
        let entries = &entries;
        let config = NetworkConfig::load_from_snapshot(view)
            .context("reading the network's fee and resource settings")?;
        let frozen_keys = match take(entries, ConfigSettingId::FrozenLedgerKeys) {
            Ok(ConfigSettingEntry::FrozenLedgerKeys(f)) => {
                f.keys.iter().map(|k| k.0.to_vec()).collect()
            }
            _ => Vec::new(),
        };
        let freeze_bypass_txs = match take(entries, ConfigSettingId::FreezeBypassTxs) {
            Ok(ConfigSettingEntry::FreezeBypassTxs(f)) => f.tx_hashes.to_vec(),
            _ => Vec::new(),
        };
        let live_state_size = match take(entries, ConfigSettingId::LiveSorobanStateSizeWindow) {
            Ok(ConfigSettingEntry::LiveSorobanStateSizeWindow(w)) if !w.is_empty() => {
                w.iter().fold(0u64, |sum, size| sum.saturating_add(*size)) / w.len() as u64
            }
            _ => 0,
        };
        Ok(Self {
            config,
            live_state_size,
            compute: setting!(entries, ContractComputeV0),
            ledger_cost: setting!(entries, ContractLedgerCostV0),
            ledger_cost_ext: setting!(entries, ContractLedgerCostExtV0),
            events: setting!(entries, ContractEventsV0),
            bandwidth: setting!(entries, ContractBandwidthV0),
            archival: setting!(entries, StateArchival),
            max_contract_size: setting!(entries, ContractMaxSizeBytes),
            max_contract_data_key_size: setting!(entries, ContractDataKeySizeBytes),
            max_contract_data_entry_size: setting!(entries, ContractDataEntrySizeBytes),
            frozen_keys,
            freeze_bypass_txs,
        })
    }

    pub fn fee_configuration(&self) -> &FeeConfiguration {
        &self.config.fee_configuration
    }

    pub fn rent_fee_configuration(&self) -> &RentFeeConfiguration {
        &self.config.rent_fee_configuration
    }

    /// Fills the TTL bounds of `info` from the settings.
    pub fn fill_ledger_info(&self, info: &mut LedgerInfo) {
        self.config.fill_config_fields_in_ledger_info(info);
    }
}
