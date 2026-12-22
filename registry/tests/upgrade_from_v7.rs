// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Upgrades a frozen version 7 deployment to today's code and reads back
//! everything version 7 wrote.
//!
//! `registry-v2` looks forward: it proves that a *future* contract can read
//! what today's code writes. This file looks back. The fixture in
//! `tests/fixtures/v7` is the version 7 wasm plus the ledger entries that wasm
//! wrote, both committed, so nothing here depends on today's storage types
//! agreeing with themselves.
//!
//! Every test loads those entries, passes an upgrade through version 7's own
//! governance, and only then calls today's wasm.
//!
//! Rebuild the fixture with `scripts/build-v7-fixture.sh`.
//!
//! Issue #494: Keep a frozen version 7 fixture and test upgrading from it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use soroban_sdk::testutils::{EnvTestConfig, Ledger};
use soroban_sdk::xdr::{
    ContractExecutable, ContractId, Hash, LedgerEntryData, LedgerKey, ScAddress, ScVal,
};
use soroban_sdk::{token, vec, Address, Env, IntoVal, String, TryFromVal, Val};

use lumina_registry::{
    Attestation, Category, ContractEntry, LuminaRegistryClient, ProposalAction, RegistrationWindow,
    RegistryError, SlashRecord, CONTRACT_VERSION, TIMELOCK_LEDGERS,
};

/// Version 7's own client, generated from the frozen wasm.
mod v7 {
    soroban_sdk::contractimport!(file = "tests/fixtures/v7/lumina_registry_v7.wasm");
}

/// The wasm a deployment would be upgraded to.
const TODAY_WASM: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../target/wasm32v1-none/release/lumina_registry.wasm"
));

/// Every `DataKey` version 7 writes. `Previous*` and `Admin` are included even
/// though today's entrypoints barely use them: a live deployment holds them.
const V7_KEYS: &[&str] = &[
    "Admin",
    "Admins",
    "AllContracts",
    "AllowlistEnabled",
    "Allowlisted",
    "Attestations",
    "ByCategory",
    "Categories",
    "Contract",
    "ContractCount",
    "Expiry",
    "MinimumStake",
    "OwnerContracts",
    "PreviousStakeToken",
    "PreviousTreasury",
    "ProposalCount",
    "ProposalData",
    "RegistrationFee",
    "RegistrationRateLimit",
    "RegistrationRateWindow",
    "RegistrationWindow",
    "Slashes",
    "Stake",
    "StakeToken",
    "SupersededBy",
    "Tags",
    "Threshold",
    "TotalRegistered",
    "TotalStaked",
    "Treasury",
    "Verified",
    "VerifiedCount",
    "WithdrawLockedUntil",
];

// ─── The deployment recorded in the fixture ─────────────────────────────────

/// Version 7's timelock. Not today's constant: the fixture must not change if
/// that one does.
const V7_TIMELOCK: u32 = 17_280;
const V7_EXPIRY: u32 = 5_256_000;
const START_LEDGER: u32 = 1_000;

const RATE_LIMIT: u32 = 3;
const RATE_WINDOW: u32 = 1_000_000;
const FEE: i128 = 10;
const MINIMUM_STAKE: i128 = 500;
const OWNER_FUNDS: i128 = 10_000;
const ALPHA_STAKE: i128 = 1_000;
const ALPHA_SLASH: i128 = 250;
const GAMMA_STAKE: i128 = 600;

/// Addresses used by the fixture. All but the registry's are fixed, so that a
/// test can name them without reading them back from the storage it is checking.
struct Actors {
    registry: Address,
    admin: Address,
    second_admin: Address,
    owner: Address,
    other_owner: Address,
    attester: Address,
    old_treasury: Address,
    treasury: Address,
    /// Active, staked, slashed, verified, tagged and attested.
    alpha: Address,
    /// Deactivated and superseded by `alpha`.
    beta: Address,
    /// Active and staked, owned by `other_owner`.
    gamma: Address,
    /// Registered and then deregistered.
    removed: Address,
}

/// Named because the constructor needs it before there are [`Actors`].
const ADMIN: u8 = 2;

fn address(env: &Env, id: u8) -> Address {
    Address::try_from_val(env, &ScAddress::Contract(ContractId(Hash([id; 32])))).unwrap()
}

impl Actors {
    fn new(env: &Env, registry: Address) -> Self {
        Actors {
            registry,
            admin: address(env, ADMIN),
            second_admin: address(env, 3),
            owner: address(env, 4),
            other_owner: address(env, 5),
            attester: address(env, 6),
            old_treasury: address(env, 7),
            treasury: address(env, 8),
            alpha: address(env, 11),
            beta: address(env, 12),
            gamma: address(env, 13),
            removed: address(env, 14),
        }
    }
}

fn text(env: &Env, value: &str) -> String {
    String::from_str(env, value)
}

fn advance(env: &Env, ledgers: u32) {
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ledgers);
}

/// Pass a proposal through version 7's governance with both admins.
fn pass_v7(env: &Env, registry: &v7::Client, actors: &Actors, proposal: u32) {
    registry.approve_proposal(&actors.admin, &proposal);
    registry.approve_proposal(&actors.second_admin, &proposal);
    advance(env, V7_TIMELOCK);
    registry.execute_proposal(&proposal);
}

/// Drive the version 7 wasm, through its own entrypoints only, until it has
/// written every key in [`V7_KEYS`].
fn populate_v7(env: &Env) {
    let a = Actors::new(env, env.register(v7::WASM, (address(env, ADMIN),)));
    let registry = v7::Client::new(env, &a.registry);

    // Governance: two admins, both required.
    let pid = registry.propose_add_admin(&a.admin, &a.second_admin);
    registry.approve_proposal(&a.admin, &pid);
    advance(env, V7_TIMELOCK);
    registry.execute_proposal(&pid);
    let pid = registry.propose_change_threshold(&a.admin, &2);
    registry.approve_proposal(&a.admin, &pid);
    advance(env, V7_TIMELOCK);
    registry.execute_proposal(&pid);

    // Staking, configured twice so the `Previous*` keys are written.
    let old_token = env
        .register_stellar_asset_contract_v2(a.admin.clone())
        .address();
    let token = env
        .register_stellar_asset_contract_v2(a.admin.clone())
        .address();
    let pid = registry.propose_configure_staking(&a.admin, &old_token, &a.old_treasury);
    pass_v7(env, &registry, &a, pid);
    let pid = registry.propose_configure_staking(&a.admin, &token, &a.treasury);
    pass_v7(env, &registry, &a, pid);
    let mint = token::StellarAssetClient::new(env, &token);
    mint.mint(&a.owner, &OWNER_FUNDS);
    mint.mint(&a.other_owner, &OWNER_FUNDS);

    // Registration policy.
    let pid = registry.propose_configure_minimum_stake(&a.admin, &MINIMUM_STAKE);
    pass_v7(env, &registry, &a, pid);
    let pid = registry.propose_set_registration_fee(&a.admin, &FEE);
    pass_v7(env, &registry, &a, pid);
    let pid = registry.propose_set_rate_limit(&a.admin, &RATE_LIMIT, &RATE_WINDOW);
    pass_v7(env, &registry, &a, pid);

    // Registrations.
    registry.register_contract(
        &a.owner,
        &a.alpha,
        &text(env, "Alpha"),
        &text(env, "Lending market"),
        &vec![env, v7::Category::DeFi, v7::Category::Payments],
    );
    registry.register_contract(
        &a.owner,
        &a.beta,
        &text(env, "Beta"),
        &text(env, "Retired market"),
        &vec![env, v7::Category::DeFi],
    );
    registry.register_contract(
        &a.other_owner,
        &a.removed,
        &text(env, "Removed"),
        &text(env, "Deregistered"),
        &vec![env, v7::Category::Nft],
    );
    registry.register_contract(
        &a.other_owner,
        &a.gamma,
        &text(env, "Gamma"),
        &text(env, "Price feed"),
        &vec![env, v7::Category::Oracle],
    );
    registry.deactivate(&a.other_owner, &a.removed);
    registry.deregister(&a.other_owner, &a.removed);

    registry.set_tags(
        &a.owner,
        &a.alpha,
        &vec![env, text(env, "lending"), text(env, "audited")],
    );
    registry.attest(&a.attester, &a.alpha, &text(env, "used in production"));
    registry.set_superseded_by(&a.owner, &a.beta, &a.alpha);
    registry.deactivate(&a.owner, &a.beta);

    // Stake and reputation.
    registry.stake(&a.owner, &a.alpha, &ALPHA_STAKE);
    registry.stake(&a.other_owner, &a.gamma, &GAMMA_STAKE);
    let pid = registry.propose_set_verified(&a.admin, &a.alpha, &true);
    pass_v7(env, &registry, &a, pid);
    let pid = registry.propose_slash(
        &a.admin,
        &a.alpha,
        &ALPHA_SLASH,
        &text(env, "missed disclosure"),
    );
    pass_v7(env, &registry, &a, pid);
    registry.respond_to_slash(&a.owner, &a.alpha, &0, &text(env, "disclosed since"));

    // Permissioned registration, last so that it does not block the above.
    let pid = registry.propose_set_allowlisted(&a.admin, &a.owner, &true);
    pass_v7(env, &registry, &a, pid);
    let pid = registry.propose_set_allowlist_enabled(&a.admin, &true);
    pass_v7(env, &registry, &a, pid);

    // Two proposals still in flight: one half approved, one ready and waiting
    // out its timelock.
    let half = registry.propose_set_registration_fee(&a.second_admin, &25);
    registry.approve_proposal(&a.second_admin, &half);
    let ready = registry.propose_set_verified(&a.admin, &a.gamma, &true);
    registry.approve_proposal(&a.admin, &ready);
    registry.approve_proposal(&a.second_admin, &ready);
}

/// The in-flight proposals are the last two `populate_v7` creates.
fn in_flight(proposal_count: u32) -> (u32, u32) {
    (proposal_count - 2, proposal_count - 1)
}

// ─── Fixture ────────────────────────────────────────────────────────────────

fn storage_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v7/storage.json")
}

fn configure(env: &mut Env) {
    env.set_config(EnvTestConfig {
        capture_snapshot_at_drop: false,
    });
    env.mock_all_auths();
    // Both wasm files are far larger than the default test budget allows for.
    env.cost_estimate().budget().reset_unlimited();
}

/// Writes `storage.json`. Run by `scripts/build-v7-fixture.sh`, never by a
/// plain `cargo test`: a fixture that rewrites itself is not frozen.
#[test]
#[ignore = "run through scripts/build-v7-fixture.sh"]
fn write_v7_storage_fixture() {
    let out = std::env::var("V7_STORAGE_OUT").expect("V7_STORAGE_OUT is the file to write");

    let mut env = Env::default();
    configure(&mut env);
    // The constructor asks for the admin's signature from inside the deployment.
    env.mock_all_auths_allowing_non_root_auth();
    env.ledger().set_sequence_number(START_LEDGER);
    env.ledger().set_timestamp(1_700_000_000);
    env.ledger().set_min_persistent_entry_ttl(10_000_000);
    populate_v7(&env);

    // Keep the deployment, not the test run. The wasm is committed beside this
    // file, and the nonces only exist because the signatures are mocked.
    let mut snapshot = env.to_ledger_snapshot();
    snapshot.ledger_entries.retain(|(key, _)| match &**key {
        LedgerKey::ContractCode(_) => false,
        LedgerKey::ContractData(data) => !matches!(data.key, ScVal::LedgerKeyNonce(_)),
        _ => true,
    });
    snapshot.write_file(out).unwrap();
}

/// The registry is the only contract in the fixture that runs wasm. The others
/// are the built-in token contracts.
fn find_registry(env: &Env) -> Address {
    let snapshot = env.to_ledger_snapshot();
    let mut wasm_contracts = snapshot
        .entries()
        .into_iter()
        .filter_map(|(_, (entry, _))| {
            let LedgerEntryData::ContractData(data) = &entry.data else {
                return None;
            };
            let ScVal::ContractInstance(instance) = &data.val else {
                return None;
            };
            matches!(instance.executable, ContractExecutable::Wasm(_))
                .then(|| data.contract.clone())
        });
    let registry = wasm_contracts.next().expect("the fixture has no registry");
    assert!(wasm_contracts.next().is_none());
    Address::try_from_val(env, &registry).unwrap()
}

/// The version 7 deployment exactly as committed, still running version 7.
fn load_v7() -> (Env, Actors) {
    // The frozen snapshot was recorded at protocol 22, which the current SDK
    // host refuses. Only the protocol number is raised, in memory: the stored
    // entries are what version 7 wrote and are read as they are.
    let mut snapshot = soroban_ledger_snapshot::LedgerSnapshot::read_file(storage_path())
        .expect("the v7 storage fixture is readable");
    snapshot.protocol_version = Env::default().ledger().get().protocol_version;
    let mut env = Env::from_ledger_snapshot(snapshot);
    configure(&mut env);
    // The stored instance refers to this wasm by hash, so a wasm that does not
    // belong to this storage fails the first call below.
    env.deployer().upload_contract_wasm(v7::WASM);

    let actors = Actors::new(&env, find_registry(&env));
    assert_eq!(v7::Client::new(&env, &actors.registry).get_version(), 7);
    (env, actors)
}

/// Upgrade to today's wasm through version 7's governance.
fn upgrade<'a>(env: &Env, actors: &Actors) -> LuminaRegistryClient<'a> {
    let registry = v7::Client::new(env, &actors.registry);
    let today = env.deployer().upload_contract_wasm(TODAY_WASM);
    let pid = registry.propose_upgrade(&actors.admin, &today);
    pass_v7(env, &registry, actors, pid);

    let client = LuminaRegistryClient::new(env, &actors.registry);
    assert_eq!(client.get_version(), CONTRACT_VERSION);
    client
}

/// Every entry the registry has in storage, as `(key, value)`.
fn registry_entries(env: &Env, registry: &Address) -> std::vec::Vec<(ScVal, ScVal)> {
    let registry = ScAddress::from(registry);
    let mut found = std::vec::Vec::new();
    for (_, (entry, _)) in env.to_ledger_snapshot().entries() {
        let LedgerEntryData::ContractData(data) = &entry.data else {
            continue;
        };
        if data.contract != registry {
            continue;
        }
        match (&data.key, &data.val) {
            (ScVal::LedgerKeyContractInstance, ScVal::ContractInstance(instance)) => {
                assert!(matches!(instance.executable, ContractExecutable::Wasm(_)));
                for item in instance.storage.iter().flat_map(|map| map.iter()) {
                    found.push((item.key.clone(), item.val.clone()));
                }
            }
            (key, value) => found.push((key.clone(), value.clone())),
        }
    }
    found
}

/// The `DataKey` variant a stored key encodes.
fn key_name(key: &ScVal) -> std::string::String {
    let ScVal::Vec(Some(parts)) = key else {
        panic!("not a DataKey: {key:?}");
    };
    let ScVal::Symbol(name) = &parts[0] else {
        panic!("not a DataKey: {key:?}");
    };
    name.to_utf8_string().unwrap()
}

fn to_xdr<T: IntoVal<Env, Val>>(env: &Env, value: &T) -> ScVal {
    ScVal::try_from_val(env, &value.into_val(env)).unwrap()
}

// ─── The fixture itself ─────────────────────────────────────────────────────

/// Guards the fixture: a key it did not contain could not fail any test below.
#[test]
fn fixture_holds_every_key_v7_writes() {
    let (env, a) = load_v7();
    let found: BTreeSet<_> = registry_entries(&env, &a.registry)
        .iter()
        .map(|(key, _)| key_name(key))
        .collect();
    let expected: BTreeSet<_> = V7_KEYS.iter().map(|key| key.to_string()).collect();
    assert_eq!(found, expected);
}

// ─── Reading it back with today's code ──────────────────────────────────────

/// Decode `value` as `T` and encode it again. Comparing the result proves that
/// today's type reads the entry without dropping or reinterpreting any of it.
fn assert_reads_as<T>(env: &Env, name: &str, value: &ScVal)
where
    T: TryFromVal<Env, Val> + IntoVal<Env, Val>,
{
    let raw = Val::try_from_val(env, value).unwrap();
    let Ok(decoded) = T::try_from_val(env, &raw) else {
        panic!("{name} no longer decodes");
    };
    assert_eq!(&to_xdr(env, &decoded), value, "{name} changed meaning");
}

/// Every entry decodes as the type today's code reads it with.
///
/// `ProposalData` is the exception, because `Proposal` has since gained a
/// field. Today's code reads it through `get_proposal`, so this does too.
#[test]
fn every_v7_entry_decodes_with_todays_types() {
    let (env, a) = load_v7();
    let entries = registry_entries(&env, &a.registry);
    let client = upgrade(&env, &a);

    let mut checked = BTreeMap::new();
    for (key, value) in &entries {
        let name = key_name(key);
        match name.as_str() {
            "Admin" | "StakeToken" | "Treasury" | "PreviousStakeToken" | "PreviousTreasury"
            | "SupersededBy" => assert_reads_as::<Address>(&env, &name, value),
            "Admins" | "AllContracts" | "OwnerContracts" | "ByCategory" => {
                assert_items_read_as::<Address>(&env, &name, value)
            }
            "Threshold"
            | "ProposalCount"
            | "ContractCount"
            | "TotalRegistered"
            | "VerifiedCount"
            | "Expiry"
            | "WithdrawLockedUntil"
            | "RegistrationRateLimit"
            | "RegistrationRateWindow" => assert_reads_as::<u32>(&env, &name, value),
            "Stake" | "TotalStaked" | "MinimumStake" | "RegistrationFee" => {
                assert_reads_as::<i128>(&env, &name, value)
            }
            "Verified" | "AllowlistEnabled" | "Allowlisted" => {
                assert_reads_as::<bool>(&env, &name, value)
            }
            "Contract" => assert_reads_as::<ContractEntry>(&env, &name, value),
            "RegistrationWindow" => assert_reads_as::<RegistrationWindow>(&env, &name, value),
            "Categories" => assert_items_read_as::<Category>(&env, &name, value),
            "Tags" => assert_items_read_as::<String>(&env, &name, value),
            "Slashes" => assert_items_read_as::<SlashRecord>(&env, &name, value),
            "Attestations" => assert_items_read_as::<Attestation>(&env, &name, value),
            "ProposalData" => {
                let ScVal::Vec(Some(parts)) = key else {
                    unreachable!()
                };
                let ScVal::U32(id) = parts[1] else {
                    panic!("unexpected proposal key {key:?}");
                };
                assert_eq!(client.get_proposal(&id).id, id);
            }
            other => panic!("version 7 wrote {other}, which this test does not know"),
        }
        *checked.entry(name).or_insert(0) += 1;
    }
    assert_eq!(checked.len(), V7_KEYS.len());
}

/// [`assert_reads_as`] for each element of a stored `Vec`, because a `Vec`
/// itself decodes without looking at its elements.
fn assert_items_read_as<T>(env: &Env, name: &str, value: &ScVal)
where
    T: TryFromVal<Env, Val> + IntoVal<Env, Val>,
{
    let ScVal::Vec(Some(items)) = value else {
        panic!("{name} is not a Vec: {value:?}");
    };
    for item in items.iter() {
        assert_reads_as::<T>(env, name, item);
    }
}

#[test]
fn registrations_survive() {
    let (env, a) = load_v7();
    // Version 7's own answers, taken before it is replaced.
    let old = v7::Client::new(&env, &a.registry);
    let before: std::vec::Vec<ScVal> = [&a.alpha, &a.beta, &a.gamma]
        .map(|id| to_xdr(&env, &old.get_contract(id)))
        .into();
    let client = upgrade(&env, &a);

    let after: std::vec::Vec<ScVal> = [&a.alpha, &a.beta, &a.gamma]
        .map(|id| to_xdr(&env, &client.get_contract(id)))
        .into();
    assert_eq!(after, before);

    let alpha = client.get_contract(&a.alpha);
    assert_eq!(alpha.owner, a.owner);
    assert_eq!(alpha.name, text(&env, "Alpha"));
    assert_eq!(alpha.description, text(&env, "Lending market"));
    assert!(alpha.active);
    assert!(!client.get_contract(&a.beta).active);
    assert_eq!(client.get_contract(&a.gamma).owner, a.other_owner);

    assert!(client.is_registered(&a.alpha));
    assert!(!client.is_registered(&a.removed));
    assert_eq!(client.get_contract_count(), 3);
    assert_eq!(client.get_total_registered(), 4);

    // Indexes. The global one moves out of instance storage on first use.
    assert_eq!(
        client.get_active_contract_ids(&0, &10),
        vec![&env, a.alpha.clone(), a.gamma.clone()]
    );
    let owned = client.get_contracts_by_owner(&a.owner, &0, &10);
    assert_eq!(owned.len(), 2);
    assert_eq!(owned.get(0).unwrap().contract_id, a.alpha);
    assert_eq!(owned.get(1).unwrap().contract_id, a.beta);
    let defi = client.get_active_contracts_by_category(&Category::DeFi, &0, &10);
    assert_eq!(defi, vec![&env, alpha]);

    // Data kept beside the entry.
    assert_eq!(
        client.get_categories(&a.alpha),
        vec![&env, Category::DeFi, Category::Payments]
    );
    assert_eq!(
        client.get_tags(&a.alpha),
        vec![&env, text(&env, "lending"), text(&env, "audited")]
    );
    let attestations = client.get_attestations(&a.alpha);
    assert_eq!(attestations.len(), 1);
    let attestation = attestations.get(0).unwrap();
    assert_eq!(attestation.attester, a.attester);
    assert_eq!(attestation.label, text(&env, "used in production"));
    assert_eq!(
        client.get_contract_profile(&a.beta).superseded_by,
        Some(a.alpha.clone())
    );
}

/// `renew` extends from the stored expiry, so it only lands on this ledger if
/// the one version 7 wrote was read.
#[test]
fn expiry_survives() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);
    let registered_at = client.get_contract(&a.alpha).registered_at;

    client.renew(&a.owner, &a.alpha);

    let expiry: u32 = env.as_contract(&a.registry, || {
        env.storage()
            .persistent()
            .get(&lumina_registry::DataKey::Expiry(a.alpha.clone()))
            .unwrap()
    });
    assert_eq!(
        expiry,
        registered_at + V7_EXPIRY + lumina_registry::EXPIRY_LEDGERS
    );
}

#[test]
fn stake_and_reputation_survive() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);

    assert_eq!(client.get_stake(&a.alpha), ALPHA_STAKE - ALPHA_SLASH);
    assert_eq!(client.get_stake(&a.gamma), GAMMA_STAKE);
    assert_eq!(client.get_minimum_stake(), MINIMUM_STAKE);

    let slashes = client.get_slashes(&a.alpha);
    assert_eq!(slashes.len(), 1);
    let slash = slashes.get(0).unwrap();
    assert_eq!(slash.amount, ALPHA_SLASH);
    assert_eq!(slash.reason, text(&env, "missed disclosure"));
    assert_eq!(slash.response, Some(text(&env, "disclosed since")));

    let reputation = client.get_reputation(&a.alpha);
    assert_eq!(reputation.stake, ALPHA_STAKE - ALPHA_SLASH);
    assert_eq!(reputation.slashed_total, ALPHA_SLASH);
    assert_eq!(
        reputation.withdraw_locked_until,
        slash.slashed_at + V7_TIMELOCK
    );
    assert!(reputation.verified);
    assert!(client.is_verified(&a.alpha));
    assert!(!client.is_verified(&a.gamma));

    let stats = client.get_registry_stats();
    assert_eq!(stats.total_registered, 4);
    assert_eq!(stats.verified_count, 1);
    assert_eq!(stats.total_staked, ALPHA_STAKE - ALPHA_SLASH + GAMMA_STAKE);

    // The recorded token is the one actually holding those funds.
    let (token, treasury) = client.get_staking_config();
    assert_eq!(treasury, a.treasury);
    let token = token::Client::new(&env, &token);
    assert_eq!(token.balance(&a.registry), stats.total_staked);
    assert_eq!(token.balance(&a.treasury), ALPHA_SLASH + 4 * FEE);
}

/// Version 7 recorded only a total, because only the owner could stake. The
/// owner has to be able to get that stake back, and then to deregister.
#[test]
fn owner_can_withdraw_v7_stake() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);
    let token = token::Client::new(&env, &client.get_staking_config().0);
    let funds = token.balance(&a.other_owner);
    client.deactivate(&a.other_owner, &a.gamma);
    advance(&env, lumina_registry::UNBONDING_LEDGERS);

    assert_eq!(
        client.try_withdraw_stake(&a.attester, &a.gamma),
        Err(Ok(RegistryError::InsufficientStake))
    );
    assert_eq!(client.withdraw_stake(&a.other_owner, &a.gamma), GAMMA_STAKE);
    assert_eq!(token.balance(&a.other_owner), funds + GAMMA_STAKE);
    assert_eq!(client.get_stake(&a.gamma), 0);
    assert_eq!(client.get_registry_stats().staked_count, 0);
    assert_eq!(
        client.try_withdraw_stake(&a.other_owner, &a.gamma),
        Err(Ok(RegistryError::InsufficientStake))
    );
    client.deregister(&a.other_owner, &a.gamma);
}

/// Someone else staking first must not hide, or take, the version 7 stake.
#[test]
fn v7_stake_stays_separate_from_new_stake() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);

    // `owner` backs a registration whose version 7 stake is `other_owner`'s.
    client.stake(&a.owner, &a.gamma, &100);
    assert_eq!(client.get_stake(&a.gamma), GAMMA_STAKE + 100);
    assert_eq!(client.get_registry_stats().staked_count, 1);

    client.deactivate(&a.other_owner, &a.gamma);
    advance(&env, lumina_registry::UNBONDING_LEDGERS);
    assert_eq!(client.withdraw_stake(&a.owner, &a.gamma), 100);
    assert_eq!(client.withdraw_stake(&a.other_owner, &a.gamma), GAMMA_STAKE);
    assert_eq!(client.get_stake(&a.gamma), 0);
}

/// Version 7 stake belonged to whoever owned the registration, so it follows a
/// transfer. Otherwise recovering from a lost key would strand it.
#[test]
fn v7_stake_follows_ownership() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);

    let pid = client.propose_admin_transfer(&a.admin, &a.gamma, &a.attester);
    client.approve_proposal(&a.admin, &pid);
    client.approve_proposal(&a.second_admin, &pid);
    advance(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a.admin, &pid);
    client.deactivate(&a.attester, &a.gamma);
    advance(&env, lumina_registry::UNBONDING_LEDGERS);
    assert_eq!(
        client.try_withdraw_stake(&a.other_owner, &a.gamma),
        Err(Ok(RegistryError::InsufficientStake))
    );
    assert_eq!(client.withdraw_stake(&a.attester, &a.gamma), GAMMA_STAKE);
}

/// A slash passed after the upgrade comes out of what the owner gets back.
#[test]
fn v7_stake_can_still_be_slashed() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);

    let pid = client.propose_slash(&a.admin, &a.gamma, &200, &text(&env, "stale feed"));
    client.approve_proposal(&a.admin, &pid);
    client.approve_proposal(&a.second_admin, &pid);
    advance(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a.admin, &pid);
    advance(&env, lumina_registry::SLASH_LOCK_LEDGERS);

    client.deactivate(&a.other_owner, &a.gamma);
    advance(&env, lumina_registry::UNBONDING_LEDGERS);
    assert_eq!(
        client.withdraw_stake(&a.other_owner, &a.gamma),
        GAMMA_STAKE - 200
    );
}

/// Version 7's `Proposal` has no `executor`. Structs decode strictly, so
/// without the compatibility read in `load_proposal` every one of these traps.
#[test]
fn proposals_survive() {
    let (env, a) = load_v7();
    let old = v7::Client::new(&env, &a.registry);
    let proposal_count = proposal_count(&env, &a);
    let before: std::vec::Vec<_> = (0..proposal_count)
        .map(|id| old.get_proposal(&id))
        .collect();
    let client = upgrade(&env, &a);

    for old in before {
        let new = client.get_proposal(&old.id);
        assert_eq!(new.id, old.id);
        assert_eq!(new.proposer, old.proposer);
        assert_eq!(to_xdr(&env, &new.action), to_xdr(&env, &old.action));
        assert_eq!(new.approvals, old.approvals);
        assert_eq!(new.ready_at, old.ready_at);
        assert_eq!(new.executed, old.executed);
        // Nobody recorded who executed it, and that must not be invented.
        assert_eq!(new.executor, None);
    }

    // Spot-check a known one, so the loop cannot pass by comparing nothing.
    let first = client.get_proposal(&0);
    assert_eq!(
        first.action,
        ProposalAction::AddAdmin(a.second_admin.clone())
    );
    assert!(first.executed);
    assert_eq!(
        client.try_get_proposal(&(proposal_count + 1)),
        Err(Ok(RegistryError::ProposalNotFound))
    );
}

fn proposal_count(env: &Env, a: &Actors) -> u32 {
    env.as_contract(&a.registry, || {
        env.storage()
            .instance()
            .get(&lumina_registry::DataKey::ProposalCount)
            .unwrap()
    })
}

/// Reading is not enough for a proposal still in flight: today's code has to
/// finish what version 7 started.
#[test]
fn in_flight_proposals_can_be_finished() {
    let (env, a) = load_v7();
    let (half, ready) = in_flight(proposal_count(&env, &a));
    let client = upgrade(&env, &a);

    // Fully approved under version 7, executed under today's code.
    client.execute_proposal(&a.attester, &ready);
    assert!(client.is_verified(&a.gamma));
    let executed = client.get_proposal(&ready);
    assert!(executed.executed);
    assert_eq!(executed.executor, Some(a.attester.clone()));
    assert_eq!(
        client.try_execute_proposal(&a.attester, &ready),
        Err(Ok(RegistryError::AlreadyExecuted))
    );

    // Half approved: the version 7 approval still counts, and only once.
    assert_eq!(
        client.try_approve_proposal(&a.second_admin, &half),
        Err(Ok(RegistryError::AlreadyApproved))
    );
    assert_eq!(
        client.try_execute_proposal(&a.admin, &half),
        Err(Ok(RegistryError::ThresholdNotMet))
    );
    client.approve_proposal(&a.admin, &half);
    advance(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a.admin, &half);
    assert_eq!(client.get_registration_fee(), 25);
}

/// Version 7 had no weights. Its admins must each count as one, which keeps
/// the stored threshold meaning what it did.
#[test]
fn admins_and_weights_survive() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);

    assert_eq!(
        client.get_admins(),
        vec![&env, a.admin.clone(), a.second_admin.clone()]
    );
    assert_eq!(client.get_admin(), a.admin);
    assert_eq!(client.get_threshold(), 2);
    assert_eq!(client.get_admin_weight(&a.admin), 1);
    assert_eq!(client.get_admin_weight(&a.second_admin), 1);
    assert_eq!(client.get_total_admin_weight(), 2);

    // A weight can be given to an admin version 7 added.
    let pid = client.propose_set_admin_weight(&a.admin, &a.second_admin, &3);
    client.approve_proposal(&a.admin, &pid);
    client.approve_proposal(&a.second_admin, &pid);
    advance(&env, TIMELOCK_LEDGERS);
    client.execute_proposal(&a.admin, &pid);
    assert_eq!(client.get_admin_weight(&a.second_admin), 3);
    assert_eq!(client.get_total_admin_weight(), 4);
}

/// The allowlist, fee and rate limit have no complete getters, so they are
/// observed through `register_contract`.
#[test]
fn registration_policy_survives() {
    let (env, a) = load_v7();
    let client = upgrade(&env, &a);
    let register = |owner: &Address, id: u8| {
        client.try_register_contract(
            owner,
            &address(&env, id),
            &text(&env, "After upgrade"),
            &text(&env, "Registered by today's code"),
            &vec![&env, Category::Other],
        )
    };

    assert_eq!(client.get_registration_fee(), FEE);

    // `AllowlistEnabled` is still on and `other_owner` was never listed.
    assert_eq!(
        register(&a.other_owner, 21),
        Err(Ok(RegistryError::NotAllowlisted))
    );

    // `owner` is listed, pays the stored fee, and has used two of the three
    // registrations the still-open version 7 window allows.
    let token = token::Client::new(&env, &client.get_staking_config().0);
    let funds = token.balance(&a.owner);
    assert_eq!(register(&a.owner, 22), Ok(Ok(())));
    assert_eq!(token.balance(&a.owner), funds - FEE);
    assert_eq!(
        register(&a.owner, 23),
        Err(Ok(RegistryError::RegistrationRateLimited))
    );
    assert_eq!(client.get_total_registered(), 5);
}
