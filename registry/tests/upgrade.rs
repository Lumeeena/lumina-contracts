// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Upgrade path: contract wasm replacement and migrations.

mod common;

use common::*;

#[test]
fn propose_migrate_category_remaps_registrations_only_on_execution() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let pid =
        client.propose_migrate_category(&admin, &Category::Infrastructure, &Category::Payments);

    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::Infrastructure])
    );
    pass_proposal(&env, &client, &admin, pid);
    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::Payments])
    );
}

#[test]
fn upgrade_swaps_code_and_preserves_registrations() {
    let (env, client, admin) = setup();
    let contract_id = client.address.clone();

    let (owner, kept_active) = register_sample(&env, &client);
    let deactivated = register_for(&env, &client, &owner);
    let (other_owner_addr, other_owner) = register_sample(&env, &client);
    client.deactivate(&owner, &deactivated);

    assert_eq!(client.get_version(), CONTRACT_VERSION);
    assert_eq!(client.get_contract_count(), 3);

    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
    govern_upgrade(&env, &client, &admin, &v2_hash);

    let v2 = registry_v2_wasm::Client::new(&env, &contract_id);
    assert_eq!(v2.get_version(), CONTRACT_VERSION + 1);
    assert_eq!(v2.get_contract_count(), 3);

    let entry = v2.get_contract(&kept_active);
    assert_eq!(entry.owner, owner);
    assert!(entry.active);
    assert!(!v2.get_contract(&deactivated).active);
    assert_ne!(v2.get_contract(&other_owner).owner, owner);
    let _ = other_owner_addr;

    let owned = v2.get_contracts_by_owner(&owner, &0, &10);
    assert_eq!(owned.len(), 2);
    assert_eq!(v2.count_active(), 2);
}

#[test]
fn upgrade_retires_previous_interface() {
    let (env, client, admin) = setup();
    let contract_id = client.address.clone();
    register_sample(&env, &client);
    assert_eq!(client.get_active_contracts(&0, &10).len(), 1);

    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
    govern_upgrade(&env, &client, &admin, &v2_hash);

    // The upgraded contract no longer exports `get_active_contracts`, so
    // invoking it through the old spec fails at the host boundary.
    let after = LuminaRegistryClient::new(&env, &contract_id);
    assert!(after.try_get_active_contracts(&0, &10).is_err());
}

#[test]
fn propose_upgrade_by_non_admin_is_rejected() {
    let (env, client, _admin) = setup();
    let stranger = Address::generate(&env);
    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
    assert_eq!(
        client.try_propose_upgrade(&stranger, &v2_hash),
        Err(Ok(RegistryError::NotAdmin))
    );
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_upgrade_without_admin_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);
    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_upgrade",
            args: (admin.clone(), v2_hash.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_upgrade(&admin, &v2_hash);
}

#[test]
fn propose_upgrade_with_admin_signature_succeeds() {
    let (env, client, admin) = setup();
    let contract_id = client.address.clone();
    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);

    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_upgrade",
            args: (admin.clone(), v2_hash.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    let pid = client.propose_upgrade(&admin, &v2_hash);
    // Restore blanket mocking for the remaining governance steps.
    env.mock_all_auths();
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    assert_eq!(
        registry_v2_wasm::Client::new(&env, &contract_id).get_version(),
        CONTRACT_VERSION + 1
    );
}

// The upgrade event carries the version of the code being *replaced*.
// Emitting the incoming version would be an equally plausible-looking
// choice, and it would silently invert every consumer's reading of the
// field — this test pins the intent so that change cannot slip through.
#[test]
fn governance_upgrade_event_reports_the_replaced_version() {
    let (env, client, admin) = setup();
    let contract_id = client.address.clone();
    let replaced = client.get_version();

    let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
    govern_upgrade(&env, &client, &admin, &v2_hash);
    // Check the event before any further call: `events().all()` only
    // covers the most recent invocation.
    let expected = expected_event(
        &env,
        &contract_id,
        "registry_upgraded",
        (v2_hash.clone(), replaced),
    );
    assert_eq!(emitted_count(&env, &expected), 1);

    let incoming = registry_v2_wasm::Client::new(&env, &contract_id).get_version();
    assert_ne!(
        replaced, incoming,
        "fixture must make the two versions distinguishable"
    );
}

// The indexer decodes event payloads by position, so each test below
// decodes the full payload tuple and compares it in order: reordering
// or dropping a field fails the comparison or the decode.
#[test]
fn category_migrated_event_payload_is_source_then_target() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    let mut actions = Vec::new(&env);
    actions.push_back(ProposalAction::MigrateCategory(
        Category::DeFi,
        Category::Gaming,
    ));
    let pid = client.propose_batch(&admin, &actions);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    // Read the event before any further call: `events().all()` only
    // covers the most recent invocation.
    let expected = expected_event(
        &env,
        &client.address,
        "category_migrated",
        (Category::DeFi, Category::Gaming),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::Gaming])
    );
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_upgrade_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let new_wasm_hash = BytesN::from_array(&env, &[7u8; 32]);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_upgrade",
            args: (admin.clone(), new_wasm_hash.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_upgrade(&admin, &new_wasm_hash);
}
