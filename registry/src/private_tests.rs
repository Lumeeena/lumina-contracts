// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Tests that need the registry's private storage keys (`DataKey`) or
//! private helpers, so they cannot be written against the public interface
//! in `registry/tests/`. Kept in the crate, and compiled only for tests.

extern crate std;

use super::*;
use soroban_sdk::testutils::{
    storage::Persistent as _, Address as _, AuthorizedFunction, AuthorizedInvocation, Ledger,
    MockAuth, MockAuthInvoke,
};
use soroban_sdk::{IntoVal, Val};

/// Set up a registry with a single admin for tests that don't need multi-sig.
fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client, admin)
}

/// Build a `Vec<Category>` from a slice, for readability at call sites.
fn cats(env: &Env, list: &[Category]) -> Vec<Category> {
    let mut v = Vec::new(env);
    for category in list {
        v.push_back(*category);
    }
    v
}

/// The category tests that don't care which category is used still need
/// one, since registration requires at least one.
fn default_cats(env: &Env) -> Vec<Category> {
    cats(env, &[Category::Infrastructure])
}

fn register_sample(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
    let owner = Address::generate(env);
    let target = Address::generate(env);
    client.register_contract(
        &owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &default_cats(env),
    );
    (owner, target)
}

/// Register under an explicit category selection.
fn register_in(
    env: &Env,
    client: &LuminaRegistryClient,
    owner: &Address,
    categories: &[Category],
) -> Address {
    let target = Address::generate(env);
    client.register_contract(
        owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &cats(env, categories),
    );
    target
}

/// Advance the mock ledger by `n` ledgers.
fn advance_ledger(env: &Env, n: u32) {
    let seq = env.ledger().sequence();
    env.ledger().set_sequence_number(seq + n);
}

fn assert_single_auth(
    env: &Env,
    signer: &Address,
    contract: &Address,
    fn_name: &str,
    args: Vec<Val>,
    sub_invocations: std::vec::Vec<AuthorizedInvocation>,
) {
    assert_eq!(
        env.auths(),
        std::vec![(
            signer.clone(),
            AuthorizedInvocation {
                function: AuthorizedFunction::Contract((
                    contract.clone(),
                    Symbol::new(env, fn_name),
                    args,
                )),
                sub_invocations,
            },
        )],
    );
}

fn register_named(
    env: &Env,
    client: &LuminaRegistryClient,
    owner: &Address,
) -> Result<(), RegistryError> {
    let target = Address::generate(env);
    match client.try_register_contract(
        owner,
        &target,
        &String::from_str(env, "Windowed"),
        &String::from_str(env, "Windowed"),
        &default_cats(env),
    ) {
        Ok(_) => Ok(()),
        Err(Ok(e)) => Err(e),
        Err(Err(e)) => panic!("unexpected invocation error: {e:?}"),
    }
}

fn register_as_allowed(
    env: &Env,
    client: &LuminaRegistryClient,
    owner: &Address,
) -> Result<(), RegistryError> {
    let target = Address::generate(env);
    match client.try_register_contract(
        owner,
        &target,
        &String::from_str(env, "Allowed"),
        &String::from_str(env, "Allowed"),
        &default_cats(env),
    ) {
        Ok(_) => Ok(()),
        Err(Ok(e)) => Err(e),
        Err(Err(e)) => panic!("unexpected invocation error: {e:?}"),
    }
}

fn transfer_by_owner(
    client: &LuminaRegistryClient,
    owner: &Address,
    contract_id: &Address,
    new_owner: &Address,
) {
    client.propose_ownership_transfer(owner, contract_id, new_owner);
    client.accept_ownership(new_owner, contract_id);
}

/// A registry with a live Stellar Asset Contract as its stake token and
/// staking already opened through governance.
///
/// Returns `(env, client, admin, token_id, treasury)`.
fn setup_staking() -> (
    Env,
    LuminaRegistryClient<'static>,
    Address,
    Address,
    Address,
) {
    let (env, client, admin) = setup();

    let issuer = Address::generate(&env);
    let token_id = env.register_stellar_asset_contract_v2(issuer).address();
    let treasury = Address::generate(&env);

    let pid = client.propose_configure_staking(&admin, &token_id, &treasury);
    pass_proposal(&env, &client, &admin, pid);

    (env, client, admin, token_id, treasury)
}

/// Drive a proposal through the 1-of-1 governance flow: approve, wait out
/// the timelock, execute.
fn pass_proposal(env: &Env, client: &LuminaRegistryClient, admin: &Address, pid: u32) {
    client.approve_proposal(admin, &pid);
    advance_ledger(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

fn mint(env: &Env, token_id: &Address, to: &Address, amount: i128) {
    token::StellarAssetClient::new(env, token_id).mint(to, &amount);
}

fn balance(env: &Env, token_id: &Address, of: &Address) -> i128 {
    token::Client::new(env, token_id).balance(of)
}

/// Keep the contract instance (and thus the test's other state) loadable
/// while the ledger moves far past the default entry TTL, so a test can
/// isolate the TTL behaviour of a single persistent key.
fn keep_instance_alive(env: &Env, client: &LuminaRegistryClient) {
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    });
}

/// Like [`setup_staking`], but with a [`FailingToken`] as the stake token.
fn setup_failing_staking() -> (
    Env,
    LuminaRegistryClient<'static>,
    Address,
    FailingTokenClient<'static>,
    Address,
) {
    let (env, client, admin) = setup();
    let token_id = env.register(FailingToken, ());
    let token = FailingTokenClient::new(&env, &token_id);
    let treasury = Address::generate(&env);

    let pid = client.propose_configure_staking(&admin, &token_id, &treasury);
    pass_proposal(&env, &client, &admin, pid);

    (env, client, admin, token, treasury)
}

/// The registry's recorded stakes must add up to exactly what the token
/// says the registry holds.
fn assert_accounting_matches_token(
    client: &LuminaRegistryClient,
    token: &FailingTokenClient,
    registrations: &[&Address],
) {
    let recorded: i128 = registrations.iter().map(|r| client.get_stake(r)).sum();
    assert_eq!(recorded, token.balance(&client.address));
}

/// Keep the contract instance loadable while the ledger moves far past the
/// default entry TTL, so the test isolates the `Categories` key.
fn keep_instance_live_for_categories(env: &Env, client: &LuminaRegistryClient) {
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(CATEGORIES_TTL_THRESHOLD, CATEGORIES_TTL_EXTEND_TO);
    });
}

/// Read the next proposal ID directly so rejected proposal calls can prove
/// they did not mutate governance state.
fn proposal_count(env: &Env, client: &LuminaRegistryClient) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap()
    })
}

/// Keep the contract instance loadable while the ledger moves past the
/// default entry TTL, so the test isolates the `RegistrationWindow` key.
fn keep_instance_live_for_rate_window(
    env: &Env,
    client: &LuminaRegistryClient,
    owner: &Address,
    ttl: u32,
) {
    env.as_contract(&client.address, || {
        env.storage().instance().extend_ttl(ttl, ttl);
        // Other persistent keys read on the registration path are covered
        // by their own TTL work; keep them live so this test only
        // exercises `RegistrationWindow`.
        let persistent = env.storage().persistent();
        for key in [
            DataKey::AllContractsLength,
            DataKey::AllContractsPage(0),
            DataKey::OwnerContracts(owner.clone()),
            DataKey::ByCategory(Category::Infrastructure),
        ] {
            if persistent.has(&key) {
                persistent.extend_ttl(&key, ttl, ttl);
            }
        }
    });
}

/// Enable permissioned mode and allowlist `owner`, then keep the instance
/// loadable so a test can isolate the `Allowlisted` key across a long
/// ledger advance.
fn allowlist_owner(env: &Env, client: &LuminaRegistryClient, admin: &Address, owner: &Address) {
    let enable = client.propose_set_allowlist_enabled(admin, &true);
    pass_proposal(env, client, admin, enable);
    let allow = client.propose_set_allowlisted(admin, owner, &true);
    pass_proposal(env, client, admin, allow);
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(ALLOWLISTED_TTL_THRESHOLD, ALLOWLISTED_TTL_EXTEND_TO);
        // Other persistent keys read on the registration path have their
        // own TTL coverage; keep them live so the test isolates
        // `Allowlisted`.
        let persistent = env.storage().persistent();
        let key = DataKey::AllContractsLength;
        if persistent.has(&key) {
            persistent.extend_ttl(&key, ALLOWLISTED_TTL_EXTEND_TO, ALLOWLISTED_TTL_EXTEND_TO);
        }
    });
}

fn allowlisted_ttl(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Allowlisted(owner.clone()))
    })
}

/// Register a contract and stake `amount` against it.
fn register_and_stake(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    amount: i128,
) -> (Address, Address) {
    let (owner, target) = register_sample(env, client);
    mint(env, token_id, &owner, amount);
    stake_and_assert_solvency(env, client, token_id, &owner, &target, amount);
    (owner, target)
}

/// Sum of every registration's tracked stake (`DataKey::Stake`).
///
/// Reads `AllContracts` from the registry's own storage, so it covers
/// deactivated entries (which keep their stake until withdrawal) rather
/// than only the active listing.
fn tracked_stake_total(env: &Env, client: &LuminaRegistryClient) -> i128 {
    env.as_contract(&client.address, || {
        let all = LuminaRegistry::all_contracts(env);
        let mut total: i128 = 0;
        for contract_id in all.iter() {
            total += env
                .storage()
                .persistent()
                .get::<DataKey, i128>(&DataKey::Stake(contract_id))
                .unwrap_or(0);
        }
        total
    })
}

/// Solvency invariant: the registry's token balance must exactly match
/// what it believes it owes across all registrations.
///
/// `stake` moves tokens in and tracks them, `withdraw_stake` moves them
/// out and untracks them, and slash execution moves them to the treasury
/// and untracks them — so after any sequence the two figures agree.
/// Deliberately an equality (not just `balance >= tracked`): both an
/// over-credited and an under-credited accounting bug break it.
fn assert_solvency(env: &Env, client: &LuminaRegistryClient, token_id: &Address) {
    let tracked = tracked_stake_total(env, client);
    let held = balance(env, token_id, &client.address);
    assert_eq!(
        held, tracked,
        "solvency invariant violated: token balance {held} != tracked stake {tracked}",
    );
}

/// Stake and assert solvency immediately afterwards.
///
/// Every test that moves stake goes through one of the three wrappers
/// below rather than calling the client directly. Attaching the check to
/// the operation is what makes an accounting bug surface across the suite
/// instead of in the one test that happened to assert it last.
fn stake_and_assert_solvency(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    staker: &Address,
    contract_id: &Address,
    amount: i128,
) {
    client.stake(staker, contract_id, &amount);
    assert_solvency(env, client, token_id);
}

/// Withdraw and assert solvency immediately afterwards, returning what
/// `withdraw_stake` returned.
fn withdraw_and_assert_solvency(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    staker: &Address,
    contract_id: &Address,
) -> i128 {
    let withdrawn = client.withdraw_stake(staker, contract_id);
    assert_solvency(env, client, token_id);
    withdrawn
}

/// Propose, pass and execute a slash, asserting solvency afterwards.
fn slash_and_assert_solvency(
    env: &Env,
    client: &LuminaRegistryClient,
    token_id: &Address,
    admin: &Address,
    contract_id: &Address,
    amount: i128,
    reason: &String,
) {
    let pid = client.propose_slash(admin, contract_id, &amount, reason);
    pass_proposal(env, client, admin, pid);
    assert_solvency(env, client, token_id);
}

fn stake_ttl(env: &Env, client: &LuminaRegistryClient, contract_id: &Address) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Stake(contract_id.clone()))
    })
}

fn categories_ttl(env: &Env, client: &LuminaRegistryClient, contract_id: &Address) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Categories(contract_id.clone()))
    })
}

// Token used by the staking tests whose transfers must fail.
//
// Real stake tokens can refuse a transfer — a frozen trustline, an
// insufficient balance, a clawback-enabled asset. Every staking path moves
// tokens before writing its own bookkeeping, and relies on the failed
// transfer aborting the whole invocation so that nothing it wrote
// survives. These tests use a token that fails on demand to check that the
// registry's stored balances never drift from what the token reports.
#[contracttype]
enum FailingTokenKey {
    Balance(Address),
    Failing,
}

/// A minimal SEP-41-shaped token whose `transfer` can be switched to fail.
#[contract]
struct FailingToken;

#[contractimpl]
impl FailingToken {
    pub fn decimals(_env: Env) -> u32 {
        7
    }

    pub fn mint(env: Env, to: Address, amount: i128) {
        let key = FailingTokenKey::Balance(to);
        let current: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(current + amount));
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&FailingTokenKey::Balance(id))
            .unwrap_or(0)
    }

    pub fn set_failing(env: Env, failing: bool) {
        env.storage()
            .instance()
            .set(&FailingTokenKey::Failing, &failing);
    }

    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        if env
            .storage()
            .instance()
            .get(&FailingTokenKey::Failing)
            .unwrap_or(false)
        {
            panic!("transfer refused: account frozen");
        }
        let from_balance = Self::balance(env.clone(), from.clone());
        if from_balance < amount {
            panic!("transfer refused: insufficient balance");
        }
        env.storage()
            .persistent()
            .set(&FailingTokenKey::Balance(from), &(from_balance - amount));
        Self::mint(env, to, amount);
    }
}

#[test]
fn registration_window_survives_a_short_window_past_the_default_ttl() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    let configure = client.propose_set_rate_limit(&admin, &1, &3);
    pass_proposal(&env, &client, &admin, configure);
    assert!(register_named(&env, &client, &owner).is_ok());

    let key = DataKey::RegistrationWindow(owner.clone());
    let ttl_after_write =
        env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
    assert!(ttl_after_write >= REGISTRATION_WINDOW_TTL_EXTEND_TO - 1);

    // The window is only 3 ledgers, so the counter is long dead state by
    // now, but it must still be loadable rather than archived.
    keep_instance_live_for_rate_window(&env, &client, &owner, default_ttl * 3);
    advance_ledger(&env, default_ttl + 1_000);

    let state = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get::<DataKey, RegistrationWindow>(&key)
    });
    assert_eq!(state.map(|w| w.count), Some(1));
    assert!(register_named(&env, &client, &owner).is_ok());
}

#[test]
fn registration_window_survives_a_ledger_advance_past_the_default_ttl() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;
    // A window longer than the network's default TTL is the case where the
    // explicit extension matters: without it the counter would be archived
    // mid-window and the owner's limit would silently reset.
    let window = default_ttl + 2_000;

    let configure = client.propose_set_rate_limit(&admin, &1, &window);
    pass_proposal(&env, &client, &admin, configure);

    assert!(register_named(&env, &client, &owner).is_ok());
    let key = DataKey::RegistrationWindow(owner.clone());
    let ttl_after_write =
        env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
    assert!(ttl_after_write >= window);

    // Move past the default TTL but stay inside the rate-limit window.
    keep_instance_live_for_rate_window(&env, &client, &owner, window * 2);
    advance_ledger(&env, default_ttl + 1_000);

    let state = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get::<DataKey, RegistrationWindow>(&key)
    });
    assert_eq!(state.map(|w| w.count), Some(1));
    assert_eq!(
        register_named(&env, &client, &owner),
        Err(RegistryError::RegistrationRateLimited),
    );

    // Once the window has elapsed the owner can register again.
    advance_ledger(&env, 1_100);
    assert!(register_named(&env, &client, &owner).is_ok());
}

#[test]
fn persistent_key_ttls_are_extended_on_write_and_read() {
    let (env, client, _) = setup();
    let contract_id = Address::generate(&env);
    let staker = Address::generate(&env);
    let max_ttl = env.storage().max_ttl();

    // Keep the contract instance alive while the ledger moves; this test
    // isolates persistent-key TTLs, not instance archival.
    let keep_instance = || {
        env.as_contract(&client.address, || {
            env.storage().instance().extend_ttl(max_ttl / 2, max_ttl);
        });
    };
    keep_instance();

    env.as_contract(&client.address, || {
        LuminaRegistry::set_contract_timestamp(&env, &contract_id, 123);
        LuminaRegistry::set_withdraw_locked_until(&env, &contract_id, 456);
        LuminaRegistry::set_stake_of_staker(&env, &contract_id, &staker, 789);
    });

    keep_instance();
    advance_ledger(&env, max_ttl / 2 + 1);
    env.as_contract(&client.address, || {
        assert_eq!(LuminaRegistry::contract_timestamp(&env, &contract_id), 123);
        assert_eq!(
            LuminaRegistry::withdraw_locked_until(&env, &contract_id),
            456
        );
        assert_eq!(
            LuminaRegistry::stake_of_staker(&env, &contract_id, &staker),
            789
        );
    });

    keep_instance();
    advance_ledger(&env, max_ttl / 2);
    env.as_contract(&client.address, || {
        assert_eq!(LuminaRegistry::contract_timestamp(&env, &contract_id), 123);
        assert_eq!(
            LuminaRegistry::withdraw_locked_until(&env, &contract_id),
            456
        );
        assert_eq!(
            LuminaRegistry::stake_of_staker(&env, &contract_id, &staker),
            789
        );
    });
}

#[test]
#[allow(deprecated)]
fn admin_membership_cache_cost_benchmark() {
    let (env, client, admin) = setup();
    let contract_id = client.address.clone();

    env.budget().reset_default();
    env.as_contract(&contract_id, || {
        assert!(env.storage().instance().has(&DataKey::Admins));
        let admins: Vec<Address> = env.storage().instance().get(&DataKey::Admins).unwrap();
        assert!(admins.contains(&admin));
    });
    let uncached_cpu = env.budget().cpu_instruction_cost();
    let uncached_memory = env.budget().memory_bytes_cost();

    env.budget().reset_default();
    env.as_contract(&contract_id, || {
        let admins = LuminaRegistry::admin_index(&env);
        access_control::assert_admin(&admins, &admin).unwrap();
    });
    let cached_cpu = env.budget().cpu_instruction_cost();
    let cached_memory = env.budget().memory_bytes_cost();

    std::println!(
        "admin membership cost: cpu {uncached_cpu} -> {cached_cpu}, memory {uncached_memory} -> {cached_memory}"
    );
    assert!(cached_cpu < uncached_cpu);
}

#[test]
fn test_active_counts_invariant() {
    let (env, client, _admin) = setup();

    let (owner1, target1) = register_sample(&env, &client); // default_cats = [Infrastructure]

    let owner2 = Address::generate(&env);
    let target2 = register_in(&env, &client, &owner2, &[Category::DeFi, Category::Oracle]);

    let owner3 = Address::generate(&env);
    let target3 = register_in(
        &env,
        &client,
        &owner3,
        &[Category::Oracle, Category::Infrastructure],
    );

    // Deactivate one
    client.deactivate(&owner2, &target2);

    // Deregister another (deactivate first)
    client.deactivate(&owner1, &target1);
    client.deregister(&owner1, &target1);

    // Change categories of an active one (target3 is still active)
    client.set_categories(
        &owner3,
        &target3,
        &cats(&env, &[Category::DeFi, Category::Infrastructure]),
    );

    let mut expected_active = 0;
    let mut expected_defi = 0;
    let mut expected_oracle = 0;
    let mut expected_infrastructure = 0;

    let all: Vec<Address> =
        env.as_contract(&client.address, || LuminaRegistry::all_contracts(&env));

    for target in all.iter() {
        let active = env.as_contract(&client.address, || {
            if let Some(entry) = env
                .storage()
                .persistent()
                .get::<DataKey, ContractEntry>(&DataKey::Contract(target.clone()))
            {
                entry.active
            } else {
                false
            }
        });

        if active {
            expected_active += 1;
            let categories = env.as_contract(&client.address, || {
                LuminaRegistry::categories_of(&env, &target)
            });
            for cat in categories.iter() {
                match cat {
                    Category::DeFi => expected_defi += 1,
                    Category::Oracle => expected_oracle += 1,
                    Category::Infrastructure => expected_infrastructure += 1,
                    _ => {}
                }
            }
        }
    }

    let actual_active = env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::ActiveCount)
            .unwrap_or(0)
    });

    assert_eq!(actual_active, expected_active);
    assert_eq!(client.get_active_contract_count(), expected_active);

    let get_cat_count = |cat: Category| -> u32 {
        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::CategoryCount(cat))
                .unwrap_or(0)
        })
    };

    assert_eq!(get_cat_count(Category::DeFi), expected_defi);
    assert_eq!(get_cat_count(Category::Oracle), expected_oracle);
    assert_eq!(
        get_cat_count(Category::Infrastructure),
        expected_infrastructure
    );
}

#[test]
fn allowlisted_survives_a_ledger_advance_past_the_default_ttl() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    allowlist_owner(&env, &client, &admin, &owner);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    advance_ledger(&env, default_ttl + 1_000);

    let allowed = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::Allowlisted(owner.clone()))
    });
    assert_eq!(allowed, Some(true));
    // The owner can still register while permissioned mode is on.
    assert!(register_as_allowed(&env, &client, &owner).is_ok());
}

/// #436: the deprecated `DataKey::Admin` slot is not an authority. With
/// only that slot set (no admin set behind it), it cannot start a transfer.
#[test]
fn legacy_admin_key_alone_cannot_propose_admin_transfer() {
    let (env, client, legacy) = setup();
    let (owner, target) = register_sample(&env, &client);
    let new_owner = Address::generate(&env);
    env.as_contract(&client.address, || {
        env.storage().instance().remove(&DataKey::Admins);
        assert!(env.storage().instance().has(&DataKey::Admin));
    });

    assert_eq!(
        client.try_propose_admin_transfer(&legacy, &target, &new_owner),
        Err(Ok(RegistryError::NotInitialized))
    );
    assert_eq!(client.get_contract(&target).owner, owner);
}

/// The shared solvency check is not vacuous: an accounting bug that
/// under-reports a tracked stake without moving tokens is caught. Because
/// every fund-moving test goes through the wrappers above, the same bug
/// fails many tests at once rather than a single assertion.
#[test]
#[should_panic(expected = "solvency invariant violated")]
fn solvency_helper_detects_a_deliberate_accounting_bug() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 500);

    // Drop one unit from the registry's books without moving a token.
    env.as_contract(&client.address, || {
        let staked = LuminaRegistry::stake_of(&env, &target);
        LuminaRegistry::set_stake(&env, &target, staked - 1);
    });

    assert_solvency(&env, &client, &token_id);
}

/// Prove that `can_slash` view and the actual slash execution path
/// always agree — every check performed by the view is also performed
/// by `apply_action::ProposalAction::Slash`.
#[test]
fn can_slash_stays_in_sync_with_execution() {
    let (env, client, admin, token_id, treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    // ----- can_slash returns false for amount > stake -----
    assert!(
        !client.can_slash(&target, &1_500),
        "can_slash should be false when amount exceeds stake"
    );

    // ----- can_slash returns false for zero amount -----
    assert!(
        !client.can_slash(&target, &0),
        "can_slash should be false for zero amount"
    );

    // ----- can_slash returns false for negative amount -----
    assert!(
        !client.can_slash(&target, &-100),
        "can_slash should be false for negative amount"
    );

    // ----- can_slash returns true for valid amount -----
    assert!(
        client.can_slash(&target, &500),
        "can_slash should be true when amount <= stake"
    );

    // ----- execute the slash and verify consistency -----
    let reason = String::from_str(&env, "test slash");
    let pid = client.propose_slash(&admin, &target, &500, &reason);
    pass_proposal(&env, &client, &admin, pid);

    // After slash, can_slash should return false for an amount exceeding remaining stake
    // (because stake is now 500, and we slashed 500 from 1000)
    assert!(
        !client.can_slash(&target, &600),
        "can_slash should be false when amount exceeds remaining stake"
    );
    // But can_slash for a smaller amount should still be true
    assert!(
        client.can_slash(&target, &300),
        "can_slash should still be true for 300 after slashing 500 from 1000"
    );

    assert_eq!(client.get_stake(&target), 500);
    assert_eq!(balance(&env, &token_id, &treasury), 500);
}

#[test]
fn reputation_of_an_untouched_registration_is_all_zeroes() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);

    let reputation = client.get_reputation(&target);
    assert_eq!(reputation.stake, 0);
    assert!(!reputation.verified);
    assert_eq!(reputation.slashed_total, 0);
    assert_eq!(reputation.withdraw_locked_until, 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn full_stake_verify_slash_withdraw_lifecycle() {
    let (env, client, admin, token_id, treasury) = setup_staking();

    // Register and post collateral.
    let (owner, target) = register_sample(&env, &client);
    mint(&env, &token_id, &owner, 1_000);
    stake_and_assert_solvency(&env, &client, &token_id, &owner, &target, 1_000);
    assert_eq!(client.get_reputation(&target).stake, 1_000);

    // Governance attests the project.
    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);
    assert!(client.get_contract_profile(&target).reputation.verified);

    // The project misbehaves and governance slashes a quarter of the stake.
    let reason = String::from_str(&env, "misreported contract metadata");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 250, &reason);

    let reputation = client.get_reputation(&target);
    assert_eq!(reputation.stake, 750);
    assert_eq!(reputation.slashed_total, 250);
    assert!(reputation.withdraw_locked_until > env.ledger().sequence());
    assert_eq!(balance(&env, &token_id, &treasury), 250);

    // Trying to exit immediately fails on both counts, in order: still
    // listed first, then still locked.
    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::RegistrationActive)),
    );
    client.deactivate(&owner, &target);
    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::StakeLocked)),
    );

    // Once the lock expires the remainder — and only the remainder —
    // comes back.
    advance_ledger(&env, SLASH_LOCK_LEDGERS);
    assert_eq!(
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
        750
    );
    assert_eq!(balance(&env, &token_id, &owner), 750);
    assert_eq!(balance(&env, &token_id, &client.address), 0);

    // The slash record outlives the stake it was taken from.
    assert_eq!(client.get_slashes(&target).len(), 1);
    assert_eq!(client.get_reputation(&target).slashed_total, 250);
    assert_eq!(client.get_reputation(&target).stake, 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn failed_slash_transfer_leaves_stake_history_and_proposal_untouched() {
    let (env, client, admin, token, treasury) = setup_failing_staking();
    let (owner, target) = register_sample(&env, &client);
    token.mint(&owner, &1_000);
    client.stake(&owner, &target, &1_000);

    let reason = String::from_str(&env, "indexed a phishing contract");
    let pid = client.propose_slash(&admin, &target, &400, &reason);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);

    token.set_failing(&true);
    assert!(client.try_execute_proposal(&admin, &pid).is_err());

    // No stake debited, no slash recorded, no withdraw lock applied, and
    // — although `execute_proposal` marks the proposal executed before
    // applying it — that mark is rolled back too, so it can be retried.
    assert_eq!(client.get_stake(&target), 1_000);
    assert_eq!(client.get_slashes(&target).len(), 0);
    assert_eq!(client.get_reputation(&target).slashed_total, 0);
    assert_eq!(client.get_reputation(&target).withdraw_locked_until, 0);
    assert!(!client.get_proposal(&pid).executed);
    assert_eq!(token.balance(&treasury), 0);
    assert_accounting_matches_token(&client, &token, &[&target]);

    token.set_failing(&false);
    client.execute_proposal(&admin, &pid);
    assert_eq!(client.get_stake(&target), 600);
    assert_eq!(client.get_slashes(&target).len(), 1);
    assert_eq!(token.balance(&treasury), 400);
    assert_accounting_matches_token(&client, &token, &[&target]);

    // The retried slash applied its lock as normal.
    client.deactivate(&owner, &target);
    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::StakeLocked)),
    );
}

#[test]
fn categories_ttl_is_extended_on_write() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);
    assert!(categories_ttl(&env, &client, &target) >= CATEGORIES_TTL_EXTEND_TO - 1);

    // `set_categories` rewrites the entry and must extend it too.
    // Keep the other persistent keys `set_categories` touches live so the
    // test isolates `Categories`; they have their own TTL coverage.
    env.as_contract(&client.address, || {
        let persistent = env.storage().persistent();
        for key in [
            DataKey::Contract(target.clone()),
            DataKey::ByCategory(Category::DeFi),
            DataKey::ByCategory(Category::Payments),
        ] {
            if persistent.has(&key) {
                persistent.extend_ttl(&key, CATEGORIES_TTL_EXTEND_TO, CATEGORIES_TTL_EXTEND_TO);
            }
        }
    });
    keep_instance_live_for_categories(&env, &client);
    advance_ledger(
        &env,
        CATEGORIES_TTL_EXTEND_TO - CATEGORIES_TTL_THRESHOLD + 1_000,
    );
    keep_instance_live_for_categories(&env, &client);
    assert!(categories_ttl(&env, &client, &target) < CATEGORIES_TTL_THRESHOLD);
    client.set_categories(&owner, &target, &cats(&env, &[Category::Payments]));
    assert!(categories_ttl(&env, &client, &target) >= CATEGORIES_TTL_EXTEND_TO - 1);
}

#[test]
fn prune_category_drops_dead_references_and_is_safe_to_repeat() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let live = register_in(&env, &client, &owner, &[Category::DeFi]);
    let gone = register_in(&env, &client, &owner, &[Category::DeFi]);

    // Simulate a dead reference the eager paths did not clean (e.g.
    // archival): remove the Contract entry behind the index's back.
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .remove(&DataKey::Contract(gone.clone()));
    });

    // The listing tolerates it, so it stays correct but pays for the walk.
    let page = client.get_active_contracts_by_category(&Category::DeFi, &0, &10);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(0).unwrap().contract_id, live);

    // Permissionless prune removes exactly the dead reference...
    assert_eq!(client.prune_category(&Category::DeFi), 1);
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::DeFi, &0, &10)
            .len(),
        1
    );

    // ...and repeating it removes nothing.
    assert_eq!(client.prune_category(&Category::DeFi), 0);
    assert_eq!(client.prune_all_contracts(), 1);
    assert_eq!(client.prune_all_contracts(), 0);
}

#[test]
fn prune_category_is_permissionless() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .remove(&DataKey::Contract(target));
    });

    // Pruning is deliberately permissionless so indexers and scheduled
    // cleanup workers can perform it without an owner or admin signature.
    env.mock_auths(&[]);
    assert_eq!(client.prune_category(&Category::DeFi), 1);
}

#[test]
fn prune_all_contracts_is_permissionless() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .remove(&DataKey::Contract(target));
    });

    // The global index has the same permissionless, idempotent contract as
    // category pruning; no authorization should be required here either.
    env.mock_auths(&[]);
    assert_eq!(client.prune_all_contracts(), 1);
}

// Issue 4: Require a minimum admin set size (#40)
#[test]
fn initialize_below_min_admins_is_refused() {
    let (env, client, admin) = setup();

    // Clear Admins so the contract behaves as uninitialized
    env.as_contract(&client.address, || {
        env.storage().instance().remove(&DataKey::Admins);
    });

    let mut admins = Vec::new(&env);
    admins.push_back(admin);
    // `initialize` touches contract storage, so it needs a real contract
    // frame to run in. Register one, then clear the admin set the
    // constructor wrote so `initialize` sees the never-initialized state
    // it is meant to guard (this is the legacy pre-constructor path).
    // MIN_ADMINS is 2; passing 1 admin must fail with AdminSetTooSmall.
    let bootstrap = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&bootstrap,));
    let res = env.as_contract(&contract_id, || {
        env.storage().instance().remove(&DataKey::Admins);
        LuminaRegistry::initialize(env.clone(), admins, 1)
    });
    assert_eq!(res, Err(RegistryError::AdminSetTooSmall));
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn initialize_without_admin_signatures_panics() {
    let (env, client, _bootstrap) = setup();
    // `initialize` only runs its no-admins-yet path when the admin set
    // the constructor wrote is absent; clear it directly in storage
    // (mirrors `initialize_below_min_admins_is_refused`).
    env.as_contract(&client.address, || {
        env.storage().instance().remove(&DataKey::Admins);
    });

    let a1 = Address::generate(&env);
    let a2 = Address::generate(&env);
    let mut admins = Vec::new(&env);
    admins.push_back(a1);
    admins.push_back(a2);

    let stranger = Address::generate(&env);
    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "initialize",
            args: (admins.clone(), 1u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.initialize(&admins, &1);
}

#[test]
fn propose_set_proposal_deposit_requires_admin_membership_and_signature() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);
    let before = proposal_count(&env, &client);

    assert_eq!(
        client.try_propose_set_proposal_deposit(&stranger, &25),
        Err(Ok(RegistryError::NotAdmin)),
    );
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_proposal_deposit(), 0);

    // Supplying an admin address is not enough: that admin must authorize
    // this exact invocation. Only the unrelated address signs here.
    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_proposal_deposit",
            args: (admin.clone(), 25i128).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    let unsigned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.propose_set_proposal_deposit(&admin, &25);
    }));
    assert!(unsigned.is_err());
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_proposal_deposit(), 0);
}

#[test]
fn propose_migrate_category_requires_admin_membership() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);
    let before = proposal_count(&env, &client);

    assert_eq!(
        client.try_propose_migrate_category(&stranger, &Category::Gaming, &Category::Nft),
        Err(Ok(RegistryError::NotAdmin)),
    );
    assert_eq!(proposal_count(&env, &client), before);

    client.propose_migrate_category(&admin, &Category::Gaming, &Category::Nft);
    assert_eq!(proposal_count(&env, &client), before + 1);
}

#[test]
fn propose_set_admin_weight_requires_admin_membership_and_signature() {
    let (env, client, admin) = setup();
    let stranger = Address::generate(&env);
    let before = proposal_count(&env, &client);

    assert_eq!(
        client.try_propose_set_admin_weight(&stranger, &admin, &2),
        Err(Ok(RegistryError::NotAdmin)),
    );
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_admin_weight(&admin), 1);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_set_admin_weight",
            args: (admin.clone(), admin.clone(), 2u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    let unsigned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.propose_set_admin_weight(&admin, &admin, &2);
    }));
    assert!(unsigned.is_err());
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_admin_weight(&admin), 1);
}

#[test]
fn negative_proposal_deposit_is_rejected_without_state_changes() {
    let (env, client, admin) = setup();
    let before = proposal_count(&env, &client);

    assert_eq!(
        client.try_propose_set_proposal_deposit(&admin, &-1),
        Err(Ok(RegistryError::InvalidProposalDeposit)),
    );
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_proposal_deposit(), 0);
}

#[test]
fn allowlisted_ttl_is_extended_on_write() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    allowlist_owner(&env, &client, &admin, &owner);

    assert!(allowlisted_ttl(&env, &client, &owner) >= ALLOWLISTED_TTL_EXTEND_TO - 1);
}

#[test]
fn allowlisted_ttl_is_extended_on_read() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    allowlist_owner(&env, &client, &admin, &owner);

    // Move far enough that the remaining TTL has fallen below the
    // extension threshold, then confirm the membership check tops it up.
    advance_ledger(
        &env,
        ALLOWLISTED_TTL_EXTEND_TO - ALLOWLISTED_TTL_THRESHOLD + 1_000,
    );
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(ALLOWLISTED_TTL_THRESHOLD, ALLOWLISTED_TTL_EXTEND_TO);
    });
    assert!(allowlisted_ttl(&env, &client, &owner) < ALLOWLISTED_TTL_THRESHOLD);

    assert!(register_as_allowed(&env, &client, &owner).is_ok());

    assert!(allowlisted_ttl(&env, &client, &owner) >= ALLOWLISTED_TTL_EXTEND_TO - 1);
}

#[test]
fn propose_admin_transfer_by_non_admin_fails() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    let new_owner = Address::generate(&env);
    let before = proposal_count(&env, &client);

    assert_eq!(
        client.try_propose_admin_transfer(&stranger, &target, &new_owner),
        Err(Ok(RegistryError::NotAdmin))
    );
    assert_eq!(proposal_count(&env, &client), before);
    assert_eq!(client.get_contract(&target).owner, owner);
}

#[test]
fn stake_moves_real_tokens_into_the_registry() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);
    mint(&env, &token_id, &owner, 1_000);
    let amount = 400i128;

    client.stake(&owner, &target, &amount);

    assert_single_auth(
        &env,
        &owner,
        &client.address,
        "stake",
        (owner.clone(), target.clone(), amount).into_val(&env),
        std::vec![AuthorizedInvocation {
            function: AuthorizedFunction::Contract((
                token_id.clone(),
                Symbol::new(&env, "transfer"),
                (owner.clone(), client.address.clone(), amount).into_val(&env),
            )),
            sub_invocations: std::vec![],
        }],
    );
    assert_eq!(client.get_stake(&target), 400);
    assert_eq!(balance(&env, &token_id, &owner), 600);
    assert_eq!(balance(&env, &token_id, &client.address), 400);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn stake_tops_up_an_existing_stake() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 300);

    mint(&env, &token_id, &owner, 200);
    stake_and_assert_solvency(&env, &client, &token_id, &owner, &target, 200);

    assert_eq!(client.get_stake(&target), 500);
    assert_eq!(balance(&env, &token_id, &client.address), 500);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn third_party_can_stake_on_be_registration() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    mint(&env, &token_id, &stranger, 500);

    stake_and_assert_solvency(&env, &client, &token_id, &stranger, &target, 100);
    assert_eq!(client.get_stake(&target), 100);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn stake_rejects_non_positive_amounts() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);
    mint(&env, &token_id, &owner, 500);

    assert_eq!(
        client.try_stake(&owner, &target, &0),
        Err(Ok(RegistryError::InvalidAmount)),
    );
    assert_eq!(
        client.try_stake(&owner, &target, &-100),
        Err(Ok(RegistryError::InvalidAmount)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn stake_rejects_an_unregistered_contract() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let owner = Address::generate(&env);
    let unregistered = Address::generate(&env);
    mint(&env, &token_id, &owner, 500);

    assert_eq!(
        client.try_stake(&owner, &unregistered, &100),
        Err(Ok(RegistryError::ContractNotFound)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn verification_is_unset_by_default() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);
    assert!(!client.is_verified(&target));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn governance_can_attest_and_later_revoke_verification() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);
    assert!(client.is_verified(&target));

    let pid = client.propose_set_verified(&admin, &target, &false);
    pass_proposal(&env, &client, &admin, pid);
    assert!(!client.is_verified(&target));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn a_registrant_cannot_verify_their_own_contract() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);

    // The owner is not an admin, and there is no non-governance path to
    // verified status at all — this is the entire value of the signal.
    assert_eq!(
        client.try_propose_set_verified(&owner, &target, &true),
        Err(Ok(RegistryError::NotAdmin)),
    );
    assert!(!client.is_verified(&target));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn verification_cannot_be_proposed_for_an_unregistered_contract() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let unregistered = Address::generate(&env);

    assert_eq!(
        client.try_propose_set_verified(&admin, &unregistered, &true),
        Err(Ok(RegistryError::ContractNotFound)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn verification_survives_the_timelock_without_early_effect() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);

    let pid = client.propose_set_verified(&admin, &target, &true);
    client.approve_proposal(&admin, &pid);

    // Approved but not executed: the attestation must not be live yet.
    assert!(!client.is_verified(&target));

    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&admin, &pid);
    assert!(client.is_verified(&target));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_moves_stake_to_the_treasury_and_records_the_reason() {
    let (env, client, admin, token_id, treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "indexed a phishing contract");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 400, &reason);

    assert_eq!(client.get_stake(&target), 600);
    assert_eq!(balance(&env, &token_id, &treasury), 400);
    assert_eq!(balance(&env, &token_id, &client.address), 600);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 1);
    let record = slashes.get(0).unwrap();
    assert_eq!(record.amount, 400);
    assert_eq!(record.reason, reason);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn repeated_slashes_accumulate_in_the_history() {
    let (env, client, admin, token_id, treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let first = String::from_str(&env, "first offence");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 200, &first);

    let second = String::from_str(&env, "second offence");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 300, &second);

    assert_eq!(client.get_stake(&target), 500);
    assert_eq!(balance(&env, &token_id, &treasury), 500);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 2);
    assert_eq!(slashes.get(0).unwrap().reason, first);
    assert_eq!(slashes.get(1).unwrap().reason, second);
    assert_eq!(client.get_reputation(&target).slashed_total, 500);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn stake_ttl_is_extended_on_write() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 100);

    // A freshly written entry only has the network's default minimum TTL;
    // the contract must have pushed it out to the configured horizon.
    assert!(stake_ttl(&env, &client, &target) >= STAKE_TTL_EXTEND_TO - 1);
}

#[test]
fn stake_survives_a_ledger_advance_past_the_default_ttl() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 100);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    keep_instance_alive(&env, &client);
    advance_ledger(&env, default_ttl + 1_000);

    assert_eq!(client.get_stake(&target), 100);
    assert_eq!(client.get_reputation(&target).stake, 100);
}

#[test]
fn stake_ttl_is_extended_on_read() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 100);

    keep_instance_alive(&env, &client);
    // Move far enough that the remaining TTL has fallen below the
    // extension threshold, then confirm a plain read tops it back up.
    advance_ledger(&env, STAKE_TTL_EXTEND_TO - STAKE_TTL_THRESHOLD + 1_000);
    keep_instance_alive(&env, &client);
    let before = stake_ttl(&env, &client, &target);
    assert!(before < STAKE_TTL_THRESHOLD);

    assert_eq!(client.get_stake(&target), 100);

    assert!(stake_ttl(&env, &client, &target) >= STAKE_TTL_EXTEND_TO - 1);
}

#[test]
fn slash_cannot_exceed_the_staked_balance() {
    let (env, client, admin, token_id, treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 100);

    let reason = String::from_str(&env, "over-slash");
    let pid = client.propose_slash(&admin, &target, &500, &reason);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);

    // The proposal passes governance but reverts on execution rather than
    // taking tokens the registry is not holding for this registration.
    assert_eq!(
        client.try_execute_proposal(&admin, &pid),
        Err(Ok(RegistryError::InsufficientStake)),
    );
    assert_eq!(client.get_stake(&target), 100);
    assert_eq!(balance(&env, &token_id, &treasury), 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slashing_a_registration_with_no_stake_is_rejected() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_sample(&env, &client);

    let reason = String::from_str(&env, "nothing at stake");
    let pid = client.propose_slash(&admin, &target, &1, &reason);
    client.approve_proposal(&admin, &pid);
    advance_ledger(&env, TIMELOCK_LEDGERS);

    assert_eq!(
        client.try_execute_proposal(&admin, &pid),
        Err(Ok(RegistryError::InsufficientStake)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_cannot_be_proposed_for_an_unregistered_contract() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let unregistered = Address::generate(&env);
    let reason = String::from_str(&env, "unknown");

    assert_eq!(
        client.try_propose_slash(&admin, &unregistered, &100, &reason),
        Err(Ok(RegistryError::ContractNotFound)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_cannot_be_proposed_for_a_non_positive_amount() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 100);
    let reason = String::from_str(&env, "zero");

    assert_eq!(
        client.try_propose_slash(&admin, &target, &0, &reason),
        Err(Ok(RegistryError::InvalidAmount)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_cannot_be_proposed_by_a_non_admin() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 100);
    let reason = String::from_str(&env, "self-serving");

    assert_eq!(
        client.try_propose_slash(&owner, &target, &50, &reason),
        Err(Ok(RegistryError::NotAdmin)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_returns_the_full_stake_once_the_owner_has_deactivated() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 750);

    client.deactivate(&owner, &target);
    assert_eq!(
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
        750
    );

    assert_eq!(client.get_stake(&target), 0);
    assert_eq!(balance(&env, &token_id, &owner), 750);
    assert_eq!(balance(&env, &token_id, &client.address), 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_is_refused_while_the_registration_is_still_active() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

    // Still listed and still benefiting from the stake.
    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::RegistrationActive)),
    );
    assert_eq!(client.get_stake(&target), 500);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_is_refused_for_anyone_without_stake() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 500);
    let stranger = Address::generate(&env);
    client.deactivate(&owner, &target);

    assert_eq!(
        client.try_withdraw_stake(&stranger, &target),
        Err(Ok(RegistryError::InsufficientStake)),
    );
    assert_eq!(client.get_stake(&target), 500);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_is_refused_when_there_is_nothing_staked() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_sample(&env, &client);
    client.deactivate(&owner, &target);

    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::InsufficientStake)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_is_frozen_while_a_slash_is_still_recent() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "under investigation");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 200, &reason);

    client.deactivate(&owner, &target);

    // Deactivated and owned by the caller, but the slash lock is what
    // stops the owner emptying the remainder before a second slash can
    // clear its own timelock.
    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::StakeLocked)),
    );
    assert_eq!(client.get_stake(&target), 800);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn withdraw_reopens_once_the_slash_lock_elapses() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "under investigation");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 200, &reason);
    client.deactivate(&owner, &target);

    advance_ledger(&env, SLASH_LOCK_LEDGERS);

    // Only what survived the slash comes back.
    assert_eq!(
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
        800
    );
    assert_eq!(balance(&env, &token_id, &owner), 800);
    assert_eq!(client.get_stake(&target), 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn contract_profile_joins_the_entry_with_its_reputation() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 600);

    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);

    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.entry.contract_id, target);
    assert_eq!(profile.entry.owner, owner);
    assert!(profile.entry.active);
    assert_eq!(profile.reputation.stake, 600);
    assert!(profile.reputation.verified);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn contract_profile_rejects_an_unregistered_contract() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let unregistered = Address::generate(&env);

    assert_eq!(
        client.try_get_contract_profile(&unregistered),
        Err(Ok(RegistryError::ContractNotFound)),
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn active_profiles_track_active_contracts_and_carry_reputation() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (_o1, staked) = register_and_stake(&env, &client, &token_id, 250);
    let (owner2, plain) = register_sample(&env, &client);

    let profiles = client.get_active_profiles(&0, &10);
    assert_eq!(profiles.len(), client.get_active_contracts(&0, &10).len());
    assert_eq!(profiles.len(), 2);

    let with_stake = profiles
        .iter()
        .find(|p| p.entry.contract_id == staked)
        .unwrap();
    assert_eq!(with_stake.reputation.stake, 250);
    let without = profiles
        .iter()
        .find(|p| p.entry.contract_id == plain)
        .unwrap();
    assert_eq!(without.reputation.stake, 0);

    // Deactivation drops it from the profile listing exactly as it does
    // from the plain listing.
    client.deactivate(&owner2, &plain);
    assert_eq!(client.get_active_profiles(&0, &10).len(), 1);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn active_profiles_paginate_like_active_contracts() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    for _ in 0..5 {
        register_sample(&env, &client);
    }

    assert_eq!(client.get_active_profiles(&0, &2).len(), 2);
    assert_eq!(client.get_active_profiles(&2, &2).len(), 2);
    assert_eq!(client.get_active_profiles(&4, &2).len(), 1);
    assert_eq!(client.get_active_profiles(&5, &2).len(), 0);
    assert_eq!(client.get_active_profiles(&99, &2).len(), 0);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn categories_ttl_is_extended_on_read() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    keep_instance_live_for_categories(&env, &client);
    // Move far enough that the remaining TTL has fallen below the
    // extension threshold, then confirm a plain read tops it back up.
    advance_ledger(
        &env,
        CATEGORIES_TTL_EXTEND_TO - CATEGORIES_TTL_THRESHOLD + 1_000,
    );
    keep_instance_live_for_categories(&env, &client);
    assert!(categories_ttl(&env, &client, &target) < CATEGORIES_TTL_THRESHOLD);

    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::DeFi])
    );

    assert!(categories_ttl(&env, &client, &target) >= CATEGORIES_TTL_EXTEND_TO - 1);
}

#[test]
fn ownership_transfer_preserves_stake_and_verification() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);
    let new_owner = Address::generate(&env);

    mint(&env, &token_id, &owner, 500);
    stake_and_assert_solvency(&env, &client, &token_id, &owner, &target, 500);
    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);

    transfer_by_owner(&client, &owner, &target, &new_owner);

    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.entry.owner, new_owner);
    assert_eq!(profile.reputation.stake, 500);
    assert!(profile.reputation.verified);
    assert_eq!(client.get_stake(&target), 500);

    assert_eq!(
        client.try_withdraw_stake(&owner, &target),
        Err(Ok(RegistryError::RegistrationActive)),
    );
    client.deactivate(&new_owner, &target);
    assert_eq!(
        client.try_withdraw_stake(&new_owner, &target),
        Err(Ok(RegistryError::InsufficientStake)),
    );
    assert_eq!(
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
        500
    );
    assert_eq!(client.get_stake(&target), 0);
    assert!(client.is_verified(&target));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn categories_and_reputation_are_independent() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    mint(&env, &token_id, &owner, 500);
    stake_and_assert_solvency(&env, &client, &token_id, &owner, &target, 500);
    let pid = client.propose_set_verified(&admin, &target, &true);
    pass_proposal(&env, &client, &admin, pid);

    // Refiling the contract must not disturb its stake or attestation.
    client.set_categories(&owner, &target, &cats(&env, &[Category::Payments]));

    let profile = client.get_contract_profile(&target);
    assert_eq!(profile.reputation.stake, 500);
    assert!(profile.reputation.verified);
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Payments, &0, &10)
            .len(),
        1,
    );
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn deregister_requires_deactivated_and_unstaked() {
    let (env, client, _admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 100);

    // Still active.
    assert_eq!(
        client.try_deregister(&owner, &target),
        Err(Ok(RegistryError::RegistrationActive)),
    );

    client.deactivate(&owner, &target);

    // Still staked.
    assert_eq!(
        client.try_deregister(&owner, &target),
        Err(Ok(RegistryError::StakeNotEmpty)),
    );
    assert_solvency(&env, &client, &token_id);

    // Non-owner cannot deregister even once eligible.
    let stranger = Address::generate(&env);
    assert_eq!(
        client.try_deregister(&stranger, &target),
        Err(Ok(RegistryError::NotOwner)),
    );
}

#[test]
fn deregister_keeps_slash_history_for_audit() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

    let reason = String::from_str(&env, "kept for audit");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);
    client.deactivate(&owner, &target);

    advance_ledger(&env, SLASH_LOCK_LEDGERS);
    withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target);
    client.deregister(&owner, &target);

    assert_eq!(client.get_slashes(&target).len(), 1);
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn owner_can_respond_to_slash() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "malicious behavior");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let response = String::from_str(&env, "This was a false accusation");
    client.respond_to_slash(&owner, &target, &0, &response);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 1);
    let record = slashes.get(0).unwrap();
    assert_eq!(record.response, Some(response));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn respond_to_slash_requires_owner() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (_owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "policy violation");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let stranger = Address::generate(&env);
    let response = String::from_str(&env, "Not my contract");

    assert_eq!(
        client.try_respond_to_slash(&stranger, &target, &0, &response),
        Err(Ok(RegistryError::NotOwner))
    );
}

#[test]
fn respond_to_slash_rejects_invalid_index() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "policy violation");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let response = String::from_str(&env, "This index doesn't exist");

    assert_eq!(
        client.try_respond_to_slash(&owner, &target, &999, &response),
        Err(Ok(RegistryError::SlashNotFound))
    );
}

#[test]
fn respond_to_slash_rejects_empty_response() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "policy violation");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let empty_response = String::from_str(&env, "");

    assert_eq!(
        client.try_respond_to_slash(&owner, &target, &0, &empty_response),
        Err(Ok(RegistryError::InvalidInput))
    );
}

#[test]
fn respond_to_slash_rejects_duplicate_response() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "malicious behavior");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let first_response = String::from_str(&env, "First response");
    client.respond_to_slash(&owner, &target, &0, &first_response);

    let second_response = String::from_str(&env, "Trying to change response");
    assert_eq!(
        client.try_respond_to_slash(&owner, &target, &0, &second_response),
        Err(Ok(RegistryError::ResponseAlreadyExists))
    );
}

#[test]
fn owner_can_respond_to_multiple_slashes() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let first_reason = String::from_str(&env, "first offence");
    slash_and_assert_solvency(
        &env,
        &client,
        &token_id,
        &admin,
        &target,
        100,
        &first_reason,
    );

    let second_reason = String::from_str(&env, "second offence");
    slash_and_assert_solvency(
        &env,
        &client,
        &token_id,
        &admin,
        &target,
        100,
        &second_reason,
    );

    let first_response = String::from_str(&env, "Response to first");
    client.respond_to_slash(&owner, &target, &0, &first_response);

    let second_response = String::from_str(&env, "Response to second");
    client.respond_to_slash(&owner, &target, &1, &second_response);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 2);
    assert_eq!(slashes.get(0).unwrap().response, Some(first_response));
    assert_eq!(slashes.get(1).unwrap().response, Some(second_response));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_response_is_visible_in_get_slashes() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

    let reason = String::from_str(&env, "governance reason");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    // Initially no response
    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.get(0).unwrap().response, None);

    // After adding response
    let response = String::from_str(&env, "owner explanation");
    client.respond_to_slash(&owner, &target, &0, &response);

    let slashes = client.get_slashes(&target);
    let record = slashes.get(0).unwrap();
    assert_eq!(record.amount, 100);
    assert_eq!(record.reason, reason);
    assert_eq!(record.response, Some(response));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn slash_response_persists_after_deregistration() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

    let reason = String::from_str(&env, "for audit");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);

    let response = String::from_str(&env, "owner's side of story");
    client.respond_to_slash(&owner, &target, &0, &response);

    client.deactivate(&owner, &target);
    advance_ledger(&env, SLASH_LOCK_LEDGERS);
    withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target);
    client.deregister(&owner, &target);

    let slashes = client.get_slashes(&target);
    assert_eq!(slashes.len(), 1);
    assert_eq!(slashes.get(0).unwrap().response, Some(response));
    assert_solvency(&env, &client, &token_id);
}

#[test]
fn response_already_exists_on_second_submission() {
    let (env, client, admin, token_id, _treasury) = setup_staking();
    let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);
    let reason = String::from_str(&env, "test");
    slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 100, &reason);
    let first = String::from_str(&env, "first reply");
    client.respond_to_slash(&owner, &target, &0, &first);
    let second = String::from_str(&env, "second reply");
    assert_eq!(
        client.try_respond_to_slash(&owner, &target, &0, &second),
        Err(Ok(RegistryError::ResponseAlreadyExists))
    );
}
