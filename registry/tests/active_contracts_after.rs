// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests for `get_active_contracts_after`.
//!
//! Covers cursor walking, an unknown cursor, and a cursor that points at a
//! deregistered entry. A change to its paging behaviour fails a test.
//!
//! Issue #479: Add tests for get_active_contracts_after.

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

fn ids(env: &Env, page: &soroban_sdk::Vec<lumina_registry::ContractEntry>) -> Vec<Address> {
    let mut out = Vec::new(env);
    for e in page.iter() {
        out.push_back(e.contract_id);
    }
    out
}

// ─── Cursor walking ──────────────────────────────────────────────────────────

/// Walking with `None` then each page's last `contract_id` visits every active
/// entry exactly once, in registration order.
#[test]
fn cursor_walk_visits_every_active_entry_once() {
    let (env, client, _admin) = setup();
    let mut expected = Vec::new(&env);
    for _ in 0..5 {
        let (_owner, target) = register(&env, &client);
        expected.push_back(target);
    }

    let mut seen = Vec::new(&env);
    let mut cursor = None;
    loop {
        let page = client.get_active_contracts_after(&cursor, &2);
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

/// A deactivated entry is skipped during the walk but does not end it.
#[test]
fn deactivated_entry_is_skipped_during_walk() {
    let (env, client, _admin) = setup();
    let (_owner_a, a) = register(&env, &client);
    let (owner_b, gone) = register(&env, &client);
    let (_owner_c, c) = register(&env, &client);

    client.deactivate(&owner_b, &gone);

    let mut seen = Vec::new(&env);
    let mut cursor = None;
    loop {
        let page = client.get_active_contracts_after(&cursor, &1);
        if page.is_empty() {
            break;
        }
        let last = page.get(0).unwrap().contract_id.clone();
        seen.push_back(last.clone());
        cursor = Some(last);
    }

    assert_eq!(seen.len(), 2);
    assert!(seen.contains(&a));
    assert!(seen.contains(&c));
    assert!(!seen.contains(&gone));
}

// ─── Unknown / dead cursors ──────────────────────────────────────────────────

/// A cursor that was never returned ends the walk: the position is
/// unrecoverable, so the page is empty rather than replaying the index.
#[test]
fn unknown_cursor_returns_empty_page() {
    let (env, client, _admin) = setup();
    register(&env, &client);
    register(&env, &client);

    let stranger = Address::generate(&env);
    let page = client.get_active_contracts_after(&Some(stranger), &10);
    assert_eq!(page.len(), 0);
}

/// A cursor pointing at a deregistered entry is no longer in the index, so it
/// is treated like an unknown cursor and returns an empty page.
#[test]
fn cursor_at_deregistered_entry_returns_empty_page() {
    let (env, client, _admin) = setup();
    let (_o1, first) = register(&env, &client);
    let (owner_mid, mid) = register(&env, &client);
    let (_o3, last) = register(&env, &client);

    client.deactivate(&owner_mid, &mid);
    client.deregister(&owner_mid, &mid);

    let page = client.get_active_contracts_after(&Some(mid.clone()), &10);
    assert_eq!(page.len(), 0);

    // Sanity: the surviving entries are still reachable from the start.
    let page = client.get_active_contracts_after(&None, &10);
    let got = ids(&env, &page);
    assert!(got.contains(&first));
    assert!(got.contains(&last));
    assert!(!got.contains(&mid));
}

/// Walking past the last entry returns an empty page, terminating the loop.
#[test]
fn cursor_at_last_entry_returns_empty_page() {
    let (env, client, _admin) = setup();
    let (_o1, only) = register(&env, &client);

    let page = client.get_active_contracts_after(&Some(only), &10);
    assert_eq!(page.len(), 0);
}
