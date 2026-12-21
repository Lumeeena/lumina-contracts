// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! TTL behaviour of the contract instance (#454).
//!
//! The admin set, threshold, pause flag, staking configuration and every
//! counter share the instance entry. Once its TTL lapses the contract cannot
//! be invoked until someone restores it, so state-changing entrypoints extend
//! it and `extend_instance_ttl` lets anyone keep an idle deployment alive.

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};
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

fn instance_ttl(env: &Env, client: &LuminaRegistryClient) -> u32 {
    env.as_contract(&client.address, || env.storage().instance().get_ttl())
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

#[test]
fn extend_instance_ttl_raises_an_idle_instance_to_the_maximum() {
    let (env, client) = setup();
    assert!(instance_ttl(&env, &client) < max_ttl(&env) / 2);

    client.extend_instance_ttl();

    assert!(instance_ttl(&env, &client) >= max_ttl(&env) - 1);
}

#[test]
fn a_state_changing_entrypoint_extends_the_instance() {
    let (env, client) = setup();
    let owner = Address::generate(&env);

    register(&env, &client, &owner);

    assert!(instance_ttl(&env, &client) >= max_ttl(&env) - 1);
}

#[test]
fn a_kept_alive_deployment_is_still_callable_after_the_default_lifetime() {
    let (env, client) = setup();
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    client.extend_instance_ttl();
    advance(&env, default_ttl + 1_000);

    assert!(client.get_version() > 0);
    assert!(!client.get_admins().is_empty());
}
