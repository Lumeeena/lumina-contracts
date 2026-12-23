// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT

use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{token, Address, Env, String, Vec};

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};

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

fn categories(env: &Env) -> Vec<Category> {
    let mut categories = Vec::new(env);
    categories.push_back(Category::Infrastructure);
    categories
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &categories(env),
    );
    (owner, target)
}

fn configure_staking(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let pid = client.propose_configure_staking(admin, &token_id, &treasury);
    client.approve_proposal(admin, &pid);
    env.ledger()
        .with_mut(|info| info.sequence_number += TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
    token_id
}

#[test]
fn get_active_contract_ids_respects_raw_offset_and_filters_inactive() {
    let (env, client, _admin) = setup();
    let (owner_a, contract_a) = register(&env, &client);
    let (_owner_b, contract_b) = register(&env, &client);
    let (_owner_c, contract_c) = register(&env, &client);

    client.deactivate(&owner_a, &contract_a);

    let first = client.get_active_contract_ids(&0, &10);
    assert_eq!(first.len(), 2);
    assert!(first.contains(&contract_b));
    assert!(first.contains(&contract_c));

    let from_second_raw_slot = client.get_active_contract_ids(&1, &1);
    assert_eq!(from_second_raw_slot.len(), 1);
    assert_eq!(from_second_raw_slot.get(0), Some(contract_b.clone()));
}

#[test]
fn get_active_contracts_page_reports_has_more_at_page_boundaries() {
    let (env, client, _admin) = setup();
    let (_owner_a, contract_a) = register(&env, &client);
    let (_owner_b, contract_b) = register(&env, &client);
    let (_owner_c, contract_c) = register(&env, &client);

    let first = client.get_active_contracts_page(&0, &1);
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries.get(0).unwrap().contract_id, contract_a);
    assert!(first.has_more);

    let second = client.get_active_contracts_page(&1, &1);
    assert_eq!(second.entries.len(), 1);
    assert_eq!(second.entries.get(0).unwrap().contract_id, contract_b);
    assert!(second.has_more);

    let final_page = client.get_active_contracts_page(&2, &1);
    assert_eq!(final_page.entries.len(), 1);
    assert_eq!(final_page.entries.get(0).unwrap().contract_id, contract_c);
    assert!(!final_page.has_more);
}

#[test]
fn get_active_contracts_page_filters_deactivated_entries() {
    let (env, client, _admin) = setup();
    let (owner_a, contract_a) = register(&env, &client);
    let (_owner_b, contract_b) = register(&env, &client);
    let (_owner_c, contract_c) = register(&env, &client);

    client.deactivate(&owner_a, &contract_a);

    let first = client.get_active_contracts_page(&0, &1);
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries.get(0).unwrap().contract_id, contract_b);
    assert!(first.has_more);

    let after_first_inactive = client.get_active_contracts_page(&2, &1);
    assert_eq!(after_first_inactive.entries.len(), 1);
    assert_eq!(
        after_first_inactive.entries.get(0).unwrap().contract_id,
        contract_c
    );
    assert!(!after_first_inactive.has_more);
}

#[test]
fn get_active_contracts_by_stake_orders_and_paginates_by_stake() {
    let (env, client, admin) = setup();
    let token_id = configure_staking(&env, &client, &admin);

    let (owner_a, contract_a) = register(&env, &client);
    let (owner_b, contract_b) = register(&env, &client);
    let (owner_c, contract_c) = register(&env, &client);

    let mint = token::StellarAssetClient::new(&env, &token_id);
    mint.mint(&owner_a, &500);
    mint.mint(&owner_b, &500);
    mint.mint(&owner_c, &500);

    client.stake(&owner_a, &contract_a, &100);
    client.stake(&owner_b, &contract_b, &300);
    client.stake(&owner_c, &contract_c, &100);

    let first = client.get_active_contracts_by_stake(&0, &1);
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries.get(0).unwrap().contract_id, contract_b);
    assert!(first.has_more);

    let second = client.get_active_contracts_by_stake(&1, &2);
    assert_eq!(second.entries.len(), 2);
    assert_eq!(second.entries.get(0).unwrap().contract_id, contract_a);
    assert_eq!(second.entries.get(1).unwrap().contract_id, contract_c);
    assert!(!second.has_more);
}
