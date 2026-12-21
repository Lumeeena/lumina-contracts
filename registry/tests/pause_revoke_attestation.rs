// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause behaviour for `revoke_attestation` (#467).
//!
//! Decision: `revoke_attestation` is **allowed while paused**.
//!
//! Revocation removes a claim the attester no longer stands behind. Blocking
//! it during an incident would keep a withdrawn claim visible. The row is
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

#[test]
fn revoke_attestation_works_while_paused() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register(&env, &client, &owner);
    let attester = Address::generate(&env);
    client.attest(&attester, &target, &String::from_str(&env, "audited"));

    set_paused(&env, &client, &admin, true);

    assert_eq!(client.revoke_attestation(&attester, &target), 0);
    assert!(client.get_attestations(&target).is_empty());
}

#[test]
fn revoke_attestation_works_while_unpaused_and_after_unpause() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register(&env, &client, &owner);
    let first = Address::generate(&env);
    let second = Address::generate(&env);
    client.attest(&first, &target, &String::from_str(&env, "audited"));
    client.attest(&second, &target, &String::from_str(&env, "reviewed"));

    assert_eq!(client.revoke_attestation(&first, &target), 1);

    set_paused(&env, &client, &admin, true);
    set_paused(&env, &client, &admin, false);

    assert_eq!(client.revoke_attestation(&second, &target), 0);
    assert_eq!(
        client.try_revoke_attestation(&second, &target),
        Err(Ok(RegistryError::AttestationNotFound)),
    );
}
