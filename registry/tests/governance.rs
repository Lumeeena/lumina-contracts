// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Proposals, approvals, timelocks and admin-set changes.

mod common;

use common::*;

#[test]
fn proposal_cannot_execute_below_threshold() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    // Only a1 approves (threshold is 2).
    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);

    // Advance past timelock — should still fail because threshold not met.
    advance_ledger(&env, TIMELOCK_LEDGERS + 1);
    assert_eq!(
        client.try_execute_proposal(&a1, &pid),
        Err(Ok(RegistryError::ThresholdNotMet))
    );
    // Contract is still active.
    assert!(client.get_contract(&target).active);
}

#[test]
fn proposal_executes_when_threshold_met_and_timelock_elapsed() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);

    advance_ledger(&env, TIMELOCK_LEDGERS + 1);
    client.execute_proposal(&a1, &pid);

    assert!(!client.get_contract(&target).active);
}

#[test]
fn proposal_cannot_execute_before_timelock_elapses() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);

    // Advance by one ledger less than required.
    advance_ledger(&env, TIMELOCK_LEDGERS - 1);
    assert_eq!(
        client.try_execute_proposal(&a1, &pid),
        Err(Ok(RegistryError::TimelockNotElapsed))
    );
    assert!(client.get_contract(&target).active);
}

#[test]
fn proposal_executes_exactly_at_timelock_boundary() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);

    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);
    assert!(!client.get_contract(&target).active);
}

#[test]
fn same_admin_approving_twice_is_rejected() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);

    assert_eq!(
        client.try_approve_proposal(&a1, &pid),
        Err(Ok(RegistryError::AlreadyApproved))
    );
}

#[test]
fn double_approval_does_not_count_toward_threshold() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    // First approval succeeds.
    client.approve_proposal(&a1, &pid);
    // Second approval rejected.
    let _ = client.try_approve_proposal(&a1, &pid).unwrap_err();

    advance_ledger(&env, TIMELOCK_LEDGERS + 1);
    // Still below threshold (need 2), so execution must fail.
    assert_eq!(
        client.try_execute_proposal(&a1, &pid),
        Err(Ok(RegistryError::ThresholdNotMet))
    );
}

#[test]
fn non_admin_cannot_propose() {
    let (env, client, _a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    assert_eq!(
        client.try_propose_deactivate(&stranger, &target),
        Err(Ok(RegistryError::NotAdmin))
    );
}

#[test]
fn non_admin_cannot_approve() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    let pid = client.propose_deactivate(&a1, &target);
    assert_eq!(
        client.try_approve_proposal(&stranger, &pid),
        Err(Ok(RegistryError::NotAdmin))
    );
}

#[test]
fn add_admin_via_governance() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let new_admin = Address::generate(&env);

    let pid = client.propose_add_admin(&a1, &new_admin);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    let admins = client.get_admins();
    assert!(admins.contains(&new_admin));
}

#[test]
fn remove_admin_via_governance() {
    let (env, client, a1, a2, a3) = setup_multisig();

    // Remove a3 — set goes from 3 to 2, still satisfies threshold=2.
    let pid = client.propose_remove_admin(&a1, &a3);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    let admins = client.get_admins();
    assert!(!admins.contains(&a3));
    assert_eq!(admins.len(), 2);
}

#[test]
fn remove_admin_that_would_violate_threshold_fails() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    // threshold=2, admins=3; removing one leaves 2 which still satisfies.
    // But if we try to remove a second one that'd leave 1 < threshold=2.
    let pid1 = client.propose_remove_admin(&a1, &a2);
    client.approve_proposal(&a1, &pid1);
    // need second approval
    let a3 = client.get_admins().get(2).unwrap();
    client.approve_proposal(&a3, &pid1);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    // Still ok: 3-1=2 >= threshold=2.
    client.execute_proposal(&a1, &pid1);

    // Now admins = {a1, a3}, threshold=2.  Removing a3 would leave 1 < 2.
    let pid2 = client.propose_remove_admin(&a1, &a3);
    client.approve_proposal(&a1, &pid2);
    client.approve_proposal(&a3, &pid2);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    assert_eq!(
        client.try_execute_proposal(&a1, &pid2),
        Err(Ok(RegistryError::AdminSetTooSmall))
    );
}

#[test]
fn change_threshold_via_governance() {
    let (env, client, a1, a2, _a3) = setup_multisig();

    let pid = client.propose_change_threshold(&a1, &1);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    assert_eq!(client.get_threshold(), 1);
}

#[test]
fn full_scenario_compromised_admin_removed_via_governance() {
    // 3 admins, 2-of-3 threshold, admin key "a3" compromised.
    // a1 and a2 vote to remove a3.
    let (env, client, a1, a2, a3) = setup_multisig();

    // Confirm a3 is currently an admin.
    assert!(client.get_admins().contains(&a3));

    let pid = client.propose_remove_admin(&a1, &a3);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    // a3 is no longer an admin.
    assert!(!client.get_admins().contains(&a3));

    // a3 can no longer propose anything.
    let (_owner, target) = register_sample(&env, &client);
    assert_eq!(
        client.try_propose_deactivate(&a3, &target),
        Err(Ok(RegistryError::NotAdmin))
    );

    // a1 and a2 can still form a 2-of-2 quorum.
    let pid2 = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid2);
    client.approve_proposal(&a2, &pid2);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid2);
    assert!(!client.get_contract(&target).active);
}

#[test]
fn executed_proposal_cannot_execute_again() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    assert_eq!(
        client.try_execute_proposal(&a1, &pid),
        Err(Ok(RegistryError::AlreadyExecuted))
    );
}

#[test]
fn allowlist_mode_is_off_by_default_and_governed() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let first_target = Address::generate(&env);
    client.register_contract(
        &owner,
        &first_target,
        &String::from_str(&env, "First"),
        &String::from_str(&env, "First"),
        &default_cats(&env),
    );
    let enable = client.propose_set_allowlist_enabled(&admin, &true);
    pass_proposal(&env, &client, &admin, enable);
    let target = Address::generate(&env);
    assert_eq!(
        client.try_register_contract(
            &owner,
            &target,
            &String::from_str(&env, "Blocked"),
            &String::from_str(&env, "Blocked"),
            &default_cats(&env),
        ),
        Err(Ok(RegistryError::NotAllowlisted)),
    );
    let allow = client.propose_set_allowlisted(&admin, &owner, &true);
    pass_proposal(&env, &client, &admin, allow);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(&env, "Allowed"),
        &String::from_str(&env, "Allowed"),
        &default_cats(&env),
    );
    assert!(client.is_registered(&target));
}

#[test]
fn registration_rate_limit_resets_after_governed_window() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let configure = client.propose_set_rate_limit(&admin, &1, &3);
    pass_proposal(&env, &client, &admin, configure);
    let first = Address::generate(&env);
    client.register_contract(
        &owner,
        &first,
        &String::from_str(&env, "First"),
        &String::from_str(&env, "First"),
        &default_cats(&env),
    );
    let second = Address::generate(&env);
    assert_eq!(
        client.try_register_contract(
            &owner,
            &second,
            &String::from_str(&env, "Second"),
            &String::from_str(&env, "Second"),
            &default_cats(&env),
        ),
        Err(Ok(RegistryError::RegistrationRateLimited)),
    );
    advance_ledger(&env, 3);
    client.register_contract(
        &owner,
        &second,
        &String::from_str(&env, "Second"),
        &String::from_str(&env, "Second"),
        &default_cats(&env),
    );
    assert!(client.is_registered(&second));
}

#[test]
fn bootstrap_admin_can_add_admin_and_raise_threshold_through_governance() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    let second_admin = Address::generate(&env);
    assert_eq!(client.get_admins().len(), 1);
    assert_eq!(client.get_threshold(), 1);
    let add = client.propose_add_admin(&admin, &second_admin);
    pass_proposal(&env, &client, &admin, add);
    let change = client.propose_change_threshold(&admin, &2);
    client.approve_proposal(&admin, &change);
    client.approve_proposal(&second_admin, &change);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &change);
    assert_eq!(client.get_admins().len(), 2);
    assert_eq!(client.get_threshold(), 2);
}

#[test]
fn transfer_ownership_moves_entry_between_owner_indices() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let kept = register_for(&env, &client, &owner);
    let new_owner = Address::generate(&env);

    transfer_by_owner(&client, &owner, &target, &new_owner);

    let old_entries = client.get_contracts_by_owner(&owner, &0, &10);
    assert_eq!(old_entries.len(), 1);
    assert!(page_contains(&old_entries, &kept));
    assert!(!page_contains(&old_entries, &target));

    let new_entries = client.get_contracts_by_owner(&new_owner, &0, &10);
    assert_eq!(new_entries.len(), 1);
    assert!(page_contains(&new_entries, &target));
}

#[test]
fn admin_transfer_by_governance_succeeds() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    admin_transfer(&env, &client, &admin, &target, &new_owner);

    assert_eq!(client.get_contract(&target).owner, new_owner);
    assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
    assert_eq!(client.get_contracts_by_owner(&new_owner, &0, &10).len(), 1);
}

#[test]
fn admin_transfer_waits_for_the_timelock() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    let pid = client.propose_admin_transfer(&admin, &target, &new_owner);
    assert_eq!(client.get_contract(&target).owner, owner);

    client.approve_proposal(&admin, &pid);
    assert_eq!(
        client.try_execute_proposal(&admin, &pid),
        Err(Ok(RegistryError::TimelockNotElapsed))
    );
    assert_eq!(client.get_contract(&target).owner, owner);

    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert_eq!(client.get_contract(&target).owner, new_owner);
}

#[test]
fn proposed_transfer_changes_nothing_until_accepted() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &new_owner);
    assert_eq!(client.get_pending_owner(&target), Some(new_owner.clone()));
    assert_eq!(client.get_contract(&target).owner, owner);

    client.accept_ownership(&new_owner, &target);
    assert_eq!(client.get_contract(&target).owner, new_owner);
    assert_eq!(client.get_pending_owner(&target), None);
}

#[test]
fn only_the_owner_can_propose_or_cancel() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    assert_eq!(
        client.try_propose_ownership_transfer(&stranger, &target, &stranger),
        Err(Ok(RegistryError::NotOwner))
    );
    client.propose_ownership_transfer(&owner, &target, &stranger);
    assert_eq!(
        client.try_cancel_ownership_transfer(&stranger, &target),
        Err(Ok(RegistryError::NotOwner))
    );
}

#[test]
fn owner_cannot_propose_admin_transfer() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    assert_eq!(
        client.try_propose_admin_transfer(&owner, &target, &new_owner),
        Err(Ok(RegistryError::NotAdmin))
    );
    assert_eq!(client.get_contract(&target).owner, owner);
}

#[test]
fn admin_transfer_drops_the_pending_proposal() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let proposed = Address::generate(&env);
    let recovered = Address::generate(&env);

    client.propose_ownership_transfer(&owner, &target, &proposed);
    admin_transfer(&env, &client, &admin, &target, &recovered);

    assert_eq!(client.get_pending_owner(&target), None);
    assert_eq!(
        client.try_accept_ownership(&proposed, &target),
        Err(Ok(RegistryError::NoPendingTransfer))
    );
    assert_eq!(client.get_contract(&target).owner, recovered);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn accept_ownership_without_new_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);
    client.propose_ownership_transfer(&owner, &target, &new_owner);

    env.set_auths(&[]);
    client.accept_ownership(&new_owner, &target);
}

#[test]
fn admin_transfer_to_current_owner_is_noop() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    admin_transfer(&env, &client, &admin, &target, &owner);
    let entries = client.get_contracts_by_owner(&owner, &0, &10);
    assert_eq!(entries.len(), 1);
}

#[test]
fn get_admin_returns_first_admin() {
    let (_, client, admin) = setup();
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn admin_can_still_deactivate_after_ownership_transfer() {
    // Via governance (propose + approve + execute).
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    transfer_by_owner(&client, &owner, &target, &new_owner);

    // Admin deactivation goes through governance.
    let pid = client.propose_deactivate(&a1, &target);
    client.approve_proposal(&a1, &pid);
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);

    assert!(!client.get_contract(&target).active);
}

#[test]
fn propose_admin_transfer_succeeds_with_real_admin_signature() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_admin_transfer",
            args: (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_admin_transfer(&admin, &target, &new_owner);
    assert_single_auth(
        &env,
        &admin,
        &client.address,
        "propose_admin_transfer",
        (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
        std::vec![],
    );
    assert_eq!(client.get_contract(&target).owner, owner);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_admin_transfer_without_admin_signature_panics() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &new_owner,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_admin_transfer",
            args: (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_admin_transfer(&admin, &target, &new_owner);
}

#[test]
fn constructor_sets_bootstrap_admin() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn staking_is_closed_until_governance_opens_it() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    assert_eq!(
        client.try_get_staking_config(),
        Err(Ok(RegistryError::StakingNotConfigured)),
    );
    assert_eq!(
        client.try_stake(&owner, &target, &100),
        Err(Ok(RegistryError::StakingNotConfigured)),
    );
}

#[test]
fn configure_staking_cannot_be_proposed_by_a_non_admin() {
    let (env, client, _admin) = setup();
    let stranger = Address::generate(&env);
    let token_id = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();

    assert_eq!(
        client.try_propose_configure_staking(&stranger, &token_id, &stranger),
        Err(Ok(RegistryError::NotAdmin)),
    );
}

#[test]
fn remove_admin_breaching_min_admins_is_refused() {
    let env = Env::default();
    env.mock_all_auths();
    let a1 = Address::generate(&env);
    let a2 = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&a1,));
    let client = LuminaRegistryClient::new(&env, &contract_id);

    // Add second admin a2 so we have 2 admins with threshold 1
    let add_a2 = client.propose_add_admin(&a1, &a2);
    pass_proposal(&env, &client, &a1, add_a2);
    assert_eq!(client.get_admins().len(), 2);
    assert_eq!(client.get_threshold(), 1);

    // Now propose removing a2. If executed, admin set would shrink to 1 (< MIN_ADMINS)
    let pid = client.propose_remove_admin(&a1, &a2);
    client.approve_proposal(&a1, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    let res = client.try_execute_proposal(&a1, &pid);
    assert_eq!(res, Err(Ok(RegistryError::AdminSetTooSmall)));
}

// Issue 3: Prevent adding an admin that is already in the set (#41)
#[test]
fn propose_add_admin_rejects_existing_admin() {
    let (_env, client, a1, _a2, _a3) = setup_multisig();
    let res = client.try_propose_add_admin(&a1, &a1);
    assert_eq!(res, Err(Ok(RegistryError::AlreadyAdmin)));
}

#[test]
fn propose_remove_admin_rejects_non_admin() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let stranger = Address::generate(&env);
    let res = client.try_propose_remove_admin(&a1, &stranger);
    assert_eq!(res, Err(Ok(RegistryError::AdminNotFound)));
}

// Issue #285: AdminSetTooSmall — raised when execute_proposal would shrink
// the admin set below MIN_ADMINS.
#[test]
fn admin_set_too_small_error_on_execute() {
    let env = Env::default();
    env.mock_all_auths();
    let a1 = Address::generate(&env);
    let a2 = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&a1,));
    let client = LuminaRegistryClient::new(&env, &contract_id);

    // Add a2 so we have exactly MIN_ADMINS (2) with threshold 1.
    let add_a2 = client.propose_add_admin(&a1, &a2);
    pass_proposal(&env, &client, &a1, add_a2);
    assert_eq!(client.get_admins().len(), 2);

    // Propose removing a2 — would leave 1 admin, violating MIN_ADMINS.
    let pid = client.propose_remove_admin(&a1, &a2);
    client.approve_proposal(&a1, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    let res = client.try_execute_proposal(&a1, &pid);
    assert_eq!(res, Err(Ok(RegistryError::AdminSetTooSmall)));
}

// Issue #286: AlreadyAdmin — raised when propose_add_admin receives an
// address that is already in the admin set.
#[test]
fn already_admin_error_when_adding_existing_admin() {
    let (_env, client, admin) = setup();
    // `admin` is already in the set; trying to add them again must fail.
    let res = client.try_propose_add_admin(&admin, &admin);
    assert_eq!(res, Err(Ok(RegistryError::AlreadyAdmin)));
}

// Issue #287: AdminNotFound — raised when propose_remove_admin receives an
// address that is not currently in the admin set.
#[test]
fn admin_not_found_error_when_removing_non_admin() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);
    let res = client.try_propose_remove_admin(&admin, &stranger);
    assert_eq!(res, Err(Ok(RegistryError::AdminNotFound)));
}

// Issue 1: Reject proposals for actions that are already true (#43)
#[test]
fn propose_change_threshold_rejects_current_threshold() {
    let (_env, client, a1, _a2, _a3) = setup_multisig();
    let current_threshold = client.get_threshold();
    let res = client.try_propose_change_threshold(&a1, &current_threshold);
    assert_eq!(res, Err(Ok(RegistryError::ThresholdAlreadySet)));
}

#[test]
fn propose_configure_staking_rejects_noop() {
    let (env, client, admin) = setup();
    // Must be a real SEP-41 token: `execute_proposal` validates this by
    // calling `decimals()` on it, which a plain generated address fails.
    let issuer = Address::generate(&env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(&env);

    let pid = client.propose_configure_staking(&admin, &token_id, &treasury);
    pass_proposal(&env, &client, &admin, pid);

    // Staking is now configured with token_id and treasury. Proposing identical config must fail.
    let res = client.try_propose_configure_staking(&admin, &token_id, &treasury);
    assert_eq!(res, Err(Ok(RegistryError::StakingAlreadyConfigured)));
}

// Issue 2: Emit an event when a proposal's approvals change the ready state (#42)
#[test]
fn proposal_approved_and_ready_events_include_extended_state() {
    let (env, client, a1, a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);
    let pid = client.propose_deactivate(&a1, &target);

    // Approve by a1 (approval count = 1, threshold = 2). Does not reach threshold yet.
    client.approve_proposal(&a1, &pid);

    // Check proposal_approved event
    let expected = expected_event(
        &env,
        &client.address,
        "proposal_approved",
        (pid, a1.clone(), 1u32, 2u32),
    );
    assert_eq!(emitted_count(&env, &expected), 1);

    // Now second approval by a2 triggers threshold (ready)
    let ready_at = env.ledger().sequence();
    client.approve_proposal(&a2, &pid);

    let expected = expected_event(
        &env,
        &client.address,
        "proposal_ready",
        (pid, ready_at, ready_at + TIMELOCK_LEDGERS),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
}

//
// A missing `require_auth()` is the highest-severity bug this contract can
// have, and it is invisible to any test that uses `mock_all_auths` — that
// helper approves *any* address's authorization, including one the
// contract never actually asked to authorize, so a dropped
// `require_auth()` call would not fail a single test above this section.
//
// Each test below signs the call as a real, wrong address (never the
// address the entrypoint's own `require_auth()` checks) via the exact
// `MockAuth`/`MockAuthInvoke` pattern already used above for
// `update_metadata`, `propose_admin_transfer` and `upgrade`, and asserts the
// call panics with `Error(Auth, InvalidAction)`. Removing the
// corresponding `require_auth()` call from `lib.rs` makes the matching
// test below pass auth and fail on the `should_panic` expectation instead
// (or run to completion), which is exactly the regression this section
// exists to catch.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn constructor_without_bootstrap_admin_signature_panics() {
    // `register_at` runs the constructor without checking its auth, so the
    // wasm is deployed through the deployer, which does.
    let env = Env::default();
    let bootstrap_admin = Address::generate(&env);
    let stranger = Address::generate(&env);
    let deployer = Address::generate(&env);
    let salt = BytesN::from_array(&env, &[7u8; 32]);
    let contract_id = env
        .deployer()
        .with_address(deployer.clone(), salt.clone())
        .deployed_address();
    let wasm_hash = env.deployer().upload_contract_wasm(registry_v1_wasm::WASM);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &contract_id,
            fn_name: "__constructor",
            args: (bootstrap_admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    env.deployer().with_address(deployer, salt).deploy_contract(
        soroban_sdk::ContractExecutable::Wasm(wasm_hash),
        (bootstrap_admin,),
    );
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_batch_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let mut actions = Vec::new(&env);
    actions.push_back(ProposalAction::SetRegistrationFee(1));
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_batch",
            args: (admin.clone(), actions.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_batch(&admin, &actions);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_deactivate_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_deactivate",
            args: (admin.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_deactivate(&admin, &target);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_add_admin_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_add_admin",
            args: (admin.clone(), new_admin.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_add_admin(&admin, &new_admin);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_remove_admin_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let other = Address::generate(&env);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_remove_admin",
            args: (admin.clone(), other.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_remove_admin(&admin, &other);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_change_threshold_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_change_threshold",
            args: (admin.clone(), 1u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_change_threshold(&admin, &1);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_configure_staking_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let token = Address::generate(&env);
    let treasury = Address::generate(&env);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_configure_staking",
            args: (admin.clone(), token.clone(), treasury.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_configure_staking(&admin, &token, &treasury);
}

/// Regression: #314 — only an admin may create this governance proposal.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_set_allowlist_enabled_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_allowlist_enabled",
            args: (admin.clone(), true).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_set_allowlist_enabled(&admin, &true);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_set_allowlisted_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_allowlisted",
            args: (admin.clone(), owner.clone(), true).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_set_allowlisted(&admin, &owner, &true);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_set_rate_limit_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_rate_limit",
            args: (admin.clone(), 10u32, 100u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_set_rate_limit(&admin, &10, &100);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_set_registration_fee_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_registration_fee",
            args: (admin.clone(), 100i128).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_set_registration_fee(&admin, &100);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn approve_proposal_without_admin_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "approve_proposal",
            args: (admin.clone(), 0u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.approve_proposal(&admin, &0);
}
