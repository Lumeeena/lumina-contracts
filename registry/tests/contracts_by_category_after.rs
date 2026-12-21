// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests for `get_contracts_by_category_after`.
//!
//! Covers cursor walking inside one category, including after `set_categories`
//! moves an entry between categories. A change to its paging behaviour fails a
//! test.
//!
//! Issue #486: Add tests for get_contracts_by_category_after.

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

fn cats(env: &Env, list: &[Category]) -> Vec<Category> {
    let mut v = Vec::new(env);
    for c in list {
        v.push_back(*c);
    }
    v
}

fn register_in(
    env: &Env,
    client: &LuminaRegistryClient,
    categories: &[Category],
) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &cats(env, categories),
    );
    (owner, target)
}

// ─── Cursor walking inside one category ──────────────────────────────────────

/// Walking a category with `None` then each page's last `contract_id` visits
/// every active entry filed under it exactly once, in index order.
#[test]
fn cursor_walk_covers_category_entries_in_order() {
    let (env, client, _admin) = setup();
    let mut expected = Vec::new(&env);
    for _ in 0..4 {
        let (_o, t) = register_in(&env, &client, &[Category::Infrastructure]);
        expected.push_back(t);
    }
    // Entries in other categories must not appear.
    register_in(&env, &client, &[Category::DeFi]);
    register_in(&env, &client, &[Category::Nft, Category::Gaming]);

    let mut seen = Vec::new(&env);
    let mut cursor = None;
    loop {
        let page = client.get_contracts_by_category_after(
            &Category::Infrastructure,
            &cursor,
            &2,
        );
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

/// A deactivated entry is skipped inside the category walk.
#[test]
fn deactivated_entry_is_skipped() {
    let (env, client, _admin) = setup();
    let (owner, a) = register_in(&env, &client, &[Category::DeFi]);
    let (owner2, gone) = register_in(&env, &client, &[Category::DeFi]);
    let (_o3, c) = register_in(&env, &client, &[Category::DeFi]);

    client.deactivate(&owner2, &gone);
    let _ = owner;

    let page = client.get_contracts_by_category_after(&Category::DeFi, &None, &10);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().contract_id, a);
    assert_eq!(page.get(1).unwrap().contract_id, c);
}

// ─── After set_categories moves an entry ─────────────────────────────────────

/// `set_categories` removes the entry from the old category's index, so a walk
/// of that category no longer returns it.
#[test]
fn moved_entry_leaves_the_old_category_walk() {
    let (env, client, _admin) = setup();
    let (o1, a) = register_in(&env, &client, &[Category::Infrastructure]);
    let (o2, moved) = register_in(&env, &client, &[Category::Infrastructure]);
    let (_o3, c) = register_in(&env, &client, &[Category::Infrastructure]);

    client.set_categories(&o2, &moved, &cats(&env, &[Category::Oracle]));

    let page = client.get_contracts_by_category_after(&Category::Infrastructure, &None, &10);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().contract_id, a);
    assert_eq!(page.get(1).unwrap().contract_id, c);
    let _ = o1;
}

/// A cursor that pointed at the moved entry is no longer in the old category's
/// index, so the walk ends with an empty page — the position is unrecoverable
/// rather than silently restarting.
#[test]
fn cursor_at_moved_entry_returns_empty_page() {
    let (env, client, _admin) = setup();
    let (_o1, _a) = register_in(&env, &client, &[Category::Infrastructure]);
    let (o2, moved) = register_in(&env, &client, &[Category::Infrastructure]);
    let (_o3, _c) = register_in(&env, &client, &[Category::Infrastructure]);

    client.set_categories(&o2, &moved, &cats(&env, &[Category::Oracle]));

    let page = client.get_contracts_by_category_after(
        &Category::Infrastructure,
        &Some(moved.clone()),
        &10,
    );
    assert_eq!(page.len(), 0);

    // The entry is now reachable under its new category instead.
    let page = client.get_contracts_by_category_after(&Category::Oracle, &None, &10);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(0).unwrap().contract_id, moved);
}

/// An entry moved *into* a category is appended to that index, so a walk in
/// progress picks it up after the cursor without duplicating earlier entries.
#[test]
fn entry_moved_into_category_is_appended() {
    let (env, client, _admin) = setup();
    let (_o1, a) = register_in(&env, &client, &[Category::DeFi]);
    let (o2, b) = register_in(&env, &client, &[Category::DeFi]);
    let (o3, mover) = register_in(&env, &client, &[Category::Nft]);

    // First page: only `a`.
    let page = client.get_contracts_by_category_after(&Category::DeFi, &None, &1);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(0).unwrap().contract_id, a);
    let cursor = page.get(0).unwrap().contract_id.clone();

    // Move `mover` into DeFi mid-walk; it appends after `b`.
    client.set_categories(&o3, &mover, &cats(&env, &[Category::DeFi]));

    let page = client.get_contracts_by_category_after(&Category::DeFi, &Some(cursor), &10);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().contract_id, b);
    assert_eq!(page.get(1).unwrap().contract_id, mover);
    let _ = o2;
}
