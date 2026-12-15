//! A counter each caller increments for themselves. It stores a total in
//! instance storage and each caller's own count in persistent storage, asks
//! the caller to authorize, and emits an event, so one call exercises most
//! of what Twin applies.
#![no_std]

use soroban_sdk::{contract, contractevent, contractimpl, contracttype, Address, Env};

#[contracttype]
enum Key {
    Total,
    Count(Address),
}

#[contractevent]
pub struct Incremented {
    #[topic]
    pub caller: Address,
    pub count: u32,
}

#[contract]
pub struct Counter;

#[contractimpl]
impl Counter {
    /// Adds `by` to the caller's count and the total; returns the caller's
    /// new count.
    pub fn increment(env: Env, caller: Address, by: u32) -> u32 {
        caller.require_auth();
        let key = Key::Count(caller.clone());
        let count = env.storage().persistent().get(&key).unwrap_or(0u32) + by;
        env.storage().persistent().set(&key, &count);
        let total = env.storage().instance().get(&Key::Total).unwrap_or(0u32) + by;
        env.storage().instance().set(&Key::Total, &total);
        Incremented { caller, count }.publish(&env);
        count
    }

    pub fn count(env: Env, caller: Address) -> u32 {
        env.storage().persistent().get(&Key::Count(caller)).unwrap_or(0)
    }

    pub fn total(env: Env) -> u32 {
        env.storage().instance().get(&Key::Total).unwrap_or(0)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::Address as _;

    #[test]
    fn counts_per_caller() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(Counter, ());
        let client = CounterClient::new(&env, &id);
        let (a, b) = (Address::generate(&env), Address::generate(&env));
        assert_eq!(client.increment(&a, &2), 2);
        assert_eq!(client.increment(&b, &5), 5);
        assert_eq!(client.increment(&a, &1), 3);
        assert_eq!(client.total(), 8);
    }
}
