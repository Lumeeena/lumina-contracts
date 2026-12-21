// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! TTL behaviour of the global registration index (#455).
//!
//! `get_active_contracts` walks `AllContractsPage(n)` using
//! `AllContractsLength`. If either is archived, every listing that crosses it
//! fails, and that is the path the indexer depends on. Both are extended on
//! every write and every read.

use lumina_registry::{Category, DataKey, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, Env, String, Vec,
};

fn setup() -> (Env, LuminaRegistryClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = TIMELOCK_LEDGERS * 16;
    });
    let admin = Address::generate(&env);
    let registry_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry_id);
    (env, client)
}

fn max_ttl(env: &Env) -> u32 {
    env.ledger().get().max_entry_ttl
}

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

/// Keep the contract instance loadable while the ledger moves far past the
/// default entry TTL, so a test isolates the TTL of a single persistent key.
fn keep_instance_alive(env: &Env, client: &LuminaRegistryClient) {
    let max = max_ttl(env);
    env.as_contract(&client.address, || {
        env.storage().instance().extend_ttl(max, max);
    });
}

fn ttl_of(env: &Env, client: &LuminaRegistryClient, key: &DataKey) -> u32 {
    env.as_contract(&client.address, || env.storage().persistent().get_ttl(key))
}

fn register(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> Address {
    let target = Address::generate(env);
    client.register_contract(
        owner,
        &target,
        &String::from_str(env, "Target"),
        &String::from_str(env, "Registered for a TTL test"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    target
}

fn registered(env: &Env, client: &LuminaRegistryClient) {
    let owner = Address::generate(env);
    register(env, client, &owner);
}

#[test]
fn index_ttl_is_extended_on_write() {
    let (env, client) = setup();
    registered(&env, &client);

    assert!(ttl_of(&env, &client, &DataKey::AllContractsLength) >= max_ttl(&env) - 1);
    assert!(ttl_of(&env, &client, &DataKey::AllContractsPage(0)) >= max_ttl(&env) - 1);
}

#[test]
fn listing_still_works_after_the_default_ttl() {
    let (env, client) = setup();
    registered(&env, &client);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    keep_instance_alive(&env, &client);
    advance(&env, default_ttl + 1_000);

    assert_eq!(client.get_active_contracts(&0, &10).len(), 1);
}

#[test]
fn index_ttl_is_extended_on_read() {
    let (env, client) = setup();
    registered(&env, &client);

    keep_instance_alive(&env, &client);
    advance(&env, max_ttl(&env) / 2 + 1_000);
    assert!(ttl_of(&env, &client, &DataKey::AllContractsLength) < max_ttl(&env) / 2);
    assert!(ttl_of(&env, &client, &DataKey::AllContractsPage(0)) < max_ttl(&env) / 2);

    assert_eq!(client.get_active_contracts(&0, &10).len(), 1);

    assert!(ttl_of(&env, &client, &DataKey::AllContractsLength) >= max_ttl(&env) - 1);
    assert!(ttl_of(&env, &client, &DataKey::AllContractsPage(0)) >= max_ttl(&env) - 1);
}
