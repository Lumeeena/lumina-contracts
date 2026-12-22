// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! TTL behaviour of the `Verified` key when governance sets it (#459).
//!
//! `is_verified` extends the TTL when it reads the flag, but the governance
//! write used to leave it at the network default. A registration that was
//! verified and never read was archived and lost its status.

use lumina_registry::{
    Category, DataKey, LuminaRegistry, LuminaRegistryClient, CATEGORIES_TTL_EXTEND_TO,
    TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Ledger},
    Address, Env, String, Vec,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = 100_000;
        info.min_temp_entry_ttl = 100_000;
        info.max_entry_ttl = 6_312_000;
    });
    let admin = Address::generate(&env);
    let registry_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry_id);
    (env, client, admin)
}

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

/// Keep the contract instance loadable while the ledger moves far past the
/// default entry TTL, so the test isolates the TTL of the `Verified` key.
fn keep_instance_alive(env: &Env, client: &LuminaRegistryClient) {
    let max = env.ledger().get().max_entry_ttl;
    env.as_contract(&client.address, || {
        env.storage().instance().extend_ttl(max, max);
    });
}

fn verify_by_governance(env: &Env, client: &LuminaRegistryClient, admin: &Address) -> Address {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Verifiable"),
        &String::from_str(env, "Verified by governance"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    let pid = client.propose_set_verified(admin, &target, &true);
    client.approve_proposal(admin, &pid);
    advance(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
    target
}

#[test]
fn verified_ttl_is_extended_by_the_governance_write() {
    let (env, client, admin) = setup();
    let target = verify_by_governance(&env, &client, &admin);

    // Nothing has read the flag yet, so only the write can have extended it.
    let ttl = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Verified(target.clone()))
    });
    assert!(ttl >= CATEGORIES_TTL_EXTEND_TO - 1);
}

#[test]
fn a_verified_registration_keeps_its_status_past_the_default_ttl() {
    let (env, client, admin) = setup();
    let target = verify_by_governance(&env, &client, &admin);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    keep_instance_alive(&env, &client);
    advance(&env, default_ttl + 1_000);

    assert!(client.is_verified(&target));
}
