// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! `stake_crossed_minimum` on withdrawal follows the registration's total (#429).
//!
//! A registration can be backed by several stakers, and `withdraw_stake`
//! returns one staker's share. The `below` event must fire only when the
//! registration's total moves from the minimum or over to under it, and must
//! report that remaining total, not the withdrawer's share and not zero.

use soroban_sdk::testutils::{Address as _, Events, Ledger};
use soroban_sdk::{token, Address, Env, String, Symbol, TryFromVal, Vec};

use lumina_registry::{Category, LuminaRegistry, LuminaRegistryClient, TIMELOCK_LEDGERS};

const MINIMUM: i128 = 1_000;

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 16;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = TIMELOCK_LEDGERS * 32;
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

/// Open staking and set the minimum, returning the stake token.
fn open_staking_with_minimum(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let pid = client.propose_configure_staking(admin, &token_id, &treasury);
    pass_proposal(env, client, admin, pid);
    let pid = client.propose_configure_minimum_stake(admin, &MINIMUM);
    pass_proposal(env, client, admin, pid);
    token_id
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

fn stake(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    staker: &Address,
    target: &Address,
    amount: i128,
) {
    token::StellarAssetClient::new(env, token_id).mint(staker, &amount);
    client.stake(staker, target, &amount);
}

/// Deactivate `target` and let several timelocks pass, so the withdrawals
/// below are not held back by a delay between deactivation and withdrawal.
fn deactivate(env: &Env, client: &LuminaRegistryClient, owner: &Address, target: &Address) {
    client.deactivate(owner, target);
    advance_ledger(env, TIMELOCK_LEDGERS * 4);
}

/// Every `stake_crossed_minimum` payload the last invocation published.
fn crossings(
    env: &Env,
    client: &LuminaRegistryClient,
) -> std::vec::Vec<(Address, i128, i128, Symbol)> {
    let topic = Symbol::new(env, "stake_crossed_minimum");
    env.events()
        .all()
        .iter()
        .filter(|(emitter, topics, _)| {
            *emitter == client.address
                && topics.len() == 1
                && topics
                    .get(0)
                    .and_then(|t| Symbol::try_from_val(env, &t).ok())
                    == Some(topic.clone())
        })
        .map(|(_, _, data)| <(Address, i128, i128, Symbol)>::try_from_val(env, &data).unwrap())
        .collect()
}

#[test]
fn withdrawal_below_minimum_reports_remaining_total() {
    let (env, client, admin) = setup();
    let token_id = open_staking_with_minimum(&env, &client, &admin);
    let (owner, target) = register(&env, &client);
    let backer = Address::generate(&env);
    stake(&env, &client, &token_id, &owner, &target, 600);
    stake(&env, &client, &token_id, &backer, &target, 600);
    deactivate(&env, &client, &owner, &target);

    // 1_200 -> 600: the total falls under the minimum while the backer's 600
    // is still staked, so the event reports 600, not 0.
    assert_eq!(client.withdraw_stake(&owner, &target), 600);
    assert_eq!(
        crossings(&env, &client),
        [(target.clone(), 600, MINIMUM, Symbol::new(&env, "below"))],
    );
    assert_eq!(client.get_stake(&target), 600);
}

#[test]
fn withdrawal_that_keeps_the_total_at_the_minimum_emits_nothing() {
    let (env, client, admin) = setup();
    let token_id = open_staking_with_minimum(&env, &client, &admin);
    let (owner, target) = register(&env, &client);
    let backer = Address::generate(&env);
    stake(&env, &client, &token_id, &owner, &target, MINIMUM);
    stake(&env, &client, &token_id, &backer, &target, 1_200);
    deactivate(&env, &client, &owner, &target);

    // The backer's share is over the minimum on its own, but the owner's stake
    // keeps the registration at the minimum, so nothing crossed.
    assert_eq!(client.withdraw_stake(&backer, &target), 1_200);
    assert!(crossings(&env, &client).is_empty());
    assert_eq!(client.get_stake(&target), MINIMUM);
}

#[test]
fn withdrawal_from_a_total_already_under_the_minimum_emits_nothing() {
    let (env, client, admin) = setup();
    let token_id = open_staking_with_minimum(&env, &client, &admin);
    let (owner, target) = register(&env, &client);
    let backer = Address::generate(&env);
    stake(&env, &client, &token_id, &owner, &target, 300);
    stake(&env, &client, &token_id, &backer, &target, 300);
    deactivate(&env, &client, &owner, &target);

    client.withdraw_stake(&owner, &target);
    assert!(crossings(&env, &client).is_empty());
}

#[test]
fn last_withdrawal_reports_a_zero_total() {
    let (env, client, admin) = setup();
    let token_id = open_staking_with_minimum(&env, &client, &admin);
    let (owner, target) = register(&env, &client);
    stake(&env, &client, &token_id, &owner, &target, 1_500);
    deactivate(&env, &client, &owner, &target);

    assert_eq!(client.withdraw_stake(&owner, &target), 1_500);
    assert_eq!(
        crossings(&env, &client),
        [(target.clone(), 0, MINIMUM, Symbol::new(&env, "below"))],
    );
}
