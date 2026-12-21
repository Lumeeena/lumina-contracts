// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! `update_metadata` validates name and description as registration does (#430).
//!
//! `register_contract` refuses an empty, blank or oversized name and an
//! oversized description with `InvalidMetadata`. Without the same check on
//! update, an owner could register with a valid name and then replace it with
//! one registration would have refused. Each rejection must leave the stored
//! entry untouched.

use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, Env, String, Vec};

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, MAX_DESCRIPTION_LEN,
    MAX_NAME_LEN,
};

const NAME: &str = "Test Contract";
const DESCRIPTION: &str = "A test contract";

fn setup() -> (Env, LuminaRegistryClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client)
}

fn categories(env: &Env) -> Vec<Category> {
    Vec::from_slice(env, &[Category::Infrastructure])
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, NAME),
        &String::from_str(env, DESCRIPTION),
        &categories(env),
    );
    (owner, target)
}

fn text(env: &Env, len: u32) -> String {
    String::from_str(env, &"a".repeat(len as usize))
}

/// Assert that `update_metadata` refuses `(name, description)` with
/// `InvalidMetadata`, leaves the entry as registered, and that
/// `register_contract` refuses the same pair, so both paths agree.
fn assert_rejected(env: &Env, client: &LuminaRegistryClient, name: &String, description: &String) {
    let (owner, target) = register(env, client);

    assert_eq!(
        client.try_update_metadata(&owner, &target, name, description),
        Err(Ok(RegistryError::InvalidMetadata)),
    );
    let entry = client.get_contract(&target);
    assert_eq!(entry.name, String::from_str(env, NAME));
    assert_eq!(entry.description, String::from_str(env, DESCRIPTION));

    assert_eq!(
        client.try_register_contract(
            &Address::generate(env),
            &Address::generate(env),
            name,
            description,
            &categories(env),
        ),
        Err(Ok(RegistryError::InvalidMetadata)),
        "registration must refuse the same metadata",
    );
}

#[test]
fn empty_name_is_rejected() {
    let (env, client) = setup();
    assert_rejected(
        &env,
        &client,
        &String::from_str(&env, ""),
        &String::from_str(&env, DESCRIPTION),
    );
}

#[test]
fn blank_name_is_rejected() {
    let (env, client) = setup();
    assert_rejected(
        &env,
        &client,
        &String::from_str(&env, " \t \n "),
        &String::from_str(&env, DESCRIPTION),
    );
}

#[test]
fn oversized_name_is_rejected() {
    let (env, client) = setup();
    assert_rejected(
        &env,
        &client,
        &text(&env, MAX_NAME_LEN + 1),
        &String::from_str(&env, DESCRIPTION),
    );
}

#[test]
fn oversized_description_is_rejected() {
    let (env, client) = setup();
    assert_rejected(
        &env,
        &client,
        &String::from_str(&env, NAME),
        &text(&env, MAX_DESCRIPTION_LEN + 1),
    );
}

#[test]
fn valid_update_is_stored() {
    let (env, client) = setup();
    let (owner, target) = register(&env, &client);

    let name = String::from_str(&env, "Renamed Protocol");
    let description = String::from_str(&env, "A corrected description");
    client.update_metadata(&owner, &target, &name, &description);

    let entry = client.get_contract(&target);
    assert_eq!(entry.name, name);
    assert_eq!(entry.description, description);
}

/// The limits are inclusive, as they are for registration.
#[test]
fn values_at_the_limits_are_accepted() {
    let (env, client) = setup();
    let (owner, target) = register(&env, &client);

    let name = text(&env, MAX_NAME_LEN);
    let description = text(&env, MAX_DESCRIPTION_LEN);
    client.update_metadata(&owner, &target, &name, &description);

    let entry = client.get_contract(&target);
    assert_eq!(entry.name, name);
    assert_eq!(entry.description, description);
}

/// Registration accepts an empty description, so an update may clear it too.
#[test]
fn empty_description_is_accepted_as_at_registration() {
    let (env, client) = setup();
    let (owner, target) = register(&env, &client);

    let empty = String::from_str(&env, "");
    client.update_metadata(&owner, &target, &String::from_str(&env, NAME), &empty);
    assert_eq!(client.get_contract(&target).description, empty);
}
