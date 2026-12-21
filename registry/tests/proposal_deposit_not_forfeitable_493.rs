// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Dedicated coverage for all `ProposalDepositNotForfeitable` return sites.

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token, Address, Env, String, Vec,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address, Address) {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 8;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = TIMELOCK_LEDGERS * 16;
    });
    let admin = Address::generate(&env);
    let registry = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry);
    (env, client, admin, registry)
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

fn configure_deposit(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let issuer = Address::generate(env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(env);
    let staking = client.propose_configure_staking(admin, &token_id, &treasury);
    execute(env, client, admin, staking);

    token::StellarAssetClient::new(env, &token_id).mint(admin, &1_000);
    let set_deposit = client.propose_set_proposal_deposit(admin, &100);
    execute(env, client, admin, set_deposit);
    token_id
}

fn register(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Deposit test"),
        &String::from_str(env, "Proposal deposit error path"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    (owner, target)
}

#[test]
fn executed_proposal_cannot_forfeit_its_deposit() {
    let (env, client, admin, _registry) = setup();
    let _token = configure_deposit(&env, &client, &admin);
    let (_owner, target) = register(&env, &client);
    let proposal = client.propose_set_verified(&admin, &target, &true);
    execute(&env, &client, &admin, proposal);

    assert_eq!(
        client.try_forfeit_stale_proposal_deposit(&proposal),
        Err(Ok(RegistryError::ProposalDepositNotForfeitable))
    );
}

#[test]
fn proposal_without_a_deposit_cannot_be_forfeited() {
    let (env, client, admin, _registry) = setup();
    let (_owner, target) = register(&env, &client);
    let proposal = client.propose_set_verified(&admin, &target, &true);

    assert_eq!(
        client.try_forfeit_stale_proposal_deposit(&proposal),
        Err(Ok(RegistryError::ProposalDepositNotForfeitable))
    );
}

#[test]
fn unexpired_deposit_cannot_be_forfeited() {
    let (env, client, admin, registry) = setup();
    let token_id = configure_deposit(&env, &client, &admin);
    let (_owner, target) = register(&env, &client);
    let proposal = client.propose_set_verified(&admin, &target, &true);

    assert_eq!(token::Client::new(&env, &token_id).balance(&registry), 100);
    assert_eq!(
        client.try_forfeit_stale_proposal_deposit(&proposal),
        Err(Ok(RegistryError::ProposalDepositNotForfeitable))
    );
}
