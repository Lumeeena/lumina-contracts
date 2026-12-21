// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause behaviour for `attest` (#466).
//!
//! Decision: `attest` is **blocked while paused**.
//!
//! Attestations are third-party claims. Allowing them during an incident would
//! let claims accumulate that governance cannot yet review. The row is
//! recorded in the pause-behaviour table in `registry/tests/pause_deregister.rs`.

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

fn label(env: &Env) -> String {
    String::from_str(env, "audited")
}

#[test]
fn attest_is_blocked_while_paused() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register(&env, &client, &owner);
    let attester = Address::generate(&env);

    set_paused(&env, &client, &admin, true);

    assert_eq!(
        client.try_attest(&attester, &target, &label(&env)),
        Err(Ok(RegistryError::Paused)),
    );
    assert!(client.get_attestations(&target).is_empty());
}

#[test]
fn attest_works_while_unpaused_and_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register(&env, &client, &owner);
    let first = Address::generate(&env);
    let second = Address::generate(&env);

    client.attest(&first, &target, &label(&env));
    assert_eq!(client.get_attestations(&target).len(), 1);

    set_paused(&env, &client, &admin, true);
    assert_eq!(
        client.try_attest(&second, &target, &label(&env)),
        Err(Ok(RegistryError::Paused)),
    );
    assert_eq!(client.get_attestations(&target).len(), 1);

    set_paused(&env, &client, &admin, false);
    client.attest(&second, &target, &label(&env));
    assert_eq!(client.get_attestations(&target).len(), 2);
}
