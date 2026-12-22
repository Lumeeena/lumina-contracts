// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Registration, deregistration, counters, TTLs, allowlisting and initialization.

mod common;

use common::*;

#[test]
fn initialize_sets_zero_count() {
    let (_, client, _) = setup();
    assert_eq!(client.get_contract_count(), 0);
    assert_eq!(client.get_total_registered(), 0);
    assert_eq!(client.get_active_contract_count(), 0);
}

#[test]
fn initialize_twice_fails() {
    let (env, client, admin) = setup();
    let mut admins = Vec::new(&env);
    admins.push_back(admin.clone());
    let result = client.try_initialize(&admins, &1);
    assert_eq!(result, Err(Ok(RegistryError::AlreadyInitialized)));
}

#[test]
fn second_party_cannot_claim_a_new_deployment() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    let attacker = Address::generate(&env);
    let mut admins = Vec::new(&env);
    admins.push_back(attacker);
    assert_eq!(
        client.try_initialize(&admins, &1),
        Err(Ok(RegistryError::AlreadyInitialized))
    );
}

#[test]
fn owner_can_deactivate_own_contract_immediately() {
    let (env, client, _a1, _a2, _a3) = setup_multisig();
    let (owner, target) = register_sample(&env, &client);

    // No proposal needed — owner deactivates directly.
    client.deactivate(&owner, &target);
    assert!(!client.get_contract(&target).active);
}

#[test]
fn deactivate_by_non_owner_is_rejected() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    // Admin attempting to bypass governance.
    assert_eq!(
        client.try_deactivate(&a1, &target),
        Err(Ok(RegistryError::Unauthorized))
    );
}

#[test]
fn register_contract_succeeds() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    assert!(client.is_registered(&target));
    assert_eq!(client.get_contract_count(), 1);
    let entry = client.get_contract(&target);
    assert_eq!(entry.owner, owner);
    assert!(entry.active);
}

#[test]
fn register_contract_rejects_duplicate() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let result = client.try_register_contract(
        &owner,
        &target,
        &String::from_str(&env, "X"),
        &String::from_str(&env, "X"),
        &default_cats(&env),
    );
    assert_eq!(result, Err(Ok(RegistryError::AlreadyRegistered)));
}

#[test]
fn deactivate_by_owner_succeeds() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    client.deactivate(&owner, &target);
    assert!(!client.get_contract(&target).active);
}

#[test]
fn deactivate_by_unrelated_caller_fails() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    assert_eq!(
        client.try_deactivate(&stranger, &target),
        Err(Ok(RegistryError::Unauthorized))
    );
}

#[test]
fn get_contract_not_found_for_unknown_address() {
    let (env, client, _admin) = setup();
    let target = Address::generate(&env);
    assert_eq!(
        client.try_get_contract(&target),
        Err(Ok(RegistryError::ContractNotFound))
    );
}

#[test]
fn get_active_contracts_excludes_deactivated() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    client.deactivate(&owner, &target);
    assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
}

#[test]
fn get_active_contracts_respects_limit_and_offset() {
    let (env, client, _admin) = setup();
    for _ in 0..5 {
        register_sample(&env, &client);
    }
    assert_eq!(client.get_active_contracts(&0, &2).len(), 2);
    assert_eq!(client.get_active_contracts(&2, &2).len(), 2);
    assert_eq!(client.get_active_contracts(&4, &2).len(), 1);
}

#[test]
fn get_contracts_by_owner_returns_only_that_owners_contracts() {
    let (env, client, _admin) = setup();
    let (owner_a, target_a) = register_sample(&env, &client);
    let (owner_b, target_b) = register_sample(&env, &client);
    let target_a2 = register_for(&env, &client, &owner_a);

    let a = client.get_contracts_by_owner(&owner_a, &0, &10);
    assert_eq!(a.len(), 2);
    assert!(page_contains(&a, &target_a));
    assert!(page_contains(&a, &target_a2));
    assert!(!page_contains(&a, &target_b));

    let b = client.get_contracts_by_owner(&owner_b, &0, &10);
    assert_eq!(b.len(), 1);
    assert!(page_contains(&b, &target_b));
}

#[test]
fn a_mistyped_transfer_can_be_cancelled_before_acceptance() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let typo = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &typo);
    client.cancel_ownership_transfer(&owner, &target);

    assert_eq!(client.get_pending_owner(&target), None);
    assert_eq!(
        client.try_accept_ownership(&typo, &target),
        Err(Ok(RegistryError::NoPendingTransfer))
    );
    assert_eq!(client.get_contract(&target).owner, owner);
    assert_eq!(
        client.try_cancel_ownership_transfer(&owner, &target),
        Err(Ok(RegistryError::NoPendingTransfer))
    );
}

#[test]
fn only_the_pending_owner_can_accept() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);
    let wrong = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &new_owner);

    assert_eq!(
        client.try_accept_ownership(&wrong, &target),
        Err(Ok(RegistryError::Unauthorized))
    );
    assert_eq!(client.get_contract(&target).owner, owner);
    assert_eq!(client.get_pending_owner(&target), Some(new_owner));
}

#[test]
fn get_version_reports_compiled_version() {
    let (_, client, _) = setup();
    assert_eq!(client.get_version(), CONTRACT_VERSION);
}

#[test]
fn unauthorized_owner_management_call_is_rejected() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    let new_owner = Address::generate(&env);

    assert_eq!(
        client.try_propose_admin_transfer(&stranger, &target, &new_owner),
        Err(Ok(RegistryError::NotAdmin)),
    );
}

#[test]
fn contract_expired_event_payload_is_contract_owner_previous_expiry() {
    let (env, client, _admin) = setup();
    let registered_at = env.ledger().sequence();
    let (owner, target) = register_sample(&env, &client);
    let previous_expiry = registered_at + EXPIRY_LEDGERS;

    // One ledger past the expiry, so `renew` reports the lapse first.
    advance_ledger(&env, EXPIRY_LEDGERS + 1);
    client.renew(&owner, &target);

    let expected = expected_event(
        &env,
        &client.address,
        "contract_expired",
        (target, owner, previous_expiry),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
}

#[test]
fn contract_renewed_event_payload_is_contract_owner_new_expiry() {
    let (env, client, _admin) = setup();
    let registered_at = env.ledger().sequence();
    let (owner, target) = register_sample(&env, &client);

    // Renewing early extends the current expiry, so the new expiry is
    // two periods after registration, not one period after this call.
    advance_ledger(&env, 5);
    client.renew(&owner, &target);

    let expected = expected_event(
        &env,
        &client.address,
        "contract_renewed",
        (target, owner, registered_at + 2 * EXPIRY_LEDGERS),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
}

#[test]
fn a_failed_transfer_on_one_registration_does_not_disturb_another() {
    let (env, client, admin, token, _treasury) = setup_failing_staking();
    let (owner_a, a) = register_sample(&env, &client);
    let (owner_b, b) = register_sample(&env, &client);
    token.mint(&owner_a, &500);
    token.mint(&owner_b, &300);
    client.stake(&owner_a, &a, &500);
    client.stake(&owner_b, &b, &300);

    let reason = String::from_str(&env, "spam");
    let pid = client.propose_slash(&admin, &a, &200, &reason);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.deactivate(&owner_b, &b);

    token.set_failing(&true);
    assert!(client.try_execute_proposal(&admin, &pid).is_err());
    assert!(client.try_withdraw_stake(&owner_b, &b).is_err());

    assert_eq!(client.get_stake(&a), 500);
    assert_eq!(client.get_stake(&b), 300);
    assert_accounting_matches_token(&client, &token, &[&a, &b]);
}

#[test]
fn revoking_twice_fails_on_the_second_call() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));
    assert_eq!(client.revoke_attestation(&alice, &target), 0);

    // Idempotence is not offered here: a second revoke is an error rather
    // than a silent no-op, so a caller cannot mistake it for success.
    assert_eq!(
        client.try_revoke_attestation(&alice, &target),
        Err(Ok(RegistryError::AttestationNotFound)),
    );
}

#[test]
fn deregister_removes_every_index_reference_and_decrements_the_live_count() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

    assert_eq!(client.get_contract_count(), 1);
    assert_eq!(client.get_total_registered(), 1);

    client.deactivate(&owner, &target);
    client.deregister(&owner, &target);

    // The entry is gone and the address may be re-registered.
    assert!(!client.is_registered(&target));
    assert_eq!(client.get_contract_count(), 0);
    // Lifetime total is untouched.
    assert_eq!(client.get_total_registered(), 1);
    assert_eq!(client.get_active_contract_count(), 0);

    // No index reference remains: global, owner, and both categories.
    assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
    assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::DeFi, &0, &10)
            .len(),
        0
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Oracle, &0, &10)
            .len(),
        0
    );
    assert_eq!(client.get_categories(&target).len(), 0);
}

#[test]
fn contract_count_is_live_and_total_registered_is_lifetime() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let first = register_in(&env, &client, &owner, &[Category::Dao]);
    let _second = register_in(&env, &client, &owner, &[Category::Dao]);

    assert_eq!(client.get_contract_count(), 2);
    assert_eq!(client.get_total_registered(), 2);
    assert_eq!(client.get_active_contract_count(), 2);

    client.deactivate(&owner, &first);
    // Deactivation is not deregistration: the live total still counts it,
    // only the active figure drops.
    assert_eq!(client.get_contract_count(), 2);
    assert_eq!(client.get_total_registered(), 2);
    assert_eq!(client.get_active_contract_count(), 1);

    client.deregister(&owner, &first);
    assert_eq!(client.get_contract_count(), 1);
    assert_eq!(client.get_total_registered(), 2);
    assert_eq!(client.get_active_contract_count(), 1);
}

#[test]
fn overlapping_address_error_when_treasury_is_registered_contract() {
    let (env, client, admin) = setup();
    // Register a contract and then try to use it as the treasury.
    let (_owner, registered) = register_sample(&env, &client);
    let issuer = Address::generate(&env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let res = client.try_propose_configure_staking(&admin, &token_id, &registered);
    assert_eq!(res, Err(Ok(RegistryError::OverlappingAddress)));
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn deactivate_without_caller_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "deactivate",
            args: (owner.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.deactivate(&owner, &target);
}

// Issue #304: deregister has a negative authorization test.
// owner.require_auth() is the first statement, so it fires before any
// state checks. A stranger signing on behalf of the owner must panic
// with Error(Auth, InvalidAction).
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn deregister_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "deregister",
            args: (owner.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.deregister(&owner, &target);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn register_contract_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = Address::generate(&env);
    let name = String::from_str(&env, "Test Contract");
    let description = String::from_str(&env, "A test contract");
    let categories = default_cats(&env);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "register_contract",
            args: (
                owner.clone(),
                target.clone(),
                name.clone(),
                description.clone(),
                categories.clone(),
            )
                .into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.register_contract(&owner, &target, &name, &description, &categories);
}

/// Regression: #325 — batch registration requires every named owner signature.
/// Regression: #329 — `set_all_contracts_index` rewrites the global index
/// but is an internal helper, not an exported entrypoint. The only external
/// path to it is an authenticated registration, so sign as a stranger while
/// naming the real owner as the caller and assert the auth failure.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn set_all_contracts_index_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = Address::generate(&env);
    let stranger = Address::generate(&env);
    let name = String::from_str(&env, "Unsigned Index Write");
    let description = String::from_str(&env, "Unsigned Index Write");
    let categories = default_cats(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "register_contract",
            args: (
                owner.clone(),
                target.clone(),
                name.clone(),
                description.clone(),
                categories.clone(),
            )
                .into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.register_contract(&owner, &target, &name, &description, &categories);
}

/// Regression: #329 — keep the index helper out of the on-chain interface.
/// An unauthenticated call can therefore never reach it directly.
#[test]
fn set_all_contracts_index_is_internal_only() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(manifest_dir.join("src/lib.rs"))
        .expect("registry source must be readable");
    let internal_marker = source
        .find("// ─── Internal helpers")
        .expect("internal helpers marker");
    let helper = source
        .find("pub fn set_all_contracts_index(")
        .expect("index helper definition");
    assert!(
        helper > internal_marker,
        "set_all_contracts_index must stay in the internal impl block"
    );
    let interface = std::fs::read_to_string(manifest_dir.join("interface.snap"))
        .expect("interface snapshot must be readable");
    assert!(
        !interface.contains("set_all_contracts_index"),
        "the index helper must never be exported as a contract entrypoint"
    );
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn register_contracts_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = Address::generate(&env);
    let entries = {
        let mut v = Vec::new(&env);
        v.push_back(RegistrationEntry {
            contract_id: target,
            name: String::from_str(&env, "Test Contract"),
            description: String::from_str(&env, "A test contract"),
            categories: default_cats(&env),
        });
        v
    };
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "register_contracts",
            args: (owner.clone(), entries.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.register_contracts(&owner, &entries);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn renew_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "renew",
            args: (owner.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.renew(&owner, &target);
}

#[test]
fn paused_set_event_emits_expected_payload() {
    let (env, client, admin) = setup();
    let pid = client.propose_set_paused(&admin, &true);
    client.approve_proposal(&admin, &pid);
    env.ledger()
        .with_mut(|l| l.sequence_number += TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    let expected = expected_event(&env, &client.address, "paused_set", (true,));
    assert_eq!(emitted_count(&env, &expected), 1);
}
