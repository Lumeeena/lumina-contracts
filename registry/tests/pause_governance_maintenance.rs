// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! The pause must never take away the registry's ability to recover (#475).
//!
//! `execute_proposal` is already pinned as pause-exempt, but an unpause can
//! never even reach execution unless proposing and approving also work under
//! the pause. The same holds for the permissionless maintenance entrypoints —
//! `prune_category`, `prune_all_contracts`, and
//! `forfeit_stale_proposal_deposit` — which must keep tidying state during a
//! long incident exactly as they do normally.
//!
//! These tests pause the registry and then run each of those entrypoints in
//! that state. If any of them starts returning `Paused` — leaving a pause
//! with no exit path — these tests fail.

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, PROPOSAL_EXPIRY_LEDGERS,
    TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token, Address, Env, String, Vec,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address, Address) {
    let env = Env::default();
    // The non-root variant keeps the constructor's admin auth and the
    // registry-contract-as-payer token transfers (deposit escrow, refund,
    // forfeit) mockable in one mode for the whole file.
    env.mock_all_auths_allowing_non_root_auth();
    env.ledger().with_mut(|info| {
        // Generous TTLs: this file advances the ledger past the timelock and
        // the proposal-deposit forfeit window within a single test.
        info.min_persistent_entry_ttl = PROPOSAL_EXPIRY_LEDGERS + TIMELOCK_LEDGERS * 4;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = PROPOSAL_EXPIRY_LEDGERS * 2;
    });
    let admin = Address::generate(&env);
    let registry_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry_id);
    let registry_address = registry_id.clone();
    (env, client, admin, registry_address)
}

/// Balance of the registry contract itself, which is where proposal-deposit
/// escrow sits.
fn registry_balance(env: &Env, registry_address: &Address, token_id: &Address) -> i128 {
    token::Client::new(env, token_id).balance(registry_address)
}

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

fn execute(env: &Env, client: &LuminaRegistryClient, admin: &Address, proposal: u32) {
    client.approve_proposal(admin, &proposal);
    advance(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &proposal);
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Under pause"),
        &String::from_str(env, "Governance recovery test"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

fn open_staking(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> (Address, Address) {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let pid = client.propose_configure_staking(admin, &token_id, &treasury);
    execute(env, client, admin, pid);
    (token_id, treasury)
}

// ─── The full unpause flow runs entirely while paused ────────────────────────

/// Pause the registry, then propose, approve, wait out the timelock, and
/// execute an unpause — every step taken while the pause flag is set. The
/// registration that lands at the end proves the pause was real during the
/// flow and is fully lifted after it.
#[test]
fn unpause_flow_works_entirely_while_paused() {
    let (env, client, admin, _registry) = setup();

    // Pause via governance.
    let pause_pid = client.propose_set_paused(&admin, &true);
    execute(&env, &client, &admin, pause_pid);

    // The registry is now paused: new registrations are refused...
    let target = Address::generate(&env);
    assert_eq!(
        client.try_register_contract(
            &Address::generate(&env),
            &target,
            &String::from_str(&env, "Under pause"),
            &String::from_str(&env, "Governance recovery test"),
            &Vec::from_slice(&env, &[Category::Infrastructure]),
        ),
        Err(Ok(RegistryError::Paused)),
    );
    assert!(!client.is_registered(&target));

    // ...but propose, approve, and execute all still work under the pause.
    let unpause_pid = client.propose_set_paused(&admin, &false);
    client.approve_proposal(&admin, &unpause_pid);
    advance(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &unpause_pid);

    // The pause is lifted: writes flow again.
    let (owner2, target2) = register(&env, &client);
    assert!(client.is_registered(&target2));
    assert_eq!(client.get_contract_profile(&target2).entry.owner, owner2);
}

// ─── Maintenance entrypoints stay open while paused ─────────────────────────

/// Both prune entrypoints run under the pause. They remove nothing while every
/// indexed entry still loads, which is exactly their documented idempotent
/// behaviour — what is pinned here is that neither returns `Paused`.
#[test]
fn prune_entrypoints_work_while_paused() {
    let (env, client, admin, _registry) = setup();
    let (_owner, _target) = register(&env, &client);

    let pause_pid = client.propose_set_paused(&admin, &true);
    execute(&env, &client, &admin, pause_pid);

    assert_eq!(client.prune_category(&Category::Infrastructure), 0);
    assert_eq!(client.prune_all_contracts(), 0);
}

/// `forfeit_stale_proposal_deposit` runs under the pause once its window has
/// elapsed. Staking is configured, a deposit is set, and an admin proposal is
/// left unexecuted; after the expiry window the deposit moves to the treasury
/// with the registry paused throughout.
#[test]
fn forfeit_stale_proposal_deposit_works_while_paused() {
    let (env, client, admin, registry) = setup();
    let (token_id, treasury) = open_staking(&env, &client, &admin);

    // Governance sets a proposal deposit; the proposer is funded to pay it.
    token::StellarAssetClient::new(&env, &token_id).mint(&admin, &10_000);
    let deposit_pid = client.propose_set_proposal_deposit(&admin, &500);
    execute(&env, &client, &admin, deposit_pid);
    assert_eq!(client.get_proposal_deposit(), 500);

    // An admin proposal opened now escrows 500 from the proposer and is never
    // executed, so its deposit becomes forfeitable once stale. It must be a
    // change that would otherwise be valid, so the escrow is what keeps it
    // alive rather than proposal-time validation.
    let (owner, target) = register(&env, &client);
    let _ = owner;
    let stale_pid = client.propose_set_verified(&admin, &target, &true);
    assert_eq!(registry_balance(&env, &registry, &token_id), 500);

    // Pause the registry before the forfeit window elapses.
    let pause_pid = client.propose_set_paused(&admin, &true);
    execute(&env, &client, &admin, pause_pid);

    // Not yet stale: forfeit is refused for the contractual reason, never Paused.
    assert_eq!(
        client.try_forfeit_stale_proposal_deposit(&stale_pid),
        Err(Ok(RegistryError::ProposalDepositNotForfeitable)),
    );

    // Stale: the deposit is forfeited to the treasury under the pause.
    advance(&env, PROPOSAL_EXPIRY_LEDGERS);
    client.forfeit_stale_proposal_deposit(&stale_pid);
    assert_eq!(token::Client::new(&env, &token_id).balance(&treasury), 500);
}
