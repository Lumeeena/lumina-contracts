// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
#![no_std]
// Soroban's `#[contracttype]`, `#[contracterror]`, `#[contractimpl]` and
// `#[contractclient]` macros emit synthetic items — the `SPEC` constants, the
// generated client methods, the error-code helpers — carrying the invocation
// site's span. `missing_docs` reports those as undocumented and there is no
// source position to attach a doc comment to, so on current rustc the lint
// cannot be satisfied by any edit to this crate. It is allowed here for that
// reason only; human-written API is documented by review, and the doc comments
// below are the standard the crate is held to.
#![allow(missing_docs)]
//! Typed, read-only client for the Lumina Registry — for *contracts*, not
//! wallets.
//!
//! A Soroban contract that wants to ask "is this address listed, and is it
//! verified?" has two options today, and both are bad: hand-write
//! `env.invoke_contract(&stack, symbol_short!("is_registered"), ...)` and
//! decode the `Val` yourself, or use `contractimport!` on the registry's wasm.
//! The second pulls the whole registry binary into your build, and the first
//! is unchecked at compile time — a renamed export becomes a runtime failure
//! in someone else's contract.
//!
//! This crate is the third option: a declared trait covering the registry's
//! read-only surface, and the [`RegistryInterfaceClient`] that
//! [scoroban_sdk::contractclient] generates from it.
//!
//! ```no_run
//! use lumina_registry_interface::RegistryInterfaceClient;
//! use soroban_sdk::{Address, Env};
//!
//! # fn check(env: &Env, registry: &Address, counterparty: &Address) {
//! let registry = RegistryInterfaceClient::new(env, registry);
//! if registry.is_registered(counterparty) && registry.is_verified(counterparty) {
//!     // ...
//! }
//! # }
//! ```
//!
//! ## Why the types are declared here instead of imported
//!
//! [`ContractEntry`], [`Category`], [`Reputation`] and friends are deliberately
//! *duplicated* from `lumina-registry` rather than re-exported from it. A
//! dependency edge on the contract crate would drag the registry's entire
//! `[contractimpl]` — every exported entrypoint and its spec — into every
//! consumer's wasm, which is both a size problem and a link problem: two
//! `[contractimpl]` exporting the same symbol do not coexist. `registry-v2`
//! does the same thing for the same reason, and says so at length.
//!
//! The duplication is a real risk — the two declarations could drift — so
//! it is *tested* rather than trusted. `tests/interface_matches_registry.rs` reads
//! the registry's compiled spec out of its wasm and asserts that every
//! function, type and error code declared here matches what the contract
//! actually exports. Run against a changed registry, it fails with the
//! signature that moved.
//!
//! ## The cost of a read
//!
//! A cross-contract read is *not* free, and not free in the way people
//! expect. It is not a `simulateTransaction` — a contract calling the registry
//! on-chain spends the transaction's whole resource budget, and the callee's
//! instructions and ledger reads are charged to *you*.
//!
//! Concretely, each read is one nested invocation frame, which costs:
//!
//! - a fixed instruction charge for the call itself, before the callee runs
//!   any code;
//! - every ledger entry the callee touches, at the callee's TUL — the registry
//!   stores registrations in `persistent` entries, so a read is a persistent
//!   entry read, which is the expensive kind;
//! - a fresh 1 MiB memory allocation for the callee's frame, and the memory
//!   cost of decoding the arguments you passed in and the result you get back.
//!
//! The practical consequence: ** the number of calls is what you pay for.** Two
//! `is_*` calls cost strictly more than one `get_contract_profile` that returns
//! both facts, and a loop over counterparties multiplies the fixed per-call
//! charge every iteration. The `examples/registry-consumer` crate measures this
//! on the real registry wasm rather than estimating it — see its `cost` module
//! and the "What a cross-contract read costs" section of the README.
//!
//! ## Reentrancy across the token transfer boundary
//!
//! The registry calls out to an external token contract in five entrypoints:
//! `stake`, `withdraw_stake`, `register_contract`, `register_contracts`, and
//! `execute_proposal` (`ConfigureStaking`, `Slash`, `WithdrawFromTreasury`,
//! and `Batch` proposals containing them). External token code is outside the
//! registry's control, so defence is layered:
//!
//! - **Checks-effects-interactions (CEI) ordering is the primary defence.**
//!   State writes belong before external calls so invariants hold even while
//!   control leaves the contract.
//!
//! - **An explicit reentrancy guard complements — does not replace — ordering.**
//!   Statement ordering is implicit and easy to undo accidentally in a later
//!   change. Every token-calling entrypoint therefore acquires a contract-wide
//!   reentrancy lock in temporary storage (`DataKey::ReentrancyLock`) and
//!   rejects any nested entry with [`RegistryError::ReentrantCall`]. The lock
//!   is cleared on drop (`Ok` or `Err`) and rolled back by the host on any
//!   trap or panic.
//!
//! - **Authorization is not a reentrancy defense.** `require_auth` is checked
//!   once at the entrypoint and does not gate nested calls that the same
//!   authorized address makes. A token that the registry calls can attempt to
//!   call back into the registry while authority is still in force.
//!
//! The test suite exercises every external-call path with a reentrant token
//! contract and asserts that reentrant calls are rejected while legitimate
//! follow-up calls continue to succeed.

use soroban_sdk::{contractclient, contracterror, contracttype, Address, Env, String, Vec};

/// The read-only half of the Lumina Registry.
///
/// Every method here corresponds one-to-one to an export the registry contract
/// actually has, with the same name and the same arguments; nothing here mutates
/// state and nothing here requires authorization. A consumer that only
/// ever needs to *read* the registry should depend on this trait rather than
/// on the contract crate.
///
/// Every `contract_id` parameter is a **contract** address (`C…`), never a
/// wallet/account address (`G…`). Registration rejects `G…` addresses, so a
/// `G…` passed to any of these reads is simply not registered. This is the
/// invariant that lets a consumer build an indexer filter over the registered
/// set without first filtering out accounts itself.
///
/// Methods are listed in the same order as the registry's own view section.
/// Two of them carry paging semantics that are easy to get wrong, and they are
/// called out on the methods themselves:
///
/// - `get_active_contracts`, `get_active_profiles`, `get_active_contract_ids`,
///   `get_active_contracts_page` and `get_active_profiles_page` treat `offset`
///   as a position in the *raw* index, not in the filtered result, so a page
///   can come back shorter than `limit` while more active entries follow.
///   The `_page` variants additionally return `has_more` so a caller can tell
///   "end of list" from "this page was short".
/// - `get_contracts_by_owner` includes deactivated entries, because an owner
///   listing is a management view, not a discovery one.
///
/// # Reentrancy
///
/// The write side of the registry calls out to an external token contract in
/// `stake`, `withdraw_stake`, `register_contract`, `register_contracts`, and
/// `execute_proposal` (`ConfigureStaking`, `Slash`, `WithdrawFromTreasury`,
/// and `Batch` proposals containing them). Checks-effects-interactions
/// ordering is the primary defence, complemented — not replaced — by an
/// explicit contract-wide reentrancy guard (`DataKey::ReentrancyLock`) on
/// every external-call entrypoint that rejects reentrant calls with
/// [`RegistryError::ReentrantCall`]. See the crate-level docs for details.
/// Consumers that only read the registry are unaffected by any of this.
#[contractclient(name = "RegistryInterfaceClient")]
pub trait RegistryInterface {
    /// Which build of the registry is live at this address.
    fn get_version(env: Env) -> u32;

    /// The first admin address. Errors with `NotInitialized` before the
    /// registry has been set up.
    fn get_admin(env: Env) -> Result<Address, RegistryError>;

    /// The full current admin set. Errors with `NotInitialized` if empty.
    fn get_admins(env: Env) -> Result<Vec<Address>, RegistryError>;

    /// The number of approvals a proposal needs. Errors with `NotInitialized`
    /// before the registry has been set up.
    fn get_threshold(env: Env) -> Result<u32, RegistryError>;

    /// Voting weight for a single admin. Defaults to `1` for an admin whose
    /// weight has never been set.
    fn get_admin_weight(env: Env, admin: Address) -> u32;

    /// Sum of voting weights across every current admin.
    fn get_total_admin_weight(env: Env) -> u32;

    /// The registry's full configuration in a single call.
    fn get_contract_config(env: Env) -> ContractConfig;

    /// Retrieve a governance proposal by ID.
    fn get_proposal(env: Env, proposal_id: u32) -> Result<Proposal, RegistryError>;

    /// Current configured proposal deposit; zero when disabled.
    fn get_proposal_deposit(env: Env) -> i128;

    /// The categories a registration declared. Empty for a registration that
    /// predates the taxonomy, or for one that was never registered.
    fn get_categories(env: Env, contract_id: Address) -> Vec<Category>;

    /// Owner-set search tags for a registration. Empty for one that has none,
    /// or that was never registered.
    fn get_tags(env: Env, contract_id: Address) -> Vec<String>;

    /// The address a registration is offered to in a two-step ownership
    /// transfer, if one is pending.
    fn get_pending_owner(env: Env, contract_id: Address) -> Option<Address>;

    /// One page of active registrations filed under `category`, in
    /// registration order.
    ///
    /// `offset` indexes the category's raw index rather than the filtered
    /// result, so a page can come back shorter than `limit` while more active
    /// registrations follow. See the trait docs.
    fn get_active_contracts_by_category(
        env: Env,
        category: Category,
        offset: u32,
        limit: u32,
    ) -> Vec<ContractEntry>;

    /// Cursor form of `get_active_contracts_by_category`, for walking a whole
    /// category without re-reading it page by page. `cursor` is the
    /// `contract_id` last returned, or `None` to start; the position is stable
    /// against registrations added mid-walk.
    fn get_contracts_by_category_after(
        env: Env,
        category: Category,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry>;

    /// Count of currently active registrations in a category.
    ///
    /// Walks the category index and counts entries that still load and are
    /// flagged active, skipping dead references and deactivated entries.
    ///
    /// # Performance
    ///
    /// This is an O(n) scan today; issue #25 tracks maintaining running
    /// counters on write so this becomes O(1).
    fn get_active_category_count(env: Env, category: Category) -> u32;

    /// One page of active registrations filed under **any** of `categories` —
    /// the union, deduplicated, in registration order.
    ///
    /// Errors with `NoCategories` if `categories` is empty. Paging semantics
    /// as for `get_active_contracts_by_category`.
    fn get_contracts_by_categories(
        env: Env,
        categories: Vec<Category>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ContractEntry>, RegistryError>;

    /// `(stake_token, treasury)`, or `StakingNotConfigured` if governance has
    /// not opened staking yet.
    fn get_staking_config(env: Env) -> Result<(Address, Address), RegistryError>;

    /// The per-registration fee. Zero means registration is free.
    fn get_registration_fee(env: Env) -> i128;

/// The stake a registration has to hold to stay listed. Zero means the
    /// threshold is not open — nothing is refused for being under-staked.
    fn get_minimum_stake(env: Env) -> i128;

    /// Total currently staked balance for a registration — the sum of every
    /// staker's contribution. Zero for a registration that never staked,
    /// and zero — not an error — for an address that was never registered.
    ///
    /// This is the aggregate across all stakers. To read a single staker's
    /// contribution, use `get_stake_of`.
    fn get_stake(env: Env, contract_id: Address) -> i128;

    /// Whether governance has attested this registration. False, not an error,
    /// for an address that was never registered.
    fn is_verified(env: Env, contract_id: Address) -> bool;

    /// Whether `contract_id` has a registration at all, active or not.
    ///
    /// This is the cheapest question to ask the registry: one `has` against one
    /// persistent entry, no decoding. Prefer it whenever the answer is a
    /// yes/no gate and the details are not needed.
    ///
    /// `contract_id` is a contract address (`C…`); a `G…` account address is
    /// never registered and returns `false`. Registration refuses `G…`
    /// addresses, so a `G…` in the registry is not a state this read can
    /// observe — the downstream `isContractAddress` filter that
    /// `lumina-backend/indexer/src/index.ts` had to add is unnecessary against
    /// a registry that enforces this.
    fn is_registered(env: Env, contract_id: Address) -> bool;

    /// Aggregate counters: lifetime, active and verified totals, plus the
    /// staked count and amount. Maintained on write, so the read is cheap
    /// apart from the per-registration stake scan.
    fn get_registry_stats(env: Env) -> RegistryStats;

    /// Every slash ever levied against a registration, oldest first. Kept
    /// after deregistration so penalties stay auditable.
    fn get_slashes(env: Env, contract_id: Address) -> Vec<SlashRecord>;

    /// Whether a slash of `amount` can be applied to `contract_id`.
    fn can_slash(env: Env, contract_id: Address, amount: i128) -> bool;

    /// Every third-party attestation recorded against a registration, oldest
    /// first. Attestations are claims, not the governance `is_verified`
    /// signal: they are published so a reader can weigh them, and an empty
    /// list is an answer rather than an error.
    fn get_attestations(env: Env, contract_id: Address) -> Vec<Attestation>;

    /// The full reputation signal for a registration. Returns zeroed values
    /// rather than erroring for an unregistered address, matching
    /// `is_registered`s tolerance.
    fn get_reputation(env: Env, contract_id: Address) -> Reputation;

    /// A registration joined with its reputation — one call instead of
    /// `get_contract` plus `get_reputation`. Errors with `ContractNotFound`
    /// for an address that is not registered.
    ///
    /// **This is the one to reach for when you want both "listed" and
    /// "verified".** The two facts cost one nested invocation here versus two
    /// via `is_registered` + `is_verified`, and the fixed per-call charge is
    /// the part that dominates a cheap read.
    fn get_contract_profile(
        env: Env,
        contract_id: Address,
    ) -> Result<ContractProfile, RegistryError>;

    /// `get_active_contracts` with each entry's reputation attached.
    fn get_active_profiles(env: Env, offset: u32, limit: u32) -> Vec<ContractProfile>;

    /// The stored metadata entry for a registered contract. Errors with
    /// `ContractNotFound` if there is no registration.
    fn get_contract(env: Env, contract_id: Address) -> Result<ContractEntry, RegistryError>;

    /// Live registrations: deactivated included, deregistered excluded.
    fn get_contract_count(env: Env) -> u32;

    /// Lifetime registrations ever made. Never decremented, so it keeps
    /// counting across deregistration.
    fn get_total_registered(env: Env) -> u32;

    /// Currently listed (active) registrations. This is the figure a stats
    /// page wants.
    ///
    /// # Performance
    ///
    /// This is an O(n) scan today; issue #25 tracks maintaining running
    /// counters on write so this becomes O(1).
    fn get_active_contract_count(env: Env) -> u32;

    /// One page of active registrations in registration order.
    ///
    /// `offset` indexes the raw index, so a page can come back shorter than
    /// `limit` while more active registrations follow. Deprecated in favour of
    /// `get_active_contracts_after`; see the trait docs.
    fn get_active_contracts(env: Env, offset: u32, limit: u32) -> Vec<ContractEntry>;

    /// Cursor form of `get_active_contracts`. Pass the `contract_id` of the
    /// last entry the previous call returned (or `None` to start) and walk
    /// until an empty page. Cheaper than offset paging and stable against
    /// registrations added mid-walk.
    fn get_active_contracts_after(
        env: Env,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry>;

    /// As `get_active_contracts`, but only the addresses. Cheaper to decode
    /// and much smaller to return, for a consumer that does not read the
    /// metadata.
    fn get_active_contract_ids(env: Env, offset: u32, limit: u32) -> Vec<Address>;

    /// As `get_active_contracts`, plus `has_more` so the caller can tell an
    /// exhausted index from a short page.
    fn get_active_contracts_page(env: Env, offset: u32, limit: u32) -> ContractPage;

    /// As `get_active_profiles`, plus `has_more`.
    fn get_active_profiles_page(env: Env, offset: u32, limit: u32) -> ContractProfilePage;

    /// Returns active registrations ordered by staked amount descending, paginated.
    /// Ties are broken by registration order (ascending index).
    fn get_active_contracts_by_stake(env: Env, offset: u32, limit: u32) -> ContractPage;

    /// Returns active profiles ordered by staked amount descending, paginated.
    /// Ties are broken by registration order (ascending index).
    fn get_active_profiles_by_stake(env: Env, offset: u32, limit: u32) -> ContractProfilePage;

    /// Every contract registered by `owner`, **including** deactivated ones.
    /// Deprecated in favour of `get_contracts_by_owner_after`.
    fn get_contracts_by_owner(
        env: Env,
        owner: Address,
        offset: u32,
        limit: u32,
    ) -> Vec<ContractEntry>;

    /// Cursor form of `get_contracts_by_owner`, including deactivated entries.
    /// `cursor` is the `contract_id` last returned, or `None` to start.
    fn get_contracts_by_owner_after(
        env: Env,
        owner: Address,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry>;
}

/// Errors the registry's read-only surface can return.
///
/// Declared in full, with the same discriminants as `lumina_registry::RegistryError`,
/// not just the handful a read can actually produce. A client decodes a
/// contract error by matching on the enum it was generated against, so a
/// variant that is missing here turns a well-defined error into an opaque
/// decode failure. `tests/interface_matches_registry.rs` pins the whole list
/// against the contract's spec, so the two cannot drift.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RegistryError {
    /// Contract is already initialized.
    AlreadyInitialized = 1,
    /// Caller lacks authorization for this action.
    Unauthorized = 2,
    /// A registration already exists for this contract address.
    AlreadyRegistered = 3,
    /// The registration does not exist.
    ContractNotFound = 4,
    /// The supplied metadata failed validation.
    InvalidMetadata = 5,
    /// The caller is not the registered owner.
    NotOwner = 6,
    /// Contract has not been initialized.
    NotInitialized = 7,
    /// The proposal does not exist.
    ProposalNotFound = 8,
    /// The proposal does not have enough approvals.
    ThresholdNotMet = 9,
    /// Timelock has not yet elapsed.
    TimelockNotElapsed = 10,
    /// Caller has already approved this proposal.
    AlreadyApproved = 11,
    /// The address is not an admin.
    NotAdmin = 12,
    /// Invalid threshold configuration.
    InvalidThreshold = 13,
    /// The proposal has already been executed.
    AlreadyExecuted = 14,
    /// Staking has not been configured.
    StakingNotConfigured = 15,
    /// The stake, slash, or fee amount is invalid.
    InvalidAmount = 16,
    /// The stake is insufficient for the requested operation.
    InsufficientStake = 17,
    /// The stake is still inside the post-slash lock or the unbonding window
    /// that deactivation starts.
    StakeLocked = 18,
    /// The registration is still active — deactivate before withdrawing.
    RegistrationActive = 19,
    /// A registration must declare at least one category.
    NoCategories = 20,
    /// The registration still holds stake — withdraw it before deregistering.
    StakeNotEmpty = 21,
    /// The registration rate limit configuration is invalid.
    InvalidRateLimit = 22,
    /// The owner is not allowlisted for registration.
    NotAllowlisted = 23,
    /// The per-owner registration rate limit, or the per-admin proposal rate
    /// limit, has been exceeded for the current window.
    RegistrationRateLimited = 24,
    /// Registration fee was not paid.
    InsufficientFee = 25,
    /// Tag count or length exceeds bounds.
    InvalidTags = 26,
    /// Attestation label is empty, too long, or the registration already has
    /// the maximum number of attestations.
    InvalidAttestation = 27,
    /// The caller has no attestation to revoke on this registration.
    AttestationNotFound = 28,
    /// The proposed treasury or stake-token address is itself a registered
    /// contract.
    OverlappingAddress = 29,
    /// The admin set would have fewer than MIN_ADMINS members.
    AdminSetTooSmall = 30,
    /// The proposed address is already an admin.
    AlreadyAdmin = 31,
    /// The proposed address to remove is not an admin.
    AdminNotFound = 32,
    /// The proposed threshold is already set.
    ThresholdAlreadySet = 33,
    /// The proposed verification status matches current status.
    AlreadyVerified = 34,
    /// Staking is already configured with the proposed token and treasury.
    StakingAlreadyConfigured = 35,
    /// Input validation failed.
    InvalidInput = 36,
    /// The specified slash record does not exist (invalid index).
    SlashNotFound = 37,
    /// This slash already has a response attached.
    ResponseAlreadyExists = 38,
    /// The contract's token balance is lower than total tracked stake.
    ContractBalanceInsufficient = 39,
    /// The stake arithmetic would overflow i128.
    StakeOverflow = 40,
    /// Off-chain metadata URI is invalid or exceeds max length.
    InvalidUri = 41,
    /// A proposal batch is empty or oversized.
    InvalidBatchSize = 42,
    /// An action inside a proposal batch is itself a batch.
    NestedBatch = 43,
    /// A registration cannot point at the registry's own address.
    SelfRegistration = 44,
    /// Registry is paused.
    Paused = 45,
    /// The proposed admin weight is zero — remove the admin instead.
    InvalidAdminWeight = 46,
    /// A reentrant call entered a guarded external-call entrypoint while
    /// another external call was already in progress.
    ReentrantCall = 47,
    /// No two-step ownership transfer is pending for this registration.
    NoPendingTransfer = 48,
    /// A negative proposal-deposit amount was proposed.
    InvalidProposalDeposit = 49,
    /// A proposal deposit cannot be forfeited: none was paid for this
    /// proposal, the proposal has executed, or the expiry window has not
    /// yet elapsed.
    ProposalDepositNotForfeitable = 50,
}

/// Byte-compatible with `lumina_registry::Category`.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Category {
    /// Decentralized finance protocols and instruments.
    DeFi,
    /// Non-fungible token contracts and collections.
    Nft,
    /// On-chain gaming contracts and state.
    Gaming,
    /// Identity and credential verification contracts.
    Identity,
    /// Core infrastructure, routers, and utility contracts.
    Infrastructure,
    /// Payment processors and payment rails.
    Payments,
    /// Data oracles and price feeds.
    Oracle,
    /// Decentralized autonomous organizations and governance contracts.
    Dao,
    /// Anything the vocabulary does not cover yet.
    Other,
}

/// The maximum number of categories a single registration may claim.
pub const MAX_CATEGORIES_PER_CONTRACT: u32 = 5;

/// Byte-compatible with `lumina_registry::ContractConfig`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractConfig {
    /// Number of current admins.
    pub admin_count: u32,
    /// Whether the registry has been initialized.
    pub initialized: bool,
    /// Whether the registry is currently paused.
    pub paused: bool,
    /// The configured stake token, if staking is configured.
    pub staking_token: Option<Address>,
    /// The configured treasury, if staking is configured.
    pub staking_treasury: Option<Address>,
    /// The current approval threshold.
    pub threshold: u32,
    /// The sum of voting weights across every current admin.
    pub total_weight: u32,
    /// The contract version.
    pub version: u32,
}

/// Byte-compatible with `lumina_registry::ContractEntry`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractEntry {
    /// The registered Soroban contract address.
    pub contract_id: Address,
    /// Owner/deployer who registered this contract.
    pub owner: Address,
    /// Human-readable name.
    pub name: String,
    /// Short description of what the contract does.
    pub description: String,
    /// Ledger at which this contract was registered.
    pub registered_at: u32,
    /// Whether indexing is currently active for this contract.
    pub active: bool,
}

/// Byte-compatible with `lumina_registry::SlashRecord`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SlashRecord {
    /// How much stake was taken.
    pub amount: i128,
    /// Why governance slashed — recorded on-chain for accountability.
    pub reason: String,
    /// Ledger at which the slash executed.
    pub slashed_at: u32,
    /// Owner's optional response to the slash.
    pub response: Option<String>,
}

/// Byte-compatible with `lumina_registry::Attestation`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Attestation {
    /// Who made the claim, so it is attributable and revocable.
    pub attester: Address,
    /// Short, bounded free-text label describing the basis of the claim.
    pub label: String,
    /// Ledger at which the attestation was made.
    pub created_at: u32,
}

/// Byte-compatible with `lumina_registry::Reputation`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Reputation {
    /// Currently staked, withdrawable balance.
    pub stake: i128,
    /// Whether governance has attested this registration.
    pub verified: bool,
    /// Lifetime total slashed, which unlike `stake` never goes down.
    pub slashed_total: i128,
    /// Ledger before which `withdraw_stake` is refused. Zero once clear.
    pub withdraw_locked_until: u32,
    /// Whether the registration is currently withdrawal-locked.
    pub withdraw_locked: bool,
}

/// Byte-compatible with `lumina_registry::ContractProfile`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractProfile {
    /// The base registration metadata and status.
    pub entry: ContractEntry,
    /// The reputation and staking signal.
    pub reputation: Reputation,
    /// The contract that supersedes this one, if the owner has set one.
    pub superseded_by: Option<Address>,
    /// Optional URI pointing at richer off-chain metadata.
    pub metadata_uri: Option<String>,
    /// The Unix timestamp of when the contract was registered, or 0 if legacy.
    pub registered_at_ts: u64,
}

/// Byte-compatible with `lumina_registry::ContractPage`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractPage {
    /// The contracts in this page.
    pub entries: Vec<ContractEntry>,
    /// True if more results are available after this page.
    pub has_more: bool,
}

/// Byte-compatible with `lumina_registry::ContractProfilePage`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractProfilePage {
    /// The profiles in this page.
    pub entries: Vec<ContractProfile>,
    /// True if more results are available after this page.
    pub has_more: bool,
}

/// Byte-compatible with `lumina_registry::RegistryStats`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RegistryStats {
    /// Total number of registrations ever made.
    pub total_registered: u32,
    /// Number of currently active registrations.
    pub active_count: u32,
    /// Number of verified registrations.
    pub verified_count: u32,
    /// Number of registrations with non-zero stake.
    pub staked_count: u32,
    /// Total staked amount across all registrations.
    pub total_staked: i128,
}

/// Byte-compatible with `lumina_registry::Proposal`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    /// Sequential proposal ID, assigned by the contract.
    pub id: u32,
    /// The admin who submitted this proposal.
    pub proposer: Address,
    /// What the proposal will do when executed.
    pub action: ProposalAction,
    /// Admins who have already approved (prevents double-counting).
    pub approvals: Vec<Address>,
    /// Ledger sequence at which the proposal reached threshold.
    /// `u32::MAX` means the threshold has not yet been reached.
    pub ready_at: u32,
    /// Whether the proposal has already been executed.
    pub executed: bool,
    /// The address that executed this proposal, if it has been executed.
    pub executor: Option<Address>,
}

/// Byte-compatible with `lumina_registry::ProposalAction`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ProposalAction {
    /// Deactivate the given contract on behalf of the registry (admin action).
    Deactivate(Address),
    /// Upgrade the contract wasm to the given hash.
    Upgrade(soroban_sdk::BytesN<32>),
    /// Add a new address to the admin set.
    AddAdmin(Address),
    /// Remove an address from the admin set.
    RemoveAdmin(Address),
    /// Change the approval threshold.
    ChangeThreshold(u32),
    /// Point staking at a token and a treasury: `(stake_token, treasury)`.
    ConfigureStaking(Address, Address),
    /// Attest (or revoke) verified status for a registration.
    SetVerified(Address, bool),
    /// Take `(contract_id, amount, reason)` of a registration's stake.
    Slash(Address, i128, String),
    /// Enable or disable permissioned registration.
    SetAllowlistEnabled(bool),
    /// Add or remove an owner from the registration allowlist.
    SetAllowlisted(Address, bool),
    /// Set the per-owner limit and ledger window; a zero limit disables it.
    ConfigureRegistrationRateLimit(u32, u32),
    /// Set the registration fee in the stake token; zero disables it.
    SetRegistrationFee(i128),
    /// Set the minimum stake threshold; zero disables it.
    ConfigureMinimumStake(i128),
    /// Withdraw from the treasury.
    WithdrawFromTreasury(i128),
    /// Remap every registration from one category to another: `(from, to)`.
    MigrateCategory(Category, Category),
    /// Enable or disable the global pause for the registry.
    SetPaused(bool),
    /// Set the deposit required to open a new proposal; zero disables it.
    SetProposalDeposit(i128),
    /// Set the voting weight of `admin` to `weight`.
    SetAdminWeight(Address, u32),
    /// Set the per-admin proposal limit and ledger window; zero disables it.
    ConfigureProposalRateLimit(u32, u32),
    /// Execute actions in order in one transaction.
    Batch(Vec<ProposalAction>),
}

/// Number of ledgers a proposal of a given action must wait before execution.
pub const TIMELOCK_LEDGERS_UPGRADE: u32 = 17_280;
/// Number of ledgers a proposal of a given action must wait before execution.
pub const TIMELOCK_LEDGERS_ADMIN: u32 = 17_280;
/// Number of ledgers a proposal of a given action must wait before execution.
pub const TIMELOCK_LEDGERS_STANDARD: u32 = 720;
