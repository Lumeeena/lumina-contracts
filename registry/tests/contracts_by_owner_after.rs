// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests for `get_contracts_by_owner_after`.
//!
//! Covers cursor walking per owner (including deactivated entries, matching
//! the management-view semantics of `get_contracts_by_owner`) and cursor
//! isolation between owners. A change to its paging behaviour fails a test.
//!
//! Issue #485: Add tests for get_contracts_by_owner_after.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{Address, Env, String, Vec};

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

fn register_for(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> Address {
    let target = Address::generate(env);
    let mut cats = Vec::new(env);
    cats.push_back(Category::Infrastructure);
    client.register_contract(
        owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &cats,
    );
    target
}

// ─── Cursor walking per owner ────────────────────────────────────────────────

/// Walking an owner's index with `None` then each page's last `contract_id`
/// visits every registration they own exactly once, in order.
#[test]
fn cursor_walk_covers_owner_entries_in_order() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let mut expected = Vec::new(&env);
    for _ in 0..4 {
        expected.push_back(register_for(&env, &client, &owner));
    }

    let mut seen = Vec::new(&env);
    let mut cursor = None;
    loop {
        let page = client.get_contracts_by_owner_after(&owner, &cursor, &2);
        if page.is_empty() {
            break;
        }
        let last = page.get(page.len() - 1).unwrap().contract_id.clone();
        for entry in page.iter() {
            seen.push_back(entry.contract_id);
        }
        cursor = Some(last);
    }

    assert_eq!(seen, expected);
}

/// Unlike the active-only views, the owner listing includes deactivated
/// entries — it is a management view.
#[test]
fn deactivated_entries_are_included() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let a = register_for(&env, &client, &owner);
    let gone = register_for(&env, &client, &owner);
    let c = register_for(&env, &client, &owner);

    client.deactivate(&owner, &gone);

    let page = client.get_contracts_by_owner_after(&owner, &None, &10);
    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap().contract_id, a);
    assert_eq!(page.get(1).unwrap().contract_id, gone);
    assert_eq!(page.get(2).unwrap().contract_id, c);
}

/// Entries owned by someone else never appear in this owner's pages.
#[test]
fn other_owners_entries_are_excluded() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let other = Address::generate(&env);

    let mine = register_for(&env, &client, &owner);
    register_for(&env, &client, &other);
    register_for(&env, &client, &other);
    let mine2 = register_for(&env, &client, &owner);

    let page = client.get_contracts_by_owner_after(&owner, &None, &10);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().contract_id, mine);
    assert_eq!(page.get(1).unwrap().contract_id, mine2);
}

// ─── Cursor isolation between owners ─────────────────────────────────────────

/// A cursor belonging to one owner's index is meaningless in another's: it is
/// not found there, so the walk ends with an empty page rather than leaking
/// positions across owners.
#[test]
fn cursor_from_another_owner_returns_empty_page() {
    let (env, client, _admin) = setup();
    let owner_a = Address::generate(&env);
    let owner_b = Address::generate(&env);

    let a1 = register_for(&env, &client, &owner_a);
    register_for(&env, &client, &owner_a);
    register_for(&env, &client, &owner_b);
    register_for(&env, &client, &owner_b);

    let page = client.get_contracts_by_owner_after(&owner_b, &Some(a1), &10);
    assert_eq!(page.len(), 0);
}

/// A cursor that was never registered ends the walk with an empty page.
#[test]
fn unknown_cursor_returns_empty_page() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    register_for(&env, &client, &owner);

    let stranger = Address::generate(&env);
    let page = client.get_contracts_by_owner_after(&owner, &Some(stranger), &10);
    assert_eq!(page.len(), 0);
}

/// An owner with no registrations gets an empty page from the start.
#[test]
fn owner_with_no_contracts_returns_empty_page() {
    let (_env, client, _admin) = setup();
    let owner = Address::generate(&_env);
    let page = client.get_contracts_by_owner_after(&owner, &None, &10);
    assert_eq!(page.len(), 0);
}
