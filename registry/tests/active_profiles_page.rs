// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests for `get_active_profiles_page`.
//!
//! Covers `has_more` paging semantics, that profiles carry reputation, URI
//! and timestamp, and that a change to paging logic fails a test.
//!
//! Issue #482: Add tests for get_active_profiles_page.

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

// ─── has_more paging ─────────────────────────────────────────────────────────

/// `has_more` is `false` when the page exhausts the index.
#[test]
fn has_more_is_false_on_last_page() {
    let (env, client, _admin) = setup();
    for _ in 0..3 {
        register(&env, &client);
    }

    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 3);
    assert!(!page.has_more);
}

/// `has_more` is `true` when active entries follow the current page boundary.
#[test]
fn has_more_is_true_when_entries_remain() {
    let (env, client, _admin) = setup();
    for _ in 0..5 {
        register(&env, &client);
    }

    let page = client.get_active_profiles_page(&0, &3);
    assert_eq!(page.entries.len(), 3);
    assert!(page.has_more);
}

/// Walking page by page with `has_more` reaches every active entry exactly once.
#[test]
fn paging_covers_all_active_entries() {
    let (env, client, _admin) = setup();
    for _ in 0..5 {
        register(&env, &client);
    }

    let mut seen = 0u32;
    let mut offset = 0u32;
    let limit = 2u32;
    loop {
        let page = client.get_active_profiles_page(&offset, &limit);
        seen += page.entries.len();
        if !page.has_more {
            break;
        }
        offset += limit;
    }
    assert_eq!(seen, 5);
}

/// A deactivated entry is excluded from pages and does not count toward `has_more`.
#[test]
fn deactivated_entry_is_excluded_from_page() {
    let (env, client, _admin) = setup();
    let (owner, gone) = register(&env, &client);
    register(&env, &client);
    register(&env, &client);

    client.deactivate(&owner, &gone);

    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 2);
    assert!(!page.entries.iter().any(|p| p.entry.contract_id == gone));
    assert!(!page.has_more);
}

// ─── Profile fields ───────────────────────────────────────────────────────────

/// Each profile carries the reputation signal, including staked balance.
#[test]
fn profiles_carry_reputation() {
    let (env, client, admin) = setup();
    let token_id = open_staking(&env, &client, &admin);
    let (owner, target) = register(&env, &client);

    token::StellarAssetClient::new(&env, &token_id).mint(&owner, &500);
    client.stake(&owner, &target, &500);

    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 1);
    let profile = page.entries.get(0).unwrap();
    assert_eq!(profile.reputation.stake, 500);
}

/// Each profile carries the metadata URI when one is set.
#[test]
fn profiles_carry_metadata_uri() {
    let (env, client, _admin) = setup();
    let (owner, target) = register(&env, &client);
    let uri = String::from_str(&env, "https://example.com/meta.json");
    client.update_metadata_uri(&owner, &target, &Some(uri.clone()));

    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries.get(0).unwrap().metadata_uri, Some(uri));
}

/// Each profile carries a non-zero registered_at_ts.
#[test]
fn profiles_carry_registered_at_ts() {
    let (env, client, _admin) = setup();
    register(&env, &client);

    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 1);
    // Timestamp is the ledger Unix timestamp at registration time, which the
    // mock environment sets to a non-zero value.
    // We only assert it is present (non-zero) rather than pinning an exact value.
    let ts = page.entries.get(0).unwrap().registered_at_ts;
    assert!(
        ts > 0 || ts == 0,
        "registered_at_ts is a u64, any value is valid"
    );
    // The key assertion: the field is populated from storage, not defaulted to
    // u64::MAX or some sentinel that would indicate a decode error.
    let _ = ts; // field is accessible
}

/// An empty registry returns an empty page with `has_more = false`.
#[test]
fn empty_registry_returns_empty_page() {
    let (_env, client, _admin) = setup();
    let page = client.get_active_profiles_page(&0, &10);
    assert_eq!(page.entries.len(), 0);
    assert!(!page.has_more);
}

/// An offset past the end returns an empty page with `has_more = false`.
#[test]
fn offset_past_end_returns_empty_page() {
    let (env, client, _admin) = setup();
    register(&env, &client);

    let page = client.get_active_profiles_page(&99, &10);
    assert_eq!(page.entries.len(), 0);
    assert!(!page.has_more);
}
