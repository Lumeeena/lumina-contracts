// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Coverage for `revoke_approval`: an admin withdraws an approval before the
//! proposal executes, and readiness is reset when the weight drops below the
//! threshold.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{Address, Env};

use lumina_registry::{LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS};

/// Registry with one admin `a` (threshold 1).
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

fn advance_ledger(env: &Env, n: u32) {
    let seq = env.ledger().sequence();
    env.ledger().set_sequence_number(seq + n);
}

/// Add `new_admin` via proposal, using only `admin`'s approval (threshold 1).
fn add_admin(env: &Env, client: &LuminaRegistryClient, admin: &Address, new_admin: &Address) {
    let pid = client.propose_add_admin(admin, new_admin);
    client.approve_proposal(admin, &pid);
    advance_ledger(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

/// Two admins with threshold 2. Returns `(a, b)`.
fn two_admin_registry() -> (Env, LuminaRegistryClient<'static>, Address, Address) {
    let (env, client, a) = setup();
    let b = Address::generate(&env);
    add_admin(&env, &client, &a, &b);

    let pid = client.propose_change_threshold(&a, &2);
    client.approve_proposal(&a, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a, &pid);

    (env, client, a, b)
}

/// Revoking an approval that drops the weight below the threshold resets the
/// proposal's readiness, so the timelock cannot be used on the old ready_at.
#[test]
fn revoke_below_threshold_resets_readiness() {
    let (env, client, a, b) = two_admin_registry();
    let new_admin = Address::generate(&env);
    let pid = client.propose_add_admin(&a, &new_admin);

    client.approve_proposal(&a, &pid);
    client.approve_proposal(&b, &pid);
    assert_ne!(client.get_proposal(&pid).ready_at, u32::MAX);

    client.revoke_approval(&b, &pid);

    let proposal = client.get_proposal(&pid);
    assert_eq!(proposal.approvals.len(), 1);
    assert_eq!(proposal.ready_at, u32::MAX);

    advance_ledger(&env, TIMELOCK_LEDGERS);
    assert_eq!(
        client.try_execute_proposal(&a, &pid),
        Err(Ok(RegistryError::ThresholdNotMet))
    );

    // Re-approving restarts the timelock from the new approval.
    client.approve_proposal(&b, &pid);
    assert_ne!(client.get_proposal(&pid).ready_at, u32::MAX);
}

/// Revoking an approval that is not in the list returns `InvalidInput`.
#[test]
fn revoke_without_approval_is_rejected() {
    let (env, client, a, b) = two_admin_registry();
    let new_admin = Address::generate(&env);
    let pid = client.propose_add_admin(&a, &new_admin);

    assert_eq!(
        client.try_revoke_approval(&b, &pid),
        Err(Ok(RegistryError::InvalidInput))
    );
}

/// An executed proposal can no longer be revoked.
#[test]
fn revoke_after_execution_is_rejected() {
    let (env, client, a) = setup();
    let new_admin = Address::generate(&env);
    let pid = client.propose_add_admin(&a, &new_admin);
    client.approve_proposal(&a, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a, &pid);

    assert_eq!(
        client.try_revoke_approval(&a, &pid),
        Err(Ok(RegistryError::AlreadyExecuted))
    );
}
