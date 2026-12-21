// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause behaviour for `set_superseded_by` (#465).
//!
//! Decision: `set_superseded_by` is **blocked while paused**.
//!
//! A succession pointer redirects consumers to another contract. Letting it
//! change during an incident could be abused, and an owner who needs to stop
//! users reaching a compromised contract can still `deactivate` it, which the
//! pause deliberately leaves open. The row is recorded in the pause-behaviour
//! table in `registry/tests/pause_deregister.rs`.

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

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

fn execute(env: &Env, client: &LuminaRegistryClient, admin: &Address, proposal: u32) {
    client.approve_proposal(admin, &proposal);
    advance(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &proposal);
}

fn set_paused(env: &Env, client: &LuminaRegistryClient, admin: &Address, paused: bool) {
    let pid = client.propose_set_paused(admin, &paused);
    execute(env, client, admin, pid);
}

fn register(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> Address {
    let target = Address::generate(env);
    client.register_contract(
        owner,
        &target,
        &String::from_str(env, "Pausable"),
        &String::from_str(env, "Registered for a pause test"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    target
}

#[test]
fn set_superseded_by_is_blocked_while_paused() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let old = register(&env, &client, &owner);
    let new = register(&env, &client, &owner);

    set_paused(&env, &client, &admin, true);

    assert_eq!(
        client.try_set_superseded_by(&owner, &old, &new),
        Err(Ok(RegistryError::Paused)),
    );
    assert_eq!(client.get_contract_profile(&old).superseded_by, None);
}

#[test]
fn set_superseded_by_works_while_unpaused_and_after_unpause() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let old = register(&env, &client, &owner);
    let new = register(&env, &client, &owner);

    client.set_superseded_by(&owner, &old, &new);
    assert_eq!(client.get_contract_profile(&old).superseded_by, Some(new));

    set_paused(&env, &client, &admin, true);
    let newer = Address::generate(&env);
    assert_eq!(
        client.try_set_superseded_by(&owner, &old, &newer),
        Err(Ok(RegistryError::Paused)),
    );

    set_paused(&env, &client, &admin, false);
    let newest = register(&env, &client, &owner);
    client.set_superseded_by(&owner, &old, &newest);
    assert_eq!(
        client.get_contract_profile(&old).superseded_by,
        Some(newest)
    );
}
