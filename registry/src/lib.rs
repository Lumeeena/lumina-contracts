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
//! Lumina Registry — on-chain contract registry for the Lumina indexer.
//!
//! Projects deploy their Soroban contracts and register them here so that
//! the Lumina indexer can discover and prioritize indexing their events.
//! This creates a permissionless, decentralized index manifest for Stellar.
//!
//! Flow:
//!   1. Project deploys a Soroban contract
//!   2. Project calls register_contract() on the Lumina Registry
//!   3. Lumina indexer polls the Registry for new entries and begins indexing
//!   4. Indexed events become queryable via the Lumina GraphQL API
//!
//! ## Governance model (multi-sig admin)
//!
//! Privileged actions — deactivating another owner's contract, upgrading the
//! wasm, changing the admin set — go through a **propose → approve →
//! execute** flow rather than a single signer:
//!
//! 1. Any admin calls `propose_*`; a `Proposal` is stored and a
//!    `proposal_proposed` event is emitted.
//! 2. Other admins call `approve_proposal`; each unique approval is counted
//!    and a `proposal_approved` event emitted.  When the threshold is reached
//!    the proposal becomes *ready* and a `proposal_ready` event is emitted —
//!    but it is **not** executed yet. Under weighted voting (#247) approvals
//!    are counted by **summed weight** — an admin whose weight was never set
//!    votes with the default weight of 1 — and a threshold proposal is valid
//!    only while it does not exceed `total_admin_weight`, checked both at
//!    proposal time and again at execution time.
//! 3. After `TIMELOCK_LEDGERS` ledgers have elapsed since the proposal became
//!    ready, anyone may call `execute_proposal`; a `proposal_executed` event
//!    is emitted.
//! 4. A proposal never expires: once ready and past the timelock it stays
//!    executable, and there is no entrypoint to cancel it. If governance has
//!    configured a proposal deposit, anyone can forfeit the deposit of an
//!    unexecuted proposal to the treasury with `forfeit_stale_proposal_deposit`
//!    once `PROPOSAL_EXPIRY_LEDGERS` have passed.
//!
//! ## Resource cost benchmarks
//!
//! Soroban meters execution: an entrypoint that grows past a resource limit
//! simply stops working on-chain while passing every test in the local host.
//! The scanning views (`get_active_contracts`,
//! `get_active_contracts_by_category`) are the obvious candidates because their
//! cost grows with the size of the registry index.
//!
//! `registry/tests/bench.rs` invokes the built wasm and reads the test host's
//! budget after each call, with 50 registrations stored and a page size of 50.
//! A call that exceeds its ceiling fails the build.
//!
//! | Entrypoint | Metric | Ceiling |
//! |------------|--------|---------|
//! | `register_contract` | CPU instructions | 25_000_000 |
//! | `get_active_contracts` | CPU instructions | 25_000_000 |
//! | `get_active_contracts_by_category` | CPU instructions | 25_000_000 |
//! | `get_active_contracts` | Memory bytes | 5_000_000 |
//!
//! When a ceiling is intentionally raised, update this table in the same
//! commit so the regression stays visible in review.
//!
//! ## Reentrancy defence
//!
//! Checks-effects-interactions (CEI) ordering is the primary defence against
//! reentrancy: state updates must be committed before calling out to an
//! external contract so invariants hold even while control is outside the
//! registry. Because statement ordering is implicit and easy to undo
//! accidentally during a refactor, every entrypoint that calls out to an
//! external token contract (`execute_proposal`, `register_contract`,
//! `register_contracts`, `stake`, `withdraw_stake`, and
//! `forfeit_stale_proposal_deposit`) also acquires an
//! explicit contract-wide [`ReentrancyGuard`] backed by temporary storage
//! (`DataKey::ReentrancyLock`).
//!
//! **The guard complements, and does not replace, correct ordering.** Making
//! the lock explicit keeps the external-call boundary visible in review and
//! rejects any reentrant entry into a guarded entrypoint with
//! [`RegistryError::ReentrantCall`]. Temporary storage is used instead of
//! instance storage because Soroban buffers instance storage per frame until
//! frame exit, whereas temporary storage writes take effect immediately in the
//! host ledger map; the guard removes the lock on drop (`Ok` or `Err`), and
//! host frame rollback clears it on any trap or panic.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, token, Address, BytesN, Env, Map, String,
    Symbol, TryFromVal, Val, Vec,
};

extern crate alloc;

mod access_control;
mod events;

use events::*;

// ─── Version ───────────────────────────────────────────────────────────────

/// Version of the deployed code, returned by [`LuminaRegistry::get_version`].
///
/// Bump this in the same commit as any change to the exported interface or to
/// the storage shapes below.
pub const CONTRACT_VERSION: u32 = 8;

/// Maximum number of addresses stored per chunk in the global registration index.
/// Chunks live in persistent storage to avoid the instance-storage ceiling that
/// made the old single `Vec<Address>` in `DataKey::AllContracts` scale poorly.
pub const ALL_CONTRACTS_PAGE_SIZE: u32 = 64;

/// Minimum number of admins required for multi-sig governance.
pub const MIN_ADMINS: u32 = 2;

/// Minimum number of ledgers that must elapse between a proposal reaching
/// threshold and becoming executable.  At ~6 s per ledger this is roughly
/// 24 h, giving affected parties a window to notice and react before an
/// admin action takes effect.
///
/// In tests we use a much smaller value so ledger-advance doesn't archive
/// instance storage entries before `execute_proposal` can read them.
#[cfg(not(test))]
pub const TIMELOCK_LEDGERS: u32 = 17_280;

/// Test configuration for timelock ledgers.
#[cfg(test)]
pub const TIMELOCK_LEDGERS: u32 = 10;

/// How long a registration's *remaining* stake stays locked after a slash.
///
/// This is what "good standing" means for [`LuminaRegistry::withdraw_stake`]:
/// a slash is evidence that something is wrong, and letting the owner pull the
/// rest of their collateral out in the next ledger would make the first slash
/// the only one governance ever lands. The production window must not be
/// shorter than [`TIMELOCK_LEDGERS`]: both are 17,280 ledgers (~24 h at six
/// seconds per ledger), giving a follow-up slash proposal time to clear the
/// governance timelock before stake unlocks. Do not tune either constant
/// independently. `follow_up_slash_can_land_before_stake_unlocks` asserts this
/// relationship with the test constants.
///
/// As with the timelock, tests use a small value so the ledger can be advanced
/// past it without archiving instance storage.
#[cfg(not(test))]
pub const SLASH_LOCK_LEDGERS: u32 = 17_280;

/// Test configuration for slash lock ledgers.
#[cfg(test)]
pub const SLASH_LOCK_LEDGERS: u32 = 10;

/// How many ledgers a registration stays current after `register_contract` or
/// `renew`. Roughly one year at ~6 s per ledger.
///
/// Tests use a much smaller value so the ledger can be advanced past an
/// expiry within a single test without archiving instance storage.
#[cfg(not(test))]
pub const EXPIRY_LEDGERS: u32 = 5_256_000;

/// Test configuration for registration expiry.
#[cfg(test)]
pub const EXPIRY_LEDGERS: u32 = 20;

// ─── Errors ────────────────────────────────────────────────────────────────

/// Errors returned by the Lumina Registry contract operations.
///
/// ## Error code reference
///
/// Error codes cross the contract boundary as bare `u32` values, so this
/// table is the authoritative documentation for a consumer that only has a
/// numeric code in hand. It is kept next to the enum so the two are updated
/// together; if you add or renumber a variant, update this table in the same
/// commit.
///
/// | Code | Name | Meaning | Usual remedy |
/// |------|------|---------|--------------|
/// | 1 | `AlreadyInitialized` | `initialize` was called on a deployment that already has an admin set. | Do not call `initialize` again; read `get_admins` / `get_threshold` to inspect the existing configuration. |
/// | 2 | `Unauthorized` | The caller is not the registered owner and not permitted to perform this action. | Call from the registered owner's address, or route the action through the governance flow (`propose_*` → `approve_proposal` → `execute_proposal`). |
/// | 3 | `AlreadyRegistered` | A `Contract` entry already exists for this `contract_id`. | Use `update_metadata` / `set_categories` to change the existing entry, or `deregister` it first if you intend to re-register. |
/// | 4 | `ContractNotFound` | No `Contract` entry exists for the given `contract_id`. | Check `is_registered` before calling; register the contract first with `register_contract`. |
/// | 5 | `InvalidMetadata` | The supplied metadata failed validation (e.g. empty batch, batch larger than 100 entries). | Pass a non-empty batch of at most 100 entries and ensure each entry has a name and description. |
/// | 6 | `NotOwner` | The caller is not the `owner` recorded on the registration. | Call from the recorded owner's address, or move ownership first with `propose_ownership_transfer` and `accept_ownership`. |
/// | 7 | `NotInitialized` | The registry has no admin set because `initialize` was never called. | Deploy with the `__constructor` bootstrap admin, or call `initialize` once with a non-empty admin set. |
/// | 8 | `ProposalNotFound` | No proposal exists for the given `proposal_id`. | Read `get_proposal` for a valid ID; IDs are assigned sequentially starting at 0. |
/// | 9 | `ThresholdNotMet` | The proposal has not collected enough approvals, or has not yet become ready. | Have additional admins call `approve_proposal` until `approvals.len()` reaches `get_threshold`. |
/// | 10 | `TimelockNotElapsed` | Fewer than `TIMELOCK_LEDGERS` ledgers have passed since the proposal became ready. | Wait until `ready_at + TIMELOCK_LEDGERS` and retry `execute_proposal`. |
/// | 11 | `AlreadyApproved` | This admin address has already approved this proposal. | Do not re-approve; have a different admin approve instead. |
/// | 12 | `NotAdmin` | The caller is not a member of the current admin set. | Call from an address returned by `get_admins`, or propose adding the caller via `propose_add_admin`. |
/// | 13 | `InvalidThreshold` | The admin set would be empty, or the threshold is zero or exceeds the set size. | Pass a non-empty admin set with `1 <= threshold <= admins.len()`. |
/// | 14 | `AlreadyExecuted` | The proposal has already been executed. | Do not retry; create a new proposal if further action is needed. |
/// | 15 | `StakingNotConfigured` | No stake token / treasury has been set, so staking is not open. | Have governance pass `propose_configure_staking` and execute it before staking. |
/// | 16 | `InvalidAmount` | A stake, slash, or fee amount was zero or negative. | Pass a strictly positive amount for `stake` / `propose_slash`, and a non-negative fee for `propose_set_registration_fee`. |
/// | 17 | `InsufficientStake` | The registration's staked balance is smaller than the requested amount. | Stake more first with `stake`, or reduce the requested amount to at most `get_stake`. |
/// | 18 | `StakeLocked` | The stake is still inside the post-slash lock window. | Wait until `get_reputation(...).withdraw_locked_until` and retry `withdraw_stake`. |
/// | 19 | `RegistrationActive` | The registration is still active, so it cannot be withdrawn or deregistered. | Call `deactivate` first, then retry `withdraw_stake` or `deregister`. |
/// | 20 | `NoCategories` | A registration or category query declared no categories. | Pass at least one `Category` (use `Category::Other` if none of the vocabulary fits). |
/// | 21 | `StakeNotEmpty` | The registration still holds stake, so it cannot be deregistered. | Call `withdraw_stake` until `get_stake` returns zero, then retry `deregister`. |
/// | 22 | `InvalidRateLimit` | The rate limit configuration is invalid (zero window with a non-zero limit, or a window larger than `max_ttl`). | Pass `window_ledgers` in `1..=max_ttl` when `limit > 0`, or set `limit = 0` to disable limiting. |
/// | 23 | `NotAllowlisted` | The owner is not allowlisted while permissioned registration is enabled. | Have governance execute `propose_set_allowlisted(owner, true)`, or disable the allowlist with `propose_set_allowlist_enabled(false)`. |
/// | 24 | `RegistrationRateLimited` | The per-owner registration rate limit has been exceeded for the current window. | Wait for the current window to elapse, or have governance raise the limit via `propose_set_rate_limit`. |
/// | 25 | `InsufficientFee` | The registration fee was not paid. | Ensure the owner holds at least `get_registration_fee()` of the stake token and approves the transfer before registering. |
/// | 26 | `InvalidTags` | The tag count exceeds 10, or a tag is longer than 16 characters. | Pass at most 10 tags, each at most 16 characters long. |
/// | 27 | `InvalidAttestation` | Attestation label is empty, too long, or maximum reached. | Pass a non-empty label of at most 64 bytes. |
/// | 28 | `AttestationNotFound` | Caller has no attestation to revoke on this registration. | Only revoke attestations you created. |
/// | 29 | `OverlappingAddress` | Token or treasury address overlaps with a registered contract. | Use distinct addresses for staking config. |
/// | 30 | `AdminSetTooSmall` | The admin set would have fewer than `MIN_ADMINS` members. | Keep at least `MIN_ADMINS` (2) admins in the set; add an admin before removing one. |
/// | 31 | `AlreadyAdmin` | The proposed address is already a member of the admin set. | Propose an address that is not returned by `get_admins`. |
/// | 32 | `AdminNotFound` | The address proposed for removal is not in the admin set. | Propose an address that is returned by `get_admins`. |
/// | 33 | `ThresholdAlreadySet` | The proposed threshold equals the current threshold. | Propose a value different from `get_threshold`. |
/// | 34 | `AlreadyVerified` | The proposed verification status already matches the registration's current status. | Check `is_verified` before proposing a change. |
/// | 35 | `StakingAlreadyConfigured` | Staking is already configured with the proposed token and treasury. | Propose a different token or treasury, or skip the proposal. |
/// | 36 | `InvalidInput` | An argument failed a general validity check. | Re-check the arguments against the entrypoint's documentation. |
/// | 37 | `SlashNotFound` | No slash record exists at the given `slash_index`. | Read `get_slashes` and pass an index below its length. |
/// | 38 | `ResponseAlreadyExists` | The slash record already has a response. | Do not retry; a response cannot be replaced. |
/// | 39 | `ContractBalanceInsufficient` | The registry's real token balance is smaller than the total it believes is staked, so the transfer cannot proceed safely. | Do not retry; have governance investigate the stake token (see `STAKE_TOKEN_RISKS.md`). |
/// | 40 | `StakeOverflow` | The stake arithmetic would overflow `i128`. | Pass a smaller amount. |
/// | 41 | `InvalidUri` | The metadata URI is too long or does not use an accepted scheme. | Pass an `http://`, `https://`, `ipfs://` or `ipns://` URI of at most 2048 bytes, or `None` to clear it. |
/// | 42 | `InvalidBatchSize` | A proposal batch is empty or holds more than `MAX_BATCH_ACTIONS` actions. | Pass between 1 and `MAX_BATCH_ACTIONS` (10) actions. |
/// | 43 | `NestedBatch` | An action inside a proposal batch is itself a batch. | Flatten the batch into one list of actions. |
/// | 44 | `SelfRegistration` | A registration cannot point at the registry's own address. | Register a different contract. |
/// | 45 | `Paused` | The registry is paused, and this entrypoint is blocked while it is. | Wait for governance to execute `propose_set_paused(false)`; renew, deactivate, stake withdrawal and governance stay open while paused. |
/// | 46 | `InvalidAdminWeight` | The proposed admin weight is zero. | Pass a weight of at least 1, or remove the admin with `propose_remove_admin`. |
/// | 47 | `ReentrantCall` | A reentrant call entered a guarded external-call entrypoint while another external call was already in progress. | Do not reenter the registry from an external token callback; wait for the outer call to complete. |
/// | 48 | `NoPendingTransfer` | No ownership transfer is pending for this registration. | Propose one first with `propose_ownership_transfer`. |
/// | 49 | `InvalidProposalDeposit` | The proposal deposit amount is negative. | Pass zero (to disable) or a positive amount. |
/// | 50 | `ProposalDepositNotForfeitable` | The deposit cannot be forfeited: the proposal has already executed, no deposit record exists, or the expiry window has not yet elapsed. | Wait until `paid_at + PROPOSAL_EXPIRY_LEDGERS` has passed and retry. |
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RegistryError {
    /// Contract is already initialized.
    AlreadyInitialized = 1,
    /// Caller lacks authorization for this action.
    Unauthorized = 2,
    /// Contract is already registered.
    AlreadyRegistered = 3,
    /// Referenced contract was not found.
    ContractNotFound = 4,
    /// Metadata provided is invalid.
    InvalidMetadata = 5,
    /// Caller is not the registered owner of the contract.
    NotOwner = 6,
    /// The registry has no admin because `initialize` was never called.
    NotInitialized = 7,
    /// The referenced proposal does not exist.
    ProposalNotFound = 8,
    /// The proposal has not yet collected enough approvals to be executed.
    ThresholdNotMet = 9,
    /// The timelock delay has not elapsed since the proposal reached threshold.
    TimelockNotElapsed = 10,
    /// This admin has already approved this proposal.
    AlreadyApproved = 11,
    /// Caller is not a member of the admin set.
    NotAdmin = 12,
    /// The admin set would become empty or the threshold would exceed the set
    /// size after this change.
    InvalidThreshold = 13,
    /// The proposal has already been executed.
    AlreadyExecuted = 14,
    /// No stake token / treasury has been set, so staking is not open yet.
    StakingNotConfigured = 15,
    /// A stake or slash amount was zero or negative.
    InvalidAmount = 16,
    /// The registration's staked balance is smaller than the requested amount.
    InsufficientStake = 17,
    /// The stake is still inside the post-slash lock window.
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
    /// The registration rate limit has been exceeded.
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
    /// The admin set would have fewer than `MIN_ADMINS` members.
    AdminSetTooSmall = 30,
    /// The proposed address is already a member of the admin set.
    AlreadyAdmin = 31,
    /// The proposed address to remove is not a member of the admin set.
    AdminNotFound = 32,
    /// The proposed threshold is already the current threshold.
    ThresholdAlreadySet = 33,
    /// The proposed verification status matches the contract's current status.
    AlreadyVerified = 34,
    /// Staking is already configured with the proposed token and treasury.
    StakingAlreadyConfigured = 35,
    /// Generic invalid input.
    InvalidInput = 36,
    /// The referenced slash record does not exist.
    SlashNotFound = 37,
    /// A response already exists for this slash record.
    ResponseAlreadyExists = 38,
    /// The registry's real token balance is smaller than the total it
    /// believes is staked, so a transfer that depends on that balance cannot
    /// proceed safely.
    ContractBalanceInsufficient = 39,
    /// The stake arithmetic would overflow `i128`.
    ///
    /// Note: the workspace profile enables `overflow-checks`, so an unchecked
    /// `+`/`-` would trap rather than wrap. That profile setting is a backstop
    /// for arithmetic we have not audited, not the mechanism that protects
    /// stake accounting — the stake and slash paths use explicit checked
    /// arithmetic and return this error instead.
    StakeOverflow = 40,
    /// Off-chain metadata URI is invalid or exceeds max length.
    InvalidUri = 41,
    /// A proposal batch is empty or contains more than `MAX_BATCH_ACTIONS` actions.
    InvalidBatchSize = 42,
    /// An action inside a proposal batch is itself a batch.
    NestedBatch = 43,
    /// A registration cannot point at the registry's own address.
    SelfRegistration = 44,
    /// Registry is paused.
    Paused = 45,
    /// The proposed admin weight is zero — remove the admin instead (#247).
    InvalidAdminWeight = 46,
    /// A reentrant call entered a guarded external-call entrypoint while
    /// another external call was already in progress.
    ReentrantCall = 47,
    /// No two-step ownership transfer is pending for this registration.
    NoPendingTransfer = 48,
    /// A negative proposal-deposit amount was proposed.
    InvalidProposalDeposit = 49,
    /// No forfeitable deposit exists, the proposal executed, or it has not expired.
    ProposalDepositNotForfeitable = 50,
}

// ─── Storage shapes ────────────────────────────────────────────────────────
//
// ## Upgrade-compatibility rules
//
// A wasm upgrade (executed through `propose_upgrade` → `approve_proposal` →
// `execute_proposal`) replaces the contract's code but leaves every ledger
// entry it has already written exactly as it is.  When changing these types:
//
// - Adding a `DataKey` variant is safe; renaming or repurposing one is not
//   (encoded by variant *name*).
// - Adding, removing, renaming, or retyping a struct field breaks every
//   existing entry.  A release that must change `ContractEntry` needs a
//   migration (see `DEPLOY.md`).
// - Bump [`CONTRACT_VERSION`] alongside any such change.
//
// `registry-v2/src/lib.rs` re-declares both types independently and reads
// back storage written by this version — that test keeps these rules honest.

/// Maximum number of contracts a single owner may have registered at once.
pub const MAX_CONTRACTS_PER_OWNER: u32 = 100;

/// Stored entry describing a registered Soroban contract.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractEntry {
    /// The registered Soroban contract address.
    pub contract_id: Address,
    /// Owner/deployer who registered this contract.
    pub owner: Address,
    /// Human-readable name (e.g. "Quorum Governance").
    pub name: String,
    /// Short description of what the contract does.
    pub description: String,
    /// Ledger at which this contract was registered.
    pub registered_at: u32,
    /// Whether indexing is currently active for this contract.
    pub active: bool,
}

// ─── Category taxonomy ─────────────────────────────────────────────────────
//
// ## Why a fixed enum rather than free-form `Vec<Symbol>` tags
//
// Tags are more flexible, and that is exactly the problem. The point of
// categories here is *browsing* — "show me the DeFi contracts" — and free-form
// tags fragment that immediately: `DeFi`, `defi`, `De-Fi` and `Defi` become
// four categories that each hold a slice of the answer, with no way for a
// client to know they are the same thing. A discovery surface needs a shared
// vocabulary more than it needs expressiveness.
//
// A fixed enum also keeps `DataKey::ByCategory` a bounded key space, so the
// number of index entries is a property of the contract rather than of what
// registrants happen to type.
//
// The cost is that adding a category needs a contract upgrade. That was a real
// objection before the registry became upgradeable; now it is a normal release
// (see `DEPLOY.md`), and adding a variant is safe under the storage rules above
// because `#[contracttype]` enums encode by variant *name* — existing entries
// keep decoding as long as current variants are neither renamed nor
// repurposed. [`Category::Other`] is the escape hatch in the meantime, so
// nothing is unclassifiable while waiting for that release.

/// The category vocabulary a registration can be browsed under.
///
/// Append new variants at the end and never rename or repurpose an existing
/// one — see the storage rules above.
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

// ─── Reputation types ──────────────────────────────────────────────────────
//
// Reputation is stored *beside* `ContractEntry`, never inside it. Adding
// fields to `ContractEntry` would break every entry already written by v1 —
// see the upgrade-compatibility rules above — and would force a migration on
// the live testnet deployment for what is, from storage's point of view,
// purely additive data. New `DataKey` variants cost nothing and are safe.
//
// [`ContractProfile`] is what closes the gap for callers: it joins the entry
// and its reputation at read time, so a consumer that wants both gets both in
// one call without the stored shape ever changing.

/// One slash levied against a registration, kept forever so the reason stays
/// auditable after the fact.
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

/// The reputation signal attached to a registration.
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

/// A registration joined with its reputation — what a discovery client wants.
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

/// Paginated result of contract entries with pagination info.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractPage {
    /// The contracts in this page.
    pub entries: Vec<ContractEntry>,
    /// True if more results are available after this page.
    pub has_more: bool,
}

/// Paginated result of contract profiles with pagination info.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractProfilePage {
    /// The profiles in this page.
    pub entries: Vec<ContractProfile>,
    /// True if more results are available after this page.
    pub has_more: bool,
}

// ─── Third-party attestations ──────────────────────────────────────────────
//
// ## Why this is not `Verified`
//
// `Verified` is the governance signal: only the admin set, through a
// threshold-and-timelocked proposal, can set it, and a registrant cannot
// vouch for themselves. That is exactly the property that makes it worth
// anything, so this feature deliberately does not touch it — there is no
// `attest`-driven path to `Verified` and no counter that aggregates
// attestations into it.
//
// An attestation is a weaker, explicitly *named* claim. "Account X says this
// contract is audited" is a different and more modest statement than
// "the registry vouches for this contract", and conflating them would let
// anyone inflate the verified signal by attaching cheap labels to a
// registration. Keeping them separate means a consumer can weight them
// differently, and can show the attester's address either way.
//
// What an attestation *is* good for is the transparency property: the
// attester's address is recorded on-chain, so a claim cannot be anonymous,
// and the attester can withdraw it themselves. A wrong attestation is
// therefore contestable by the party it misleads, without needing governance
// to act.
//
// Labels are bounded in both count and length (see
// [`MAX_ATTESTATIONS_PER_CONTRACT`] and [`MAX_ATTESTATION_LABEL_LEN`]) so one
// party cannot inflate a registration's state with unbounded storage at a
// cost imposed on every future reader of that list.

/// One third party's claim about a registration.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Attestation {
    /// Who made the attestation. Recorded so the claim is attributable rather
    /// than anonymous, and so the attester can revoke it.
    pub attester: Address,
    /// Short, bounded free-text label describing the basis of the claim
    /// (e.g. "audited", "used in production"). Bounded by
    /// [`MAX_ATTESTATION_LABEL_LEN`].
    pub label: String,
    /// Ledger at which the attestation was made.
    pub created_at: u32,
}

/// Maximum attestations a single registration may accumulate.
///
/// Bounded so the cost of listing a registration's attestations is a property
/// of the contract rather than of how many parties choose to speak up.
pub const MAX_ATTESTATIONS_PER_CONTRACT: u32 = 20;

/// Maximum length of an attestation label, in bytes.
pub const MAX_ATTESTATION_LABEL_LEN: u32 = 64;

/// Upper bound for a registration name. This is small enough for UI cards and
/// large enough for a short human-readable project label without letting a
/// caller force unbounded storage or rendering cost onto every consumer.
pub const MAX_NAME_LEN: u32 = 64;

/// Upper bound for a registration description. The limit is intentionally high
/// enough for a summary while still keeping storage and rendering costs bounded.
pub const MAX_DESCRIPTION_LEN: u32 = 512;

/// Entry for batch registration.
#[contracttype]
#[derive(Clone, Debug)]
pub struct RegistrationEntry {
    /// Contract to register.
    pub contract_id: Address,
    /// Human-readable name.
    pub name: String,
    /// Short description.
    pub description: String,
    /// Categories for browsing.
    pub categories: Vec<Category>,
}

/// Registry statistics aggregating key metrics.
#[contracttype]
#[derive(Clone, Debug)]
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

/// Snapshot of the registry's configuration, returned by
/// [`LuminaRegistry::get_contract_config`] (#248). All fields are safe to
/// read on an uninitialised contract — `initialized` is `false` in that case
/// and every other field holds its default.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractConfig {
    /// `CONTRACT_VERSION` baked into the deployed wasm.
    pub version: u32,
    /// `true` once `__constructor` or `initialize` has run.
    pub initialized: bool,
    /// Size of the current admin set (`0` pre-init).
    pub admin_count: u32,
    /// Current approval threshold (`0` pre-init). Under weighted voting this
    /// is the **minimum summed weight** required to pass a proposal (#247).
    pub threshold: u32,
    /// Sum of all admin weights (equals `admin_count` for legacy equal-weight
    /// sets); `0` pre-init.
    pub total_weight: u32,
    /// Staking token address, `None` until `ConfigureStaking` has run.
    pub staking_token: Option<Address>,
    /// Treasury address, `None` until `ConfigureStaking` has run.
    pub staking_treasury: Option<Address>,
    /// `true` while the pause flag is set.
    pub paused: bool,
}

// ─── Proposal types ────────────────────────────────────────────────────────

/// The action a governance proposal will execute once it clears threshold and
/// timelock.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ProposalAction {
    /// Deactivate the given contract on behalf of the registry (admin action).
    Deactivate(Address),
    /// Reassign `(contract_id, new_owner)` without the owner's signature: the
    /// admin recovery path for a lost owner key. See `propose_admin_transfer`.
    AdminTransfer(Address, Address),
    /// Upgrade the contract wasm to the given hash.
    Upgrade(BytesN<32>),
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
    /// Set the voting weight of `admin` to `weight` (0 is not allowed —
    /// remove the admin instead). See `propose_set_admin_weight` (#247).
    SetAdminWeight(Address, u32),
    /// Execute actions in order in one transaction, reverting all on failure.
    /// Contains 1..=[`MAX_BATCH_ACTIONS`] actions; nested batches are forbidden.
    Batch(Vec<ProposalAction>),
}

/// Maximum number of actions in one governance proposal batch.
pub const MAX_BATCH_ACTIONS: u32 = 10;

/// `RegistrationWindow` follows the [`LONG_LIVED_TTL_THRESHOLD`] policy.
pub const REGISTRATION_WINDOW_TTL_THRESHOLD: u32 = LONG_LIVED_TTL_THRESHOLD;

/// Minimum number of ledgers a `RegistrationWindow` entry is extended to.
/// Roughly 180 days. The actual horizon is `max(this, window)`, capped at the
/// network's maximum entry TTL.
///
/// The counter is only *meaningful* for one window, but it must stay loadable
/// well past that: once archived, the owner's next registration touches an
/// archived key, which a real network refuses to invoke until the entry is
/// restored.
pub const REGISTRATION_WINDOW_TTL_EXTEND_TO: u32 = LONG_LIVED_TTL_EXTEND_TO;

/// Fixed-window registration counter for one owner.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RegistrationWindow {
    /// Ledger sequence at which the current window opened.
    pub started_at: u32,
    /// Registrations the owner has made since `started_at`.
    pub count: u32,
}

/// Window after which an unexecuted proposal's deposit can be forfeited to
/// the treasury by anyone. Measured from the ledger the deposit was taken on.
/// ~24 days at 6 s per ledger — comfortably past the standard timelock plus
/// a long execution grace period, so an honest proposer who wants to see their
/// proposal executed has ample time.
pub const PROPOSAL_EXPIRY_LEDGERS: u32 = 345_600;

/// Deposit record stored alongside a proposal while funds sit in escrow.
/// Lets `execute_proposal` refund the original proposer the exact amount that
/// was taken, regardless of config changes between propose and execute.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDepositRecord {
    /// Amount taken from the proposer and held by the registry.
    pub amount: i128,
    /// Ledger sequence at which the deposit was taken. The forfeit window,
    /// `PROPOSAL_EXPIRY_LEDGERS`, is counted from here.
    pub paid_at: u32,
}

/// State stored for every open (or executed) proposal.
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
    /// `u32::MAX` (0xFFFF_FFFF) means the threshold has not yet been reached.
    pub ready_at: u32,
    /// Whether the proposal has already been executed.
    pub executed: bool,
    /// The address that executed this proposal, if it has been executed.
    /// `None` for proposals created before this field existed or not yet executed.
    pub executor: Option<Address>,
}

/// The TTL policy for long-lived persistent entries. When an entry's remaining
/// TTL drops below [`LONG_LIVED_TTL_THRESHOLD`] ledgers (roughly 30 days at
/// ~6 s per ledger) it is extended to [`LONG_LIVED_TTL_EXTEND_TO`] (roughly 180
/// days, comfortably under the network's maximum entry TTL).
///
/// This is the one definition of the policy. Each key family below names the
/// policy it follows, so a new key refers to it instead of copying the numbers.
pub const LONG_LIVED_TTL_THRESHOLD: u32 = 518_400;

/// Target of the [`LONG_LIVED_TTL_THRESHOLD`] policy.
pub const LONG_LIVED_TTL_EXTEND_TO: u32 = 3_110_400;

/// `Categories`, `ByCategory`, `Tags` and `Verified` follow the long-lived policy.
pub const CATEGORIES_TTL_THRESHOLD: u32 = LONG_LIVED_TTL_THRESHOLD;
pub const CATEGORIES_TTL_EXTEND_TO: u32 = LONG_LIVED_TTL_EXTEND_TO;

/// `Stake` and `Slashes` follow the long-lived policy.
pub const STAKE_TTL_THRESHOLD: u32 = LONG_LIVED_TTL_THRESHOLD;
pub const STAKE_TTL_EXTEND_TO: u32 = LONG_LIVED_TTL_EXTEND_TO;

/// `Allowlisted` follows the long-lived policy.
pub const ALLOWLISTED_TTL_THRESHOLD: u32 = LONG_LIVED_TTL_THRESHOLD;

/// Number of ledgers an `Allowlisted` entry is extended to once it falls under
/// [`ALLOWLISTED_TTL_THRESHOLD`]. That is [`LONG_LIVED_TTL_EXTEND_TO`].
///
/// Membership is a governance decision. An archived entry reads as "not
/// allowlisted", so an approved owner would be silently locked out of
/// registering while permissioned mode is on, until governance re-approves.
pub const ALLOWLISTED_TTL_EXTEND_TO: u32 = LONG_LIVED_TTL_EXTEND_TO;

/// Storage keys used by the Lumina Registry contract.
///
/// ## Storage keys, storage types and lifetimes
///
/// Every variant is listed below, in declaration order, with the storage it
/// lives in and what keeps it alive. This matters operationally because Soroban
/// archives instance and persistent entries independently: an archived entry has
/// to be restored before it can be read again.
///
/// TTL terms used in the table:
/// - **instance**: shares the contract instance's TTL. No entrypoint extends it,
///   so keeping the instance alive is an operator task.
/// - **max**: `extend_persistent_ttl`, which raises a TTL below half the network
///   maximum back to the maximum.
/// - **30d/180d**: below 518,400 ledgers, extended to 3,110,400.
/// - **none**: the contract never extends it.
///
/// | Key | Storage | Holds | TTL and removal |
/// |-----|---------|-------|-----------------|
/// | `Admins` | instance | `Vec<Address>`, the admin set | instance |
/// | `Threshold` | instance | `u32`, approval weight needed to pass | instance |
/// | `AdminWeight(Address)` | instance | `u32`, voting weight (absent means 1) | instance; removed with the admin |
/// | `ProposalCount` | instance | `u32`, next proposal ID | instance |
/// | `ProposalData(u32)` | instance | `Proposal` | instance; never removed |
/// | `Paused` | instance | `bool`, pause flag | instance |
/// | `ProposalDeposit` | instance | `i128`, deposit per proposal | instance |
/// | `ProposalDepositPaid(u32)` | instance | `ProposalDepositRecord` | instance; removed on refund or forfeit |
/// | `ContractCount` | instance | `u32`, live registrations | instance; lowered by `deregister` |
/// | `ActiveCount` | instance | `u32`, active registrations | instance; lowered by the owner's `deactivate`, not by a governance `Deactivate` |
/// | `TotalRegistered` | instance | `u32`, lifetime registrations | instance; never lowered |
/// | `Contract(Address)` | persistent | `ContractEntry` | max on registration and `is_registered`; removed by `deregister` |
/// | `OwnerContracts(Address)` | persistent | `Vec<Address>`, one owner's registrations | none |
/// | `ContractTimestamp(Address)` | persistent | `u64`, registration Unix time | max on registration and some profile reads; kept after `deregister` |
/// | `AllContracts` | instance | legacy `Vec<Address>` global index | removed once migrated to `AllContractsPage` |
/// | `AllContractsLength` | persistent | `u32`, length of the global index | none |
/// | `AllContractsPage(u32)` | persistent | `Vec<Address>`, up to `ALL_CONTRACTS_PAGE_SIZE` entries of the global index | none; surplus pages removed when the index shrinks |
/// | `Expiry(Address)` | persistent | `u32`, ledger the registration expires at | max on registration, not on `renew`; kept after `deregister` |
/// | `StakeToken` | instance | `Address`, SEP-41 stake token | instance; set by `ConfigureStaking` |
/// | `Treasury` | instance | `Address`, slash and fee destination | instance; set by `ConfigureStaking` |
/// | `PreviousStakeToken` | unused | declared, never read or written | |
/// | `PreviousTreasury` | unused | declared, never read or written | |
/// | `Stake(Address)` | persistent | `i128`, total stake on a registration | 30d/180d on writes and most reads; removed by `deregister` |
/// | `StakeOf(Address, Address)` | persistent | `i128`, one staker's stake | max on writes and reads; zeroed by `withdraw_stake` |
/// | `Verified(Address)` | persistent | `bool`, governance verification | 30d/180d on writes and reads; removed by `deregister` |
/// | `Slashes(Address)` | persistent | `Vec<SlashRecord>` | 30d/180d on `respond_to_slash`, not on slash; kept after `deregister` |
/// | `WithdrawLockedUntil(Address)` | persistent | `u32`, post-slash lock ledger | max on writes and reads; removed by `deregister` |
/// | `MinimumStake` | instance | `i128`, zero disables | instance |
/// | `CategoryCount(Category)` | instance | `u32`, active registrations in a category | instance |
/// | `Categories(Address)` | persistent | `Vec<Category>` | 30d/180d on writes and reads; removed by `deregister` |
/// | `ByCategory(Category)` | persistent | `Vec<Address>`, one category's index | 30d/180d on writes |
/// | `AllowlistEnabled` | instance | `bool` | instance |
/// | `Allowlisted(Address)` | persistent | `bool`, allowlist membership | 30d/180d on writes and reads |
/// | `RegistrationRateLimit` | instance | `u32`, zero disables | instance |
/// | `RegistrationRateWindow` | instance | `u32`, window size in ledgers | instance |
/// | `RegistrationWindow(Address)` | persistent | `RegistrationWindow`, current window counter | extended on write to the longer of the window and 3,110,400 ledgers |
/// | `RegistrationFee` | instance | `i128`, zero disables | instance |
/// | `Tags(Address)` | persistent | `Vec<String>` | 30d/180d on writes and reads; removed by `deregister` |
/// | `SupersededBy(Address)` | persistent | `Address`, replacement registration | max on writes and reads; removed by `deregister` |
/// | `Attestations(Address)` | persistent | `Vec<Attestation>` | max on writes and reads; removed by `deregister` |
/// | `PendingOwner(Address)` | persistent | `Address`, offered new owner | max on propose; removed on accept, cancel, admin transfer or `deregister` |
/// | `TotalStaked` | instance | `i128`, stake across all registrations | instance |
/// | `Stakers(Address)` | persistent | `Vec<Address>`, who staked on a registration | none; removed when the stake reaches zero |
/// | `VerifiedCount` | instance | `u32`, verified registrations | instance |
/// | `StakedCount` | instance | `u32`, staked registrations | instance |
/// | `MetadataUri(Address)` | persistent | `String`, off-chain metadata URI | max on writes and reads; removed by clearing the URI, kept after `deregister` |
/// | `MigrationCursor` | unused | declared, never read or written | |
/// | `ReentrancyLock` | temporary | `bool`, external call in progress | set and removed within one invocation |
/// | `Admin` | instance | `Address`, legacy single admin | instance; written by `__constructor`, read by `get_admin` only; grants no authority (#436) |
///
/// The indexes (`OwnerContracts`, `AllContractsPage`, `ByCategory`) name
/// `Contract` entries, so a removed or archived entry leaves a dead reference
/// behind until `deregister` or a prune entrypoint cleans it up.
#[contracttype]
pub enum DataKey {
    // ── Governance ──────────────────────────────────────────────────────────
    /// Vec<Address> — the current admin set.
    Admins,
    /// u32 — number of approvals required to pass a proposal. Under weighted
    /// voting (#247) this is the minimum summed **weight** instead of the
    /// minimum admin count.
    Threshold,
    /// u32 — voting weight of a single admin (#247). Any admin missing from
    /// this map votes with weight 1, so pre-weighting deployments migrate
    /// to equal weights unchanged.
    AdminWeight(Address),
    /// u32 — monotonically-increasing proposal counter.
    ProposalCount,
    /// Proposal — the full proposal record.
    ProposalData(u32),
    /// bool — governance‑controlled pause flag. When true, write entrypoints reject.
    Paused,
    /// i128 — the deposit required to open a new proposal; zero disables it.
    /// Settable only through `SetProposalDeposit` governance proposals. See
    /// `PROPOSAL_EXPIRY_LEDGERS` for the forfeit interaction.
    ProposalDeposit,
    /// ProposalDepositRecord — the deposit actually paid for one proposal,
    /// held in escrow in the contract. Cleared on refund (execute) or forfeit.
    ProposalDepositPaid(u32),

    // ── Registry ────────────────────────────────────────────────────────────
    /// u32 — live registrations (deactivated included, deregistered excluded).
    /// Incremented on `register_contract`, decremented on `deregister`.
    /// See `get_contract_count` / `get_total_registered` for which figure to read.
    ContractCount,
    /// u32 — number of active registrations (active: true).
    ActiveCount,
    /// u32 — lifetime registrations ever made. Incremented on
    /// `register_contract` and never decremented, so it survives `deregister`.
    /// Added alongside deregistration to keep the old "registrations ever made"
    /// figure available after `ContractCount` became the live total. Missing on
    /// deployments that predate it — `get_total_registered` falls back to
    /// `ContractCount` in that case.
    TotalRegistered,
    /// Contract(Address) — the stored entry for one registered contract.
    Contract(Address),
    /// Vec<Address> — list of contracts registered by a specific owner.
    OwnerContracts(Address),
    /// u64 — the Unix timestamp of when the contract was registered.
    ContractTimestamp(Address),
    /// Legacy Vec<Address> — retained so old instance-backed deployments can be
    /// migrated to the chunked persistent index on first access.
    AllContracts,
    /// u32 — number of entries in the chunked persistent `AllContracts` index.
    AllContractsLength,

    /// Vec<Address> — one chunk of the insertion-ordered global registration list.
    AllContractsPage(u32),

    Expiry(Address),

    // ── Staking & reputation ────────────────────────────────────────────────
    /// Address — the SEP-41 token stakes are denominated in.
    StakeToken,
    /// Address — where slashed stake is sent.
    Treasury,
    /// Address — the previous staking token, if any (for reconfiguration tracking).
    PreviousStakeToken,
    /// Address — the previous treasury, if any (for reconfiguration tracking).
    PreviousTreasury,
    /// i128 — currently staked balance for a registration.
    Stake(Address),
    /// i128 — stake posted by one staker against one registration.
    /// Keyed by (registration, staker) so third parties can back a
    /// registration without owning it, and each withdraws only their own.
    StakeOf(Address, Address),
    /// bool — governance-attested verified status.
    Verified(Address),
    /// Vec<SlashRecord> — the most recent slashes levied, oldest first,
    /// capped at [`MAX_SLASH_HISTORY`]. Older records are pruned; the
    /// lifetime total lives in `Reputation::slashed_total`.
    Slashes(Address),
    /// u32 — ledger before which `withdraw_stake` is refused.
    WithdrawLockedUntil(Address),
    /// i128 — minimum stake threshold; zero disables it.
    MinimumStake,

    // ── Category taxonomy ───────────────────────────────────────────────────
    /// u32 — number of active registrations in a category.
    CategoryCount(Category),
    /// Vec<Category> — the categories a registration declared, deduplicated.
    Categories(Address),
    /// Vec<Address> — insertion-ordered registrations in one category.
    ///
    /// Persistent rather than instance, following `OwnerContracts`: these grow
    /// with the number of registrations, and instance storage is a single
    /// bounded entry shared by everything in it.
    ByCategory(Category),

    // ── Registration policy ─────────────────────────────────────────────────
    /// bool — whether only allowlisted owners may register.
    AllowlistEnabled,
    /// bool — whether an owner is allowlisted.
    Allowlisted(Address),
    /// u32 — per-owner registrations per fixed window; zero disables limiting.
    RegistrationRateLimit,
    /// u32 — fixed registration window size in ledgers.
    RegistrationRateWindow,
    /// RegistrationWindow — the current fixed-window counter for one owner.
    RegistrationWindow(Address),

    // ── Registration fee ────────────────────────────────────────────────────
    /// i128 — governance-set registration fee in the stake token; zero disables it.
    RegistrationFee,

    // ── Tags ────────────────────────────────────────────────────────────────
    /// Vec<String> — owner-set normalized tags for a registration.
    Tags(Address),

    // ── Succession ──────────────────────────────────────────────────────────
    /// Address — the contract that supersedes this registration, if any.
    SupersededBy(Address),

    // ── Third-party attestations ────────────────────────────────────────────
    /// Vec<Attestation> — third-party attestations on a registration, oldest
    /// first. Kept beside `ContractEntry` rather than inside it, for the same
    /// reason as `Reputation`: a new field on `ContractEntry` would break every
    /// entry already written (see the upgrade-compatibility rules above),
    /// whereas a new `DataKey` variant is safe.
    Attestations(Address),

    // ── Ownership transfer ──────────────────────────────────────────────────
    /// Address — pending owner proposed for a two-step ownership transfer.
    PendingOwner(Address),

    // ── Registry statistics ────────────────────────────────────────────────
    /// i128 — total staked across all registrations.
    TotalStaked,
    /// Vec<Address> — insertion-ordered stakers backing one registration.
    /// Needed to enumerate whose stake a slash takes, and to report the
    /// per-registration total as the sum over stakers.
    Stakers(Address),
    /// u32 — count of verified registrations.
    VerifiedCount,
    /// u32 — count of currently staked registrations.
    StakedCount,
    /// String — off-chain metadata URI for a registration.
    MetadataUri(Address),
    /// Resumable cursor for an in-progress category migration.
    MigrationCursor,

    // ── Reentrancy guard ────────────────────────────────────────────────────
    /// bool — transient reentrancy lock in temporary storage while an
    /// external-call entrypoint is active. Complements, does not replace,
    /// checks-effects-interactions ordering.
    ReentrancyLock,

    // ── Legacy key kept for upgrade compatibility ────────────────────────
    /// Single-admin key written by the original v1 `initialize`.  Retained so
    /// old deployments still decode it, but it is **deprecated and grants no
    /// authority**: no entrypoint authorizes against it.  Current
    /// `__constructor` / `initialize` no longer write it, and `get_admin`
    /// consults it only as a fallback for a registry that predates the admin
    /// set.
    Admin,
}

// ─── Reentrancy guard ──────────────────────────────────────────────────────
//
// Checks-effects-interactions (CEI) ordering is the primary defence against
// reentrancy: state updates must be committed before calling out to external
// contracts so invariants hold while control is outside the registry. Because
// statement ordering is implicit and easy to regress in a later refactor,
// every entrypoint that calls out to a token contract also acquires
// [`ReentrancyGuard`].
//
// This guard **complements, and does not replace**, correct ordering. It makes
// the reentrancy boundary explicit in the code and rejects any nested entry
// into a guarded entrypoint with [`RegistryError::ReentrantCall`].
//
// The lock is stored in **temporary** storage rather than instance storage:
// Soroban buffers instance storage per frame and only flushes it when the
// frame exits, whereas temporary storage writes take effect immediately in the
// host ledger map so a nested frame observes the lock right away. Dropping the
// guard removes the key on both `Ok` and `Err` paths, and host frame rollback
// clears it on any trap or panic, so the lock can never be left stuck.

/// Scoped reentrancy lock for every entrypoint that calls out to an external
/// token contract.
///
/// Complements, and does not replace, checks-effects-interactions ordering.
#[must_use = "the reentrancy lock is released immediately if the guard is dropped"]
struct ReentrancyGuard<'a> {
    env: &'a Env,
}

impl<'a> ReentrancyGuard<'a> {
    /// Acquire the contract-wide reentrancy lock, or reject with
    /// [`RegistryError::ReentrantCall`] if a guarded entrypoint is already
    /// executing.
    fn enter(env: &'a Env) -> Result<Self, RegistryError> {
        let storage = env.storage().temporary();
        if storage.has(&DataKey::ReentrancyLock) {
            return Err(RegistryError::ReentrantCall);
        }
        storage.set(&DataKey::ReentrancyLock, &true);
        Ok(Self { env })
    }
}

impl Drop for ReentrancyGuard<'_> {
    fn drop(&mut self) {
        self.env
            .storage()
            .temporary()
            .remove(&DataKey::ReentrancyLock);
    }
}

// ─── Contract ──────────────────────────────────────────────────────────────

/// Main contract type implementing the Lumina on-chain contract registry.
#[contract]
pub struct LuminaRegistry;

#[contractimpl]
impl LuminaRegistry {
    /// Atomically initialize a new deployment with one bootstrap admin.
    /// The deployment transaction must include that admin's authorization.
    pub fn __constructor(env: Env, bootstrap_admin: Address) {
        access_control::require_auth(&bootstrap_admin);
        let mut admins = Vec::new(&env);
        admins.push_back(bootstrap_admin.clone());
        env.storage().instance().set(&DataKey::Admins, &admins);
        env.storage().instance().set(&DataKey::Threshold, &1u32);
        env.storage().instance().set(&DataKey::ProposalCount, &0u32);
        env.storage().instance().set(&DataKey::ContractCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::Admin, &bootstrap_admin);

        env.storage()
            .persistent()
            .set(&DataKey::AllContractsLength, &0u32);
    }

    // ── Initialization ──────────────────────────────────────────────────────

    /// Set the admin set and threshold of a registry that has none.
    ///
    /// New deployments do not need this: `__constructor` already sets one
    /// bootstrap admin with a threshold of 1, so calling it on them returns
    /// `AlreadyInitialized`. It remains for instances deployed before the
    /// constructor existed. Whoever calls first chooses the admins.
    ///
    /// Also sets the proposal and registration counters to zero. Emits no
    /// event. Later changes go through governance proposals.
    ///
    /// - `admins`: at least two distinct addresses. Each must authorize the call.
    /// - `threshold`: approvals a proposal needs, from 1 to the number of admins.
    ///
    /// Returns nothing on success. Errors, in the order checked:
    /// - `AlreadyInitialized`: an admin set is already stored.
    /// - `AdminSetTooSmall`: fewer than two admins.
    /// - `InvalidThreshold`: `threshold` is zero or above the number of admins.
    ///
    /// A missing authorization or a repeated admin aborts the call instead of
    /// returning one of these errors.
    pub fn initialize(env: Env, admins: Vec<Address>, threshold: u32) -> Result<(), RegistryError> {
        if env.storage().instance().has(&DataKey::Admins) {
            return Err(RegistryError::AlreadyInitialized);
        }

        if admins.len() < MIN_ADMINS {
            return Err(RegistryError::AdminSetTooSmall);
        }

        if threshold == 0 || threshold > admins.len() {
            return Err(RegistryError::InvalidThreshold);
        }

        // Every admin must authorize the initialization.
        for admin in admins.iter() {
            access_control::require_auth(&admin);
        }

        env.storage().instance().set(&DataKey::Admins, &admins);
        env.storage()
            .instance()
            .set(&DataKey::Threshold, &threshold);
        env.storage().instance().set(&DataKey::ProposalCount, &0u32);
        env.storage().instance().set(&DataKey::ContractCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::TotalRegistered, &0u32);

        // Deliberately does *not* write `DataKey::Admin`: it is a deprecated
        // compatibility slot that grants no authority (see its docs). The
        // first admin is already in `DataKey::Admins`, which `get_admin`
        // returns for a fresh deployment.

        Ok(())
    }

    // ── Governance: proposal creation ───────────────────────────────────────

    /// Propose a bounded, non-nested batch of governance actions.
    ///
    /// Actions execute in the supplied order after the ordinary approval and
    /// timelock checks. Action-specific validation runs against the state at
    /// each execution step, so later actions can depend on earlier ones. An
    /// error rolls back every action and leaves the proposal available to retry.
    pub fn propose_batch(
        env: Env,
        proposer: Address,
        actions: Vec<ProposalAction>,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        access_control::assert_admin(&Self::admin_index(&env), &proposer)?;
        Self::validate_batch(&actions)?;

        let action_count = actions.len();
        let proposal_id =
            Self::create_proposal(&env, proposer.clone(), ProposalAction::Batch(actions))?;
        ProposalBatch {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "batch"),
            action_count,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Propose deactivating a contract that belongs to someone else.
    /// Returns the new proposal ID.
    pub fn propose_deactivate(
        env: Env,
        proposer: Address,
        contract_id: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        // Make sure the target actually exists.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::Deactivate(contract_id.clone()),
        )?;

        ProposalDeactivate {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "deactivate"),
            contract_id,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose reassigning a registration to `new_owner` without the owner's
    /// signature. This is the recovery path for a lost owner key, and like
    /// every other action on someone else's registration it goes through
    /// approval and the timelock. Owners use `propose_ownership_transfer`.
    pub fn propose_admin_transfer(
        env: Env,
        proposer: Address,
        contract_id: Address,
        new_owner: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::AdminTransfer(contract_id.clone(), new_owner.clone()),
        )?;

        ProposalAdminTransfer {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "admin_transfer"),
            transfer: (contract_id, new_owner),
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose adding a new admin.
    pub fn propose_add_admin(
        env: Env,
        proposer: Address,
        new_admin: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if admins.contains(&new_admin) {
            return Err(RegistryError::AlreadyAdmin);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::AddAdmin(new_admin.clone()),
        )?;

        ProposalAddAdmin {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "add_admin"),
            admin: new_admin,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose removing an admin.
    pub fn propose_remove_admin(
        env: Env,
        proposer: Address,
        admin_to_remove: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if !admins.contains(&admin_to_remove) {
            return Err(RegistryError::AdminNotFound);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::RemoveAdmin(admin_to_remove.clone()),
        )?;

        ProposalRemoveAdmin {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "remove_admin"),
            admin: admin_to_remove,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose changing the approval threshold.
    pub fn propose_change_threshold(
        env: Env,
        proposer: Address,
        new_threshold: u32,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if new_threshold == 0 || new_threshold > Self::total_admin_weight(&env) {
            return Err(RegistryError::InvalidThreshold);
        }

        let current_threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(1);
        if new_threshold == current_threshold {
            return Err(RegistryError::ThresholdAlreadySet);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ChangeThreshold(new_threshold),
        )?;

        ProposalChangeThreshold {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "change_threshold"),
            threshold: new_threshold,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose a wasm upgrade via governance.
    pub fn propose_upgrade(
        env: Env,
        proposer: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::Upgrade(new_wasm_hash.clone()),
        )?;

        ProposalUpgrade {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "upgrade"),
            wasm_hash: new_wasm_hash,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose pointing staking at `token`, with slashed stake going to
    /// `treasury`.
    ///
    /// Deliberately a proposal rather than a setter on `initialize`: whoever
    /// sets the treasury decides where every future slash lands, and the live
    /// registry was already initialized under the old signature — routing this
    /// through governance lets a deployed registry adopt staking after an
    /// upgrade instead of needing to be redeployed.
    ///
    /// Both `token` and `treasury` must not be addresses already registered in
    /// the registry.  Permitting an overlap would create a confusing state: a
    /// `ContractEntry` whose owner could receive its own slashes, making the
    /// slash semantics circular.  The validation is intentionally placed here —
    /// at proposal time — so an obviously-invalid configuration is rejected
    /// immediately rather than sitting through the timelock only to revert on
    /// execution.
    pub fn propose_configure_staking(
        env: Env,
        proposer: Address,
        token: Address,
        treasury: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        // Reject if either address is already a registered contract.
        // See `RegistryError::OverlappingAddress` for the full rationale.
        if env
            .storage()
            .persistent()
            .has(&DataKey::Contract(token.clone()))
        {
            return Err(RegistryError::OverlappingAddress);
        }
        if env
            .storage()
            .persistent()
            .has(&DataKey::Contract(treasury.clone()))
        {
            return Err(RegistryError::OverlappingAddress);
        }

        if let (Some(cur_token), Some(cur_treasury)) = (
            env.storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::StakeToken),
            env.storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::Treasury),
        ) {
            if cur_token == token && cur_treasury == treasury {
                return Err(RegistryError::StakingAlreadyConfigured);
            }
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ConfigureStaking(token.clone(), treasury.clone()),
        )?;

        ProposalConfigureStaking {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "configure_staking"),
            token,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose attesting — or revoking — verified status for a registration.
    ///
    /// There is no non-governance path to this: a registrant cannot mark
    /// themselves verified, which is the whole point of the signal.
    pub fn propose_set_verified(
        env: Env,
        proposer: Address,
        contract_id: Address,
        verified: bool,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }

        let current_verified = Self::verified_of(&env, &contract_id);
        if current_verified == verified {
            return Err(RegistryError::AlreadyVerified);
        }

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetVerified(contract_id.clone(), verified),
        )?;

        ProposalSetVerified {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_verified"),
            contract_id,
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose remapping every registration in category `from` to `to`.
    /// Executes as `ProposalAction::MigrateCategory` once the timelock passes.
    pub fn propose_migrate_category(
        env: Env,
        proposer: Address,
        from: Category,
        to: Category,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::MigrateCategory(from, to),
        )?;

        ProposalMigrateCategory {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "migrate_category"),
            categories: (from, to),
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Propose slashing `amount` of a registration's stake, with a reason that
    /// is recorded on-chain.
    ///
    /// Validated here as well as at execution time so an obviously bad
    /// proposal (unknown contract, non-positive amount) fails at proposal time
    /// rather than sitting through the timelock only to revert.
    pub fn propose_slash(
        env: Env,
        proposer: Address,
        contract_id: Address,
        amount: i128,
        reason: String,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }
        Self::validate_positive_amount(amount)?;

        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::Slash(contract_id.clone(), amount, reason.clone()),
        )?;

        ProposalSlash {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "slash"),
            slash: (contract_id, amount, reason),
        }
        .publish(&env);

        Ok(proposal_id)
    }

    /// Govern whether new registrations require an allowlisted owner.
    /// Permissionless registration remains the default until this proposal executes.
    pub fn propose_set_allowlist_enabled(
        env: Env,
        proposer: Address,
        enabled: bool,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetAllowlistEnabled(enabled),
        )?;
        ProposalSetAllowlist {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_allowlist"),
            enabled,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Govern an owner's membership in the registration allowlist.
    pub fn propose_set_allowlisted(
        env: Env,
        proposer: Address,
        owner: Address,
        allowed: bool,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetAllowlisted(owner.clone(), allowed),
        )?;
        ProposalSetAllowlisted {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_allowlisted"),
            allowlisted: (owner, allowed),
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Govern a fixed-window per-owner registration limit. Zero disables it.
    ///
    /// The name is short on purpose: Soroban caps exported contract function
    /// names at 32 characters, and the descriptive spelling would be 41, which
    /// the SDK rejects at compile time.
    pub fn propose_set_rate_limit(
        env: Env,
        proposer: Address,
        limit: u32,
        window_ledgers: u32,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if limit > 0 && (window_ledgers == 0 || window_ledgers > env.storage().max_ttl()) {
            return Err(RegistryError::InvalidRateLimit);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ConfigureRegistrationRateLimit(limit, window_ledgers),
        )?;
        ProposalConfigureRateLimit {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "configure_rate_limit"),
            rate_limit: (limit, window_ledgers),
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Set the registration fee. Zero disables it (registration becomes free).
    pub fn propose_set_registration_fee(
        env: Env,
        proposer: Address,
        fee: i128,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if fee < 0 {
            return Err(RegistryError::InvalidAmount);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetRegistrationFee(fee),
        )?;
        ProposalSetRegistrationFee {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_registration_fee"),
            fee,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// #245: Set the deposit required to open a new proposal. Zero disables
    /// the requirement. Non-zero values require staking to be configured —
    /// the deposit uses the same SEP-41 token the stake does.
    ///
    /// Interaction with proposal expiry: the deposit is held in escrow for
    /// the life of the proposal. `execute_proposal` refunds it on success.
    /// If a proposal never reaches threshold (or reaches threshold but is
    /// never executed) the deposit sits in escrow until
    /// `forfeit_stale_proposal_deposit` is called, which anyone may do once
    /// `PROPOSAL_EXPIRY_LEDGERS` has elapsed since the deposit was paid;
    /// forfeit sends the amount to the treasury.
    pub fn propose_set_proposal_deposit(
        env: Env,
        proposer: Address,
        amount: i128,
    ) -> Result<u32, RegistryError> {
        proposer.require_auth();
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if amount < 0 {
            return Err(RegistryError::InvalidProposalDeposit);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetProposalDeposit(amount),
        )?;
        ProposalSetProposalDeposit {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_proposal_deposit"),
            amount,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// #245: Send the deposit of a stale (unexecuted, expired) proposal to
    /// the treasury. Permissionless — any address can trigger forfeit once
    /// the proposal is past `PROPOSAL_EXPIRY_LEDGERS` from the ledger the
    /// deposit was paid on. Executed proposals have their deposit refunded
    /// during `execute_proposal` and no record remains to forfeit.
    ///
    /// Returns `ProposalDepositNotForfeitable` if no deposit sits against
    /// this proposal, if the proposal has already executed, or if the expiry
    /// window has not yet elapsed.
    pub fn forfeit_stale_proposal_deposit(env: Env, proposal_id: u32) -> Result<(), RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        let proposal = Self::load_proposal(&env, proposal_id)?;
        if proposal.executed {
            return Err(RegistryError::ProposalDepositNotForfeitable);
        }
        let record: ProposalDepositRecord = env
            .storage()
            .instance()
            .get(&DataKey::ProposalDepositPaid(proposal_id))
            .ok_or(RegistryError::ProposalDepositNotForfeitable)?;
        if env.ledger().sequence() < record.paid_at + PROPOSAL_EXPIRY_LEDGERS {
            return Err(RegistryError::ProposalDepositNotForfeitable);
        }
        let (token_id, treasury) = Self::staking_config(&env)?;
        token::Client::new(&env, &token_id).transfer(
            &env.current_contract_address(),
            &treasury,
            &record.amount,
        );
        env.storage()
            .instance()
            .remove(&DataKey::ProposalDepositPaid(proposal_id));
        ProposalDepositForfeited {
            proposal_id,
            treasury,
            amount: record.amount,
        }
        .publish(&env);
        Ok(())
    }

    /// #245: current configured proposal deposit; zero when disabled.
    pub fn get_proposal_deposit(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::ProposalDeposit)
            .unwrap_or(0)
    }

    /// Set the minimum stake threshold. Zero disables it (no minimum).
    pub fn propose_configure_minimum_stake(
        env: Env,
        proposer: Address,
        minimum: i128,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if minimum < 0 {
            return Err(RegistryError::InvalidAmount);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ConfigureMinimumStake(minimum),
        )?;
        ProposalConfigureMinimumStake {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "configure_minimum_stake"),
            minimum,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Propose withdrawing from the treasury.
    pub fn propose_withdraw_from_treasury(
        env: Env,
        proposer: Address,
        amount: i128,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if amount <= 0 {
            return Err(RegistryError::InvalidAmount);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::WithdrawFromTreasury(amount),
        )?;
        ProposalWithdrawFromTreasury {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "withdraw_from_treasury"),
            amount,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Propose to enable or disable the registry pause.
    pub fn propose_set_paused(
        env: Env,
        proposer: Address,
        paused: bool,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        let proposal_id =
            Self::create_proposal(&env, proposer.clone(), ProposalAction::SetPaused(paused))?;
        ProposalSetPaused {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_paused"),
            paused,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    /// Propose setting `admin`'s voting weight to `weight` (#247).
    ///
    /// Zero weights are not accepted — remove the admin via
    /// `propose_remove_admin` instead. Pre-existing admins who have never
    /// had a weight set vote with the default weight of `1`, so a
    /// deployment migrates to weighted voting without a storage write.
    pub fn propose_set_admin_weight(
        env: Env,
        proposer: Address,
        admin: Address,
        weight: u32,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        if weight == 0 {
            return Err(RegistryError::InvalidAdminWeight);
        }
        if !admins.contains(&admin) {
            return Err(RegistryError::AdminNotFound);
        }
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::SetAdminWeight(admin.clone(), weight),
        )?;
        ProposalSetAdminWeight {
            proposal_id,
            proposer,
            kind: Symbol::new(&env, "set_admin_weight"),
            admin,
            weight,
        }
        .publish(&env);
        Ok(proposal_id)
    }

    // ── Governance: approval ────────────────────────────────────────────────

    /// Record an admin's approval of a proposal.  When the number of unique
    /// approvals reaches the stored threshold the proposal transitions to
    /// *ready* (but is not yet executed).
    pub fn approve_proposal(
        env: Env,
        admin: Address,
        proposal_id: u32,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&admin);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &admin)?;

        let mut proposal = Self::load_proposal(&env, proposal_id)?;

        if proposal.executed {
            return Err(RegistryError::AlreadyExecuted);
        }

        // Reject duplicate approvals.
        if proposal.approvals.contains(&admin) {
            return Err(RegistryError::AlreadyApproved);
        }

        proposal.approvals.push_back(admin.clone());

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(1);
        // Weighted approval total (#247). Legacy equal-weight admins each
        // contribute 1, so pre-weighting deployments behave as before.
        let weight = Self::approval_weight(&env, &proposal.approvals);

        ProposalApproved {
            proposal_id,
            admin: admin.clone(),
            weight,
            threshold,
        }
        .publish(&env);

        // Transition to ready when threshold is first reached.
        if proposal.ready_at == u32::MAX && weight >= threshold {
            proposal.ready_at = env.ledger().sequence();
            let executable_from = proposal.ready_at + TIMELOCK_LEDGERS;
            ProposalReady {
                proposal_id,
                ready_at: proposal.ready_at,
                executable_from,
            }
            .publish(&env);
        }

        Self::save_proposal(&env, &proposal);
        Ok(())
    }

    // ── Governance: execution ───────────────────────────────────────────────

    /// Execute a proposal that has reached threshold and passed the timelock.
    /// Callable by anyone once those conditions are satisfied.
    /// The executor's address is recorded for audit purposes.
    ///
    /// Guarded by [`ReentrancyGuard`] because proposal actions (`ConfigureStaking`,
    /// `Slash`, `WithdrawFromTreasury`, and `Batch` containing them) call out to
    /// external token contracts. The guard complements, and does not replace,
    /// checks-effects-interactions ordering.
    pub fn execute_proposal(
        env: Env,
        executor: Address,
        proposal_id: u32,
    ) -> Result<(), RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        executor.require_auth();

        let mut proposal = Self::load_proposal(&env, proposal_id)?;

        if proposal.executed {
            return Err(RegistryError::AlreadyExecuted);
        }

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(1);
        // Weighted approval total (#247); matches `approve_proposal`.
        if Self::approval_weight(&env, &proposal.approvals) < threshold {
            return Err(RegistryError::ThresholdNotMet);
        }

        if proposal.ready_at == u32::MAX {
            return Err(RegistryError::ThresholdNotMet);
        }

        let current = env.ledger().sequence();
        if current < proposal.ready_at + TIMELOCK_LEDGERS {
            return Err(RegistryError::TimelockNotElapsed);
        }

        // Mark executed and record executor before side effects (prevents re-entrance).
        proposal.executed = true;
        proposal.executor = Some(executor.clone());
        Self::save_proposal(&env, &proposal);

        Self::apply_action(&env, &proposal.action)?;

        // #245: refund the deposit the proposer paid, if any. Done after
        // `apply_action` so a failing execution rolls the refund back along
        // with every other side effect.
        Self::refund_proposal_deposit(&env, proposal_id, &proposal.proposer);

        ProposalExecuted {
            proposal_id,
            current,
            executor,
        }
        .publish(&env);

        Ok(())
    }

    // ── Governance: instant deactivate by the owner ─────────────────────────

    /// Deactivate a contract you own *immediately* — no proposal needed because
    /// you are the registered owner.  An admin deactivating *another* owner's
    /// contract must go through `propose_deactivate`.
    ///
    /// Pause behaviour (#473): deliberately exempt from the pause. Like
    /// `withdraw_stake`, deactivation is the safe direction — an owner who
    /// wants out during an incident should be able to take their registration
    /// out of discovery immediately rather than wait for an unpause. It only
    /// clears the `active` flag and adjusts the active-count counter
    /// downward, so it cannot be used to add registry surface mid-incident.
    pub fn deactivate(
        env: Env,
        caller: Address,
        contract_id: Address,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&caller);

        let mut entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        // Owners can self-deactivate instantly.  Admins deactivating someone
        // else's contract must go through the governance flow.
        access_control::assert_owner_with_error(
            &caller,
            &entry.owner,
            RegistryError::Unauthorized,
        )?;

        let was_active = entry.active;
        entry.active = false;
        env.storage()
            .persistent()
            .set(&DataKey::Contract(contract_id.clone()), &entry);

        if was_active {
            let categories = Self::categories_of(&env, &contract_id);
            Self::decrement_active_counts(&env, &categories);
        }

        ContractDeactivated {
            contract_id,
            caller,
        }
        .publish(&env);

        Ok(())
    }

    /// Permanently remove a deactivated, unstaked registration.
    ///
    /// This is the deregistration path, as opposed to `deactivate` (a soft
    /// flag that keeps the entry so the owner stays listed under
    /// `get_contracts_by_owner` and the address cannot be re-registered).
    /// `deregister` deletes the `Contract` entry itself, so the same address
    /// may be registered again later as a fresh entry.
    ///
    /// Requirements, checked in order:
    ///
    /// 1. the caller is the registered owner;
    /// 2. the registration is already deactivated (`deactivate` first);
    /// 3. no stake remains (`withdraw_stake` first — otherwise funds would be
    ///    stranded under an address the registry no longer tracks).
    ///
    /// Cleanup is **eager**: the entry is removed from the global
    /// `AllContracts` index, the owner's index, and every category index it
    /// claimed, and `ContractCount` (the live total) is decremented.
    /// `TotalRegistered` (the lifetime total) is deliberately left untouched.
    /// Slash records are intentionally kept so penalties stay auditable after
    /// the registration they were levied against is gone.
    ///
    /// Storage archival (TTL expiry making a `Contract` entry unloadable
    /// without any explicit call) is handled separately by the permissionless,
    /// idempotent `prune_category` / `prune_all_contracts` entrypoints: eager
    /// removal covers every path the contract itself controls, while pruning
    /// covers the one path it does not — the ledger garbage-collecting an
    /// entry out from under an index that still names it.
    ///
    /// Pause behaviour (#474): **blocked** while the registry is paused.
    /// Unlike `deactivate`, deregistration deletes state and rewrites three
    /// indexes, which could destroy evidence an incident investigation under a
    /// pause exists to protect. The preconditions (deactivated, unstaked) mean
    /// an honest owner loses nothing by waiting: the entry cannot lapse
    /// mid-pause because `renew` is exempt, and stake is withdrawable because
    /// `withdraw_stake` is exempt. Deletion is the only thing that must wait.
    pub fn deregister(env: Env, owner: Address, contract_id: Address) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        // Pause guard: reject state-destroying writes when paused (#474).
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;
        if entry.active {
            return Err(RegistryError::RegistrationActive);
        }
        if Self::stake_of(&env, &contract_id) != 0 {
            return Err(RegistryError::StakeNotEmpty);
        }

        // Drop every category index reference first, so a deregistered
        // contract leaves no index reference behind (see #140).
        for category in Self::categories_of(&env, &contract_id).iter() {
            let mut index = Self::category_index(&env, &category);
            if let Some(i) = index.first_index_of(&contract_id) {
                index.remove(i);
                Self::set_category_index(&env, &category, &index);
            }
        }
        env.storage()
            .persistent()
            .remove(&DataKey::Categories(contract_id.clone()));

        // Drop the global and owner indexes.
        let mut all = Self::all_contracts(&env);
        if let Some(i) = all.first_index_of(&contract_id) {
            all.remove(i);
            Self::set_all_contracts_index(&env, &all);
        }
        let mut owned = Self::owner_index(&env, &entry.owner);
        if let Some(i) = owned.first_index_of(&contract_id) {
            owned.remove(i);
            Self::set_owner_index(&env, &entry.owner, &owned);
        }

        // Delete the entry and its live reputation state. Slashes are kept
        // for auditability (see docstring above).
        let was_verified = Self::verified_of(&env, &contract_id);
        let staked = Self::stake_of(&env, &contract_id);

        env.storage()
            .persistent()
            .remove(&DataKey::Contract(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Stake(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Verified(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::WithdrawLockedUntil(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Tags(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::PendingOwner(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::SupersededBy(contract_id.clone()));
        // Attestations are opinions about a live registration; once the entry
        // is gone they have nothing left to refer to. Slashes, by contrast,
        // are kept above, because those stay auditable after the fact.
        env.storage()
            .persistent()
            .remove(&DataKey::Attestations(contract_id.clone()));

        if was_verified {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::VerifiedCount)
                .unwrap_or(1);
            env.storage()
                .instance()
                .set(&DataKey::VerifiedCount, &count.saturating_sub(1));
        }

        if staked > 0 {
            let total_staked: i128 = env
                .storage()
                .instance()
                .get(&DataKey::TotalStaked)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&DataKey::TotalStaked, &(total_staked - staked));
        }

        // Live total goes down; lifetime total does not (see #141).
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ContractCount)
            .unwrap_or(1);
        env.storage()
            .instance()
            .set(&DataKey::ContractCount, &count.saturating_sub(1));

        ContractDeregistered { contract_id, owner }.publish(&env);

        Ok(())
    }

    /// Remove dead references from one category index.
    ///
    /// A reference is dead when its `Contract` entry no longer loads — either
    /// because the registration was removed outside the indexed paths (e.g.
    /// storage archival/TTL expiry) or because it predates eager cleanup.
    /// `deregister` and `set_categories` already remove their own references
    /// eagerly; this covers the paths they cannot, which is why it exists
    /// alongside eager removal rather than instead of it.
    ///
    /// Permissionless (no auth) so anyone — indexer, frontend, or a cron-like
    /// caller — can pay for the cleanup. Idempotent and safe to call
    /// repeatedly: a second call with nothing dead removes nothing and
    /// returns 0. Returns the number of references removed.
    pub fn prune_category(env: Env, category: Category) -> u32 {
        let index = Self::category_index(&env, &category);
        let mut live = Vec::new(&env);
        let mut removed: u32 = 0;

        for contract_id in index.iter() {
            if env
                .storage()
                .persistent()
                .has(&DataKey::Contract(contract_id.clone()))
            {
                live.push_back(contract_id);
            } else {
                removed += 1;
            }
        }

        if removed > 0 {
            Self::set_category_index(&env, &category, &live);
        }

        CategoryPruned { category, removed }.publish(&env);

        removed
    }

    /// Remove dead references from the global `AllContracts` index.
    ///
    /// Same dead-definition, permissionless idempotent semantics, and return
    /// value as `prune_category`, but for the paginated
    /// `get_active_contracts` / `get_active_profiles` listing instead of one
    /// category. Callers that prune categories on a schedule should prune the
    /// global index on the same schedule.
    pub fn prune_all_contracts(env: Env) -> u32 {
        let all = Self::all_contracts(&env);
        let mut live = Vec::new(&env);
        let mut removed: u32 = 0;

        for contract_id in all.iter() {
            if env
                .storage()
                .persistent()
                .has(&DataKey::Contract(contract_id.clone()))
            {
                live.push_back(contract_id);
            } else {
                removed += 1;
            }
        }

        if removed > 0 {
            Self::set_all_contracts_index(&env, &live);
        }

        AllContractsPruned { removed }.publish(&env);

        removed
    }

    // ── Registry ────────────────────────────────────────────────────────────
    //
    // There is deliberately no single-signer `upgrade` entrypoint. Changing the
    // code is governance-only: `propose_upgrade` → `approve_proposal` →
    // `execute_proposal`. A direct `upgrade(admin, hash)` used to exist next to
    // the proposal flow and accepted either the current admin set or the legacy
    // `DataKey::Admin` slot, which handed a single key exactly the power the
    // multi-sig admin set was introduced to remove. It has been deleted; see
    // #36.

    /// Register a Soroban contract for Lumina indexing.
    /// Anyone can register — the owner must authorize the call.
    ///
    /// `categories` must name at least one [`Category`]; duplicates are
    /// collapsed, so passing the same category twice indexes it once. Use
    /// [`Category::Other`] if none of the vocabulary fits.
    ///
    /// Guarded by [`ReentrancyGuard`] because fee collection calls out to the
    /// configured stake token contract. Complements, does not replace, CEI
    /// ordering.
    pub fn register_contract(
        env: Env,
        owner: Address,
        contract_id: Address,
        name: String,
        description: String,
        categories: Vec<Category>,
    ) -> Result<(), RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        owner.require_auth();
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        if contract_id == env.current_contract_address() {
            return Err(RegistryError::SelfRegistration);
        }

        if env
            .storage()
            .instance()
            .get(&DataKey::AllowlistEnabled)
            .unwrap_or(false)
            && !Self::is_allowlisted(&env, &owner)
        {
            return Err(RegistryError::NotAllowlisted);
        }

        if env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::AlreadyRegistered);
        }

        Self::validate_contract_metadata(&name, &description)?;

        let categories = Self::dedup_categories(&env, &categories)?;

        Self::consume_registration_rate(&env, &owner)?;

        let fee: i128 = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationFee)
            .unwrap_or(0);
        if fee > 0 {
            let (token_id, treasury) = Self::staking_config(&env)?;
            token::Client::new(&env, &token_id).transfer(&owner, &treasury, &fee);
        }

        let entry = ContractEntry {
            contract_id: contract_id.clone(),
            owner: owner.clone(),
            name: name.clone(),
            description,
            registered_at: env.ledger().sequence(),
            active: true,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Contract(contract_id.clone()), &entry);
        Self::extend_persistent_ttl(&env, &DataKey::Contract(contract_id.clone()));

        let ts: u64 = env.ledger().timestamp();
        Self::set_contract_timestamp(&env, &contract_id, ts);

        env.storage().persistent().set(
            &DataKey::Expiry(contract_id.clone()),
            &(env.ledger().sequence() + EXPIRY_LEDGERS),
        );
        Self::extend_persistent_ttl(&env, &DataKey::Expiry(contract_id.clone()));
        let mut owned = Self::owner_index(&env, &owner);
        owned.push_back(contract_id.clone());
        Self::set_owner_index(&env, &owner, &owned);

        let mut all = Self::all_contracts(&env);
        all.push_back(contract_id.clone());
        Self::set_all_contracts_index(&env, &all);

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ContractCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::ContractCount, &(count + 1));
        // Lifetime total: never decremented, so it keeps counting across
        // `deregister`. `ContractCount` above is the live total.
        let total: u32 = env
            .storage()
            .instance()
            .get(&DataKey::TotalRegistered)
            .unwrap_or(count);
        env.storage()
            .instance()
            .set(&DataKey::TotalRegistered, &(total + 1));

        Self::index_categories(&env, &contract_id, &categories);
        Self::increment_active_counts(&env, &categories);

        ContractRegistered {
            contract_id,
            owner,
            name,
            categories,
        }
        .publish(&env);

        Ok(())
    }

    /// Register multiple contracts in a single atomic transaction.
    /// Fails and registers nothing if any entry is invalid or already registered.
    /// The combined count of new registrations is subject to the per-owner cap
    /// if registration rate limiting is enabled.
    ///
    /// Guarded by [`ReentrancyGuard`] because batch fee collection calls out to
    /// the configured stake token contract. Complements, does not replace, CEI
    /// ordering.
    pub fn register_contracts(
        env: Env,
        owner: Address,
        entries: Vec<RegistrationEntry>,
    ) -> Result<(), RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        owner.require_auth();
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        if entries.is_empty() {
            return Err(RegistryError::InvalidMetadata);
        }

        let max_batch: u32 = 100;
        if entries.len() > max_batch {
            return Err(RegistryError::InvalidMetadata);
        }

        if env
            .storage()
            .instance()
            .get(&DataKey::AllowlistEnabled)
            .unwrap_or(false)
            && !Self::is_allowlisted(&env, &owner)
        {
            return Err(RegistryError::NotAllowlisted);
        }

        for entry in entries.iter() {
            if entry.contract_id == env.current_contract_address() {
                return Err(RegistryError::SelfRegistration);
            }
            if env
                .storage()
                .persistent()
                .has(&DataKey::Contract(entry.contract_id.clone()))
            {
                return Err(RegistryError::AlreadyRegistered);
            }
            Self::validate_contract_metadata(&entry.name, &entry.description)?;
            Self::dedup_categories(&env, &entry.categories)?;
        }

        let fee: i128 = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationFee)
            .unwrap_or(0);
        if fee > 0 {
            let total_fee = fee * (entries.len() as i128);
            let (token_id, treasury) = Self::staking_config(&env)?;
            token::Client::new(&env, &token_id).transfer(&owner, &treasury, &total_fee);
        }

        for entry in entries.iter() {
            Self::consume_registration_rate(&env, &owner)?;

            let contract_entry = ContractEntry {
                contract_id: entry.contract_id.clone(),
                owner: owner.clone(),
                name: entry.name.clone(),
                description: entry.description.clone(),
                registered_at: env.ledger().sequence(),
                active: true,
            };

            env.storage().persistent().set(
                &DataKey::Contract(entry.contract_id.clone()),
                &contract_entry,
            );
            Self::extend_persistent_ttl(&env, &DataKey::Contract(entry.contract_id.clone()));

            env.storage().persistent().set(
                &DataKey::Expiry(entry.contract_id.clone()),
                &(env.ledger().sequence() + EXPIRY_LEDGERS),
            );
            Self::extend_persistent_ttl(&env, &DataKey::Expiry(entry.contract_id.clone()));
            let mut owned = Self::owner_index(&env, &owner);
            owned.push_back(entry.contract_id.clone());
            Self::set_owner_index(&env, &owner, &owned);

            let mut all = Self::all_contracts(&env);
            all.push_back(entry.contract_id.clone());
            Self::set_all_contracts_index(&env, &all);

            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::ContractCount)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&DataKey::ContractCount, &(count + 1));
            let total: u32 = env
                .storage()
                .instance()
                .get(&DataKey::TotalRegistered)
                .unwrap_or(count);
            env.storage()
                .instance()
                .set(&DataKey::TotalRegistered, &(total + 1));

            let categories = Self::dedup_categories(&env, &entry.categories)?;
            Self::index_categories(&env, &entry.contract_id, &categories);
            Self::increment_active_counts(&env, &categories);

            ContractRegistered {
                contract_id: entry.contract_id.clone(),
                owner: owner.clone(),
                name: entry.name.clone(),
                categories,
            }
            .publish(&env);
        }

        Ok(())
    }

    // ── Registration Metadata & Taxonomies ──────────────────────────────────

    /// Re-declare which categories a registration is browsable under.
    pub fn set_categories(
        env: Env,
        owner: Address,
        contract_id: Address,
        categories: Vec<Category>,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        let categories = Self::dedup_categories(&env, &categories)?;

        let previous_categories = Self::categories_of(&env, &contract_id);

        // Drop the registration from any category it is leaving
        for previous in previous_categories.iter() {
            if !categories.contains(previous) {
                let mut index = Self::category_index(&env, &previous);
                if let Some(i) = index.first_index_of(&contract_id) {
                    index.remove(i);
                    Self::set_category_index(&env, &previous, &index);
                }
                if entry.active {
                    Self::change_category_count(&env, &previous, -1);
                }
            }
        }

        Self::index_categories(&env, &contract_id, &categories);

        if entry.active {
            for new_cat in categories.iter() {
                if !previous_categories.contains(new_cat) {
                    Self::change_category_count(&env, &new_cat, 1);
                }
            }
        }

        CategoriesUpdated {
            contract_id,
            owner,
            categories,
        }
        .publish(&env);

        Ok(())
    }

    /// Set normalized, owner-defined tags for a registration.
    pub fn set_tags(
        env: Env,
        owner: Address,
        contract_id: Address,
        tags: Vec<String>,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        const MAX_TAG_COUNT: u32 = 10;
        const MAX_TAG_LEN: u32 = 16;

        if tags.len() > MAX_TAG_COUNT {
            return Err(RegistryError::InvalidTags);
        }

        for tag in tags.iter() {
            if tag.len() > MAX_TAG_LEN {
                return Err(RegistryError::InvalidTags);
            }
        }

        Self::store_tags(&env, &contract_id, &tags);

        TagsUpdated {
            contract_id,
            owner,
            count: tags.len(),
        }
        .publish(&env);

        Ok(())
    }

    /// Get tags for a registration.
    pub fn get_tags(env: Env, contract_id: Address) -> Vec<String> {
        Self::tags_of(&env, &contract_id)
    }

    /// Point a registration at its replacement.
    /// Requires the owner to own both the old and new contract entries.
    pub fn set_superseded_by(
        env: Env,
        owner: Address,
        contract_id: Address,
        replacement: Address,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let old_entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &old_entry.owner)?;

        let replacement_entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(replacement.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        if replacement_entry.owner != owner {
            return Err(RegistryError::Unauthorized);
        }

        let key = DataKey::SupersededBy(contract_id.clone());
        env.storage().persistent().set(&key, &replacement);
        Self::extend_persistent_ttl(&env, &key);

        SupersededBy {
            contract_id,
            replacement,
        }
        .publish(&env);

        Ok(())
    }

    // ── Third-Party Attestations ────────────────────────────────────────────

    /// Vouch for a registration with a short, bounded label.
    pub fn attest(
        env: Env,
        attester: Address,
        contract_id: Address,
        label: String,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&attester);
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }

        if label.is_empty() || label.len() > MAX_ATTESTATION_LABEL_LEN {
            return Err(RegistryError::InvalidAttestation);
        }

        let mut attestations = Self::attestations_of(&env, &contract_id);
        let created_at = env.ledger().sequence();

        for i in 0..attestations.len() {
            if let Some(existing) = attestations.get(i) {
                if existing.attester == attester {
                    let recorded = label.clone();
                    attestations.set(
                        i,
                        Attestation {
                            attester: attester.clone(),
                            label,
                            created_at,
                        },
                    );
                    Self::set_attestations(&env, &contract_id, &attestations);
                    AttestationUpdated {
                        contract_id,
                        attester,
                        recorded,
                    }
                    .publish(&env);
                    return Ok(());
                }
            }
        }

        if attestations.len() >= MAX_ATTESTATIONS_PER_CONTRACT {
            return Err(RegistryError::InvalidAttestation);
        }

        attestations.push_back(Attestation {
            attester: attester.clone(),
            label: label.clone(),
            created_at,
        });
        Self::set_attestations(&env, &contract_id, &attestations);

        AttestationAdded {
            contract_id,
            attester,
            label,
        }
        .publish(&env);

        Ok(())
    }

    /// Withdraw your own attestation from a registration.
    pub fn revoke_attestation(
        env: Env,
        attester: Address,
        contract_id: Address,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&attester);
        // Deliberately not guarded by the pause flag: revoking removes a claim
        // the attester no longer stands behind, and blocking it during an
        // incident would keep a withdrawn claim visible. See the pause-behaviour
        // table in `registry/tests/pause_deregister.rs`.

        if !env
            .storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
        {
            return Err(RegistryError::ContractNotFound);
        }

        let mut attestations = Self::attestations_of(&env, &contract_id);

        let index = (0..attestations.len())
            .find(|i| {
                attestations
                    .get(*i)
                    .map(|a| a.attester == attester)
                    .unwrap_or(false)
            })
            .ok_or(RegistryError::AttestationNotFound)?;

        attestations.remove(index);
        let remaining = attestations.len();
        Self::set_attestations(&env, &contract_id, &attestations);

        AttestationRevoked {
            attester,
            remaining,
        }
        .publish(&env);

        Ok(remaining)
    }

    /// Every third-party attestation on a registration, oldest first.
    pub fn get_attestations(env: Env, contract_id: Address) -> Vec<Attestation> {
        Self::attestations_of(&env, &contract_id)
    }

    // ── Staking ─────────────────────────────────────────────────────────────

    /// Post collateral against a registration.
    ///
    /// Guarded by [`ReentrancyGuard`] because depositing collateral calls out to
    /// the configured stake token contract. Complements, does not replace, CEI
    /// ordering.
    pub fn stake(
        env: Env,
        staker: Address,
        contract_id: Address,
        amount: i128,
    ) -> Result<(), RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        staker.require_auth();

        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        Self::validate_positive_amount(amount)?;

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        let (token_id, _) = Self::staking_config(&env)?;

        token::Client::new(&env, &token_id).transfer(
            &staker,
            env.current_contract_address(),
            &amount,
        );

        Self::credit_owner_only_stake(&env, &contract_id, &entry.owner);
        let old_stake = Self::stake_of(&env, &contract_id);
        let staked = old_stake + amount;
        Self::set_stake(&env, &contract_id, staked);

        let mut stakers = Self::stakers_of(&env, &contract_id);
        if !stakers.contains(&staker) {
            stakers.push_back(staker.clone());
            env.storage()
                .persistent()
                .set(&DataKey::Stakers(contract_id.clone()), &stakers);
        }
        let previous = Self::stake_of_staker(&env, &contract_id, &staker);
        Self::set_stake_of_staker(&env, &contract_id, &staker, previous + amount);

        if old_stake == 0 && staked > 0 {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::StakedCount)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&DataKey::StakedCount, &(count + 1));
        }

        let total_staked: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalStaked)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::TotalStaked, &(total_staked + amount));

        let minimum: i128 = env
            .storage()
            .instance()
            .get(&DataKey::MinimumStake)
            .unwrap_or(0);
        if minimum > 0 && old_stake < minimum && staked >= minimum {
            StakeCrossedMinimum {
                contract_id: contract_id.clone(),
                staked,
                minimum,
                direction: Symbol::new(&env, "above"),
            }
            .publish(&env);
        }

        StakeDeposited {
            contract_id,
            staker,
            amount,
            staked,
        }
        .publish(&env);

        Ok(())
    }

    /// Reclaim the full remaining stake for a registration.
    ///
    /// Guarded by [`ReentrancyGuard`] because returning collateral calls out to
    /// the configured stake token contract. Complements, does not replace, CEI
    /// ordering.
    pub fn withdraw_stake(
        env: Env,
        staker: Address,
        contract_id: Address,
    ) -> Result<i128, RegistryError> {
        let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
        staker.require_auth();

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        if entry.active {
            return Err(RegistryError::RegistrationActive);
        }
        if env.ledger().sequence() < Self::withdraw_locked_until(&env, &contract_id) {
            return Err(RegistryError::StakeLocked);
        }

        Self::credit_owner_only_stake(&env, &contract_id, &entry.owner);
        let staked = Self::stake_of_staker(&env, &contract_id, &staker);
        if staked <= 0 {
            return Err(RegistryError::InsufficientStake);
        }

        let (token_id, _) = Self::staking_config(&env)?;

        token::Client::new(&env, &token_id).transfer(
            &env.current_contract_address(),
            &staker,
            &staked,
        );

        Self::set_stake_of_staker(&env, &contract_id, &staker, 0);
        let total_before = Self::stake_of(&env, &contract_id);
        let remaining = total_before - staked;
        Self::set_stake(&env, &contract_id, remaining);
        if remaining == 0 {
            env.storage()
                .persistent()
                .remove(&DataKey::Stakers(contract_id.clone()));
        }

        // Decrement staked contract count
        let staked_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::StakedCount)
            .unwrap_or(0);
        if staked_count > 0 {
            env.storage()
                .instance()
                .set(&DataKey::StakedCount, &(staked_count - 1));
        }

        let total_staked: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalStaked)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::TotalStaked, &(total_staked - staked));

        let minimum: i128 = env
            .storage()
            .instance()
            .get(&DataKey::MinimumStake)
            .unwrap_or(0);
        // Compare the registration's total, not this staker's share: other
        // stakers can keep it at or over the minimum (#429).
        if minimum > 0 && total_before >= minimum && remaining < minimum {
            StakeCrossedMinimum {
                contract_id: contract_id.clone(),
                staked: remaining,
                minimum,
                direction: Symbol::new(&env, "below"),
            }
            .publish(&env);
        }

        StakeWithdrawn {
            contract_id,
            staker,
            staked,
        }
        .publish(&env);

        Ok(staked)
    }

    // ── Views ──────────────────────────────────────────────────────────────

    /// Which build of the registry is live at this address.
    pub fn get_version(_env: Env) -> u32 {
        CONTRACT_VERSION
    }

    /// The first admin address.
    pub fn get_admin(env: Env) -> Result<Address, RegistryError> {
        if let Some(legacy) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::Admin)
        {
            return Ok(legacy);
        }
        let admins = Self::admin_index(&env);
        admins.get(0).ok_or(RegistryError::NotInitialized)
    }

    /// The full current admin set.
    pub fn get_admins(env: Env) -> Result<Vec<Address>, RegistryError> {
        let admins = Self::admin_index(&env);
        if admins.is_empty() {
            return Err(RegistryError::NotInitialized);
        }
        Ok(admins)
    }

    /// The current approval threshold.
    pub fn get_threshold(env: Env) -> Result<u32, RegistryError> {
        env.storage()
            .instance()
            .get(&DataKey::Threshold)
            .ok_or(RegistryError::NotInitialized)
    }

    /// Voting weight for a single admin (#247). Defaults to `1` for an admin
    /// whose weight has never been set — mirroring the on-chain migration
    /// behaviour — so this is also the right call for callers who want to
    /// know "what would this admin count as in the next vote".
    pub fn get_admin_weight(env: Env, admin: Address) -> u32 {
        Self::admin_weight(&env, &admin)
    }

    /// Sum of voting weights across every current admin (#247). Equals the
    /// admin count for a deployment that has never set a non-default weight.
    pub fn get_total_admin_weight(env: Env) -> u32 {
        Self::total_admin_weight(&env)
    }

    /// Return the registry's full configuration in a single call (#248).
    ///
    /// Safe to call on an uninitialised contract: `initialized` is `false`
    /// in that case and every other field holds its default. This is the
    /// view the status dashboard reads so a monitor does not have to make
    /// four separate calls just to show the configuration band.
    pub fn get_contract_config(env: Env) -> ContractConfig {
        let admins = Self::admin_index(&env);
        let initialized = !admins.is_empty();
        let admin_count = admins.len();
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(0);
        let total_weight = if initialized {
            Self::total_admin_weight(&env)
        } else {
            0
        };
        let (staking_token, staking_treasury) = match (
            env.storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::StakeToken),
            env.storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::Treasury),
        ) {
            (Some(token), Some(treasury)) => (Some(token), Some(treasury)),
            _ => (None, None),
        };
        let paused = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);

        ContractConfig {
            version: CONTRACT_VERSION,
            initialized,
            admin_count,
            threshold,
            total_weight,
            staking_token,
            staking_treasury,
            paused,
        }
    }

    /// Retrieve a proposal by ID.
    pub fn get_proposal(env: Env, proposal_id: u32) -> Result<Proposal, RegistryError> {
        Self::load_proposal(&env, proposal_id)
    }

    /// The categories a registration declared.
    pub fn get_categories(env: Env, contract_id: Address) -> Vec<Category> {
        Self::categories_of(&env, &contract_id)
    }

    /// Paginated list of active registrations in one category.
    pub fn get_active_contracts_by_category(
        env: Env,
        category: Category,
        offset: u32,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let index = Self::category_index(&env, &category);
        let mut result = Vec::new(&env);

        let mut i = offset;
        while i < index.len() && result.len() < limit {
            if let Some(contract_id) = index.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    if entry.active {
                        result.push_back(entry);
                    }
                }
            }
            i += 1;
        }

        result
    }

    /// Count of currently active registrations in a category.
    ///
    /// Walks the category index and counts entries that still load and are
    /// flagged active, skipping dead references and deactivated entries exactly
    /// as `get_active_contracts_by_category` does.
    ///
    /// # Performance
    /// Read the number of contracts currently active in `category`.
    pub fn get_active_category_count(env: Env, category: Category) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::CategoryCount(category))
            .unwrap_or(0)
    }

    /// Cursor form of [`LuminaRegistry::get_active_contracts_by_category`].
    ///
    /// `cursor` is the `contract_id` of the last entry the previous call
    /// returned (`None` to start at the beginning). The position is anchored to
    /// a registration rather than to a numeric index, so a registration added
    /// mid-walk is appended after the cursor and cannot duplicate or skip an
    /// entry already returned. Named without the `active_` prefix, and without
    /// `get_active_contracts_by_category`'s full length, because Soroban caps
    /// exported names at 32 characters.
    pub fn get_contracts_by_category_after(
        env: Env,
        category: Category,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let index = Self::category_index(&env, &category);
        Self::active_page_after(&env, &index, &cursor, limit)
    }

    /// Paginated list of active registrations in multiple categories.
    pub fn get_contracts_by_categories(
        env: Env,
        categories: Vec<Category>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ContractEntry>, RegistryError> {
        if categories.is_empty() {
            return Err(RegistryError::NoCategories);
        }

        let mut seen = Vec::new(&env);
        let mut result = Vec::new(&env);

        for category in categories.iter() {
            let index = Self::category_index(&env, &category);
            for contract_id in index.iter() {
                if !seen.contains(&contract_id) {
                    seen.push_back(contract_id.clone());

                    if let Some(entry) = env
                        .storage()
                        .persistent()
                        .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
                    {
                        if entry.active {
                            result.push_back(entry);
                        }
                    }
                }
            }
        }

        let total = result.len();
        let mut page = Vec::new(&env);
        let mut i = offset;
        while i < total && page.len() < limit {
            if let Some(entry) = result.get(i) {
                page.push_back(entry);
            }
            i += 1;
        }

        Ok(page)
    }

    /// Return the configured staking token and treasury addresses.
    ///
    /// This view returns `StakingNotConfigured` until governance has executed
    /// a `propose_configure_staking` proposal. Once configured, the first
    /// tuple element is the SEP-41 token used for staking and the second is
    /// the treasury that receives proposal deposits and other registry funds.
    /// The view takes no arguments and does not require authorization.
    pub fn get_staking_config(env: Env) -> Result<(Address, Address), RegistryError> {
        Self::staking_config(&env)
    }

    /// The fee for one registration, in the stake token's smallest unit.
    ///
    /// Zero, the default, means registration is free. The value is changed only
    /// by executing a `propose_set_registration_fee` proposal.
    ///
    /// While it is above zero, `register_contract` transfers the fee from the
    /// owner to the treasury, and `register_contracts` transfers it once per
    /// entry. `deregister` does not refund it. `get_staking_config` returns the
    /// token and the treasury. If they are not configured, registering with a
    /// fee set fails with `StakingNotConfigured`.
    ///
    /// Takes no arguments, needs no authorization and returns no errors. An
    /// uninitialized registry also answers zero.
    pub fn get_registration_fee(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::RegistrationFee)
            .unwrap_or(0)
    }

    /// The minimum stake set by governance, in the stake token's smallest unit.
    ///
    /// Zero, the default, means no minimum is set. The value is changed only by
    /// executing a `propose_configure_minimum_stake` proposal.
    ///
    /// The minimum is a signal, not a requirement: no entrypoint refuses or
    /// delists a registration for holding less. While it is above zero,
    /// `stake_crossed_minimum` is emitted when:
    ///
    /// - `stake` lifts a registration's total to the minimum or over (`above`);
    /// - a slash takes that total from the minimum or over to under it (`below`);
    /// - `withdraw_stake` takes that total from the minimum or over to under
    ///   it (`below`).
    ///
    /// The payload carries the registration's total after the change.
    ///
    /// Changing the minimum does not emit it for existing registrations.
    ///
    /// Takes no arguments, needs no authorization and returns no errors. An
    /// uninitialized registry also answers zero.
    pub fn get_minimum_stake(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::MinimumStake)
            .unwrap_or(0)
    }

    pub fn get_stake(env: Env, contract_id: Address) -> i128 {
        Self::stake_of(&env, &contract_id)
    }

    /// Returns whether governance has verified the registration at `contract_id`.
    ///
    /// This is a governance-controlled status, independent of third-party
    /// attestations. Returns `false` for an unregistered address or a
    /// registration that is not verified.
    ///
    /// Takes no authorization and returns no errors.
    ///
    /// # Arguments
    ///
    /// * `contract_id` - The contract address to check.
    ///
    /// # Returns
    ///
    /// `true` if the registration is verified; otherwise `false`.
    pub fn is_verified(env: Env, contract_id: Address) -> bool {
        Self::verified_of(&env, &contract_id)
    }

    /// Aggregate registry statistics running in O(1) time.
    pub fn get_registry_stats(env: Env) -> RegistryStats {
        let total_registered = env
            .storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::TotalRegistered)
            .unwrap_or(0);
        let active_count = Self::get_active_contract_count(env.clone());
        let verified_count = env
            .storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::VerifiedCount)
            .unwrap_or(0);
        let total_staked = env
            .storage()
            .instance()
            .get::<DataKey, i128>(&DataKey::TotalStaked)
            .unwrap_or(0);
        let staked_count = env
            .storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::StakedCount)
            .unwrap_or(0);

        RegistryStats {
            total_registered,
            active_count,
            verified_count,
            staked_count,
            total_staked,
        }
    }

    /// Return the stored slash records for `contract_id`, oldest first.
    ///
    /// The registry does not cap or prune this history. If no slash records
    /// are stored for the address, this returns an empty vector. This read
    /// does not require authorization.
    ///
    /// This entrypoint returns `Vec<SlashRecord>` directly and does not return
    /// a [`RegistryError`].
    pub fn get_slashes(env: Env, contract_id: Address) -> Vec<SlashRecord> {
        Self::slash_history(&env, &contract_id)
    }

    /// Whether a slash of `amount` can be applied to `contract_id`.
    /// Mirrors the exact checks in `apply_action::ProposalAction::Slash` so
    /// the view and execution path can never disagree.
    pub fn can_slash(env: Env, contract_id: Address, amount: i128) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::Contract(contract_id.clone()))
            && amount > 0
            && Self::stake_of(&env, &contract_id) >= amount
    }

    /// Attach an owner response to a slash record.
    pub fn respond_to_slash(
        env: Env,
        owner: Address,
        contract_id: Address,
        slash_index: u32,
        response: String,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        // respond_to_slash is intentionally exempt from the global pause.
        // A slashed owner's on-chain right of reply must remain open even
        // while governance has halted new writes: blocking it during a pause
        // would mean governance acts and the owner cannot answer.

        if response.is_empty() {
            return Err(RegistryError::InvalidInput);
        }

        // Validate the contract exists and caller is the owner
        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        let mut history = Self::slash_history(&env, &contract_id);

        if slash_index >= history.len() {
            return Err(RegistryError::SlashNotFound);
        }

        let mut record = history.get(slash_index).unwrap();

        if record.response.is_some() {
            return Err(RegistryError::ResponseAlreadyExists);
        }

        record.response = Some(response.clone());
        history.set(slash_index, record);

        // Save updated history
        Self::set_slash_history(&env, &contract_id, &history);

        SlashResponseAdded {
            contract_id,
            slash_index,
            owner,
        }
        .publish(&env);

        Ok(())
    }

    pub fn get_reputation(env: Env, contract_id: Address) -> Reputation {
        Self::reputation_of(&env, &contract_id)
    }

    pub fn get_contract_profile(
        env: Env,
        contract_id: Address,
    ) -> Result<ContractProfile, RegistryError> {
        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        // #236: saturate instead of trapping; matches `reputation_of`.
        let mut slashed_total: i128 = 0;
        let slashes = Self::slash_history(&env, &contract_id);
        for record in slashes.iter() {
            slashed_total = slashed_total.saturating_add(record.amount);
        }

        let withdraw_locked_until = Self::withdraw_locked_until(&env, &contract_id);

        let reputation = Reputation {
            stake: Self::stake_of(&env, &contract_id),
            verified: env
                .storage()
                .persistent()
                .get(&DataKey::Verified(contract_id.clone()))
                .unwrap_or(false),
            slashed_total,
            withdraw_locked_until,
            withdraw_locked: env.ledger().sequence() < withdraw_locked_until,
        };

        Ok(ContractProfile {
            reputation,
            entry,
            superseded_by: Self::superseded_by_of(&env, &contract_id),
            metadata_uri: Self::metadata_uri_of(&env, &contract_id),
            registered_at_ts: Self::contract_timestamp(&env, &contract_id),
        })
    }

    /// `get_active_contracts`, with each entry's reputation attached. Same
    /// offset/limit and active-filtering semantics.
    pub fn get_active_profiles(env: Env, offset: u32, limit: u32) -> Vec<ContractProfile> {
        let all = Self::all_contracts(&env);
        let mut result = Vec::new(&env);

        let mut i = offset;
        while i < all.len() && result.len() < limit {
            if let Some(contract_id) = all.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
                {
                    if entry.active {
                        result.push_back(ContractProfile {
                            reputation: Self::reputation_of(&env, &contract_id),
                            superseded_by: Self::superseded_by_of(&env, &contract_id),
                            metadata_uri: Self::metadata_uri_of(&env, &contract_id),
                            registered_at_ts: Self::contract_timestamp(&env, &contract_id),
                            entry,
                        });
                    }
                }
            }
            i += 1;
        }

        result
    }

    /// Retrieve the metadata entry for a registered contract.
    pub fn get_contract(env: Env, contract_id: Address) -> Result<ContractEntry, RegistryError> {
        env.storage()
            .persistent()
            .get(&DataKey::Contract(contract_id))
            .ok_or(RegistryError::ContractNotFound)
    }

    /// Live registrations: deactivated entries included, deregistered ones
    /// not. Incremented on `register_contract`, decremented on `deregister`.
    /// This is the figure a "how many entries exist right now" consumer wants.
    /// For lifetime registrations ever made see `get_total_registered`; for
    /// currently listed (active) entries see `get_active_contract_count` (the
    /// frontend stats page should read that one).
    pub fn get_contract_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ContractCount)
            .unwrap_or(0)
    }

    /// Lifetime registrations ever made. Incremented on `register_contract`
    /// and never decremented, so it keeps counting across `deregister`.
    /// Falls back to `ContractCount` on deployments that predate the split
    /// (where the single counter was the lifetime figure).
    pub fn get_total_registered(env: Env) -> u32 {
        if let Some(total) = env
            .storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::TotalRegistered)
        {
            return total;
        }
        env.storage()
            .instance()
            .get(&DataKey::ContractCount)
            .unwrap_or(0)
    }

    /// Currently listed (active) registrations. Walks `AllContracts` and
    /// counts entries that still load and are flagged active, skipping dead
    /// references and deactivated entries exactly as `get_active_contracts` does.
    ///
    /// # Performance
    ///
    /// This is an O(n) scan over `AllContracts` today. Issue #25 ("Maintain
    /// active and per-category counters instead of scanning") tracks maintaining
    /// running counters on write so this read becomes O(1).
    pub fn get_active_contract_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ActiveCount)
            .unwrap_or(0)
    }

    #[allow(dead_code)]
    fn is_active_listing(env: &Env, entry: &ContractEntry) -> bool {
        if !entry.active {
            return false;
        }
        let expiry_key = DataKey::Expiry(entry.contract_id.clone());
        let expiry: u32 = env
            .storage()
            .persistent()
            .get(&expiry_key)
            .unwrap_or(entry.registered_at + EXPIRY_LEDGERS);
        Self::extend_persistent_ttl(env, &expiry_key);
        env.ledger().sequence() <= expiry
    }

    /// Check whether a contract has a live persistent registration entry.
    ///
    /// `contract_id` is the address whose `Contract(Address)` entry is checked.
    /// The check does not inspect the entry's `active` flag or expiry ledger,
    /// so deactivated and expired registrations continue to return `true` while
    /// their persistent entry still exists.
    ///
    /// Returns `true` when the registration entry exists, or `false` if it has
    /// been deregistered or is no longer available from persistent storage.
    /// This is a tolerant view entrypoint: it returns a boolean and has no
    /// `RegistryError` return.
    pub fn is_registered(env: Env, contract_id: Address) -> bool {
        let key = DataKey::Contract(contract_id);
        let exists = env.storage().persistent().has(&key);
        if exists {
            Self::extend_persistent_ttl(&env, &key);
        }
        exists
    }

    /// Paginated list of active registered contracts in registration order.
    ///
    /// **Deprecated:** prefer [`LuminaRegistry::get_active_contracts_after`].
    /// `offset` indexes into the raw `AllContracts` index, so walking the whole
    /// registry re-reads every earlier entry on each page, and a registration
    /// inserted mid-walk shifts every later page. Retained for one release so
    /// `lumina-backend`'s indexer keeps working; see #26.
    pub fn get_active_contracts(env: Env, offset: u32, limit: u32) -> Vec<ContractEntry> {
        let all = Self::all_contracts(&env);
        let mut result = Vec::new(&env);

        let mut i = offset;
        while i < all.len() && result.len() < limit {
            if let Some(contract_id) = all.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    if entry.active {
                        result.push_back(entry);
                    }
                }
            }
            i += 1;
        }

        result
    }

    /// Cursor-based listing of active registrations, for callers walking the
    /// whole registry.
    ///
    /// `cursor` is the `contract_id` of the last entry the previous call
    /// returned (`None` to start at the beginning), and `limit` bounds this
    /// page. The position is anchored to a registration rather than to a
    /// numeric index, so a registration inserted while the caller is walking is
    /// appended after the cursor and neither duplicates nor skips an entry
    /// already returned — the stability the offset form cannot offer.
    ///
    /// Typical loop:
    ///
    /// ```text
    /// let mut cursor = None;
    /// loop {
    ///     let page = registry.get_active_contracts_after(cursor, 50);
    ///     if page.is_empty() { break; }
    ///     cursor = Some(page.last().contract_id);
    ///     // consume page...
    /// }
    /// ```
    pub fn get_active_contracts_after(
        env: Env,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let all = Self::all_contracts(&env);
        Self::active_page_after(&env, &all, &cursor, limit)
    }

    /// Paginated list of active contract addresses only, intended for indexers
    /// that need only the addresses without the full entries.
    pub fn get_active_contract_ids(env: Env, offset: u32, limit: u32) -> Vec<Address> {
        let all = Self::all_contracts(&env);
        let mut result = Vec::new(&env);

        let mut i = offset;
        while i < all.len() && result.len() < limit {
            if let Some(contract_id) = all.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
                {
                    if entry.active {
                        result.push_back(contract_id);
                    }
                }
            }
            i += 1;
        }

        result
    }

    /// Paginated list of active registered contracts with indication of whether more results exist.
    pub fn get_active_contracts_page(env: Env, offset: u32, limit: u32) -> ContractPage {
        let all = Self::all_contracts(&env);
        let mut entries = Vec::new(&env);

        let mut i = offset;
        while i < all.len() && entries.len() < limit {
            if let Some(contract_id) = all.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    if entry.active {
                        entries.push_back(entry);
                    }
                }
            }
            i += 1;
        }

        let has_more = i < all.len();

        ContractPage { entries, has_more }
    }

    /// Paginated list of contract profiles with indication of whether more results exist.
    pub fn get_active_profiles_page(env: Env, offset: u32, limit: u32) -> ContractProfilePage {
        let all = Self::all_contracts(&env);
        let mut entries = Vec::new(&env);

        let mut i = offset;
        while i < all.len() && entries.len() < limit {
            if let Some(contract_id) = all.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
                {
                    if entry.active {
                        entries.push_back(ContractProfile {
                            reputation: Self::reputation_of(&env, &contract_id),
                            superseded_by: Self::superseded_by_of(&env, &contract_id),
                            metadata_uri: Self::metadata_uri_of(&env, &contract_id),
                            registered_at_ts: env
                                .storage()
                                .persistent()
                                .get(&DataKey::ContractTimestamp(contract_id.clone()))
                                .unwrap_or(0),
                            entry,
                        });
                    }
                }
            }
            i += 1;
        }

        let has_more = i < all.len();

        ContractProfilePage { entries, has_more }
    }

    /// Returns active registrations ordered by staked amount descending, paginated.
    /// Ties are broken by registration order (ascending index).
    ///
    /// ## Cost tradeoff: computed on read
    /// This ordering is computed on read rather than maintained on write.
    /// - **Write cost**: Zero overhead. `stake`, `withdraw_stake`, `slash`, etc. do not need to update an index.
    /// - **Read cost**: O(N log N) sorting cost and O(N) persistent reads, where N is the total number of active contracts.
    ///   As the registry grows, this view becomes expensive. Maintaining an index on write would invert this,
    ///   making the read cheap but imposing overhead on every stake mutation.
    pub fn get_active_contracts_by_stake(env: Env, offset: u32, limit: u32) -> ContractPage {
        let all = Self::all_contracts(&env);

        let mut active_with_stake: alloc::vec::Vec<(i128, u32, ContractEntry)> =
            alloc::vec::Vec::new();

        for (i, contract_id) in all.into_iter().enumerate() {
            if let Some(entry) = env
                .storage()
                .persistent()
                .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
            {
                if entry.active {
                    let stake = env
                        .storage()
                        .persistent()
                        .get::<DataKey, i128>(&DataKey::Stake(contract_id.clone()))
                        .unwrap_or(0);
                    active_with_stake.push((stake, i as u32, entry));
                }
            }
        }

        active_with_stake.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut entries = Vec::new(&env);
        let start = offset as usize;
        let end = core::cmp::min(start + (limit as usize), active_with_stake.len());

        if start < active_with_stake.len() {
            for item in &active_with_stake[start..end] {
                entries.push_back(item.2.clone());
            }
        }

        let has_more = end < active_with_stake.len();
        ContractPage { entries, has_more }
    }

    /// Returns active profiles ordered by staked amount descending, paginated.
    /// Ties are broken by registration order (ascending index).
    ///
    /// ## Cost tradeoff: computed on read
    /// See `get_active_contracts_by_stake` for the tradeoffs of this approach.
    pub fn get_active_profiles_by_stake(env: Env, offset: u32, limit: u32) -> ContractProfilePage {
        let all = Self::all_contracts(&env);

        let mut active_with_stake: alloc::vec::Vec<(i128, u32, ContractProfile)> =
            alloc::vec::Vec::new();

        for (i, contract_id) in all.into_iter().enumerate() {
            if let Some(entry) = env
                .storage()
                .persistent()
                .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id.clone()))
            {
                if entry.active {
                    let reputation = Self::reputation_of(&env, &contract_id);
                    let profile = ContractProfile {
                        reputation: reputation.clone(),
                        metadata_uri: Self::metadata_uri_of(&env, &contract_id),
                        superseded_by: Self::superseded_by_of(&env, &contract_id),
                        registered_at_ts: env
                            .storage()
                            .persistent()
                            .get(&DataKey::ContractTimestamp(contract_id.clone()))
                            .unwrap_or(0),
                        entry,
                    };
                    active_with_stake.push((reputation.stake, i as u32, profile));
                }
            }
        }

        active_with_stake.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut entries = Vec::new(&env);
        let start = offset as usize;
        let end = core::cmp::min(start + (limit as usize), active_with_stake.len());

        if start < active_with_stake.len() {
            for item in &active_with_stake[start..end] {
                entries.push_back(item.2.clone());
            }
        }

        let has_more = end < active_with_stake.len();
        ContractProfilePage { entries, has_more }
    }

    /// Paginated list of every contract registered by `owner`, including
    /// deactivated entries.
    ///
    /// **Deprecated:** prefer [`LuminaRegistry::get_contracts_by_owner_after`].
    /// Offset pagination re-reads the owner's index up to `offset` on each
    /// page, and a registration inserted mid-walk shifts every later page.
    /// Retained for one release so existing callers keep working; see #26.
    pub fn get_contracts_by_owner(
        env: Env,
        owner: Address,
        offset: u32,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let owned = Self::owner_index(&env, &owner);
        let mut result = Vec::new(&env);

        let mut i = offset;
        while i < owned.len() && result.len() < limit {
            if let Some(contract_id) = owned.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    result.push_back(entry);
                }
            }
            i += 1;
        }

        result
    }
    /// Cursor-based form of [`LuminaRegistry::get_contracts_by_owner`].
    ///
    /// `cursor` is the `contract_id` of the last entry the previous call
    /// returned (`None` to start at the beginning). Like the offset form, this
    /// includes deactivated registrations — an owner listing is a management
    /// view, not a discovery one — and a registration added mid-walk is
    /// appended after the cursor without duplicating or skipping earlier
    /// entries.
    pub fn get_contracts_by_owner_after(
        env: Env,
        owner: Address,
        cursor: Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let owned = Self::owner_index(&env, &owner);
        Self::page_after(&env, &owned, &cursor, limit)
    }

    /// Renew a registration, adding EXPIRY_LEDGERS to its expiration.
    /// Only the registered owner can call this.
    ///
    /// Pause behaviour (#469): deliberately exempt from the pause. Renewal
    /// pays no fee and mints no new state — it only moves the existing
    /// registration's expiry forward — so a long pause must not be able to
    /// let an honest, current registration lapse. The pause gates writes
    /// that create new registry surface (registration, category edits);
    /// keeping `renew` open keeps the "no owner is trapped by the pause"
    /// guarantee already established for `withdraw_stake`.
    pub fn renew(env: Env, owner: Address, contract_id: Address) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        let current_ledger = env.ledger().sequence();
        let expiry_key = DataKey::Expiry(contract_id.clone());
        let current_expiry: u32 = env
            .storage()
            .persistent()
            .get(&expiry_key)
            .unwrap_or(entry.registered_at + EXPIRY_LEDGERS);

        if current_ledger > current_expiry {
            ContractExpired {
                contract_id: contract_id.clone(),
                owner: owner.clone(),
                current_expiry,
            }
            .publish(&env);
        }

        let new_expiry = current_ledger.max(current_expiry) + EXPIRY_LEDGERS;

        env.storage().persistent().set(&expiry_key, &new_expiry);

        ContractRenewed {
            contract_id,
            owner,
            new_expiry,
        }
        .publish(&env);

        Ok(())
    }

    /// Replace the `name` and `description` on an existing registration.
    ///
    /// Only the current registered owner can call this. `owner` must authorize
    /// the call; the host will panic if authorization is absent.
    ///
    /// The new values are validated exactly as `register_contract` validates
    /// them (#430): `name` must be non-empty, not entirely whitespace and at
    /// most [`MAX_NAME_LEN`] bytes, and `description` at most
    /// [`MAX_DESCRIPTION_LEN`] bytes. Nothing is written when either fails.
    ///
    /// # Arguments
    ///
    /// * `owner` — the address recorded as the registration owner; must
    ///   authorize the call.
    /// * `contract_id` — the previously registered contract whose metadata is
    ///   being updated.
    /// * `name` — new human-readable name for the contract.
    /// * `description` — new short description of what the contract does.
    ///
    /// # Returns
    ///
    /// `Ok(())` on success. Emits a `metadata_updated` event carrying
    /// `(contract_id, owner, name)`.
    ///
    /// # Errors
    ///
    /// | Error | Condition |
    /// |-------|-----------|
    /// | [`RegistryError::ContractNotFound`] | No registration exists for `contract_id`. |
    /// | [`RegistryError::NotOwner`] | `owner` is not the address recorded on the registration. |
    /// | [`RegistryError::InvalidMetadata`] | `name` is empty, blank or longer than [`MAX_NAME_LEN`], or `description` is longer than [`MAX_DESCRIPTION_LEN`]. |
    pub fn update_metadata(
        env: Env,
        owner: Address,
        contract_id: Address,
        name: String,
        description: String,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        // update_metadata is blocked while paused. Name and description changes
        // alter what consumers display; a pause is governance's signal to halt
        // all content writes until the situation is resolved.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let mut entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        // Hold an update to the same rules as registration, so an owner cannot
        // register with a valid name and then replace it with one that
        // `register_contract` would have refused (#430).
        Self::validate_contract_metadata(&name, &description)?;

        entry.name = name.clone();
        entry.description = description;
        env.storage()
            .persistent()
            .set(&DataKey::Contract(contract_id.clone()), &entry);

        MetadataUpdated {
            contract_id,
            owner,
            name,
        }
        .publish(&env);

        Ok(())
    }

    /// Update the off-chain metadata URI for a registration.
    ///
    /// The URI should point to a JSON document with this suggested shape:
    /// `json
    /// {
    ///   "name": "Contract Name",
    ///   "description": "...",
    ///   "logo_uri": "https://...",
    ///   "links": {
    ///     "website": "...",
    ///     "twitter": "...",
    ///     "github": "..."
    ///   },
    ///   "audit": "https://..."
    /// }
    /// `
    pub fn update_metadata_uri(
        env: Env,
        owner: Address,
        contract_id: Address,
        uri: Option<String>,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);
        // Pause guard: reject writes when paused.
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(RegistryError::Paused);
        }

        let entry: ContractEntry = env
            .storage()
            .persistent()
            .get(&DataKey::Contract(contract_id.clone()))
            .ok_or(RegistryError::ContractNotFound)?;

        access_control::assert_owner(&owner, &entry.owner)?;

        if let Some(u) = &uri {
            let len = u.len() as usize;
            if len > 2048 {
                return Err(RegistryError::InvalidUri);
            }

            let mut buf = [0u8; 2048];
            u.copy_into_slice(&mut buf[..len]);
            let slice = &buf[..len];
            if !slice.starts_with(b"http://")
                && !slice.starts_with(b"https://")
                && !slice.starts_with(b"ipfs://")
                && !slice.starts_with(b"ipns://")
            {
                return Err(RegistryError::InvalidUri);
            }
        }

        if let Some(u) = uri {
            let key = DataKey::MetadataUri(contract_id.clone());
            env.storage().persistent().set(&key, &u);
            Self::extend_persistent_ttl(&env, &key);
        } else {
            env.storage()
                .persistent()
                .remove(&DataKey::MetadataUri(contract_id.clone()));
        }

        MetadataUriUpdated { contract_id, owner }.publish(&env);

        Ok(())
    }

    /// Offer a registration to `new_owner`. Nothing changes until they call
    /// `accept_ownership`, so a mistyped address can be cancelled or replaced.
    pub fn propose_ownership_transfer(
        env: Env,
        owner: Address,
        contract_id: Address,
        new_owner: Address,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        let entry = Self::get_contract(env.clone(), contract_id.clone())?;
        access_control::assert_owner(&owner, &entry.owner)?;

        let key = DataKey::PendingOwner(contract_id.clone());
        env.storage().persistent().set(&key, &new_owner);
        Self::extend_persistent_ttl(&env, &key);

        OwnershipTransferProposed {
            contract_id,
            owner,
            new_owner,
        }
        .publish(&env);

        Ok(())
    }

    /// Take ownership of a registration offered to the caller.
    pub fn accept_ownership(
        env: Env,
        new_owner: Address,
        contract_id: Address,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&new_owner);

        let entry = Self::get_contract(env.clone(), contract_id.clone())?;
        let pending = Self::get_pending_owner(env.clone(), contract_id)
            .ok_or(RegistryError::NoPendingTransfer)?;
        access_control::assert_owner_with_error(&new_owner, &pending, RegistryError::Unauthorized)?;

        Self::move_ownership(&env, entry, new_owner);

        Ok(())
    }

    /// Withdraw a pending transfer. Only the current owner can call this.
    pub fn cancel_ownership_transfer(
        env: Env,
        owner: Address,
        contract_id: Address,
    ) -> Result<(), RegistryError> {
        access_control::require_auth(&owner);

        let entry = Self::get_contract(env.clone(), contract_id.clone())?;
        access_control::assert_owner(&owner, &entry.owner)?;

        let key = DataKey::PendingOwner(contract_id.clone());
        if !env.storage().persistent().has(&key) {
            return Err(RegistryError::NoPendingTransfer);
        }
        env.storage().persistent().remove(&key);

        OwnershipTransferCanceled { contract_id, owner }.publish(&env);

        Ok(())
    }

    /// The address a registration is currently offered to, if any.
    pub fn get_pending_owner(env: Env, contract_id: Address) -> Option<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingOwner(contract_id))
    }
}

// ─── Internal helpers ──────────────────────────────────────────────────────

impl LuminaRegistry {
    /// Reassign `entry` to `new_owner`, keeping both owner indexes in step.
    /// Any pending proposal is dropped: it was made by the previous owner.
    fn move_ownership(env: &Env, mut entry: ContractEntry, new_owner: Address) {
        let contract_id = entry.contract_id.clone();
        env.storage()
            .persistent()
            .remove(&DataKey::PendingOwner(contract_id.clone()));

        let previous_owner = entry.owner.clone();
        if previous_owner == new_owner {
            return;
        }

        let mut previous_owned = Self::owner_index(env, &previous_owner);
        if let Some(i) = previous_owned.first_index_of(&contract_id) {
            previous_owned.remove(i);
            Self::set_owner_index(env, &previous_owner, &previous_owned);
        }

        let mut new_owned = Self::owner_index(env, &new_owner);
        new_owned.push_back(contract_id.clone());
        Self::set_owner_index(env, &new_owner, &new_owned);

        entry.owner = new_owner.clone();
        env.storage()
            .persistent()
            .set(&DataKey::Contract(contract_id.clone()), &entry);

        OwnershipTransferred {
            contract_id,
            previous_owner,
            new_owner,
        }
        .publish(env);
    }

    fn superseded_by_of(env: &Env, contract_id: &Address) -> Option<Address> {
        let key = DataKey::SupersededBy(contract_id.clone());
        let value = env.storage().persistent().get::<DataKey, Address>(&key);
        if value.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        value
    }

    fn metadata_uri_of(env: &Env, contract_id: &Address) -> Option<String> {
        let key = DataKey::MetadataUri(contract_id.clone());
        let value = env.storage().persistent().get::<DataKey, String>(&key);
        if value.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        value
    }

    /// Write the verified flag and extend its TTL, so a registration that
    /// governance verifies and nobody reads is not archived.
    fn set_verified(env: &Env, contract_id: &Address, verified: bool) {
        let key = DataKey::Verified(contract_id.clone());
        env.storage().persistent().set(&key, &verified);
        env.storage().persistent().extend_ttl(
            &key,
            CATEGORIES_TTL_THRESHOLD,
            CATEGORIES_TTL_EXTEND_TO,
        );
    }

    fn verified_of(env: &Env, contract_id: &Address) -> bool {
        let key = DataKey::Verified(contract_id.clone());
        let value = env.storage().persistent().get::<DataKey, bool>(&key);
        if value.is_some() {
            env.storage().persistent().extend_ttl(
                &key,
                CATEGORIES_TTL_THRESHOLD,
                CATEGORIES_TTL_EXTEND_TO,
            );
        }
        value.unwrap_or(false)
    }
    fn set_category_index(env: &Env, category: &Category, index: &Vec<Address>) {
        let key = DataKey::ByCategory(*category);
        env.storage().persistent().set(&key, index);
        env.storage().persistent().extend_ttl(
            &key,
            CATEGORIES_TTL_THRESHOLD,
            CATEGORIES_TTL_EXTEND_TO,
        );
    }
    fn tags_of(env: &Env, contract_id: &Address) -> Vec<String> {
        let key = DataKey::Tags(contract_id.clone());
        let value = env.storage().persistent().get::<DataKey, Vec<String>>(&key);
        if value.is_some() {
            env.storage().persistent().extend_ttl(
                &key,
                CATEGORIES_TTL_THRESHOLD,
                CATEGORIES_TTL_EXTEND_TO,
            );
        }
        value.unwrap_or_else(|| Vec::new(env))
    }
    fn store_tags(env: &Env, contract_id: &Address, tags: &Vec<String>) {
        let key = DataKey::Tags(contract_id.clone());
        env.storage().persistent().set(&key, tags);
        env.storage().persistent().extend_ttl(
            &key,
            CATEGORIES_TTL_THRESHOLD,
            CATEGORIES_TTL_EXTEND_TO,
        );
    }
    fn set_slash_history(env: &Env, contract_id: &Address, history: &Vec<SlashRecord>) {
        let key = DataKey::Slashes(contract_id.clone());
        env.storage().persistent().set(&key, history);
        env.storage()
            .persistent()
            .extend_ttl(&key, STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    }
    fn extend_categories_ttl(env: &Env, key: &DataKey) {
        env.storage().persistent().extend_ttl(
            key,
            CATEGORIES_TTL_THRESHOLD,
            CATEGORIES_TTL_EXTEND_TO,
        );
    }

    /// Read the global registration index from its chunked persistent form,
    /// migrating any legacy instance-backed vector the first time it is used.
    pub fn all_contracts(env: &Env) -> Vec<Address> {
        if env.storage().persistent().has(&DataKey::AllContractsLength) {
            let len: u32 = env
                .storage()
                .persistent()
                .get::<DataKey, u32>(&DataKey::AllContractsLength)
                .unwrap_or(0);

            let mut all = Vec::new(env);
            let page_size = ALL_CONTRACTS_PAGE_SIZE;
            let pages = len.div_ceil(page_size);

            for page in 0..pages {
                let page_entries: Vec<Address> = env
                    .storage()
                    .persistent()
                    .get(&DataKey::AllContractsPage(page))
                    .unwrap_or(Vec::new(env));

                for contract_id in page_entries.iter() {
                    all.push_back(contract_id);
                }
            }

            return all;
        }

        let legacy: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AllContracts)
            .unwrap_or(Vec::new(env));

        if !legacy.is_empty() {
            Self::set_all_contracts_index(env, &legacy);
            env.storage().instance().remove(&DataKey::AllContracts);
        } else {
            env.storage()
                .persistent()
                .set(&DataKey::AllContractsLength, &0u32);
        }

        legacy
    }

    /// Rewrite the global registration index in its new chunked persistent form.
    pub fn set_all_contracts_index(env: &Env, all: &Vec<Address>) {
        let len = all.len();
        let page_size = ALL_CONTRACTS_PAGE_SIZE;
        let pages = len.div_ceil(page_size);

        for page in 0..pages {
            let start = page * page_size;
            let end = start + page_size;
            let mut chunk = Vec::new(env);

            for i in start..end {
                if let Some(contract_id) = all.get(i) {
                    chunk.push_back(contract_id);
                }
            }

            env.storage()
                .persistent()
                .set(&DataKey::AllContractsPage(page), &chunk);
        }

        let mut stale = pages;

        while env
            .storage()
            .persistent()
            .has(&DataKey::AllContractsPage(stale))
        {
            env.storage()
                .persistent()
                .remove(&DataKey::AllContractsPage(stale));

            stale += 1;
        }

        env.storage()
            .persistent()
            .set(&DataKey::AllContractsLength, &len);
    }

    fn consume_registration_rate(env: &Env, owner: &Address) -> Result<(), RegistryError> {
        let limit: u32 = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationRateLimit)
            .unwrap_or(0);
        if limit == 0 {
            return Ok(());
        }
        let window: u32 = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationRateWindow)
            .unwrap_or(0);
        if window == 0 {
            return Err(RegistryError::InvalidRateLimit);
        }
        let now = env.ledger().sequence();
        let key = DataKey::RegistrationWindow(owner.clone());
        let mut state: RegistrationWindow =
            env.storage()
                .persistent()
                .get(&key)
                .unwrap_or(RegistrationWindow {
                    started_at: now,
                    count: 0,
                });
        if now.saturating_sub(state.started_at) >= window {
            state = RegistrationWindow {
                started_at: now,
                count: 0,
            };
        }
        if state.count >= limit {
            return Err(RegistryError::RegistrationRateLimited);
        }
        state.count += 1;
        env.storage().persistent().set(&key, &state);
        // Keep the counter loadable well past its window: an entry that
        // archives exactly when its window ends would force a restore on the
        // owner's next registration.
        let extend_to = REGISTRATION_WINDOW_TTL_EXTEND_TO
            .max(window)
            .min(env.storage().max_ttl());
        let threshold = REGISTRATION_WINDOW_TTL_THRESHOLD.min(extend_to);
        env.storage()
            .persistent()
            .extend_ttl(&key, threshold, extend_to);
        Ok(())
    }

    /// Return the current admin set (may be empty before initialization).
    fn admin_index(env: &Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&DataKey::Admins)
            .unwrap_or(Vec::new(env))
    }

    /// Voting weight for one admin (#247). Any admin missing from the
    /// `AdminWeight` map votes with weight 1, so a legacy equal-weight
    /// deployment migrates to the weighted model without a storage write.
    fn admin_weight(env: &Env, admin: &Address) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::AdminWeight(admin.clone()))
            .unwrap_or(1)
    }

    /// Sum of voting weights across every admin in the set (#247). Equals
    /// `admin_index(env).len()` for a legacy equal-weight deployment.
    fn total_admin_weight(env: &Env) -> u32 {
        let admins = Self::admin_index(env);
        let mut total: u32 = 0;
        for admin in admins.iter() {
            total = total.saturating_add(Self::admin_weight(env, &admin));
        }
        total
    }

    /// Sum of voting weights for the approvals already recorded on a proposal
    /// (#247). Used in place of `approvals.len()` by `approve_proposal` and
    /// `execute_proposal`.
    fn approval_weight(env: &Env, approvals: &Vec<Address>) -> u32 {
        let mut total: u32 = 0;
        for admin in approvals.iter() {
            total = total.saturating_add(Self::admin_weight(env, &admin));
        }
        total
    }

    fn validate_contract_metadata(
        name: &String,
        description: &String,
    ) -> Result<(), RegistryError> {
        let len = name.len();
        if name.is_empty() || len > MAX_NAME_LEN {
            return Err(RegistryError::InvalidMetadata);
        }

        let mut raw = [0u8; MAX_NAME_LEN as usize];
        let bytes = &mut raw[..len as usize];
        name.copy_into_slice(bytes);
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err(RegistryError::InvalidMetadata);
        }

        if description.len() > MAX_DESCRIPTION_LEN {
            return Err(RegistryError::InvalidMetadata);
        }
        Ok(())
    }

    /// Allocate a new proposal ID, store the proposal, and return the ID.
    fn create_proposal(
        env: &Env,
        proposer: Address,
        action: ProposalAction,
    ) -> Result<u32, RegistryError> {
        // A configured proposal deposit invokes the token contract. Guard the
        // helper so every proposal entrypoint inherits the same protection.
        let _reentrancy_guard = ReentrancyGuard::enter(env)?;
        let id: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap_or(0);
        // #245: if governance has configured a proposal deposit, collect it
        // from the proposer before the proposal lands in storage. The paid
        // amount is remembered against this proposal id so the refund amount
        // on execute is decoupled from any later config changes.
        let deposit: i128 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalDeposit)
            .unwrap_or(0);
        if deposit > 0 {
            let (token_id, _) = Self::staking_config(env)?;
            token::Client::new(env, &token_id).transfer(
                &proposer,
                env.current_contract_address(),
                &deposit,
            );
            env.storage().instance().set(
                &DataKey::ProposalDepositPaid(id),
                &ProposalDepositRecord {
                    amount: deposit,
                    paid_at: env.ledger().sequence(),
                },
            );
        }
        let proposal = Proposal {
            id,
            proposer,
            action,
            approvals: Vec::new(env),
            ready_at: u32::MAX,
            executed: false,
            executor: None,
        };
        Self::save_proposal(env, &proposal);
        env.storage()
            .instance()
            .set(&DataKey::ProposalCount, &(id + 1));
        Ok(id)
    }

    /// Read a proposal, including one written before `Proposal::executor`
    /// existed (version 7 and earlier).
    ///
    /// Structs decode strictly: an entry that lacks a field traps instead of
    /// defaulting it. The missing field is therefore filled in with `None`
    /// before decoding. `save_proposal` writes the full shape back the next
    /// time the proposal changes. Pinned by `tests/upgrade_from_v7.rs`.
    fn load_proposal(env: &Env, proposal_id: u32) -> Result<Proposal, RegistryError> {
        let mut stored: Map<Symbol, Val> = env
            .storage()
            .instance()
            .get(&DataKey::ProposalData(proposal_id))
            .ok_or(RegistryError::ProposalNotFound)?;

        let executor = Symbol::new(env, "executor");
        if !stored.contains_key(executor.clone()) {
            stored.set(executor, Val::VOID.into());
        }

        Proposal::try_from_val(env, stored.as_val()).map_err(|_| RegistryError::ProposalNotFound)
    }

    fn save_proposal(env: &Env, proposal: &Proposal) {
        env.storage()
            .instance()
            .set(&DataKey::ProposalData(proposal.id), proposal);
    }

    /// #245: refund the escrowed proposal deposit to `proposer` if one was
    /// taken for `proposal_id`. Silent no-op when no deposit sits against
    /// this id, so callers that do not know whether a deposit was configured
    /// at propose time can call this unconditionally.
    fn refund_proposal_deposit(env: &Env, proposal_id: u32, proposer: &Address) {
        let Some(record): Option<ProposalDepositRecord> = env
            .storage()
            .instance()
            .get(&DataKey::ProposalDepositPaid(proposal_id))
        else {
            return;
        };
        // Staking must be configured for a deposit to have been taken; if the
        // token has since been reconfigured, `staking_config` returns the
        // current token, which is the one that actually holds the escrowed
        // funds (the escrow is on-contract, not on an external vault).
        if let Ok((token_id, _)) = Self::staking_config(env) {
            token::Client::new(env, &token_id).transfer(
                &env.current_contract_address(),
                proposer,
                &record.amount,
            );
        }
        env.storage()
            .instance()
            .remove(&DataKey::ProposalDepositPaid(proposal_id));
        ProposalDepositRefunded {
            proposal_id,
            proposer: proposer.clone(),
            amount: record.amount,
        }
        .publish(env);
    }

    fn validate_batch(actions: &Vec<ProposalAction>) -> Result<(), RegistryError> {
        if actions.is_empty() || actions.len() > MAX_BATCH_ACTIONS {
            return Err(RegistryError::InvalidBatchSize);
        }
        for action in actions.iter() {
            if matches!(action, ProposalAction::Batch(_)) {
                return Err(RegistryError::NestedBatch);
            }
        }
        Ok(())
    }

    /// Execute the side-effect of a passed proposal.
    fn apply_action(env: &Env, action: &ProposalAction) -> Result<(), RegistryError> {
        match action {
            ProposalAction::Batch(actions) => {
                Self::validate_batch(actions)?;
                for a in actions.iter() {
                    Self::apply_action(env, &a)?;
                }
            }
            ProposalAction::Deactivate(contract_id) => {
                let mut entry: ContractEntry = env
                    .storage()
                    .persistent()
                    .get(&DataKey::Contract(contract_id.clone()))
                    .ok_or(RegistryError::ContractNotFound)?;
                entry.active = false;
                env.storage()
                    .persistent()
                    .set(&DataKey::Contract(contract_id.clone()), &entry);
                ContractDeactivatedByGovernance {
                    contract_id: contract_id.clone(),
                    caller: Symbol::new(env, "governance"),
                }
                .publish(env);
            }
            ProposalAction::AdminTransfer(contract_id, new_owner) => {
                let entry: ContractEntry = env
                    .storage()
                    .persistent()
                    .get(&DataKey::Contract(contract_id.clone()))
                    .ok_or(RegistryError::ContractNotFound)?;
                Self::move_ownership(env, entry, new_owner.clone());
            }
            ProposalAction::Upgrade(new_wasm_hash) => {
                env.deployer()
                    .update_current_contract(soroban_sdk::ContractExecutable::Wasm(
                        new_wasm_hash.clone(),
                    ));
                // The version being replaced, deliberately — see `upgrade`.
                RegistryUpgraded {
                    new_wasm_hash: new_wasm_hash.clone(),
                    version: CONTRACT_VERSION,
                }
                .publish(env);
            }
            ProposalAction::AddAdmin(new_admin) => {
                let mut admins = Self::admin_index(env);
                if !admins.contains(new_admin) {
                    admins.push_back(new_admin.clone());
                    env.storage().instance().set(&DataKey::Admins, &admins);
                }
                AdminAdded {
                    admin: new_admin.clone(),
                }
                .publish(env);
            }
            ProposalAction::RemoveAdmin(admin_to_remove) => {
                let mut admins = Self::admin_index(env);
                let threshold: u32 = env
                    .storage()
                    .instance()
                    .get(&DataKey::Threshold)
                    .unwrap_or(1);

                // After removal the set must still be large enough for the
                // threshold to be satisfiable.
                let new_len = admins.len().saturating_sub(1);
                if new_len < MIN_ADMINS {
                    return Err(RegistryError::AdminSetTooSmall);
                }
                // Under weighted voting (#247) the threshold is compared
                // against remaining **summed weight**, not remaining count,
                // so removing a heavily-weighted admin can leave the
                // remaining set unable to satisfy the threshold even when
                // the count is otherwise sufficient.
                let removed_weight = Self::admin_weight(env, admin_to_remove);
                let total_weight = Self::total_admin_weight(env);
                if total_weight.saturating_sub(removed_weight) < threshold {
                    return Err(RegistryError::InvalidThreshold);
                }

                if let Some(i) = admins.first_index_of(admin_to_remove) {
                    admins.remove(i);
                    env.storage().instance().set(&DataKey::Admins, &admins);
                }
                // Clear the removed admin's weight so a future re-add starts
                // from the default weight of 1.
                env.storage()
                    .instance()
                    .remove(&DataKey::AdminWeight(admin_to_remove.clone()));
                AdminRemoved {
                    admin: admin_to_remove.clone(),
                }
                .publish(env);
            }
            ProposalAction::ChangeThreshold(new_threshold) => {
                // Under weighted voting (#247) the threshold is a minimum
                // summed weight, so it cannot exceed `total_admin_weight`.
                let total_weight = Self::total_admin_weight(env);
                if *new_threshold == 0 || *new_threshold > total_weight {
                    return Err(RegistryError::InvalidThreshold);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::Threshold, new_threshold);
                ThresholdChanged {
                    threshold: *new_threshold,
                }
                .publish(env);
            }
            ProposalAction::ConfigureStaking(token_id, treasury) => {
                let prev_token: Option<Address> =
                    env.storage().instance().get(&DataKey::StakeToken);
                let prev_treasury: Option<Address> =
                    env.storage().instance().get(&DataKey::Treasury);

                if *treasury == env.current_contract_address() {
                    return Err(RegistryError::InvalidMetadata);
                }
                let _ = token::Client::new(env, token_id).decimals();
                // Guard at execution time as well as proposal time: the
                // registration state may have changed between the two, and an
                // overlap that slipped through (e.g. a pre-existing proposal
                // created before the contract was registered) must still be
                // caught before the config is written.
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(token_id.clone()))
                {
                    return Err(RegistryError::OverlappingAddress);
                }
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(treasury.clone()))
                {
                    return Err(RegistryError::OverlappingAddress);
                }
                env.storage().instance().set(&DataKey::StakeToken, token_id);
                env.storage().instance().set(&DataKey::Treasury, treasury);
                StakingConfigured {
                    prev_token,
                    prev_treasury,
                    token: token_id.clone(),
                    treasury: treasury.clone(),
                }
                .publish(env);
            }
            ProposalAction::SetVerified(contract_id, verified) => {
                if !env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(contract_id.clone()))
                {
                    return Err(RegistryError::ContractNotFound);
                }
                let was_verified = env
                    .storage()
                    .persistent()
                    .get::<DataKey, bool>(&DataKey::Verified(contract_id.clone()))
                    .unwrap_or(false);
                Self::set_verified(env, contract_id, *verified);

                if *verified && !was_verified {
                    let count: u32 = env
                        .storage()
                        .instance()
                        .get(&DataKey::VerifiedCount)
                        .unwrap_or(0);
                    env.storage()
                        .instance()
                        .set(&DataKey::VerifiedCount, &(count + 1));
                } else if !*verified && was_verified {
                    let count: u32 = env
                        .storage()
                        .instance()
                        .get(&DataKey::VerifiedCount)
                        .unwrap_or(1);
                    env.storage()
                        .instance()
                        .set(&DataKey::VerifiedCount, &count.saturating_sub(1));
                }

                VerificationSet {
                    contract_id: contract_id.clone(),
                    verified: *verified,
                }
                .publish(env);
            }
            ProposalAction::Slash(contract_id, amount, reason) => {
                Self::validate_positive_amount(*amount)?;

                let staked = Self::stake_of(env, contract_id);
                if staked < *amount {
                    return Err(RegistryError::InsufficientStake);
                }

                let (token_id, treasury) = Self::staking_config(env)?;

                // Invariant guard: the contract's real token balance must be at
                // least as large as the sum of all tracked stakes before we
                // attempt to move any tokens.  If the two figures disagree the
                // transfer would fail deep inside the token contract with an
                // opaque panic; this check surfaces the discrepancy as a
                // named, diagnosable error instead.
                //
                // Note: fee-on-transfer tokens are **not supported**.  Every
                // `stake()` call credits the full `amount` to the per-
                // registration counter while the contract receives only
                // `amount - fee`, so the tracked total immediately exceeds
                // the real balance, and this guard fires on the first slash.
                {
                    let contract_balance =
                        token::Client::new(env, &token_id).balance(&env.current_contract_address());
                    let tracked_total: i128 = env
                        .storage()
                        .instance()
                        .get(&DataKey::TotalStaked)
                        .unwrap_or(0);
                    if contract_balance < tracked_total {
                        return Err(RegistryError::ContractBalanceInsufficient);
                    }
                }

                token::Client::new(env, &token_id).transfer(
                    &env.current_contract_address(),
                    &treasury,
                    amount,
                );

                let new_stake = staked - *amount;
                Self::set_stake(env, contract_id, new_stake);

                let stakers = Self::stakers_of(env, contract_id);
                if !stakers.is_empty() {
                    let mut remaining_slash = *amount;
                    let stakers_len = stakers.len();
                    for (i, s) in stakers.iter().enumerate() {
                        let prev_s = Self::stake_of_staker(env, contract_id, &s);
                        let slash_for_s = if i == (stakers_len - 1) as usize {
                            remaining_slash
                        } else if staked > 0 {
                            let share = (prev_s * *amount) / staked;
                            share.min(remaining_slash)
                        } else {
                            0
                        };
                        remaining_slash -= slash_for_s;
                        let new_s = prev_s.saturating_sub(slash_for_s);
                        Self::set_stake_of_staker(env, contract_id, &s, new_s);
                    }
                }

                let total_staked: i128 = env
                    .storage()
                    .instance()
                    .get(&DataKey::TotalStaked)
                    .unwrap_or(0);
                env.storage()
                    .instance()
                    .set(&DataKey::TotalStaked, &(total_staked - *amount));

                let minimum: i128 = env
                    .storage()
                    .instance()
                    .get(&DataKey::MinimumStake)
                    .unwrap_or(0);
                if minimum > 0 && staked >= minimum && new_stake < minimum {
                    StakeCrossedMinimum {
                        contract_id: contract_id.clone(),
                        staked: new_stake,
                        minimum,
                        direction: Symbol::new(env, "below"),
                    }
                    .publish(env);
                }

                let slashed_at = env.ledger().sequence();
                let mut history = Self::slash_history(env, contract_id);
                history.push_back(SlashRecord {
                    amount: *amount,
                    reason: reason.clone(),
                    slashed_at,
                    response: None,
                });
                env.storage()
                    .persistent()
                    .set(&DataKey::Slashes(contract_id.clone()), &history);

                // Freeze what is left, so the owner cannot empty the stake
                // before a second slash can clear the timelock.
                Self::set_withdraw_locked_until(env, contract_id, slashed_at + SLASH_LOCK_LEDGERS);

                StakeSlashed {
                    contract_id: contract_id.clone(),
                    amount: *amount,
                    reason: reason.clone(),
                    treasury,
                }
                .publish(env);
            }
            ProposalAction::SetAllowlistEnabled(enabled) => {
                env.storage()
                    .instance()
                    .set(&DataKey::AllowlistEnabled, enabled);
                AllowlistModeChanged { enabled: *enabled }.publish(env);
            }
            ProposalAction::SetAllowlisted(owner, allowed) => {
                Self::set_allowlisted(env, owner, *allowed);
                OwnerAllowlisted {
                    owner: owner.clone(),
                    allowed: *allowed,
                }
                .publish(env);
            }
            ProposalAction::ConfigureRegistrationRateLimit(limit, window) => {
                if *limit > 0 && (*window == 0 || *window > env.storage().max_ttl()) {
                    return Err(RegistryError::InvalidRateLimit);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateLimit, limit);
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateWindow, window);
                RegistrationRateLimitChanged {
                    limit: *limit,
                    window: *window,
                }
                .publish(env);
            }
            ProposalAction::SetRegistrationFee(fee) => {
                if *fee < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage().instance().set(&DataKey::RegistrationFee, fee);
                RegistrationFeeSet { fee: *fee }.publish(env);
            }
            // #245
            ProposalAction::SetProposalDeposit(amount) => {
                if *amount < 0 {
                    return Err(RegistryError::InvalidProposalDeposit);
                }
                // A non-zero deposit is only useful if staking is configured —
                // otherwise the next `propose_*` call would fail with
                // `StakingNotConfigured`. Guard here so execution does not
                // land the registry in a broken proposal-closed state.
                if *amount > 0 {
                    let _ = Self::staking_config(env)?;
                }
                env.storage()
                    .instance()
                    .set(&DataKey::ProposalDeposit, amount);
                ProposalDepositSet { amount: *amount }.publish(env);
            }
            ProposalAction::ConfigureMinimumStake(minimum) => {
                if *minimum < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::MinimumStake, minimum);
                MinimumStakeSet { minimum: *minimum }.publish(env);
            }
            ProposalAction::WithdrawFromTreasury(amount) => {
                if *amount <= 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                let (token_id, treasury) = Self::staking_config(env)?;
                token::Client::new(env, &token_id).transfer(
                    &treasury,
                    env.current_contract_address(),
                    amount,
                );
                TreasuryWithdrawn { amount: *amount }.publish(env);
            }
            ProposalAction::MigrateCategory(from, to) => {
                let index = Self::category_index(env, from);
                for contract_id in index.iter() {
                    let mut cats = Self::categories_of(env, &contract_id);
                    if let Some(pos) = cats.first_index_of(from) {
                        cats.set(pos, *to);
                        Self::index_categories(env, &contract_id, &cats);
                    }
                }
                CategoryMigrated {
                    from: *from,
                    to: *to,
                }
                .publish(env);
            }
            ProposalAction::SetPaused(paused) => {
                env.storage().instance().set(&DataKey::Paused, paused);
                PausedSet { paused: *paused }.publish(env);
            }
            ProposalAction::SetAdminWeight(admin, weight) => {
                if *weight == 0 {
                    return Err(RegistryError::InvalidAdminWeight);
                }
                let admins = Self::admin_index(env);
                if !admins.contains(admin) {
                    return Err(RegistryError::AdminNotFound);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::AdminWeight(admin.clone()), weight);
                AdminWeightSet {
                    admin: admin.clone(),
                    weight: *weight,
                }
                .publish(env);
            }
        }
        Ok(())
    }

    /// `(stake_token, treasury)`, or `StakingNotConfigured` if the
    /// `ConfigureStaking` proposal has never been executed.
    fn staking_config(env: &Env) -> Result<(Address, Address), RegistryError> {
        let token_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::StakeToken)
            .ok_or(RegistryError::StakingNotConfigured)?;
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::Treasury)
            .ok_or(RegistryError::StakingNotConfigured)?;
        Ok((token_id, treasury))
    }

    fn validate_positive_amount(amount: i128) -> Result<(), RegistryError> {
        if amount <= 0 {
            return Err(RegistryError::InvalidAmount);
        }
        Ok(())
    }

    /// Read a registration's tracked stake, keeping the entry alive.
    ///
    /// Extending on read means a registration that is only ever queried (and
    /// never staked against again) still keeps its collateral record from
    /// being archived.
    fn stake_of(env: &Env, contract_id: &Address) -> i128 {
        let key = DataKey::Stake(contract_id.clone());
        match env.storage().persistent().get::<DataKey, i128>(&key) {
            Some(stake) => {
                Self::extend_stake_ttl(env, &key);
                stake
            }
            None => 0,
        }
    }

    /// Write a registration's tracked stake and extend its TTL.
    fn set_stake(env: &Env, contract_id: &Address, amount: i128) {
        let key = DataKey::Stake(contract_id.clone());
        env.storage().persistent().set(&key, &amount);
        Self::extend_stake_ttl(env, &key);
    }

    fn extend_stake_ttl(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    }

    fn stakers_of(env: &Env, contract_id: &Address) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::Stakers(contract_id.clone()))
            .unwrap_or(Vec::new(env))
    }

    /// Credit stake deposited before stakers were tracked individually to the
    /// registration's owner, so that it can be withdrawn.
    ///
    /// Up to version 7 only the owner could stake, and only `Stake` recorded
    /// it. A positive `Stake` without any `Stakers` is therefore the owner's.
    /// Until this first runs the stake keeps following the registration when
    /// its ownership moves, as it did then. A no-op for any later stake.
    fn credit_owner_only_stake(env: &Env, contract_id: &Address, owner: &Address) {
        let staked = Self::stake_of(env, contract_id);
        if staked <= 0 || !Self::stakers_of(env, contract_id).is_empty() {
            return;
        }

        let mut stakers = Vec::new(env);
        stakers.push_back(owner.clone());
        env.storage()
            .persistent()
            .set(&DataKey::Stakers(contract_id.clone()), &stakers);
        Self::set_stake_of_staker(env, contract_id, owner, staked);

        // `StakedCount` is newer than this stake, so it was never counted.
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::StakedCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::StakedCount, &(count + 1));
    }

    fn stake_of_staker(env: &Env, contract_id: &Address, staker: &Address) -> i128 {
        let key = DataKey::StakeOf(contract_id.clone(), staker.clone());
        let stake = env.storage().persistent().get(&key);
        if stake.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        stake.unwrap_or(0)
    }

    fn set_stake_of_staker(env: &Env, contract_id: &Address, staker: &Address, amount: i128) {
        let key = DataKey::StakeOf(contract_id.clone(), staker.clone());
        env.storage().persistent().set(&key, &amount);
        Self::extend_persistent_ttl(env, &key);
    }

    fn attestations_of(env: &Env, contract_id: &Address) -> Vec<Attestation> {
        let key = DataKey::Attestations(contract_id.clone());
        let stored = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<Attestation>>(&key);
        if stored.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        stored.unwrap_or(Vec::new(env))
    }

    /// Write a registration's attestations and extend the entry's TTL. An
    /// archived entry reads as "no attestations", so every write goes here.
    fn set_attestations(env: &Env, contract_id: &Address, attestations: &Vec<Attestation>) {
        let key = DataKey::Attestations(contract_id.clone());
        env.storage().persistent().set(&key, attestations);
        Self::extend_persistent_ttl(env, &key);
    }

    fn slash_history(env: &Env, contract_id: &Address) -> Vec<SlashRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::Slashes(contract_id.clone()))
            .unwrap_or(Vec::new(env))
    }

    fn withdraw_locked_until(env: &Env, contract_id: &Address) -> u32 {
        let key = DataKey::WithdrawLockedUntil(contract_id.clone());
        let until = env.storage().persistent().get(&key);
        if until.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        until.unwrap_or(0)
    }

    fn set_withdraw_locked_until(env: &Env, contract_id: &Address, until: u32) {
        let key = DataKey::WithdrawLockedUntil(contract_id.clone());
        env.storage().persistent().set(&key, &until);
        Self::extend_persistent_ttl(env, &key);
    }

    fn contract_timestamp(env: &Env, contract_id: &Address) -> u64 {
        let key = DataKey::ContractTimestamp(contract_id.clone());
        let timestamp = env.storage().persistent().get(&key);
        if timestamp.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        timestamp.unwrap_or(0)
    }

    fn set_contract_timestamp(env: &Env, contract_id: &Address, timestamp: u64) {
        let key = DataKey::ContractTimestamp(contract_id.clone());
        env.storage().persistent().set(&key, &timestamp);
        Self::extend_persistent_ttl(env, &key);
    }

    /// Raise a persistent entry's TTL to the network maximum once it falls
    /// below half of it. The thresholds are derived from `max_ttl` here on
    /// purpose; there are no separate persistent-TTL constants to keep in step.
    fn extend_persistent_ttl(env: &Env, key: &DataKey) {
        let max_ttl = env.storage().max_ttl();
        env.storage()
            .persistent()
            .extend_ttl(key, max_ttl / 2, max_ttl);
    }

    fn reputation_of(env: &Env, contract_id: &Address) -> Reputation {
        // #236: slashed_total is read on every reputation query, so an
        // overflow here would turn a read into a trap. The workspace enables
        // `overflow-checks` on release, which would otherwise `abort` the
        // call. `saturating_add` keeps the read infallible and pins the
        // reported total at `i128::MAX`; see `tests/reputation_boundaries.rs`.
        let mut slashed_total: i128 = 0;
        for record in Self::slash_history(env, contract_id).iter() {
            slashed_total = slashed_total.saturating_add(record.amount);
        }

        let withdraw_locked_until = Self::withdraw_locked_until(env, contract_id);
        Reputation {
            stake: Self::stake_of(env, contract_id),
            verified: env
                .storage()
                .persistent()
                .get(&DataKey::Verified(contract_id.clone()))
                .unwrap_or(false),
            slashed_total,
            withdraw_locked_until,
            withdraw_locked: env.ledger().sequence() < withdraw_locked_until,
        }
    }

    /// Collapse duplicates, rejecting an empty selection.
    ///
    /// Deduplication is what bounds the work `register_contract` does: without
    /// it a registrant could pass the same category a thousand times and pay
    /// for a thousand index writes. With it, the number of index writes is at
    /// most the size of the [`Category`] vocabulary.
    fn dedup_categories(
        env: &Env,
        categories: &Vec<Category>,
    ) -> Result<Vec<Category>, RegistryError> {
        if categories.is_empty() {
            return Err(RegistryError::NoCategories);
        }

        let mut unique = Vec::new(env);
        for category in categories.iter() {
            if !unique.contains(category) {
                unique.push_back(category);
            }
        }

        Ok(unique)
    }

    fn categories_of(env: &Env, contract_id: &Address) -> Vec<Category> {
        let key = DataKey::Categories(contract_id.clone());
        let value = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<Category>>(&key);
        if value.is_some() {
            Self::extend_categories_ttl(env, &key);
        }
        value.unwrap_or(Vec::new(env))
    }

    /// Whether governance has allowlisted `owner`, keeping the entry alive.
    fn is_allowlisted(env: &Env, owner: &Address) -> bool {
        let key = DataKey::Allowlisted(owner.clone());
        match env.storage().persistent().get::<DataKey, bool>(&key) {
            Some(allowed) => {
                Self::extend_allowlisted_ttl(env, &key);
                allowed
            }
            None => false,
        }
    }

    /// Record allowlist membership and extend the entry's TTL.
    fn set_allowlisted(env: &Env, owner: &Address, allowed: bool) {
        let key = DataKey::Allowlisted(owner.clone());
        env.storage().persistent().set(&key, &allowed);
        Self::extend_allowlisted_ttl(env, &key);
    }

    fn extend_allowlisted_ttl(env: &Env, key: &DataKey) {
        env.storage().persistent().extend_ttl(
            key,
            ALLOWLISTED_TTL_THRESHOLD,
            ALLOWLISTED_TTL_EXTEND_TO,
        );
    }

    fn category_index(env: &Env, category: &Category) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::ByCategory(*category))
            .unwrap_or(Vec::new(env))
    }

    /// Record a registration's categories and append it to each category's
    /// index. Idempotent per category, so re-declaring an existing category
    /// does not list the registration under it twice.
    fn index_categories(env: &Env, contract_id: &Address, categories: &Vec<Category>) {
        let categories_key = DataKey::Categories(contract_id.clone());
        env.storage().persistent().set(&categories_key, categories);
        Self::extend_categories_ttl(env, &categories_key);

        for category in categories.iter() {
            let mut index = Self::category_index(env, &category);
            if !index.contains(contract_id) {
                index.push_back(contract_id.clone());
                let by_category = DataKey::ByCategory(category);
                env.storage().persistent().set(&by_category, &index);
                Self::extend_categories_ttl(env, &by_category);
            }
        }
    }

    fn owner_index(env: &Env, owner: &Address) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::OwnerContracts(owner.clone()))
            .unwrap_or(Vec::new(env))
    }

    fn set_owner_index(env: &Env, owner: &Address, contracts: &Vec<Address>) {
        env.storage()
            .persistent()
            .set(&DataKey::OwnerContracts(owner.clone()), contracts);
    }

    /// Raw index position a cursor walk resumes from: immediately after
    /// `cursor`, or the end of the index when the cursor is absent.
    ///
    /// Ending rather than restarting when the cursor is gone is deliberate: a
    /// cursor whose registration was removed has no recoverable position, and
    /// replaying entries the caller already saw is worse than stopping.
    fn cursor_start(index: &Vec<Address>, cursor: &Option<Address>) -> u32 {
        match cursor {
            None => 0,
            Some(c) => index
                .first_index_of(c)
                .map(|i| i + 1)
                .unwrap_or(index.len()),
        }
    }

    /// Active `ContractEntry`s at or after `cursor` in `index`, up to `limit`.
    fn active_page_after(
        env: &Env,
        index: &Vec<Address>,
        cursor: &Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let mut result = Vec::new(env);
        let mut i = Self::cursor_start(index, cursor);
        while i < index.len() && result.len() < limit {
            if let Some(contract_id) = index.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    if entry.active {
                        result.push_back(entry);
                    }
                }
            }
            i += 1;
        }
        result
    }

    /// Every `ContractEntry` at or after `cursor` in `index`, up to `limit`.
    /// Unlike [`LuminaRegistry::active_page_after`] this does not filter on
    /// `active`, matching `get_contracts_by_owner`'s management-view semantics.
    fn page_after(
        env: &Env,
        index: &Vec<Address>,
        cursor: &Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let mut result = Vec::new(env);
        let mut i = Self::cursor_start(index, cursor);
        while i < index.len() && result.len() < limit {
            if let Some(contract_id) = index.get(i) {
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
                {
                    result.push_back(entry);
                }
            }
            i += 1;
        }
        result
    }

    fn change_active_count(env: &Env, delta: i32) {
        if delta == 0 {
            return;
        }
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveCount)
            .unwrap_or(0);
        let new_count = if delta > 0 {
            count.saturating_add(delta as u32)
        } else {
            count.saturating_sub((-delta) as u32)
        };
        env.storage()
            .instance()
            .set(&DataKey::ActiveCount, &new_count);
    }

    fn change_category_count(env: &Env, category: &Category, delta: i32) {
        if delta == 0 {
            return;
        }
        let key = DataKey::CategoryCount(*category);
        let count: u32 = env.storage().instance().get(&key).unwrap_or(0);
        let new_count = if delta > 0 {
            count.saturating_add(delta as u32)
        } else {
            count.saturating_sub((-delta) as u32)
        };
        env.storage().instance().set(&key, &new_count);
    }

    fn increment_active_counts(env: &Env, categories: &Vec<Category>) {
        Self::change_active_count(env, 1);
        for category in categories.iter() {
            Self::change_category_count(env, &category, 1);
        }
    }

    fn decrement_active_counts(env: &Env, categories: &Vec<Category>) {
        Self::change_active_count(env, -1);
        for category in categories.iter() {
            Self::change_category_count(env, &category, -1);
        }
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod private_tests;
