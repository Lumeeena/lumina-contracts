// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause interaction with `register_contracts` (#463).
//!
//! `register_contract` returns `Paused` while the registry is paused. The
//! batch form must do the same, otherwise pausing does not stop registrations:
//! a caller just submits a batch of one. Both paths go through the same helper
//! here so they cannot drift apart again.

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistrationEntry, RegistryError,
    TIMELOCK_LEDGERS,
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

#[derive(Clone, Copy)]
enum Path {
    Single,
    Batch,
}

/// Register a fresh contract through one of the two registration paths.
fn try_register(
    env: &Env,
    client: &LuminaRegistryClient,
    owner: &Address,
    path: Path,
) -> (Address, Result<(), RegistryError>) {
    let target = Address::generate(env);
    let name = String::from_str(env, "Pausable");
    let description = String::from_str(env, "Registered for a pause test");
    let categories = Vec::from_slice(env, &[Category::Infrastructure]);
    let result = match path {
        Path::Single => client
            .try_register_contract(owner, &target, &name, &description, &categories)
            .map(|_| ())
            .map_err(|e| e.unwrap()),
        Path::Batch => client
            .try_register_contracts(
                owner,
                &Vec::from_slice(
                    env,
                    &[RegistrationEntry {
                        contract_id: target.clone(),
                        name,
                        description,
                        categories,
                    }],
                ),
            )
            .map(|_| ())
            .map_err(|e| e.unwrap()),
    };
    (target, result)
}

fn check(path: Path) {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);

    set_paused(&env, &client, &admin, true);
    let (target, result) = try_register(&env, &client, &owner, path);
    assert_eq!(result, Err(RegistryError::Paused));
    assert!(!client.is_registered(&target));
    assert_eq!(client.get_contract_count(), 0);

    set_paused(&env, &client, &admin, false);
    let (target, result) = try_register(&env, &client, &owner, path);
    assert_eq!(result, Ok(()));
    assert!(client.is_registered(&target));
    assert_eq!(client.get_contract_count(), 1);
}

#[test]
fn register_contract_is_blocked_while_paused() {
    check(Path::Single);
}

#[test]
fn register_contracts_is_blocked_while_paused() {
    check(Path::Batch);
}
