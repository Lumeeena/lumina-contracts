// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Negative authorization coverage for `propose_set_paused` (#489) and
//! `update_metadata_uri` (#491).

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
        info.max_entry_ttl = TIMELOCK_LEDGERS * 8;
    });
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client, admin)
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Authorization test"),
        &String::from_str(env, "Authorization regression"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

#[test]
fn propose_set_paused_rejects_non_admin_and_preserves_state() {
    let (env, client, _admin) = setup();
    let stranger = Address::generate(&env);

    assert_eq!(
        client.try_propose_set_paused(&stranger, &true),
        Err(Ok(RegistryError::NotAdmin))
    );
    assert_eq!(
        client.try_get_proposal(&0),
        Err(Ok(RegistryError::ProposalNotFound))
    );
}

#[test]
fn propose_set_paused_rejects_an_unsigned_admin_and_preserves_state() {
    let (env, client, admin) = setup();
    env.mock_auths(&[]);

    assert!(client.try_propose_set_paused(&admin, &true).is_err());
    assert_eq!(
        client.try_get_proposal(&0),
        Err(Ok(RegistryError::ProposalNotFound))
    );
}

#[test]
fn update_metadata_uri_rejects_non_owner_and_preserves_uri() {
    let (env, client, _admin) = setup();
    let (owner, target) = register(&env, &client);
    let original = String::from_str(&env, "https://example.com/original.json");
    client.update_metadata_uri(&owner, &target, &Some(original.clone()));

    let stranger = Address::generate(&env);
    let replacement = String::from_str(&env, "https://example.com/attacker.json");
    assert_eq!(
        client.try_update_metadata_uri(&stranger, &target, &Some(replacement)),
        Err(Ok(RegistryError::NotOwner))
    );
    assert_eq!(
        client.get_contract_profile(&target).metadata_uri,
        Some(original)
    );
}

#[test]
fn update_metadata_uri_rejects_an_unsigned_owner_and_preserves_uri() {
    let (env, client, _admin) = setup();
    let (owner, target) = register(&env, &client);
    let original = String::from_str(&env, "https://example.com/original.json");
    client.update_metadata_uri(&owner, &target, &Some(original.clone()));

    env.mock_auths(&[]);
    let replacement = String::from_str(&env, "https://example.com/unsigned.json");
    assert!(client
        .try_update_metadata_uri(&owner, &target, &Some(replacement))
        .is_err());
    assert_eq!(
        client.get_contract_profile(&target).metadata_uri,
        Some(original)
    );
}
