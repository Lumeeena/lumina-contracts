// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Helpers shared by the registry's integration tests.
//!
//! The SDK's event API hands back XDR events, not typed `(emitter, topics,
//! data)` tuples, so payload checks build the expected event from literal
//! values and compare it with what the host recorded.

#![allow(dead_code, unused_imports)]

pub use lumina_registry::*;
pub use soroban_sdk::testutils::{
    storage::Persistent as _, Address as _, AuthorizedFunction, AuthorizedInvocation, Events,
    Ledger, MockAuth, MockAuthInvoke,
};
use soroban_sdk::{contract, contractimpl, contracttype};
pub use soroban_sdk::{
    token, xdr, Address, Bytes, BytesN, Env, IntoVal, String, Symbol, TryFromVal, Val, Vec,
};

/// How many events in the last invocation equal `expected`.
pub fn emitted_count(env: &Env, expected: &xdr::ContractEvent) -> usize {
    env.events()
        .all()
        .events()
        .iter()
        .filter(|e| *e == expected)
        .count()
}

pub mod registry_v1_wasm {
    soroban_sdk::contractimport!(file = "../target/wasm32v1-none/release/lumina_registry.wasm");
}

pub mod registry_v2_wasm {
    soroban_sdk::contractimport!(file = "../target/wasm32v1-none/release/lumina_registry_v2.wasm");
}

/// Set up a registry with a 2-of-3 multi-sig admin.
pub fn setup_multisig() -> (
    Env,
    LuminaRegistryClient<'static>,
    Address,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();
    let a1 = Address::generate(&env);
    let a2 = Address::generate(&env);
    let a3 = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&a1,));
    let client = LuminaRegistryClient::new(&env, &contract_id);

    let add_a2 = client.propose_add_admin(&a1, &a2);
    pass_proposal(&env, &client, &a1, add_a2);
    let add_a3 = client.propose_add_admin(&a1, &a3);
    pass_proposal(&env, &client, &a1, add_a3);
    let change_threshold = client.propose_change_threshold(&a1, &2);
    client.approve_proposal(&a1, &change_threshold);
    client.approve_proposal(&a2, &change_threshold);
    advance_ledger(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a1, &change_threshold);
    (env, client, a1, a2, a3)
}

/// Set up a registry with a single admin for tests that don't need multi-sig.
pub fn setup() -> (Env, LuminaRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(LuminaRegistry, (&admin,));
    let client = LuminaRegistryClient::new(&env, &contract_id);
    (env, client, admin)
}

/// Build a `Vec<Category>` from a slice, for readability at call sites.
pub fn cats(env: &Env, list: &[Category]) -> Vec<Category> {
    let mut v = Vec::new(env);
    for category in list {
        v.push_back(*category);
    }
    v
}

/// The category tests that don't care which category is used still need
/// one, since registration requires at least one.
pub fn default_cats(env: &Env) -> Vec<Category> {
    cats(env, &[Category::Infrastructure])
}

pub fn register_sample(env: &Env, client: &LuminaRegistryClient) -> (Address, Address) {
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

pub fn register_for(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> Address {
    let target = Address::generate(env);
    client.register_contract(
        owner,
        &target,
        &String::from_str(env, "Test Contract"),
        &String::from_str(env, "A test contract"),
        &default_cats(env),
    );
    target
}

/// Register under an explicit category selection.
pub fn register_in(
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

pub fn page_contains(entries: &Vec<ContractEntry>, contract_id: &Address) -> bool {
    entries.iter().any(|e| &e.contract_id == contract_id)
}

/// Advance the mock ledger by `n` ledgers.
pub fn advance_ledger(env: &Env, n: u32) {
    let seq = env.ledger().sequence();
    env.ledger().set_sequence_number(seq + n);
}

pub fn assert_single_auth(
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

pub fn register_named(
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

pub fn register_as_allowed(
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

/// Reassign `target` through governance: propose, approve, wait out the
/// timelock, execute. Admin transfers have no shortcut.
pub fn admin_transfer(
    env: &Env,
    client: &LuminaRegistryClient,
    admin: &Address,
    target: &Address,
    new_owner: &Address,
) {
    let pid = client.propose_admin_transfer(admin, target, new_owner);
    pass_proposal(env, client, admin, pid);
}

pub fn transfer_by_owner(
    client: &LuminaRegistryClient,
    owner: &Address,
    contract_id: &Address,
    new_owner: &Address,
) {
    client.propose_ownership_transfer(owner, contract_id, new_owner);
    client.accept_ownership(new_owner, contract_id);
}

//
// The registry is deployed natively so these run under the shortened
// `cfg(test)` timelock. The *incoming* code is the real `registry-v2` wasm,
// so `execute_proposal` performs a genuine wasm swap; the old code being
// replaced is the native registry under test.
/// Drive a native registry through the governance upgrade flow.
///
/// `__constructor` sets a 1-of-1 threshold, so a single approval readies
/// the proposal; the timelock then has to elapse before `execute_proposal`
/// swaps the code. This is the only path that changes the wasm — the direct
/// `upgrade` entrypoint no longer exists (#36).
pub fn govern_upgrade(
    env: &Env,
    client: &LuminaRegistryClient,
    admin: &Address,
    new_wasm_hash: &BytesN<32>,
) {
    let pid = client.propose_upgrade(admin, new_wasm_hash);
    client.approve_proposal(admin, &pid);
    advance_ledger(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

/// A registry with a live Stellar Asset Contract as its stake token and
/// staking already opened through governance.
///
/// Returns `(env, client, admin, token_id, treasury)`.
pub fn setup_staking() -> (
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
pub fn pass_proposal(env: &Env, client: &LuminaRegistryClient, admin: &Address, pid: u32) {
    client.approve_proposal(admin, &pid);
    advance_ledger(env, TIMELOCK_LEDGERS);
    client.execute_proposal(admin, &pid);
}

pub fn mint(env: &Env, token_id: &Address, to: &Address, amount: i128) {
    token::StellarAssetClient::new(env, token_id).mint(to, &amount);
}

pub fn balance(env: &Env, token_id: &Address, of: &Address) -> i128 {
    token::Client::new(env, token_id).balance(of)
}

/// Keep the contract instance (and thus the test's other state) loadable
/// while the ledger moves far past the default entry TTL, so a test can
/// isolate the TTL behaviour of a single persistent key.
pub fn keep_instance_alive(env: &Env, client: &LuminaRegistryClient) {
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    });
}

//
// Real stake tokens can refuse a transfer — a frozen trustline, an
// insufficient balance, a clawback-enabled asset. Every staking path moves
// tokens before writing its own bookkeeping, and relies on the failed
// transfer aborting the whole invocation so that nothing it wrote
// survives. These tests use a token that fails on demand to check that the
// registry's stored balances never drift from what the token reports.
#[contracttype]
pub enum FailingTokenKey {
    Balance(Address),
    Failing,
}

/// A minimal SEP-41-shaped token whose `transfer` can be switched to fail.
#[contract]
pub struct FailingToken;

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

/// Like [`setup_staking`], but with a [`FailingToken`] as the stake token.
pub fn setup_failing_staking() -> (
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
pub fn assert_accounting_matches_token(
    client: &LuminaRegistryClient,
    token: &FailingTokenClient,
    registrations: &[&Address],
) {
    let recorded: i128 = registrations.iter().map(|r| client.get_stake(r)).sum();
    assert_eq!(recorded, token.balance(&client.address));
}

/// Keep the contract instance loadable while the ledger moves far past the
/// default entry TTL, so the test isolates the `Categories` key.
pub fn keep_instance_live_for_categories(env: &Env, client: &LuminaRegistryClient) {
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(CATEGORIES_TTL_THRESHOLD, CATEGORIES_TTL_EXTEND_TO);
    });
}

/// The XDR form of the event `topic` emitted by `emitter` with `data`, built
/// the way the host records it. The field order it pins is the order of the
/// tuple the caller passes in.
pub fn expected_event(
    env: &Env,
    emitter: &Address,
    topic: &str,
    data: impl IntoVal<Env, Val>,
) -> xdr::ContractEvent {
    let topics: Vec<Val> = Vec::from_array(env, [Symbol::new(env, topic).to_val()]);
    let data = xdr::ScVal::try_from_val(env, &data.into_val(env)).unwrap();
    let contract_id = match xdr::ScVal::try_from_val(env, &emitter.to_val()).unwrap() {
        xdr::ScVal::Address(xdr::ScAddress::Contract(id)) => id,
        other => panic!("expected a contract address, got {other:?}"),
    };
    xdr::ContractEvent {
        ext: xdr::ExtensionPoint::V0,
        type_: xdr::ContractEventType::Contract,
        contract_id: Some(contract_id),
        body: xdr::ContractEventBody::V0(xdr::ContractEventV0 {
            topics: topics.into(),
            data,
        }),
    }
}

/// Whether the last invocation emitted `expected`. `events().all()` only
/// covers the most recent invocation, so call this before any further call.
pub fn emitted(env: &Env, expected: &xdr::ContractEvent) -> bool {
    env.events().all().events().iter().any(|e| e == expected)
}

/// Whether the last invocation emitted an event from `emitter` whose first
/// topic is `topic`, whatever its payload.
pub fn emitted_topic(env: &Env, emitter: &Address, topic: &str) -> bool {
    let topic = xdr::ScVal::try_from_val(env, &Symbol::new(env, topic)).unwrap();
    env.events()
        .all()
        .filter_by_contract(emitter)
        .events()
        .iter()
        .any(|e| match &e.body {
            xdr::ContractEventBody::V0(body) => body.topics.first() == Some(&topic),
        })
}
