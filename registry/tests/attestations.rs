// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Third-party attestations.

mod common;

use common::*;

#[test]
fn multiple_parties_can_attest_to_the_same_registration() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);

    let alice = Address::generate(&env);
    let bob = Address::generate(&env);
    let carol = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));
    client.attest(&bob, &target, &String::from_str(&env, "used in production"));
    client.attest(
        &carol,
        &target,
        &String::from_str(&env, "independent review"),
    );

    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 3);

    // Every attester's identity is recorded — the claim is attributable,
    // not anonymous.
    assert!(attestations.iter().any(|a| a.attester == alice));
    assert!(attestations.iter().any(|a| a.attester == bob));
    assert!(attestations.iter().any(|a| a.attester == carol));
}

#[test]
fn attestation_records_the_attester_label_and_ledger() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    let before = env.ledger().sequence();
    client.attest(&alice, &target, &String::from_str(&env, "audited by acme"));

    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 1);
    let attestation = attestations.get(0).unwrap();
    assert_eq!(attestation.attester, alice);
    assert_eq!(attestation.label, String::from_str(&env, "audited by acme"));
    assert_eq!(attestation.created_at, before);
}

#[test]
fn attestations_are_kept_in_the_order_they_were_made() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "first"));
    advance_ledger(&env, 5);
    client.attest(&bob, &target, &String::from_str(&env, "second"));

    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.get(0).unwrap().attester, alice);
    assert_eq!(attestations.get(1).unwrap().attester, bob);
}

#[test]
fn attesting_twice_updates_rather_than_duplicating() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "preliminary"));
    advance_ledger(&env, 100);
    client.attest(&alice, &target, &String::from_str(&env, "final audit"));

    // One entry, not two, and the stale label is gone.
    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 1);
    assert_eq!(
        attestations.get(0).unwrap().label,
        String::from_str(&env, "final audit")
    );
}

#[test]
fn an_attester_can_revoke_their_own_attestation() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));
    client.attest(&bob, &target, &String::from_str(&env, "audited too"));

    // Returns the number remaining.
    assert_eq!(client.revoke_attestation(&alice, &target), 1);

    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 1);
    // Only Alice's is gone; Bob's is untouched.
    assert_eq!(attestations.get(0).unwrap().attester, bob);
}

#[test]
fn revoking_removes_only_the_callers_own_attestation() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);
    let carol = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "a"));
    client.attest(&bob, &target, &String::from_str(&env, "b"));
    client.attest(&carol, &target, &String::from_str(&env, "c"));

    // Bob revokes; Alice's and Carol's must both survive.
    assert_eq!(client.revoke_attestation(&bob, &target), 2);

    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 2);
    assert!(attestations.iter().any(|a| a.attester == alice));
    assert!(attestations.iter().any(|a| a.attester == carol));
    assert!(!attestations.iter().any(|a| a.attester == bob));
}

#[test]
fn a_caller_cannot_revoke_someone_elses_attestation() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);
    let mallory = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));

    // Mallory has no attestation of her own to revoke.
    assert_eq!(
        client.try_revoke_attestation(&mallory, &target),
        Err(Ok(RegistryError::AttestationNotFound)),
    );

    // Alice's attestation is untouched by the attempt.
    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 1);
    assert_eq!(attestations.get(0).unwrap().attester, alice);
}

#[test]
fn neither_an_admin_nor_the_owner_can_revoke_another_partys_attestation() {
    let (env, client, admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));

    // Privilege confers no standing here: the governance admin set and the
    // registration's owner are both refused, because the record is keyed
    // to the attester and only the attester can withdraw it.
    assert_eq!(
        client.try_revoke_attestation(&admin, &target),
        Err(Ok(RegistryError::AttestationNotFound)),
    );
    assert_eq!(
        client.try_revoke_attestation(&owner, &target),
        Err(Ok(RegistryError::AttestationNotFound)),
    );

    assert_eq!(client.get_attestations(&target).len(), 1);
    assert_eq!(
        client.get_attestations(&target).get(0).unwrap().attester,
        alice
    );
}

#[test]
fn attesting_is_rejected_for_an_unregistered_contract() {
    let (env, client, _admin) = setup();
    let alice = Address::generate(&env);
    let unregistered = Address::generate(&env);

    assert_eq!(
        client.try_attest(&alice, &unregistered, &String::from_str(&env, "audited")),
        Err(Ok(RegistryError::ContractNotFound)),
    );
    assert_eq!(
        client.try_revoke_attestation(&alice, &unregistered),
        Err(Ok(RegistryError::ContractNotFound)),
    );
}

#[test]
fn attestation_labels_are_length_bounded() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    // Empty labels carry no claim but still cost storage.
    assert_eq!(
        client.try_attest(&alice, &target, &String::from_str(&env, "")),
        Err(Ok(RegistryError::InvalidAttestation)),
    );

    // At the limit: accepted.
    let at_limit = "a".repeat(MAX_ATTESTATION_LABEL_LEN as usize);
    client.attest(&alice, &target, &String::from_str(&env, &at_limit));
    assert_eq!(client.get_attestations(&target).len(), 1);

    // One byte over: rejected.
    let over_limit = "a".repeat(MAX_ATTESTATION_LABEL_LEN as usize + 1);
    let bob = Address::generate(&env);
    assert_eq!(
        client.try_attest(&bob, &target, &String::from_str(&env, &over_limit)),
        Err(Ok(RegistryError::InvalidAttestation)),
    );

    // The rejected attestation left nothing behind.
    let attestations = client.get_attestations(&target);
    assert_eq!(attestations.len(), 1);
    assert_eq!(attestations.get(0).unwrap().attester, alice);
}

#[test]
fn the_number_of_attestations_per_registration_is_bounded() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);

    for i in 0..MAX_ATTESTATIONS_PER_CONTRACT {
        client.attest(
            &Address::generate(&env),
            &target,
            &String::from_str(&env, "audited"),
        );
        // Keep labels distinct from the counter for clarity if it ever fails.
        let _ = i;
    }
    assert_eq!(
        client.get_attestations(&target).len(),
        MAX_ATTESTATIONS_PER_CONTRACT
    );

    // The next distinct attester is refused: the list cannot grow without
    // bound, so a reader's cost stays fixed.
    let overflow = Address::generate(&env);
    assert_eq!(
        client.try_attest(&overflow, &target, &String::from_str(&env, "audited")),
        Err(Ok(RegistryError::InvalidAttestation)),
    );
    assert_eq!(
        client.get_attestations(&target).len(),
        MAX_ATTESTATIONS_PER_CONTRACT
    );

    // An existing attester can still revise their own label at the cap,
    // since that replaces rather than appends.
    let first = client.get_attestations(&target).get(0).unwrap().attester;
    client.attest(&first, &target, &String::from_str(&env, "revised"));
    assert_eq!(
        client.get_attestations(&target).len(),
        MAX_ATTESTATIONS_PER_CONTRACT
    );

    // And revoking frees a slot again.
    client.revoke_attestation(&first, &target);
    client.attest(&overflow, &target, &String::from_str(&env, "audited"));
    assert_eq!(
        client.get_attestations(&target).len(),
        MAX_ATTESTATIONS_PER_CONTRACT
    );
}

#[test]
fn attestations_are_scoped_to_one_registration() {
    let (env, client, _admin) = setup();
    let alice = Address::generate(&env);
    let first = register_for(&env, &client, &alice);
    let second = register_for(&env, &client, &alice);

    client.attest(&alice, &first, &String::from_str(&env, "audited"));
    client.attest(&alice, &second, &String::from_str(&env, "audited"));

    // Same attester, two registrations, one entry each.
    assert_eq!(client.get_attestations(&first).len(), 1);
    assert_eq!(client.get_attestations(&second).len(), 1);

    client.revoke_attestation(&alice, &first);
    assert_eq!(client.get_attestations(&first).len(), 0);
    // Revoking on one registration leaves the other alone.
    assert_eq!(client.get_attestations(&second).len(), 1);
}

#[test]
fn a_registration_with_no_attestations_reports_an_empty_list() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    assert_eq!(client.get_attestations(&target).len(), 0);

    // Unregistered addresses read as empty too, mirroring `get_tags`.
    assert_eq!(client.get_attestations(&Address::generate(&env)).len(), 0);
}

#[test]
fn attesting_does_not_affect_governance_only_verification() {
    let (env, client, admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);

    // Attestation is not verification, in either direction.
    client.attest(&alice, &target, &String::from_str(&env, "audited"));
    client.attest(&bob, &target, &String::from_str(&env, "audited"));
    assert!(!client.is_verified(&target));
    assert!(!client.get_reputation(&target).verified);

    // Verified statistics do not move either: attestations are not an
    // input to the verified signal.
    let stats = client.get_registry_stats();
    assert_eq!(stats.verified_count, 0);

    // Only governance can set it, and it still goes through the proposal
    // flow rather than being implied by the attestations.
    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);
    assert!(client.is_verified(&target));
    assert_eq!(client.get_registry_stats().verified_count, 1);
    assert_eq!(client.get_attestations(&target).len(), 2);
}

#[test]
fn attesting_does_not_grant_verification_or_privilege_to_the_attester() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));

    // The attester gained nothing: still not verified, and still not an
    // admin, so it cannot propose governance actions.
    assert!(!client.is_verified(&target));
    assert!(!client.get_admins().contains(&alice));
    assert_eq!(
        client.try_propose_set_verified(&alice, &target, &true),
        Err(Ok(RegistryError::NotAdmin)),
    );

    // And it is not the registration's owner, so owner-gated actions
    // remain closed to it.
    assert_ne!(alice, owner);
    assert_eq!(
        client.try_update_metadata(
            &alice,
            &target,
            &String::from_str(&env, "x"),
            &String::from_str(&env, "y")
        ),
        Err(Ok(RegistryError::NotOwner)),
    );
}

#[test]
fn deregistering_removes_the_registrations_attestations() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let alice = Address::generate(&env);

    client.attest(&alice, &target, &String::from_str(&env, "audited"));
    assert_eq!(client.get_attestations(&target).len(), 1);

    client.deactivate(&owner, &target);
    client.deregister(&owner, &target);

    // Opinions about a registration that no longer exists are cleared, so
    // a later re-registration does not inherit them.
    assert!(!client.is_registered(&target));
    assert_eq!(client.get_attestations(&target).len(), 0);

    let fresh = register_for(&env, &client, &owner);
    assert_eq!(client.get_attestations(&fresh).len(), 0);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn attest_without_attester_signature_panics() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let label = String::from_str(&env, "trustworthy");
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "attest",
            args: (attester.clone(), target.clone(), label.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.attest(&attester, &target, &label);
}

/// Regression: #328 — only the attester may withdraw their own attestation.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn revoke_attestation_without_attester_signature_panics() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let label = String::from_str(&env, "trustworthy");
    client.attest(&attester, &target, &label);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "revoke_attestation",
            args: (attester.clone(), target.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.revoke_attestation(&attester, &target);
}

#[test]
fn test_invalid_attestation_empty_label() {
    // #282: InvalidAttestation — empty label
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let result = client.try_attest(&attester, &target, &String::from_str(&env, ""));
    assert_eq!(result, Err(Ok(RegistryError::InvalidAttestation)));
}

#[test]
fn test_attestation_not_found_on_revoke() {
    // #283: AttestationNotFound — revoking an attestation that doesn't exist
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let attester = Address::generate(&env);
    let result = client.try_revoke_attestation(&attester, &target);
    assert_eq!(result, Err(Ok(RegistryError::AttestationNotFound)));
}
