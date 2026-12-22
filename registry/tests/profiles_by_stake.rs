// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests for `get_active_profiles_by_stake`.
//!
//! Covers ordering by stake (descending, ties by registration order), paging,
//! and agreement with the contract-entry variant `get_active_contracts_by_stake`.
//! A change to its paging behaviour fails a test.
//!
//! Issue #484: Add tests for get_active_profiles_by_stake.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{token, Address, Env, String, Vec};

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 4;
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

/// Mint `amount` of the stake token to `owner` and stake it on `target`.
fn stake(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    owner: &Address,
    target: &Address,
    amount: i128,
) {
    token::StellarAssetClient::new(env, token_id).mint(owner, &amount);
    client.stake(owner, target, &amount);
}

// ─── Ordering ────────────────────────────────────────────────────────────────

/// Profiles come back ordered by staked amount, highest first.
#[test]
fn profiles_are_ordered_by_stake_descending() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    let (o1, t1) = register(&env, &client);
    let (o2, t2) = register(&env, &client);
    let (o3, t3) = register(&env, &client);

    stake(&env, &client, &token_id, &o1, &t1, 100);
    stake(&env, &client, &token_id, &o2, &t2, 300);
    stake(&env, &client, &token_id, &o3, &t3, 200);

    let page = client.get_active_profiles_by_stake(&0, &10);
    assert_eq!(page.entries.len(), 3);
    assert_eq!(page.entries.get(0).unwrap().entry.contract_id, t2);
    assert_eq!(page.entries.get(1).unwrap().entry.contract_id, t3);
    assert_eq!(page.entries.get(2).unwrap().entry.contract_id, t1);
    assert!(!page.has_more);
}

/// Equal stakes keep registration order: the earlier registration sorts first.
#[test]
fn equal_stakes_break_ties_by_registration_order() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    let (o1, t1) = register(&env, &client);
    let (o2, t2) = register(&env, &client);
    let (_o3, t3) = register(&env, &client); // unstaked: sorts last

    stake(&env, &client, &token_id, &o2, &t2, 100);
    stake(&env, &client, &token_id, &o1, &t1, 100);

    let page = client.get_active_profiles_by_stake(&0, &10);
    assert_eq!(page.entries.len(), 3);
    assert_eq!(page.entries.get(0).unwrap().entry.contract_id, t1);
    assert_eq!(page.entries.get(1).unwrap().entry.contract_id, t2);
    assert_eq!(page.entries.get(2).unwrap().entry.contract_id, t3);
}

/// Unstaked profiles sort after every staked one.
#[test]
fn unstaked_profiles_sort_last() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    let (_o1, unstaked) = register(&env, &client);
    let (o2, staked) = register(&env, &client);
    stake(&env, &client, &token_id, &o2, &staked, 1);

    let page = client.get_active_profiles_by_stake(&0, &10);
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.entries.get(0).unwrap().entry.contract_id, staked);
    assert_eq!(page.entries.get(1).unwrap().entry.contract_id, unstaked);
}

/// Each profile carries its stake in `reputation.stake`.
#[test]
fn profile_reputation_carries_the_stake() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    let (owner, target) = register(&env, &client);
    stake(&env, &client, &token_id, &owner, &target, 777);

    let page = client.get_active_profiles_by_stake(&0, &10);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries.get(0).unwrap().reputation.stake, 777);
}

// ─── Paging ──────────────────────────────────────────────────────────────────

/// `has_more` is set correctly and offset paging covers every profile once.
#[test]
fn paging_covers_all_profiles() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    for i in 0..5 {
        let (owner, target) = register(&env, &client);
        stake(
            &env,
            &client,
            &token_id,
            &owner,
            &target,
            (i as i128 + 1) * 10,
        );
    }

    let mut seen = 0u32;
    let mut offset = 0u32;
    let limit = 2u32;
    loop {
        let page = client.get_active_profiles_by_stake(&offset, &limit);
        seen += page.entries.len();
        if !page.has_more {
            break;
        }
        offset += limit;
    }
    assert_eq!(seen, 5);
}

/// An offset past the end returns an empty page with `has_more = false`.
#[test]
fn offset_past_end_returns_empty_page() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);
    let (owner, target) = register(&env, &client);
    stake(&env, &client, &token_id, &owner, &target, 10);

    let page = client.get_active_profiles_by_stake(&99, &10);
    assert_eq!(page.entries.len(), 0);
    assert!(!page.has_more);
}

// ─── Agreement with the contract-entry variant ───────────────────────────────

/// `get_active_profiles_by_stake` orders entries identically to
/// `get_active_contracts_by_stake`; only the payload differs.
#[test]
fn agrees_with_contracts_by_stake_ordering() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);

    let (o1, t1) = register(&env, &client);
    let (o2, t2) = register(&env, &client);
    let (o3, t3) = register(&env, &client);
    let (_o4, _t4) = register(&env, &client); // unstaked

    stake(&env, &client, &token_id, &o1, &t1, 50);
    stake(&env, &client, &token_id, &o2, &t2, 50); // tie with t1
    stake(&env, &client, &token_id, &o3, &t3, 200);
    // _t4 unstaked

    let profiles = client.get_active_profiles_by_stake(&0, &10);
    let entries = client.get_active_contracts_by_stake(&0, &10);

    assert_eq!(profiles.entries.len(), entries.entries.len());
    for i in 0..profiles.entries.len() {
        assert_eq!(
            profiles.entries.get(i).unwrap().entry.contract_id,
            entries.entries.get(i).unwrap().contract_id
        );
    }
}
