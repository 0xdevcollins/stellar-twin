//! Rehearsal receipts.
//!
//! A receipt says: starting from this state of a network, these transactions
//! gave these results. It holds only hashes. The state, transactions and
//! results are in a bundle published elsewhere, which anyone can check
//! against the receipt and replay with `twin verify`.
//!
//! The contract has no owner and cannot be upgraded. A receipt never changes
//! once posted.
#![no_std]

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, Address, BytesN, Env,
    String,
};

/// The longest bundle address, in bytes.
pub const MAX_BUNDLE_URL: u32 = 256;
/// The longest Twin version, in bytes.
pub const MAX_VERSION: u32 = 32;

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// Where the bundle can be downloaded.
    pub bundle: String,
    /// The ledger the rehearsal forked the network at.
    pub fork_ledger: u32,
    /// SHA-256 of what the transactions did: entry changes, events and
    /// return values.
    pub results: BytesN<32>,
    /// SHA-256 of every entry the transactions read, and the ledger header.
    pub state: BytesN<32>,
    /// SHA-256 of the transactions, without signatures.
    pub transactions: BytesN<32>,
    /// The version of Twin that made it.
    pub twin_version: String,
}

/// A receipt as stored.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Posted {
    /// The ledger it was posted in.
    pub ledger: u32,
    pub poster: Address,
    pub receipt: Receipt,
}

#[contracttype]
pub enum Key {
    /// How many receipts there are; the last one's id.
    Count,
    Receipt(u32),
}

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Error {
    /// The bundle address or the version is empty or too long.
    BadText = 1,
}

#[contractevent(topics = ["posted"])]
pub struct ReceiptPosted {
    #[topic]
    pub id: u32,
    #[topic]
    pub poster: Address,
    pub receipt: Receipt,
}

#[contract]
pub struct Receipts;

#[contractimpl]
impl Receipts {
    /// Stores `receipt` and returns its id. Ids count up from 1.
    pub fn post(env: Env, poster: Address, receipt: Receipt) -> Result<u32, Error> {
        poster.require_auth();
        let fits = |s: &String, max| (1..=max).contains(&s.len());
        if !fits(&receipt.bundle, MAX_BUNDLE_URL) || !fits(&receipt.twin_version, MAX_VERSION) {
            return Err(Error::BadText);
        }
        let id = Self::count(env.clone()) + 1;
        let key = Key::Receipt(id);
        env.storage().persistent().set(
            &key,
            &Posted {
                ledger: env.ledger().sequence(),
                poster: poster.clone(),
                receipt: receipt.clone(),
            },
        );
        env.storage().instance().set(&Key::Count, &id);
        // As long as the network allows; after that anyone can restore it.
        let longest = env.storage().max_ttl();
        env.storage()
            .persistent()
            .extend_ttl(&key, longest, longest);
        env.storage().instance().extend_ttl(longest, longest);
        ReceiptPosted {
            id,
            poster,
            receipt,
        }
        .publish(&env);
        Ok(id)
    }

    /// The receipt with this id, if there is one.
    pub fn get(env: Env, id: u32) -> Option<Posted> {
        env.storage().persistent().get(&Key::Receipt(id))
    }

    /// How many receipts there are.
    pub fn count(env: Env) -> u32 {
        env.storage().instance().get(&Key::Count).unwrap_or(0)
    }
}

#[cfg(test)]
mod test;
