// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause interaction with the owner-only writes that are deliberately exempt
//! from the pause flag: `renew` (#469) and `deactivate` (#473).
//!
//! Both share the rationale already established for `withdraw_stake`: the
//! pause exists to stop new registry surface during an incident, not to trap
//! owners who are already inside the registry. Renewal pays no fee and adds no
//! state, so blocking it during a long pause could let an honest registration
//! lapse; deactivation is the safe direction — clearing the discovery flag —
//! so an owner who wants out during an incident must be able to leave
//! immediately, and the counters it touches must still move correctly.
//!
//! The pause-behaviour table recording these decisions lives in
//! `registry/tests/pause_deregister.rs`, alongside the one owner write the
//! pause blocks (`deregister`, #474).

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

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Pausable"),
        &String::from_str(env, "Renew and deactivate under pause"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

// ─── renew stays open while paused (#469) ────────────────────────────────────

/// `renew` must succeed while the pause flag is set. A `Paused` rejection
/// here is the failure this test exists to catch: it would mean a long pause
/// can let honest registrations lapse.
#[test]
fn renew_succeeds_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);

    client.renew(&owner, &target);

    // The renewal landed: the registration is untouched apart from its expiry,
    // which `renew` is the only writer of.
    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.entry.owner, owner);
    assert!(profile.entry.active);
}

/// After the pause is lifted, `renew` behaves exactly as before: it succeeds
/// for the registered owner and still refuses anyone else.
#[test]
fn renew_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);
    client.renew(&owner, &target);
    set_paused(&env, &client, &admin, false);

    client.renew(&owner, &target);
    assert_eq!(
        client.try_renew(&Address::generate(&env), &target),
        Err(Ok(RegistryError::NotOwner)),
    );
}

// ─── deactivate stays open while paused (#473) ──────────────────────────────

/// Deactivating your own registration is the safe direction, so it must keep
/// working under the pause, and the active counter it decrements must move.
#[test]
fn deactivate_succeeds_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);
    let before = client.get_registry_stats();

    set_paused(&env, &client, &admin, true);

    client.deactivate(&owner, &target);

    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.entry.active, false);

    let after = client.get_registry_stats();
    assert_eq!(after.active_count, before.active_count - 1);
}

/// After the pause is lifted, `deactivate` keeps its normal semantics: it
/// still refuses a non-owner outright, and a fresh owner's own deactivation
/// still works end-to-end.
#[test]
fn deactivate_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);
    client.deactivate(&owner, &target);
    set_paused(&env, &client, &admin, false);

    assert_eq!(
        client.try_deactivate(&Address::generate(&env), &target),
        Err(Ok(RegistryError::Unauthorized)),
    );

    let owner2 = Address::generate(&env);
    let target2 = Address::generate(&env);
    client.register_contract(
        &owner2,
        &target2,
        &String::from_str(&env, "Second"),
        &String::from_str(&env, "Post-unpause deactivation"),
        &Vec::from_slice(&env, &[Category::Other]),
    );
    client.deactivate(&owner2, &target2);
    let profile = client.get_contract_profile(&target2);
    assert_eq!(profile.entry.active, false);
}
