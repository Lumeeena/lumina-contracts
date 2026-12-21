// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause behaviour for `update_metadata_uri`.
//!
//! Decision: `update_metadata_uri` is **blocked while paused**.
//!
//! The URI points at off-chain content the registry cannot vet. Allowing it
//! during an incident would let an attacker silently swap the metadata pointer
//! on a registration that is under investigation, potentially redirecting
//! indexers to malicious content before governance can act.
//!
//! | Entrypoint            | Paused behaviour |
//! |-----------------------|-----------------|
//! | `update_metadata_uri` | Blocked — returns `RegistryError::Paused` |
//!
//! Issue #471: Decide and test pause behaviour for update_metadata_uri.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{Address, Env, String, Vec};

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS,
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
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client, admin)
}

fn advance_ledger(env: &Env, n: u32) {
    let seq = env.ledger().sequence();
    env.ledger().set_sequence_number(seq + n);
}

fn pass_proposal(env: &Env, client: &LuminaRegistryClient, admin: &Address, pid: u32) {
    client.approve_proposal(admin, &pid);
    advance_ledger(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

fn set_paused(env: &Env, client: &LuminaRegistryClient, admin: &Address, paused: bool) {
    let pid = client.propose_set_paused(admin, &paused);
    pass_proposal(env, client, admin, pid);
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    let mut cats = Vec::new(env);
    cats.push_back(Category::Infrastructure);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &cats,
    );
    (owner, target)
}

// ─── Blocked while paused ────────────────────────────────────────────────────

/// `update_metadata_uri` must return `Paused` when the global pause flag is set.
///
/// Removing the pause guard from `update_metadata_uri` must fail this test.
#[test]
fn update_metadata_uri_is_blocked_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);

    let uri = String::from_str(&env, "https://example.com/meta.json");
    assert_eq!(
        client.try_update_metadata_uri(&owner, &target, &Some(uri)),
        Err(Ok(RegistryError::Paused)),
    );
}

// ─── Works while unpaused ────────────────────────────────────────────────────

/// `update_metadata_uri` succeeds normally when the registry is not paused.
#[test]
fn update_metadata_uri_works_while_unpaused() {
    let (env, client, _admin) = setup();
    let (owner, target) = register(&env, &client);

    let uri = String::from_str(&env, "https://example.com/meta.json");
    client.update_metadata_uri(&owner, &target, &Some(uri.clone()));

    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.metadata_uri, Some(uri));
}

// ─── Unpausing restores access ───────────────────────────────────────────────

/// After unpausing, `update_metadata_uri` works again.
#[test]
fn update_metadata_uri_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);
    let uri = String::from_str(&env, "https://example.com/meta.json");
    assert_eq!(
        client.try_update_metadata_uri(&owner, &target, &Some(uri.clone())),
        Err(Ok(RegistryError::Paused)),
    );

    set_paused(&env, &client, &admin, false);

    client.update_metadata_uri(&owner, &target, &Some(uri.clone()));
    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.metadata_uri, Some(uri));
}
