// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Proposals live in persistent storage, not in the instance entry (#453).
//!
//! Instance storage is one ledger entry shared with the admin set, threshold,
//! counters and pause flag, so a proposal kept there makes every invocation
//! load and write more. Deployments upgraded from version 8 or earlier still
//! hold their proposals in instance storage; they move on first read.

use lumina_registry::{
    DataKey, LuminaRegistry, LuminaRegistryClient, Proposal, ProposalAction, TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, Env,
};

fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|info| {
        info.min_persistent_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.min_temp_entry_ttl = TIMELOCK_LEDGERS * 4;
        info.max_entry_ttl = TIMELOCK_LEDGERS * 16;
    });
    let admin = Address::generate(&env);
    let registry_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry_id);
    (env, client, admin)
}

fn in_instance(env: &Env, client: &LuminaRegistryClient, id: u32) -> bool {
    env.as_contract(&client.address, || {
        env.storage().instance().has(&DataKey::ProposalData(id))
    })
}

fn in_persistent(env: &Env, client: &LuminaRegistryClient, id: u32) -> bool {
    env.as_contract(&client.address, || {
        env.storage().persistent().has(&DataKey::ProposalData(id))
    })
}

#[test]
fn many_proposals_leave_instance_storage_alone_and_the_first_still_executes() {
    let (env, client, admin) = setup();

    let first = client.propose_set_paused(&admin, &true);
    let mut last = first;
    for _ in 0..40 {
        last = client.propose_add_admin(&admin, &Address::generate(&env));
    }

    assert!(!in_instance(&env, &client, first));
    assert!(!in_instance(&env, &client, last));
    assert!(in_persistent(&env, &client, first));
    assert!(in_persistent(&env, &client, last));

    client.approve_proposal(&admin, &first);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &first);

    assert!(client.get_proposal(&first).executed);
    assert!(client.get_contract_config().paused);
    assert!(!client.get_proposal(&last).executed);
}

#[test]
fn a_legacy_instance_proposal_is_readable_and_moves_on_first_read() {
    let (env, client, admin) = setup();
    let id = 7;
    let legacy = Proposal {
        id,
        proposer: admin.clone(),
        action: ProposalAction::SetPaused(true),
        approvals: soroban_sdk::Vec::new(&env),
        ready_at: u32::MAX,
        executed: false,
        executor: None,
    };
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .set(&DataKey::ProposalData(id), &legacy);
    });
    assert!(in_instance(&env, &client, id));

    assert_eq!(client.get_proposal(&id), legacy);

    assert!(!in_instance(&env, &client, id));
    assert!(in_persistent(&env, &client, id));
    assert_eq!(client.get_proposal(&id), legacy);
}
