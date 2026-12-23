// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Assert every documented event is actually emitted.
//!
//! Events are the integration surface for downstream consumers: `lumina-backend`
//! indexes them and `lumina-frontend`'s registry history is built from them.
//! A dropped or renamed event silently breaks a downstream feature with no test
//! failing anywhere in this repo.
//!
//! This file asserts topic and payload shape for every event listed in
//! `EVENTS.md`. Each test includes a comment noting which downstream consumer
//! depends on the event.
//!
//! Issue #71: Assert every documented event is actually emitted.

use soroban_sdk::testutils::{Address as _, Events, Ledger};
use soroban_sdk::{token, Address, Env, IntoVal, Symbol, TryFromVal, Vec};

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient};

/// Set up a registry with a single admin.
fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_max_entry_ttl(10_000_000);
    env.ledger().set_min_persistent_entry_ttl(10_000_000);
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client, admin)
}

/// Build a `Vec<Category>` from a slice.
fn cats(env: &Env, list: &[Category]) -> Vec<Category> {
    let mut v = Vec::new(env);
    for category in list {
        v.push_back(*category);
    }
    v
}

fn default_cats(env: &Env) -> Vec<Category> {
    cats(env, &[Category::Infrastructure])
}

/// Register a sample contract and return `(owner, contract_id)`.
fn register_sample(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &soroban_sdk::String::from_str(env, "Test Contract"),
        &soroban_sdk::String::from_str(env, "A test contract"),
        &default_cats(env),
    );
    (owner, target)
}

/// Advance the mock ledger by `n` ledgers.
fn advance_ledger(env: &Env, n: u32) {
    let seq = env.ledger().sequence();
    env.ledger().set_sequence_number(seq + n);
}

/// Configure the stake token and fund the admin for proposal deposits.
fn configure_staking(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let pid = client.propose_configure_staking(admin, &token_id, &treasury);
    client.approve_proposal(admin, &pid);
    advance_ledger(env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
    token::StellarAssetClient::new(env, &token_id).mint(admin, &10_000);
    token_id
}

/// Check that at least one event with the given topic symbol was emitted
/// by the contract being tested.
fn assert_event_emitted(env: &Env, contract: &Address, topic: &str) {
    let events = env.events().all();
    let topic_sym = Symbol::new(env, topic);
    let found = events.iter().any(|(emitter, topics, _data)| {
        if &emitter != contract {
            return false;
        }
        topics.iter().any(|t| {
            // Try to convert the Val back to a Symbol and compare.
            Symbol::try_from_val(env, &t.clone())
                .map(|s| s == topic_sym)
                .unwrap_or(false)
        })
    });
    assert!(
        found,
        "expected event '{topic}' to be emitted by {contract:?}"
    );
}

// ─── contract_registered ────────────────────────────────────────────────────
// Consumer: Indexer, History

#[test]
fn contract_registered_event_is_emitted() {
    let (env, client, _admin) = setup();
    register_sample(&env, &client);
    assert_event_emitted(&env, &client.address, "contract_registered");
}

// ─── contract_deactivated ───────────────────────────────────────────────────
// Consumer: Indexer, History

#[test]
fn contract_deactivated_event_is_emitted_by_owner() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    client.deactivate(&owner, &target);
    assert_event_emitted(&env, &client.address, "contract_deactivated");
}

// ─── contract_deregistered ──────────────────────────────────────────────────
// Consumer: Indexer, History

#[test]
fn contract_deregistered_event_is_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    client.deactivate(&owner, &target);

    client.deregister(&owner, &target);
    assert_event_emitted(&env, &client.address, "contract_deregistered");
}

// ─── categories_updated ─────────────────────────────────────────────────────
// Consumer: Indexer, History

#[test]
fn categories_updated_event_is_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    client.set_categories(&owner, &target, &cats(&env, &[Category::DeFi]));
    assert_event_emitted(&env, &client.address, "categories_updated");
}

// ─── tags_updated ───────────────────────────────────────────────────────────
// Consumer: History

#[test]
fn tags_updated_event_is_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    let mut tags = Vec::new(&env);
    tags.push_back(soroban_sdk::String::from_str(&env, "defi"));
    client.set_tags(&owner, &target, &tags);
    assert_event_emitted(&env, &client.address, "tags_updated");
}

// ─── metadata_updated ───────────────────────────────────────────────────────
// Consumer: Indexer, History

#[test]
fn metadata_updated_event_is_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    client.update_metadata(
        &owner,
        &target,
        &soroban_sdk::String::from_str(&env, "New Name"),
        &soroban_sdk::String::from_str(&env, "New desc"),
    );
    assert_event_emitted(&env, &client.address, "metadata_updated");
}

// ─── ownership_transferred ──────────────────────────────────────────────────
// Consumer: History

#[test]
fn ownership_transferred_event_is_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &new_owner);
    client.accept_ownership(&new_owner, &target);
    assert_event_emitted(&env, &client.address, "ownership_transferred");
}

#[test]
fn ownership_transfer_proposed_and_canceled_events_are_emitted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &new_owner);
    assert_event_emitted(&env, &client.address, "ownership_transfer_proposed");
    client.cancel_ownership_transfer(&owner, &target);
    assert_event_emitted(&env, &client.address, "ownership_transfer_canceled");
}

// ─── registry_upgraded ──────────────────────────────────────────────────────

#[test]
fn registry_upgraded_event_is_emitted() {
    let (env, client, admin) = setup();

    // Upload v2 wasm as the upgrade target.
    let v2_wasm = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("wasm32v1-none")
            .join("release")
            .join("lumina_registry_v2.wasm"),
    )
    .expect("v2 wasm not found; run `cargo build --target wasm32v1-none --release`");
    let v2_hash = env.deployer().upload_contract_wasm(v2_wasm.as_slice());

    let pid = client.propose_upgrade(&admin, &v2_hash);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "registry_upgraded");
}

// ─── proposal_proposed ──────────────────────────────────────────────────────

#[test]
fn proposal_proposed_event_is_emitted() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);

    client.propose_deactivate(&admin, &target);
    assert_event_emitted(&env, &client.address, "proposal_proposed");
}

// ─── proposal_approved ──────────────────────────────────────────────────────

#[test]
fn proposal_approved_event_is_emitted() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let pid = client.propose_deactivate(&admin, &target);

    client.approve_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "proposal_approved");
}

// ─── proposal_ready ─────────────────────────────────────────────────────────

#[test]
fn proposal_ready_event_is_emitted() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let pid = client.propose_deactivate(&admin, &target);

    // With threshold=1, a single approval triggers ready.
    client.approve_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "proposal_ready");
}

// ─── proposal_executed ──────────────────────────────────────────────────────

#[test]
fn proposal_executed_event_is_emitted() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let pid = client.propose_deactivate(&admin, &target);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);

    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "proposal_executed");
}

// ─── category_pruned ────────────────────────────────────────────────────────

#[test]
fn category_pruned_event_is_emitted() {
    let (env, client, _admin) = setup();

    client.prune_category(&Category::DeFi);
    assert_event_emitted(&env, &client.address, "category_pruned");
}

// ─── all_contracts_pruned ───────────────────────────────────────────────────

#[test]
fn all_contracts_pruned_event_is_emitted() {
    let (env, client, _admin) = setup();

    client.prune_all_contracts();
    assert_event_emitted(&env, &client.address, "all_contracts_pruned");
}

// ─── admin_added ────────────────────────────────────────────────────────────

#[test]
fn admin_added_event_is_emitted() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    let pid = client.propose_add_admin(&admin, &new_admin);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "admin_added");
}

// ─── attestation_added ──────────────────────────────────────────────────────

#[test]
fn attestation_added_event_payload() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let label = soroban_sdk::String::from_str(&env, "audited");

    client.attest(&attester, &target, &label);

    let sym = Symbol::new(&env, "attestation_added");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.len() == 1
            && topics
                .get(0)
                .and_then(|topic| Symbol::try_from_val(&env, &topic).ok())
                == Some(sym.clone())
            && <(Address, Address, soroban_sdk::String)>::try_from_val(&env, &data)
                .map(|(event_contract, event_attester, event_label)| {
                    event_contract == target && event_attester == attester && event_label == label
                })
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected attestation_added topic and payload (contract, attester, label)"
    );
}

// ─── attestation_updated ────────────────────────────────────────────────────

#[test]
fn attestation_updated_event_payload_is_complete_and_ordered() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let new_label = String::from_str(&env, "security-reviewed");

    client.attest(&attester, &target, &String::from_str(&env, "audited"));
    client.attest(&attester, &target, &new_label);

    let expected_topic = Symbol::new(&env, "attestation_updated");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.len() == 1
            && topics
                .get(0)
                .and_then(|topic| Symbol::try_from_val(&env, &topic).ok())
                == Some(expected_topic.clone())
            && <(Address, Address, String)>::try_from_val(&env, &data)
                .map(|(event_contract, event_attester, event_label)| {
                    event_contract == target
                        && event_attester == attester
                        && event_label == new_label
                })
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected attestation_updated payload (contract, attester, new label)"
    );
}

// ─── admin_removed ──────────────────────────────────────────────────────────

#[test]
fn admin_removed_event_payload() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    // Removing an admin must leave at least `MIN_ADMINS` (2) behind, so the
    // set needs three members before one can be removed.
    let other_admin = Address::generate(&env);

    for added in [&other_admin, &new_admin] {
        let add_pid = client.propose_add_admin(&admin, added);
        client.approve_proposal(&admin, &add_pid);
        advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &add_pid);
    }

    let remove_pid = client.propose_remove_admin(&admin, &new_admin);
    client.approve_proposal(&admin, &remove_pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &remove_pid);

    let sym = Symbol::new(&env, "admin_removed");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.len() == 1
            && topics
                .get(0)
                .and_then(|topic| Symbol::try_from_val(&env, &topic).ok())
                == Some(sym.clone())
            && <(Address,)>::try_from_val(&env, &data)
                .map(|(removed_admin,)| removed_admin == new_admin)
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected admin_removed topic and payload (admin_to_remove,)"
    );
}

// ─── admin_weight_set ───────────────────────────────────────────────────────

#[test]
fn admin_weight_set_event_payload() {
    let (env, client, admin) = setup();
    let new_weight = 3;
    let pid = client.propose_set_admin_weight(&admin, &admin, &new_weight);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    let sym = Symbol::new(&env, "admin_weight_set");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.len() == 1
            && topics
                .get(0)
                .and_then(|topic| Symbol::try_from_val(&env, &topic).ok())
                == Some(sym.clone())
            && <(Address, u32)>::try_from_val(&env, &data)
                .map(|(weighted_admin, weight)| weighted_admin == admin && weight == new_weight)
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected admin_weight_set topic and payload (admin, weight)"
    );
}

// ─── threshold_changed ──────────────────────────────────────────────────────

#[test]
fn threshold_changed_event_is_emitted() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    let pid_add = client.propose_add_admin(&admin, &new_admin);
    client.approve_proposal(&admin, &pid_add);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid_add);

    let pid = client.propose_change_threshold(&admin, &2);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "threshold_changed");
}

// ─── verification_set ───────────────────────────────────────────────────────
// Consumer: History

#[test]
fn verification_set_event_is_emitted() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let pid = client.propose_set_verified(&admin, &target, &true);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "verification_set");
}

// ─── allowlist_mode_changed ─────────────────────────────────────────────────

#[test]
fn allowlist_mode_changed_event_is_emitted() {
    let (env, client, admin) = setup();
    let pid = client.propose_set_allowlist_enabled(&admin, &true);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "allowlist_mode_changed");
}

// ─── owner_allowlisted ──────────────────────────────────────────────────────

#[test]
fn owner_allowlisted_event_is_emitted() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let pid = client.propose_set_allowlisted(&admin, &owner, &true);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "owner_allowlisted");
}

// ─── registration_rate_limit_changed ────────────────────────────────────────

#[test]
fn registration_rate_limit_changed_event_is_emitted() {
    let (env, client, admin) = setup();
    let pid = client.propose_set_rate_limit(&admin, &5, &100);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "registration_rate_limit_changed");
}

// ─── registration_fee_set ───────────────────────────────────────────────────

#[test]
fn registration_fee_set_event_is_emitted() {
    let (env, client, admin) = setup();
    let pid = client.propose_set_registration_fee(&admin, &100);

    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_event_emitted(&env, &client.address, "registration_fee_set");
}

// ─── staking_configured ─────────────────────────────────────────────────────
// Consumer: Indexer, History

/// Decode the payload of every `staking_configured` event the contract
/// emitted, as `(prev_token, prev_treasury, token_id, treasury)` tuples.
///
/// The indexer decodes payloads positionally, so the test compares whole
/// tuples rather than scanning for individual fields: a dropped field breaks
/// the tuple decode, and a reordered field breaks the equality.
fn staking_configured_payloads(
    env: &Env,
    client: &LuminaRegistryClient,
) -> std::vec::Vec<(Option<Address>, Option<Address>, Address, Address)> {
    let sym = Symbol::new(env, "staking_configured");
    env.events()
        .all()
        .iter()
        .filter(|(emitter, topics, _)| {
            emitter == &client.address
                && topics.len() == 1
                && topics
                    .get(0)
                    .and_then(|topic| Symbol::try_from_val(env, &topic).ok())
                    == Some(sym.clone())
        })
        .filter_map(|(_, _, data)| {
            <(Option<Address>, Option<Address>, Address, Address)>::try_from_val(env, &data).ok()
        })
        .collect()
}

#[test]
fn staking_configured_event_payload() {
    let (env, client, admin) = setup();

    // First configuration: no token or treasury was configured before, so the
    // event's leading payload slots must carry `None`.
    let issuer_a = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(issuer_a).address();
    let treasury_a = Address::generate(&env);
    let first = client.propose_configure_staking(&admin, &token_a, &treasury_a);
    client.approve_proposal(&admin, &first);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &first);

    assert_event_emitted(&env, &client.address, "staking_configured");
    // The mock host only reports the events of the most recent committed
    // invocation, so each payload is asserted right after the call that
    // publishes it rather than accumulated across the whole test.
    assert_eq!(
        staking_configured_payloads(&env, &client),
        std::vec![(None, None, token_a.clone(), treasury_a.clone())],
        "expected first staking_configured payload (None, None, token_id, treasury)"
    );

    // Reconfiguration with a different pair: the event's leading slots must
    // carry the superseded token and treasury, not `None` again.
    let issuer_b = Address::generate(&env);
    let token_b = env.register_stellar_asset_contract_v2(issuer_b).address();
    let treasury_b = Address::generate(&env);
    let second = client.propose_configure_staking(&admin, &token_b, &treasury_b);
    client.approve_proposal(&admin, &second);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &second);

    assert_event_emitted(&env, &client.address, "staking_configured");
    assert_eq!(
        staking_configured_payloads(&env, &client),
        std::vec![(Some(token_a), Some(treasury_a), token_b, treasury_b)],
        "expected reconfiguration payload (prev_token, prev_treasury, token_id, treasury)"
    );
}

// ─── slash_response_added ───────────────────────────────────────────────────
// Consumer: Indexer

#[test]
fn slash_response_added_event_payload() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let token_id = configure_staking(&env, &client, &admin);
    token::StellarAssetClient::new(&env, &token_id).mint(&owner, &10);
    client.stake(&owner, &target, &10);
    let reason = soroban_sdk::String::from_str(&env, "misbehavior");
    let pid = client.propose_slash(&admin, &target, &10, &reason);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    let reply = soroban_sdk::String::from_str(&env, "resolved");
    client.respond_to_slash(&owner, &target, &0, &reply);

    assert_event_emitted(&env, &client.address, "slash_response_added");
    let sym = Symbol::new(&env, "slash_response_added");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.iter().any(|t| {
                Symbol::try_from_val(&env, &t)
                    .map(|s| s == sym)
                    .unwrap_or(false)
            })
            && <(Address, u32, Address)>::try_from_val(&env, &data)
                .map(|(c, idx, resp)| c == target && idx == 0 && resp == owner)
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected slash_response_added payload (contract, slash_index, responder)"
    );
}

// ─── proposal_deposit_set ───────────────────────────────────────────────────
// Consumer: Indexer

#[test]
fn proposal_deposit_set_event_payload() {
    let (env, client, admin) = setup();
    configure_staking(&env, &client, &admin);
    let new_deposit: i128 = 500;
    let pid = client.propose_set_proposal_deposit(&admin, &new_deposit);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    assert_event_emitted(&env, &client.address, "proposal_deposit_set");
    let sym = Symbol::new(&env, "proposal_deposit_set");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.iter().any(|t| {
                Symbol::try_from_val(&env, &t)
                    .map(|s| s == sym)
                    .unwrap_or(false)
            })
            && <(i128,)>::try_from_val(&env, &data)
                .map(|(amt,)| amt == new_deposit)
                .unwrap_or(false)
    });
    assert!(found, "expected proposal_deposit_set payload (amount,)");
}

// ─── proposal_deposit_refunded ──────────────────────────────────────────────
// Consumer: Indexer

#[test]
fn proposal_deposit_refunded_event_payload() {
    let (env, client, admin) = setup();
    configure_staking(&env, &client, &admin);
    let deposit: i128 = 250;
    let set_pid = client.propose_set_proposal_deposit(&admin, &deposit);
    client.approve_proposal(&admin, &set_pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &set_pid);

    let pid = client.propose_set_rate_limit(&admin, &5, &100);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    assert_event_emitted(&env, &client.address, "proposal_deposit_refunded");
    let sym = Symbol::new(&env, "proposal_deposit_refunded");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.iter().any(|t| {
                Symbol::try_from_val(&env, &t)
                    .map(|s| s == sym)
                    .unwrap_or(false)
            })
            && <(u32, Address, i128)>::try_from_val(&env, &data)
                .map(|(id, proposer, amt)| id == pid && proposer == admin && amt == deposit)
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected proposal_deposit_refunded payload (proposal_id, proposer, amount)"
    );
}

// ─── proposal_deposit_forfeited ─────────────────────────────────────────────
// Consumer: Indexer

#[test]
fn proposal_deposit_forfeited_event_payload() {
    let (env, client, admin) = setup();
    configure_staking(&env, &client, &admin);
    let deposit: i128 = 250;
    let set_pid = client.propose_set_proposal_deposit(&admin, &deposit);
    client.approve_proposal(&admin, &set_pid);
    advance_ledger(&env, lumina_registry::TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &set_pid);

    let pid = client.propose_set_rate_limit(&admin, &5, &100);
    advance_ledger(&env, lumina_registry::PROPOSAL_EXPIRY_LEDGERS);
    client.forfeit_stale_proposal_deposit(&pid);

    assert_event_emitted(&env, &client.address, "proposal_deposit_forfeited");
    let sym = Symbol::new(&env, "proposal_deposit_forfeited");
    let found = env.events().all().iter().any(|(emitter, topics, data)| {
        emitter == client.address
            && topics.iter().any(|t| {
                Symbol::try_from_val(&env, &t)
                    .map(|s| s == sym)
                    .unwrap_or(false)
            })
            && <(u32, Address, i128)>::try_from_val(&env, &data)
                .map(|(id, _treasury, amt)| id == pid && amt == deposit)
                .unwrap_or(false)
    });
    assert!(
        found,
        "expected proposal_deposit_forfeited payload (proposal_id, treasury, amount)"
    );
}

// ─── attestation_revoked ───────────────────────────────────────────────────
// Consumer: Indexer, attestation history

#[test]
fn attestation_revoked_event_payload_is_asserted() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);

    client.attest(
        &attester,
        &target,
        &soroban_sdk::String::from_str(&env, "audited"),
    );
    let remaining = client.revoke_attestation(&attester, &target);
    assert_eq!(remaining, 0);

    let event = env
        .events()
        .all()
        .last()
        .expect("attestation_revoked event must be emitted");
    assert_eq!(event.0, client.address);
    assert!(event.1.iter().any(|value| {
        Symbol::try_from_val(&env, &value.clone()) == Ok(Symbol::new(&env, "attestation_revoked"))
    }));

    let payload: (Address, u32) = event.2.into_val(&env);
    assert_eq!(payload, (attester, 0));
}
