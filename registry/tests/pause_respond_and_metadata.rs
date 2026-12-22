// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause interaction with the owner reply and metadata entrypoints (#468, #470).
//!
//! The global pause flag halts new writes. Two owner-facing entrypoints sit
//! on opposite sides of that line, and this file pins both decisions:
//!
//! - `respond_to_slash` is **exempt**: a slashed owner's on-chain right of
//!   reply must stay open while governance has halted writes, otherwise
//!   governance could slash during a pause and the owner could never answer.
//! - `update_metadata` is **blocked**: name and description changes alter
//!   what consumers display, so they are treated like any other content
//!   write and refused with `Paused` until governance lifts the flag.
//!
//! Unpausing restores normal behaviour on both paths.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{token, Address, Env, String, Vec};

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        // Nothing extends the instance TTL, and a test here runs up to four
        // timelocked proposals, so the instance must outlive all of them.
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 16;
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

fn open_staking(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let pid = client.propose_configure_staking(admin, &token_id, &treasury);
    pass_proposal(env, client, admin, pid);
    token_id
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

/// Register a contract, stake on it, and land one executed slash against it,
/// returning the slashed owner and target.
fn slashed_registration(
    env: &Env,
    client: &LuminaRegistryClient,
    admin: &Address,
    token_id: &Address,
) -> (Address, Address) {
    let (owner, target) = register(env, client);
    token::StellarAssetClient::new(env, token_id).mint(&owner, &1_000);
    client.stake(&owner, &target, &1_000);

    let reason = String::from_str(env, "policy violation");
    let pid = client.propose_slash(admin, &target, &100, &reason);
    pass_proposal(env, client, admin, pid);
    (owner, target)
}

// ─── #468: respond_to_slash is exempt from the pause ────────────────────────

/// While paused, a slashed owner can still reply: governance must not be able
/// to slash during a pause and leave the owner without an on-chain answer.
#[test]
fn respond_to_slash_still_works_while_paused() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);
    let (owner, target) = slashed_registration(&env, &client, &admin, &token_id);

    set_paused(&env, &client, &admin, true);

    let response = String::from_str(&env, "This slash was mistaken");
    client.respond_to_slash(&owner, &target, &0, &response);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 1);
    assert_eq!(slashes.get(0).unwrap().response, Some(response));
}

/// While unpaused, respond_to_slash behaves as before — the reply lands on
/// the slash record.
#[test]
fn respond_to_slash_works_while_unpaused() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);
    let (owner, target) = slashed_registration(&env, &client, &admin, &token_id);

    let response = String::from_str(&env, "We fixed the reported issue");
    client.respond_to_slash(&owner, &target, &0, &response);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.get(0).unwrap().response, Some(response));
}

/// Unpausing keeps the reply path working exactly as before the pause.
#[test]
fn respond_to_slash_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);
    let (owner, target) = slashed_registration(&env, &client, &admin, &token_id);

    set_paused(&env, &client, &admin, true);
    set_paused(&env, &client, &admin, false);

    let response = String::from_str(&env, "Reply after the pause lifted");
    client.respond_to_slash(&owner, &target, &0, &response);
    assert_eq!(
        client.get_slashes(&target).get(0).unwrap().response,
        Some(response),
    );
}

// ─── #470: update_metadata is blocked while paused ──────────────────────────

/// Metadata writes alter what consumers display, so they are refused with
/// `Paused` while the flag is set.
#[test]
fn update_metadata_is_refused_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);

    let name = String::from_str(&env, "Paused Rename");
    let desc = String::from_str(&env, "Must not land while paused");
    assert_eq!(
        client.try_update_metadata(&owner, &target, &name, &desc),
        Err(Ok(RegistryError::Paused)),
    );
    // The stored entry is unchanged.
    let entry = client.get_contract(&target);
    assert_eq!(entry.name, String::from_str(&env, "Test Contract"));
}

/// While unpaused, the owner can still update name and description.
#[test]
fn update_metadata_works_while_unpaused() {
    let (env, client, _admin) = setup();
    let (owner, target) = register(&env, &client);

    let name = String::from_str(&env, "Fresh Name");
    let desc = String::from_str(&env, "Fresh description");
    client.update_metadata(&owner, &target, &name, &desc);

    let entry = client.get_contract(&target);
    assert_eq!(entry.name, name);
    assert_eq!(entry.description, desc);
}

/// After an unpause proposal executes, metadata writes go through again.
#[test]
fn update_metadata_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register(&env, &client);

    set_paused(&env, &client, &admin, true);
    set_paused(&env, &client, &admin, false);

    let name = String::from_str(&env, "Post Pause Name");
    let desc = String::from_str(&env, "Post pause description");
    client.update_metadata(&owner, &target, &name, &desc);
    assert_eq!(client.get_contract(&target).name, name);
}
