//! Compiled contracts, kept as stellar-core keeps them.
//!
//! stellar-core compiles every live contract ahead of time, outside any
//! transaction's budget, and hands the host the compiled modules. A
//! transaction that calls a contract then pays only to instantiate it, and
//! simulation charges for exactly that. Twin does the same: it compiles each
//! contract the first time a transaction's footprint names it, and keeps it
//! for later transactions. A contract uploaded in the same transaction is
//! not in the cache, so the host compiles it and charges for it, as on
//! mainnet.

use crate::impersonate::Impersonation;
use anyhow::{anyhow, Result};
use soroban_env_host::budget::{AsBudget, Budget};
use soroban_env_host::vm::{ParsedModule, VersionedContractCodeCostInputs};
use soroban_env_host::xdr::{ContractCodeEntry, ContractCostParams, Hash};
use soroban_env_host::{CompilationContext, Error, ErrorHandler, HostError, ModuleCache, Val};
use std::collections::BTreeSet;

/// A context to compile in, with a budget of its own that never runs out.
#[derive(Clone)]
struct Compiler(Budget);

impl Compiler {
    fn new() -> Result<Self> {
        Ok(Self(Budget::try_from_configs(
            u64::MAX,
            u64::MAX,
            ContractCostParams(Default::default()),
            ContractCostParams(Default::default()),
        )?))
    }
}

impl AsBudget for Compiler {
    fn as_budget(&self) -> &Budget {
        &self.0
    }
}

impl ErrorHandler for Compiler {
    fn map_err<T, E>(&self, res: Result<T, E>) -> Result<T, HostError>
    where
        Error: From<E>,
        E: std::fmt::Debug,
    {
        res.map_err(HostError::from)
    }

    fn error(&self, error: Error, _msg: &str, _args: &[Val]) -> HostError {
        HostError::from(error)
    }
}

impl CompilationContext for Compiler {}

pub struct Modules {
    cache: ModuleCache,
}

impl Modules {
    pub fn new() -> Result<Self> {
        Ok(Self {
            cache: ModuleCache::new(&Compiler::new()?)?,
        })
    }

    /// Compiles `wasm` unless it is compiled already. Like stellar-core,
    /// Twin skips a contract that does not compile: the host then reports
    /// the problem when the contract is called.
    pub fn ensure(&self, hash: &Hash, wasm: &[u8], protocol: u32) {
        if self.cache.contains_module(hash).unwrap_or(false) {
            return;
        }
        if let Ok(compiler) = Compiler::new() {
            let _ = self
                .cache
                .parse_and_cache_module_simple(&compiler, protocol, wasm);
        }
    }

    /// A cache for one call only, of `codes`, in which Twin can act as the
    /// contracts that run a code in `acting` (crate::impersonate). A call is
    /// charged for the code each contract really has.
    pub fn acting(
        imp: &Impersonation,
        codes: &[&ContractCodeEntry],
        acting: &BTreeSet<Hash>,
        protocol: u32,
    ) -> Result<ModuleCache> {
        let modules = Self::new()?;
        for code in codes {
            if !acting.contains(&code.hash) {
                modules.ensure(&code.hash, &code.code, protocol);
                continue;
            }
            let compiler = Compiler::new()?;
            let patched = imp.accepting(&code.code)?;
            ParsedModule::extract_refined_contract_cost_inputs(&compiler, &code.code)
                .and_then(|cost| {
                    modules.cache.parse_and_cache_module(
                        &compiler,
                        protocol,
                        &code.hash,
                        &patched,
                        VersionedContractCodeCostInputs::V1(cost),
                    )
                })
                .map_err(|e| anyhow!("compiling a contract that Twin acts as: {:?}", e.error))?;
        }
        Ok(modules.cache)
    }

    /// The cache to hand the host. It shares the compiled modules.
    pub fn cache(&self) -> ModuleCache {
        self.cache.clone()
    }
}
