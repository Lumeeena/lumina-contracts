// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause behaviour for `set_tags` (#464).
//!
//! Decision: `set_tags` is **blocked while paused**.
//!
//! Tags are metadata that consumers filter on, so a paused registry should not
//! let new content in. The row is recorded in the pause-behaviour table in
//! `registry/tests/pause_deregister.rs`.

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, Env, String, Vec,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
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
    (env, client, admin)
}

fn set_paused(env: &Env, client: &LuminaRegistryClient, admin: &Address, paused: bool) {
    let pid = client.propose_set_paused(admin, &paused);
    client.approve_proposal(admin, &pid);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Taggable"),
        &String::from_str(env, "Registered for a pause test"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

fn tags(env: &Env, names: &[&str]) -> Vec<String> {
    let mut out = Vec::new(env);
    for name in names {
        out.push_back(String::from_str(env, name));
    }
    out
}

#[test]
fn set_tags_is_blocked_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);

    assert_eq!(
        client.try_set_tags(&owner, &target, &tags(&env, &["defi"])),
        Err(Ok(RegistryError::Paused)),
    );
    assert!(client.get_tags(&target).is_empty());
}

#[test]
fn set_tags_works_while_unpaused_and_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    client.set_tags(&owner, &target, &tags(&env, &["defi"]));
    assert_eq!(client.get_tags(&target).len(), 1);

    set_paused(&env, &client, &admin, true);
    assert_eq!(
        client.try_set_tags(&owner, &target, &tags(&env, &["defi", "dex"])),
        Err(Ok(RegistryError::Paused)),
    );
    assert_eq!(client.get_tags(&target).len(), 1);

    set_paused(&env, &client, &admin, false);
    client.set_tags(&owner, &target, &tags(&env, &["defi", "dex"]));
    assert_eq!(client.get_tags(&target).len(), 2);
}
