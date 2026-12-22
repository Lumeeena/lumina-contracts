// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Per-admin proposal rate limit (#426).
//!
//! Governance sets `limit` proposals per `window` ledgers with
//! `propose_set_proposal_rate_limit`. Each admin has their own fixed window:
//! the `limit + 1`th proposal inside it fails with `RegistrationRateLimited`,
//! other admins are unaffected, and the window resets once `window` ledgers
//! have passed since it opened. The error is code 24, shared with the
//! registration limit, because the error enum is at Soroban's 50-variant cap. The counter's TTL is extended on every write so it
//! stays loadable past the window.

use lumina_registry::{
    LuminaRegistry, LuminaRegistryClient, ProposalRateKey, RegistrationWindow, RegistryError,
    PROPOSAL_WINDOW_TTL_EXTEND_TO, TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Events, Ledger},
    Address, Env, Symbol, TryFromVal,
};

/// Long enough for the window to outlive the counter's TTL threshold, so the
/// reset write has to extend it again.
const LONG_WINDOW: u32 = 3_000_000;

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        // New entries start well under the counter's TTL policy
        // (`PROPOSAL_WINDOW_TTL_EXTEND_TO`), which must fit under the maximum.
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = 6_000_000;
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

fn set_proposal_rate_limit(
    env: &Env,
    client: &LuminaRegistryClient,
    admin: &Address,
    limit: u32,
    window: u32,
) {
    let pid = client.propose_set_proposal_rate_limit(admin, &limit, &window);
    pass_proposal(env, client, admin, pid);
}

/// A cheap proposal that is valid at any time.
fn propose(client: &LuminaRegistryClient, admin: &Address) -> Result<u32, RegistryError> {
    match client.try_propose_set_paused(admin, &false) {
        Ok(Ok(pid)) => Ok(pid),
        Err(Ok(error)) => Err(error),
        other => panic!("unexpected result {other:?}"),
    }
}

fn window_of(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> RegistrationWindow {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get(&ProposalRateKey::ProposalWindow(admin.clone()))
            .expect("the admin has a proposal window")
    })
}

fn window_ttl(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&ProposalRateKey::ProposalWindow(admin.clone()))
    })
}

#[test]
fn proposals_are_unlimited_by_default() {
    let (_env, client, admin) = setup();
    for _ in 0..5 {
        assert!(propose(&client, &admin).is_ok());
    }
}

#[test]
fn the_proposal_past_the_limit_is_rejected() {
    let (env, client, admin) = setup();
    set_proposal_rate_limit(&env, &client, &admin, 2, 100);

    assert!(propose(&client, &admin).is_ok());
    let last = propose(&client, &admin).expect("the limit allows two");
    assert_eq!(
        propose(&client, &admin),
        Err(RegistryError::RegistrationRateLimited)
    );
    // The refused proposal was not stored.
    assert_eq!(
        client.try_get_proposal(&(last + 1)),
        Err(Ok(RegistryError::ProposalNotFound)),
    );

    // Every propose_* entrypoint counts, not only the one used above.
    assert_eq!(
        client.try_propose_set_proposal_rate_limit(&admin, &0, &0),
        Err(Ok(RegistryError::RegistrationRateLimited)),
    );
}

#[test]
fn the_limit_is_per_admin() {
    let (env, client, admin) = setup();
    let other = Address::generate(&env);
    let pid = client.propose_add_admin(&admin, &other);
    pass_proposal(&env, &client, &admin, pid);
    set_proposal_rate_limit(&env, &client, &admin, 1, 100);

    assert!(propose(&client, &admin).is_ok());
    assert_eq!(
        propose(&client, &admin),
        Err(RegistryError::RegistrationRateLimited)
    );

    // One admin hitting the limit does not stop the others.
    assert!(propose(&client, &other).is_ok());
}

#[test]
fn the_window_resets_after_it_elapses() {
    let (env, client, admin) = setup();
    set_proposal_rate_limit(&env, &client, &admin, 1, 100);

    assert!(propose(&client, &admin).is_ok());
    advance_ledger(&env, 99);
    assert_eq!(
        propose(&client, &admin),
        Err(RegistryError::RegistrationRateLimited)
    );

    advance_ledger(&env, 1);
    assert!(propose(&client, &admin).is_ok());
    let window = window_of(&env, &client, &admin);
    assert_eq!(window.started_at, env.ledger().sequence());
    assert_eq!(window.count, 1);
}

#[test]
fn the_counter_ttl_is_extended_when_the_window_resets() {
    let (env, client, admin) = setup();
    set_proposal_rate_limit(&env, &client, &admin, 1, LONG_WINDOW);

    assert!(propose(&client, &admin).is_ok());
    assert!(window_ttl(&env, &client, &admin) >= PROPOSAL_WINDOW_TTL_EXTEND_TO - 1);

    // Nothing extends the instance, so keep it alive across the long window;
    // this test is about the counter's own TTL.
    env.as_contract(&client.address, || {
        let max = env.storage().max_ttl();
        env.storage().instance().extend_ttl(max, max);
    });

    // By the end of the window the counter has used up most of its TTL...
    advance_ledger(&env, LONG_WINDOW);
    let decayed = window_ttl(&env, &client, &admin);
    assert!(decayed < PROPOSAL_WINDOW_TTL_EXTEND_TO - LONG_WINDOW + 1);

    // ...and the write that opens the new window extends it again.
    assert!(propose(&client, &admin).is_ok());
    assert!(window_ttl(&env, &client, &admin) >= PROPOSAL_WINDOW_TTL_EXTEND_TO - 1);
    assert_eq!(window_of(&env, &client, &admin).count, 1);
}

#[test]
fn a_zero_limit_disables_it_again() {
    let (env, client, admin) = setup();
    set_proposal_rate_limit(&env, &client, &admin, 2, 100);
    // Two proposals in the window: the one disabling the limit, and one spare.
    set_proposal_rate_limit(&env, &client, &admin, 0, 0);

    for _ in 0..5 {
        assert!(propose(&client, &admin).is_ok());
    }
}

#[test]
fn an_invalid_configuration_is_rejected() {
    let (env, client, admin) = setup();
    assert_eq!(
        client.try_propose_set_proposal_rate_limit(&admin, &1, &0),
        Err(Ok(RegistryError::InvalidRateLimit)),
    );
    let too_long = env.storage().max_ttl() + 1;
    assert_eq!(
        client.try_propose_set_proposal_rate_limit(&admin, &1, &too_long),
        Err(Ok(RegistryError::InvalidRateLimit)),
    );
}

#[test]
fn only_an_admin_can_propose_a_limit() {
    let (env, client, _admin) = setup();
    let stranger = Address::generate(&env);
    assert_eq!(
        client.try_propose_set_proposal_rate_limit(&stranger, &1, &100),
        Err(Ok(RegistryError::NotAdmin)),
    );
}

#[test]
fn proposal_rate_limit_changed_event_payload() {
    let (env, client, admin) = setup();
    let pid = client.propose_set_proposal_rate_limit(&admin, &3, &250);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);

    let topic = Symbol::new(&env, "proposal_rate_limit_changed");
    let payloads: std::vec::Vec<(u32, u32)> = env
        .events()
        .all()
        .iter()
        .filter(|(emitter, topics, _)| {
            *emitter == client.address
                && topics.len() == 1
                && topics
                    .get(0)
                    .and_then(|t| Symbol::try_from_val(&env, &t).ok())
                    == Some(topic.clone())
        })
        .map(|(_, _, data)| <(u32, u32)>::try_from_val(&env, &data).unwrap())
        .collect();
    assert_eq!(payloads, [(3, 250)]);
}
