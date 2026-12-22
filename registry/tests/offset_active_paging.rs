// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Offset listings count active entries, so a walker that advances `offset` by
//! `limit` neither repeats nor skips a registration. `limit` is clamped to
//! `MAX_PAGE_SIZE` on every listing view.

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{Address, Env, String, Vec};

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};

fn setup() -> (Env, LuminaRegistryClient<'static>) {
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
    (env, client)
}

/// Register `n` contracts in one category and return their addresses in order.
fn register_many(env: &Env, client: &LuminaRegistryClient, n: u32) -> Vec<Address> {
    let mut out = Vec::new(env);
    for _ in 0..n {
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
        out.push_back(target);
    }
    out
}

/// Walk `get_active_contract_ids` by advancing `offset` by `limit`. With
/// deactivated entries in the middle, every active registration appears once.
#[test]
fn offset_walk_by_limit_reads_each_active_entry_once() {
    let (env, client) = setup();
    let ids = register_many(&env, &client, 7);
    // Deactivate entries 1 and 4; they must not occupy page slots.
    client.deactivate(
        &owner_of(&client, &ids.get(1).unwrap()),
        &ids.get(1).unwrap(),
    );
    client.deactivate(
        &owner_of(&client, &ids.get(4).unwrap()),
        &ids.get(4).unwrap(),
    );

    let limit = 2;
    let mut seen = Vec::new(&env);
    let mut offset = 0;
    loop {
        let page = client.get_active_contract_ids(&offset, &limit);
        if page.is_empty() {
            break;
        }
        for id in page.iter() {
            assert!(!seen.contains(&id), "entry returned twice");
            seen.push_back(id);
        }
        offset += limit;
    }

    assert_eq!(seen.len(), 5);
    for i in [0u32, 2, 3, 5, 6] {
        assert!(seen.contains(&ids.get(i).unwrap()));
    }
}

/// `get_active_contracts_page` reports `has_more` from active entries, so a
/// trailing run of deactivated entries does not make the last page look open.
#[test]
fn page_has_more_ignores_trailing_inactive_entries() {
    let (env, client) = setup();
    let ids = register_many(&env, &client, 3);
    let last = ids.get(2).unwrap();
    client.deactivate(&owner_of(&client, &last), &last);

    let page = client.get_active_contracts_page(&0, &2);
    assert_eq!(page.entries.len(), 2);
    assert!(!page.has_more);
}

/// A `limit` above `MAX_PAGE_SIZE` returns a full page instead of trapping.
#[test]
fn oversized_limit_is_clamped_to_page_cap() {
    let (env, client) = setup();
    register_many(&env, &client, 105);

    let page = client.get_active_contracts(&0, &u32::MAX);
    assert_eq!(page.len(), 100);

    let cursor_page = client.get_active_contracts_after(&None, &u32::MAX);
    assert_eq!(cursor_page.len(), 100);
}

fn owner_of(client: &LuminaRegistryClient, contract_id: &Address) -> Address {
    client.get_contract(contract_id).owner
}
