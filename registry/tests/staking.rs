// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Staking, verification, slashing, withdrawal and reputation.

mod common;

use common::*;

#[test]
fn configure_staking_records_token_and_treasury() {
    let (_env, client, _admin, token_id, treasury) = setup_staking();
    assert_eq!(client.get_staking_config(), (token_id, treasury));
}

#[test]
fn failed_stake_transfer_records_no_stake() {
    let (env, client, _admin, token, _treasury) = setup_failing_staking();
    let (owner, target) = register_sample(&env, &client);
    token.mint(&owner, &1_000);

    token.set_failing(&true);
    assert!(client.try_stake(&owner, &target, &400).is_err());

    assert_eq!(client.get_stake(&target), 0);
    assert_eq!(client.get_reputation(&target).stake, 0);
    assert_eq!(token.balance(&owner), 1_000);
    assert_accounting_matches_token(&client, &token, &[&target]);

    // Nothing was half-applied, so a retry once the token recovers counts
    // the stake exactly once.
    token.set_failing(&false);
    client.stake(&owner, &target, &400);
    assert_eq!(client.get_stake(&target), 400);
    assert_eq!(token.balance(&owner), 600);
    assert_accounting_matches_token(&client, &token, &[&target]);
}

#[test]
fn failed_top_up_leaves_the_existing_stake_untouched() {
    let (env, client, _admin, token, _treasury) = setup_failing_staking();
    let (owner, target) = register_sample(&env, &client);
    token.mint(&owner, &1_000);
    client.stake(&owner, &target, &400);

    token.set_failing(&true);
    assert!(client.try_stake(&owner, &target, &100).is_err());

    assert_eq!(client.get_stake(&target), 400);
    assert_eq!(token.balance(&owner), 600);
    assert_accounting_matches_token(&client, &token, &[&target]);
}

#[test]
fn stake_beyond_the_owners_balance_records_nothing() {
    // The same guarantee against a real Stellar Asset Contract, whose
    // refusal here is an ordinary insufficient-balance error.
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);
    mint(&env, &token_id, &owner, 100);

    assert!(client.try_stake(&owner, &target, &101).is_err());

    assert_eq!(client.get_stake(&target), 0);
    assert_eq!(balance(&env, &token_id, &owner), 100);
    assert_eq!(balance(&env, &token_id, &client.address), 0);
}

#[test]
fn failed_withdraw_transfer_keeps_the_stake_recorded() {
    let (env, client, _admin, token, _treasury) = setup_failing_staking();
    let (owner, target) = register_sample(&env, &client);
    token.mint(&owner, &750);
    client.stake(&owner, &target, &750);
    client.deactivate(&owner, &target);

    token.set_failing(&true);
    assert!(client.try_withdraw_stake(&owner, &target).is_err());

    // Zeroing the stake without the tokens leaving would strand them in
    // the registry with no registration able to claim them.
    assert_eq!(client.get_stake(&target), 750);
    assert_eq!(token.balance(&owner), 0);
    assert_accounting_matches_token(&client, &token, &[&target]);

    token.set_failing(&false);
    assert_eq!(client.withdraw_stake(&owner, &target), 750);
    assert_eq!(client.get_stake(&target), 0);
    assert_eq!(token.balance(&owner), 750);
    assert_accounting_matches_token(&client, &token, &[&target]);
}

#[test]
fn respond_to_slash_requires_registered_contract() {
    let (env, client, _admin, _token_id, _treasury) = setup_staking();
    let unregistered = Address::generate(&env);
    let owner = Address::generate(&env);
    let response = String::from_str(&env, "No such contract");

    assert_eq!(
        client.try_respond_to_slash(&owner, &unregistered, &0, &response),
        Err(Ok(RegistryError::ContractNotFound))
    );
}

// Issue #284: OverlappingAddress — raised when propose_configure_staking
// receives a token or treasury address that is already a registered contract.
#[test]
fn overlapping_address_error_when_token_is_registered_contract() {
    let (env, client, admin) = setup();
    // Register a contract and then try to use it as a staking token.
    let (_owner, registered) = register_sample(&env, &client);
    let treasury = Address::generate(&env);
    let res = client.try_propose_configure_staking(&admin, &registered, &treasury);
    assert_eq!(res, Err(Ok(RegistryError::OverlappingAddress)));
}

#[test]
fn propose_set_verified_rejects_noop() {
    let (env, client, a1, _a2, _a3) = setup_multisig();
    let (_owner, target) = register_sample(&env, &client);

    // Target is initially unverified (false). Proposing false should fail.
    assert!(!client.is_verified(&target));
    let res_false = client.try_propose_set_verified(&a1, &target, &false);
    assert_eq!(res_false, Err(Ok(RegistryError::AlreadyVerified)));

    // Propose true and execute it
    let pid = client.propose_set_verified(&a1, &target, &true);
    client.approve_proposal(&a1, &pid);
    let a2 = client.get_admins().get(1).unwrap();
    client.approve_proposal(&a2, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &pid);
    assert!(client.is_verified(&target));

    // Now that it is verified, proposing true should fail.
    let res_true = client.try_propose_set_verified(&a1, &target, &true);
    assert_eq!(res_true, Err(Ok(RegistryError::AlreadyVerified)));
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_set_verified_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_verified",
            args: (admin.clone(), target.clone(), true).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_set_verified(&admin, &target, &true);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_slash_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let reason = String::from_str(&env, "test");
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_slash",
            args: (admin.clone(), target.clone(), 100i128, reason.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_slash(&admin, &target, &100, &reason);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_configure_minimum_stake_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_configure_minimum_stake",
            args: (admin.clone(), 100i128).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_configure_minimum_stake(&admin, &100);
}

/// Regression: #321 — a non-admin cannot authorize a treasury withdrawal proposal.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn propose_withdraw_from_treasury_without_proposer_signature_panics() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_withdraw_from_treasury",
            args: (admin.clone(), 100i128).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.propose_withdraw_from_treasury(&admin, &100);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn stake_without_owner_signature_panics() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);
    mint(&env, &token_id, &owner, 1_000);
    let stranger = Address::generate(&env);
    let amount = 400i128;

    env.mock_auths(&[
        MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "stake",
                args: (owner.clone(), target.clone(), amount).into_val(&env),
                sub_invokes: &[],
            },
        },
        MockAuth {
            address: &owner,
            invoke: &MockAuthInvoke {
                contract: &token_id,
                fn_name: "transfer",
                args: (owner.clone(), client.address.clone(), amount).into_val(&env),
                sub_invokes: &[],
            },
        },
    ]);
    client.stake(&owner, &target, &amount);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn withdraw_stake_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "withdraw_stake",
            args: (owner.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.withdraw_stake(&owner, &target);
}

/// Regression: #327 — only the registration owner may respond to a slash.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn respond_to_slash_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let response = String::from_str(&env, "it was a mistake");
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "respond_to_slash",
            args: (owner.clone(), target.clone(), 0u32, response.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.respond_to_slash(&owner, &target, &0, &response);
}

// #295: StakeOverflow — the variant is defined (value 40) but no code path
// currently raises it. This test documents the unreachable variant so that
// future renumbering or removal is caught immediately.
#[test]
fn stake_overflow_variant_has_expected_discriminant() {
    // RegistryError is #[repr(u32)]; assert the stable integer value.
    assert_eq!(RegistryError::StakeOverflow as u32, 40);
}

#[test]
fn minimum_stake_set_event_emits_expected_payload() {
    let (env, client, admin) = setup();
    let pid = client.propose_configure_minimum_stake(&admin, &500);
    client.approve_proposal(&admin, &pid);
    env.ledger()
        .with_mut(|l| l.sequence_number += TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    let expected = expected_event(&env, &client.address, "minimum_stake_set", (500i128,));
    assert_eq!(emitted_count(&env, &expected), 1);
}
