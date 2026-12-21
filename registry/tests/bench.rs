// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Resource ceilings for the entrypoints listed in the crate docs, "Resource
//! cost benchmarks". Keep that table and the constants here identical.
//!
//! The built wasm is invoked rather than the native contract, because native
//! execution underestimates CPU and memory. Run `make test`, or build for
//! `wasm32v1-none --release` first.

use lumina_registry::{Category, LuminaRegistryClient};
use soroban_sdk::{testutils::Address as _, vec, Address, Env, String};
use std::path::PathBuf;

/// Registrations already stored when a call is measured, and the page size.
const REGISTRY_SIZE: u32 = 50;

const REGISTER_CPU: u64 = 25_000_000;
const ACTIVE_CPU: u64 = 27_000_000;
const BY_CATEGORY_CPU: u64 = 27_000_000;
const ACTIVE_MEM: u64 = 6_000_000;

fn register_one(env: &Env, client: &LuminaRegistryClient) {
    client.register_contract(
        &Address::generate(env),
        &Address::generate(env),
        &String::from_str(env, "Benchmark"),
        &String::from_str(env, "A benchmark registration"),
        &vec![env, Category::DeFi],
    );
}

/// The wasm registry holding [`REGISTRY_SIZE`] registrations.
fn setup() -> (Env, LuminaRegistryClient<'static>) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32v1-none/release/lumina_registry.wasm");
    let wasm =
        std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {} ({e})", path.display()));

    let env = Env::default();
    // The wasm upload and 50 registration calls each require more CPU than
    // the host's 100M-instruction per-call default. Remove the limit for
    // setup, then restore it before each measurement so the ceiling assertion
    // reflects the real per-call budget headroom.
    // reset_unlimited also resets the auth tracker, so re-enable mock auth
    // afterwards to restore the recording mode.
    env.mock_all_auths_allowing_non_root_auth();
    env.cost_estimate().budget().reset_unlimited();
    env.mock_all_auths_allowing_non_root_auth();
    let admin = Address::generate(&env);
    let registry = env.register(wasm.as_slice(), (&admin,));
    let client = LuminaRegistryClient::new(&env, &registry);
    for _ in 0..REGISTRY_SIZE {
        register_one(&env, &client);
    }
    // Restore the default limit so each measurement test starts from a clean
    // per-call budget window.
    env.cost_estimate().budget().reset_default();
    env.mock_all_auths_allowing_non_root_auth();
    (env, client)
}

/// Check the cost of the last contract invocation.
fn assert_within(what: &str, metric: &str, used: u64, ceiling: u64) {
    assert!(
        used <= ceiling,
        "{what} used {used} {metric}, over its ceiling of {ceiling}"
    );
}

fn cpu(env: &Env) -> u64 {
    env.cost_estimate().budget().cpu_instruction_cost()
}

fn memory(env: &Env) -> u64 {
    env.cost_estimate().budget().memory_bytes_cost()
}

#[test]
fn register_contract_stays_within_its_ceiling() {
    let (env, client) = setup();
    env.cost_estimate().budget().reset_unlimited();
    register_one(&env, &client);
    assert_within(
        "register_contract",
        "CPU instructions",
        cpu(&env),
        REGISTER_CPU,
    );
}

#[test]
fn get_active_contracts_stays_within_its_ceilings() {
    let (env, client) = setup();
    env.cost_estimate().budget().reset_unlimited();
    let page = client.get_active_contracts(&0, &REGISTRY_SIZE);
    let (used_cpu, used_mem) = (cpu(&env), memory(&env));
    assert_eq!(page.len(), REGISTRY_SIZE);
    assert_within(
        "get_active_contracts",
        "CPU instructions",
        used_cpu,
        ACTIVE_CPU,
    );
    assert_within("get_active_contracts", "memory bytes", used_mem, ACTIVE_MEM);
}

#[test]
fn get_active_contracts_by_category_stays_within_its_ceiling() {
    let (env, client) = setup();
    env.cost_estimate().budget().reset_unlimited();
    let page = client.get_active_contracts_by_category(&Category::DeFi, &0, &REGISTRY_SIZE);
    let used_cpu = cpu(&env);
    assert_eq!(page.len(), REGISTRY_SIZE);
    assert_within(
        "get_active_contracts_by_category",
        "CPU instructions",
        used_cpu,
        BY_CATEGORY_CPU,
    );
}
