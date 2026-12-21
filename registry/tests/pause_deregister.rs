// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Pause interaction with `deregister` (issue #474), plus the pause-behaviour
//! table that issues #469/#473/#474/#475 asked to be recorded in one place.
//!
//! `deregister` is the one owner write that is *blocked* by the pause: it
//! deletes state and rewrites three indexes, which could destroy evidence an
//! investigation under a pause exists to protect. Its preconditions (already
//! deactivated, fully unstaked) mean an honest owner loses nothing by waiting:
//! renewal and stake withdrawal both stay open, so nothing can lapse or get
//! trapped mid-pause.
//!
//! ## Pause behaviour table (from #427)
//!
//! | Entrypoint | Paused? | Reason |
//! | --- | --- | --- |
//! | `register_contract` / `register_contracts` | blocked | The pause exists to stop new registry surface mid-incident. |
//! | `set_categories` | blocked | Rewrites category indexes; same rationale as registration. |
//! | `set_tags` | blocked | Tags are metadata that consumers filter on; a paused registry should not let new content in (#464). |
//! | `deregister` | blocked | Deletes state and rewrites three indexes; could destroy evidence (#474). |
//! | `attest` | blocked | Attestations are third-party claims; allowing them mid-pause lets claims pile up that governance cannot yet review (#466). |
//! | `set_superseded_by` | blocked | A succession pointer redirects consumers to another contract; changing it mid-incident could be abused, and `deactivate` already lets an owner stop discovery (#465). |
//! | `renew` | allowed | Pays no fee, adds no surface; blocking it during a long pause would let honest registrations lapse (#469). |
//! | `deactivate` | allowed | Safe direction only; an owner wanting out during an incident must not be trapped (#473). |
//! | `revoke_attestation` | allowed | Removes a claim the attester no longer stands behind; blocking it would keep a withdrawn claim visible (#467). |
//! | `withdraw_stake` | allowed | Stakers must not be trapped by the pause. |
//! | all reads | allowed | Indexers must not go blind. |
//! | governance (`propose_*`, `approve_proposal`, `execute_proposal`) | allowed | Otherwise a pause would have no exit path (#475). |
//! | maintenance (`prune_category`, `prune_all_contracts`, `forfeit_stale_proposal_deposit`) | allowed | Permissionless cleanup that keeps working during an incident (#475). |

use lumina_registry::{
    Category, LuminaRegistry, LuminaRegistryClient, RegistryError, TIMELOCK_LEDGERS,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, Env, String, Vec,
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

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

fn execute(env: &Env, client: &LuminaRegistryClient, admin: &Address, proposal: u32) {
    client.approve_proposal(admin, &proposal);
    advance(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &proposal);
}

fn set_paused(env: &Env, client: &LuminaRegistryClient, admin: &Address, paused: bool) {
    let pid = client.propose_set_paused(admin, &paused);
    execute(env, client, admin, pid);
}

/// Register a contract, deactivate it, and clear any stake so it is fully
/// eligible for `deregister`. Returns `(owner, target)`.
fn register_deregistrable(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Doomed"),
        &String::from_str(env, "Awaiting deregistration"),
        &Vec::from_slice(env, &[Category::Infrastructure]),
    );
    client.deactivate(&owner, &target);
    (owner, target)
}

/// A deregistration that satisfies every precondition must still return
/// `Paused` while the pause flag is set — deletion is the write the pause
/// is there to stop.
#[test]
fn deregister_is_refused_while_paused() {
    let (env, client, admin) = setup();
    let (owner, target) = register_deregistrable(&env, &client);
    assert!(client.is_registered(&target));

    set_paused(&env, &client, &admin, true);

    assert_eq!(
        client.try_deregister(&owner, &target),
        Err(Ok(RegistryError::Paused)),
    );
    // Nothing was deleted under the pause.
    assert!(client.is_registered(&target));
}

/// The blocked deregistration goes through once the pause is lifted, and the
/// removed entry can be registered again as a fresh entry.
#[test]
fn deregister_is_restored_after_unpause() {
    let (env, client, admin) = setup();
    let (owner, target) = register_deregistrable(&env, &client);

    set_paused(&env, &client, &admin, true);
    assert_eq!(
        client.try_deregister(&owner, &target),
        Err(Ok(RegistryError::Paused)),
    );

    set_paused(&env, &client, &admin, false);

    client.deregister(&owner, &target);
    assert!(!client.is_registered(&target));

    // The address is registerable again as a fresh entry.
    client.register_contract(
        &owner,
        &target,
        &String::from_str(&env, "Reborn"),
        &String::from_str(&env, "Registered after deregistration"),
        &Vec::from_slice(&env, &[Category::Other]),
    );
    assert!(client.is_registered(&target));
}
