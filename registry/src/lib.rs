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
//! | `get_active_contracts` | Memory bytes | 5_100_000 |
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
    contract, contracterror, contractimpl, contractmeta, contracttype, token, Address, BytesN, Env,
    IntoVal, Map, String, Symbol, TryFromVal, Val, Vec,
};

contractmeta!(key = "name", val = "Lumina Registry");
contractmeta!(key = "version", val = "9");
contractmeta!(
    key = "description",
    val = "On-chain registry for Lumina contracts"
);

extern crate alloc;

mod access_control;

// ─── Version ───────────────────────────────────────────────────────────────

/// Version of the deployed code, returned by [`LuminaRegistry::get_version`].
///
/// Bump this in the same commit as any change to the exported interface or to
/// the storage shapes below.
pub const CONTRACT_VERSION: u32 = 9;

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
/// independently. [`UNBONDING_LEDGERS`] applies the same reasoning to
/// deactivation. `follow_up_slash_can_land_before_stake_unlocks` asserts this
/// relationship with the test constants.
///
/// As with the timelock, tests use a small value so the ledger can be advanced
/// past it without archiving instance storage.
#[cfg(not(test))]
pub const SLASH_LOCK_LEDGERS: u32 = 17_280;

/// Test configuration for slash lock ledgers.
#[cfg(test)]
pub const SLASH_LOCK_LEDGERS: u32 = 10;

/// How long a registration's stake stays locked after it is deactivated (#423).
///
/// Deactivation is the precondition for [`LuminaRegistry::withdraw_stake`], so
/// without a delay an owner who sees a slash proposal coming could deactivate
/// and withdraw in the next ledger, long before the proposal clears
/// [`TIMELOCK_LEDGERS`]. Deactivating, by the owner or by governance, therefore
/// starts an unbonding window, and `withdraw_stake` returns `StakeLocked` until
/// it ends.
///
/// The window is twice [`TIMELOCK_LEDGERS`] (34,560 ledgers, ~48 h at six
/// seconds per ledger). A slash proposed before deactivation gets a full
/// timelock to collect its approvals and a full timelock to clear, and becomes
/// executable strictly before the stake unlocks. A window equal to the
/// timelock would make the slash executable in the very ledger the stake
/// unlocks, leaving the owner a race to withdraw first.
///
/// It shares the lock with [`SLASH_LOCK_LEDGERS`]: both write the ledger
/// `withdraw_stake` waits for (`get_reputation(..).withdraw_locked_until`),
/// and each only ever extends it, so a deactivation never shortens a
/// post-slash lock and a slash never shortens an unbonding window. Keep this
/// constant derived from [`TIMELOCK_LEDGERS`] so the two cannot drift apart.
pub const UNBONDING_LEDGERS: u32 = 2 * TIMELOCK_LEDGERS;

// A slash ready at deactivation must become executable strictly before the
// stake unlocks, so the window can never be tuned down to the timelock.
const _: () = assert!(UNBONDING_LEDGERS > TIMELOCK_LEDGERS);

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
/// | 18 | `StakeLocked` | The stake is still inside the post-slash lock or the unbonding window that deactivation starts. | Wait until `get_reputation(...).withdraw_locked_until` and retry `withdraw_stake`. |
/// | 19 | `RegistrationActive` | The registration is still active, so it cannot be withdrawn or deregistered. | Call `deactivate` first, then retry `withdraw_stake` or `deregister`. |
/// | 20 | `NoCategories` | A registration or category query declared no categories. | Pass at least one `Category` (use `Category::Other` if none of the vocabulary fits). |
/// | 21 | `StakeNotEmpty` | The registration still holds stake, so it cannot be deregistered. | Call `withdraw_stake` until `get_stake` returns zero, then retry `deregister`. |
/// | 22 | `InvalidRateLimit` | The rate limit configuration is invalid (zero window with a non-zero limit, or a window larger than `max_ttl`). | Pass `window_ledgers` in `1..=max_ttl` when `limit > 0`, or set `limit = 0` to disable limiting. |
/// | 23 | `NotAllowlisted` | The owner is not allowlisted while permissioned registration is enabled. | Have governance execute `propose_set_allowlisted(owner, true)`, or disable the allowlist with `propose_set_allowlist_enabled(false)`. |
/// | 24 | `RegistrationRateLimited` | The per-owner registration rate limit, or the per-admin proposal rate limit, has been exceeded for the current window. | Wait for the current window to elapse, have another admin propose, or have governance raise the limit via `propose_set_rate_limit` or `propose_set_proposal_rate_limit`. |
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
    /// A registration or proposal rate limit was exceeded for this window.
    // The proposal limit (#426) shares this code: a Soroban error enum holds
    // at most 50 variants, and this one is full.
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

/// Largest page any listing view returns. A larger `limit` is clamped to this
/// value, so a caller passing `u32::MAX` gets a full page rather than a budget trap.
const MAX_PAGE_SIZE: u32 = 100;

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
    /// Set the per-admin proposal limit and window; zero disables it (#426).
    ConfigureProposalRateLimit(u32, u32),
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

/// `ProposalWindow` follows the [`LONG_LIVED_TTL_THRESHOLD`] policy.
pub const PROPOSAL_WINDOW_TTL_THRESHOLD: u32 = LONG_LIVED_TTL_THRESHOLD;

/// Minimum number of ledgers a `ProposalWindow` entry is extended to. As with
/// [`REGISTRATION_WINDOW_TTL_EXTEND_TO`], the horizon is `max(this, window)`,
/// capped at the network's maximum entry TTL, so the counter stays loadable
/// past its window instead of forcing a restore on the admin's next proposal.
pub const PROPOSAL_WINDOW_TTL_EXTEND_TO: u32 = LONG_LIVED_TTL_EXTEND_TO;

/// Fixed-window registration counter for one owner.
// The per-admin proposal limit (#426) stores the same shape under
// `ProposalRateKey::ProposalWindow`.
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
/// | `ProposalRateKey::ProposalRateLimit` | instance | `u32`, proposals per admin per window, zero disables | instance |
/// | `ProposalRateKey::ProposalRateWindow` | instance | `u32`, window size in ledgers | instance |
/// | `ProposalRateKey::ProposalWindow(Address)` | persistent | `RegistrationWindow`, one admin's current window counter | extended on write to the longer of the window and 3,110,400 ledgers |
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
/// | `WithdrawLockedUntil(Address)` | persistent | `u32`, post-slash or unbonding lock ledger | max on writes and reads; removed by `deregister` |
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
    /// u32 — ledger before which `withdraw_stake` is refused. Raised by a
    /// slash (`SLASH_LOCK_LEDGERS`) and by deactivation (`UNBONDING_LEDGERS`),
    /// never lowered.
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

// Kept out of `DataKey` because a Soroban `#[contracttype]` enum holds at most
// 50 variants and `DataKey` is one short of that. Keys encode by variant name,
// so these must never reuse a `DataKey` variant name. The storage table above
// `DataKey` lists each key's type and TTL. Docs here are `//`, not `///`:
// doc comments on contract types are compiled into the wasm.
/// Storage keys for the per-admin proposal rate limit (#426).
#[contracttype]
pub enum ProposalRateKey {
    // u32: proposals one admin may open per window; zero disables limiting.
    // Settable only through `ConfigureProposalRateLimit`.
    ProposalRateLimit,
    // u32: window size in ledgers.
    ProposalRateWindow,
    // RegistrationWindow: one admin's current window counter.
    ProposalWindow(Address),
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "batch"),
                action_count,
            ),
        );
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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "deactivate"),
                contract_id,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "admin_transfer"),
                (contract_id, new_owner),
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "add_admin"),
                new_admin,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "remove_admin"),
                admin_to_remove,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "change_threshold"),
                new_threshold,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "upgrade"),
                new_wasm_hash,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "configure_staking"),
                token,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_verified"),
                contract_id,
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "migrate_category"),
                (from, to),
            ),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "slash"),
                (contract_id, amount, reason),
            ),
        );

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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_allowlist"),
                enabled,
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_allowlisted"),
                (owner, allowed),
            ),
        );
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
        Self::validate_rate_limit(&env, limit, window_ledgers)?;
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ConfigureRegistrationRateLimit(limit, window_ledgers),
        )?;
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "configure_rate_limit"),
                (limit, window_ledgers),
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_registration_fee"),
                fee,
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_proposal_deposit"),
                amount,
            ),
        );
        Ok(proposal_id)
    }

    /// Govern a per-admin limit of `limit` proposals per `window_ledgers`
    /// ledgers (#426). Zero disables it. Over the limit, every `propose_*`
    /// returns `RegistrationRateLimited`.
    //
    // Each admin's window opens with their first proposal and resets once
    // `window_ledgers` have passed since it opened. The limit is per admin, so
    // one compromised or careless admin cannot flood the proposal list, and
    // the others can still propose, including a change to this limit. Every
    // `propose_*` call counts, this one too. A non-zero limit with a zero
    // window or one longer than the network's maximum entry TTL returns
    // `InvalidRateLimit`.
    pub fn propose_set_proposal_rate_limit(
        env: Env,
        proposer: Address,
        limit: u32,
        window_ledgers: u32,
    ) -> Result<u32, RegistryError> {
        access_control::require_auth(&proposer);
        let admins = Self::admin_index(&env);
        access_control::assert_admin(&admins, &proposer)?;
        Self::validate_rate_limit(&env, limit, window_ledgers)?;
        let proposal_id = Self::create_proposal(
            &env,
            proposer.clone(),
            ProposalAction::ConfigureProposalRateLimit(limit, window_ledgers),
        )?;
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_proposal_rate_limit"),
                (limit, window_ledgers),
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_deposit_forfeited"),),
            (proposal_id, treasury, record.amount),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "configure_minimum_stake"),
                minimum,
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "withdraw_from_treasury"),
                amount,
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_paused"),
                paused,
            ),
        );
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
        env.events().publish(
            (Symbol::new(&env, "proposal_proposed"),),
            (
                proposal_id,
                proposer,
                Symbol::new(&env, "set_admin_weight"),
                admin,
                weight,
            ),
        );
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

        env.events().publish(
            (Symbol::new(&env, "proposal_approved"),),
            (proposal_id, admin.clone(), weight, threshold),
        );

        // Transition to ready when threshold is first reached.
        if proposal.ready_at == u32::MAX && weight >= threshold {
            proposal.ready_at = env.ledger().sequence();
            let executable_from = proposal.ready_at + TIMELOCK_LEDGERS;
            env.events().publish(
                (Symbol::new(&env, "proposal_ready"),),
                (proposal_id, proposal.ready_at, executable_from),
            );
        }

        Self::save_proposal(&env, &proposal);
        Ok(())
    }

    /// Withdraw an earlier approval of a proposal. Allowed until the proposal
    /// executes. Returns `InvalidInput` if `admin` has not approved it.
    ///
    /// If the revocation drops the approval weight below the threshold, the
    /// proposal's readiness is reset, so the timelock restarts when the
    /// threshold is reached again.
    pub fn revoke_approval(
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

        let position = proposal
            .approvals
            .first_index_of(&admin)
            .ok_or(RegistryError::InvalidInput)?;
        proposal.approvals.remove(position);

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(1);
        let weight = Self::approval_weight(&env, &proposal.approvals);
        if proposal.ready_at != u32::MAX && weight < threshold {
            proposal.ready_at = u32::MAX;
        }

        env.events().publish(
            (Symbol::new(&env, "proposal_approval_revoked"),),
            (proposal_id, admin, weight, threshold),
        );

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

        env.events().publish(
            (Symbol::new(&env, "proposal_executed"),),
            (proposal_id, current, executor),
        );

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
            Self::start_unbonding(&env, &contract_id);
        }

        env.events().publish(
            (Symbol::new(&env, "contract_deactivated"),),
            (contract_id, caller),
        );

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
        // MetadataUri, registration timestamp, and expiry belong to this
        // registration. Leaving them behind would leak stale state into a
        // future re-registration of the same contract address.
        env.storage()
            .persistent()
            .remove(&DataKey::MetadataUri(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::ContractTimestamp(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Expiry(contract_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Stakers(contract_id.clone()));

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

        env.events().publish(
            (Symbol::new(&env, "contract_deregistered"),),
            (contract_id, owner),
        );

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

        env.events()
            .publish((Symbol::new(&env, "category_pruned"),), (category, removed));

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

        env.events()
            .publish((Symbol::new(&env, "all_contracts_pruned"),), (removed,));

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

        let mut owned = Self::owner_index(&env, &owner);
        if owned.len() >= MAX_CONTRACTS_PER_OWNER {
            return Err(RegistryError::InvalidInput);
        }

        let fee: i128 = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationFee)
            .unwrap_or(0);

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

        // Transfer last (checks-effects-interactions): all state is written
        // above. If the transfer fails, the transaction rolls those writes back.
        if fee > 0 {
            let (token_id, treasury) = Self::staking_config(&env)?;
            token::Client::new(&env, &token_id).transfer(&owner, &treasury, &fee);
        }

        env.events().publish(
            (Symbol::new(&env, "contract_registered"),),
            (contract_id, owner, name, categories),
        );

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

        let mut owned = Self::owner_index(&env, &owner);
        let projected = owned.len() as u64 + entries.len() as u64;
        if projected > MAX_CONTRACTS_PER_OWNER as u64 {
            return Err(RegistryError::InvalidInput);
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

            env.events().publish(
                (Symbol::new(&env, "contract_registered"),),
                (
                    entry.contract_id.clone(),
                    owner.clone(),
                    entry.name.clone(),
                    categories,
                ),
            );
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

        env.events().publish(
            (Symbol::new(&env, "categories_updated"),),
            (contract_id, owner, categories),
        );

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

        env.events().publish(
            (Symbol::new(&env, "tags_updated"),),
            (contract_id, owner, tags.len()),
        );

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

        env.events().publish(
            (Symbol::new(&env, "superseded_by"),),
            (contract_id, replacement),
        );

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
                    env.events().publish(
                        (Symbol::new(&env, "attestation_updated"),),
                        (contract_id, attester, recorded),
                    );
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

        env.events().publish(
            (Symbol::new(&env, "attestation_added"),),
            (contract_id, attester, label),
        );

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

        env.events().publish(
            (Symbol::new(&env, "attestation_revoked"),),
            (attester, remaining),
        );

        Ok(remaining)
    }

    /// Every third-party attestation on a registration, oldest first.
    pub fn get_attestations(env: Env, contract_id: Address) -> Vec<Attestation> {
        Self::attestations_of(&env, &contract_id)
    }

    // ── Staking ─────────────────────────────────────────────────────────────

    /// Post collateral against a registration.
    ///
    /// This entrypoint is blocked while the global pause flag is set and returns
    /// [`RegistryError::Paused`]. Governance and withdrawal remain available so
    /// existing stakers are not trapped. Reads and stake withdrawal stay open;
    /// pause policy is governed by the `Paused` instance flag.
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

        Self::credit_owner_only_stake(&env, &contract_id, &entry.owner);
        let old_stake = Self::stake_of(&env, &contract_id);
        let staked = old_stake
            .checked_add(amount)
            .ok_or(RegistryError::StakeOverflow)?;
        let mut stakers = Self::stakers_of(&env, &contract_id);
        let previous = Self::stake_of_staker(&env, &contract_id, &staker);
        let next_staker_stake = previous
            .checked_add(amount)
            .ok_or(RegistryError::StakeOverflow)?;
        let total_staked: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalStaked)
            .unwrap_or(0);
        let next_total_staked = total_staked
            .checked_add(amount)
            .ok_or(RegistryError::StakeOverflow)?;

        Self::set_stake(&env, &contract_id, staked);

        if !stakers.contains(&staker) {
            stakers.push_back(staker.clone());
            env.storage()
                .persistent()
                .set(&DataKey::Stakers(contract_id.clone()), &stakers);
        }
        Self::set_stake_of_staker(&env, &contract_id, &staker, next_staker_stake);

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

        env.storage()
            .instance()
            .set(&DataKey::TotalStaked, &next_total_staked);

        let minimum: i128 = env
            .storage()
            .instance()
            .get(&DataKey::MinimumStake)
            .unwrap_or(0);
        if minimum > 0 && old_stake < minimum && staked >= minimum {
            env.events().publish(
                (Symbol::new(&env, "stake_crossed_minimum"),),
                (
                    contract_id.clone(),
                    staked,
                    minimum,
                    Symbol::new(&env, "above"),
                ),
            );
        }

        // Transfer last (checks-effects-interactions): balances are credited
        // above. If the transfer fails, the transaction rolls those writes back.
        let (token_id, _) = Self::staking_config(&env)?;
        token::Client::new(&env, &token_id).transfer(
            &staker,
            &env.current_contract_address(),
            &amount,
        );

        env.events().publish(
            (Symbol::new(&env, "stake_deposited"),),
            (contract_id, staker, amount, staked),
        );

        Ok(())
    }

    /// Reclaim the full remaining stake for a registration.
    ///
    /// Only after the registration is deactivated (`RegistrationActive`
    /// otherwise) and its stake has unlocked (`StakeLocked` otherwise). The
    /// lock covers [`UNBONDING_LEDGERS`] from deactivation and
    /// [`SLASH_LOCK_LEDGERS`] from the latest slash, whichever ends later.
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

        env.storage()
            .persistent()
            .remove(&DataKey::StakeOf(contract_id.clone(), staker.clone()));
        let total_before = Self::stake_of(&env, &contract_id);
        let remaining = total_before - staked;
        if remaining == 0 {
            env.storage()
                .persistent()
                .remove(&DataKey::Stake(contract_id.clone()));
            env.storage()
                .persistent()
                .remove(&DataKey::Stakers(contract_id.clone()));

            // A staked registration is counted once, only while its aggregate
            // stake is non-zero. Do not decrement when another staker remains.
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
        } else {
            Self::set_stake(&env, &contract_id, remaining);

            let stakers = Self::stakers_of(&env, &contract_id);
            let mut remaining_stakers = Vec::new(&env);
            for existing_staker in stakers.iter() {
                if existing_staker != staker {
                    remaining_stakers.push_back(existing_staker);
                }
            }
            env.storage()
                .persistent()
                .set(&DataKey::Stakers(contract_id.clone()), &remaining_stakers);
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
            env.events().publish(
                (Symbol::new(&env, "stake_crossed_minimum"),),
                (
                    contract_id.clone(),
                    remaining,
                    minimum,
                    Symbol::new(&env, "below"),
                ),
            );
        }

        env.events().publish(
            (Symbol::new(&env, "stake_withdrawn"),),
            (contract_id, staker, staked),
        );

        Ok(staked)
    }

    // ── Views ──────────────────────────────────────────────────────────────

    /// Which build of the registry is live at this address.
    pub fn get_version(_env: Env) -> u32 {
        CONTRACT_VERSION
    }

    /// Return the interface version offered by this deployment.
    ///
    /// This is an explicit feature-probe entrypoint for integrators. It mirrors
    /// [`LuminaRegistry::get_version`] so consumers can discover interface
    /// capabilities without decoding deployment metadata.
    pub fn get_interface_version(_env: Env) -> u32 {
        CONTRACT_VERSION
    }

    /// Whether this deployment supports at least `interface_version`.
    pub fn supports_interface(_env: Env, interface_version: u32) -> bool {
        CONTRACT_VERSION >= interface_version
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
        let (entries, _) = Self::active_offset_page(&env, &index, offset, limit);
        entries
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
        let limit = limit.min(MAX_PAGE_SIZE);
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

        env.events().publish(
            (Symbol::new(&env, "slash_response_added"),),
            (contract_id, slash_index, owner),
        );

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
        let (entries, _) =
            Self::active_offset_page(&env, &Self::all_contracts(&env), offset, limit);
        let mut result = Vec::new(&env);
        for entry in entries.iter() {
            result.push_back(Self::profile_of(&env, entry));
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
    /// `offset` counts active entries: it skips that many active registrations,
    /// then returns up to `limit` more. Deactivated entries count toward neither
    /// value. A walk re-reads everything before its position on each page, and
    /// a registration inserted mid-walk shifts every later page. `limit` is
    /// clamped to `MAX_PAGE_SIZE`. Retained for one release; see #26.
    pub fn get_active_contracts(env: Env, offset: u32, limit: u32) -> Vec<ContractEntry> {
        let (entries, _) =
            Self::active_offset_page(&env, &Self::all_contracts(&env), offset, limit);
        entries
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
        let (entries, _) =
            Self::active_offset_page(&env, &Self::all_contracts(&env), offset, limit);
        let mut ids = Vec::new(&env);
        for entry in entries.iter() {
            ids.push_back(entry.contract_id);
        }
        ids
    }

    /// Paginated list of active registered contracts with indication of whether more results exist.
    pub fn get_active_contracts_page(env: Env, offset: u32, limit: u32) -> ContractPage {
        let (entries, has_more) =
            Self::active_offset_page(&env, &Self::all_contracts(&env), offset, limit);
        ContractPage { entries, has_more }
    }

    /// Paginated list of contract profiles with indication of whether more results exist.
    pub fn get_active_profiles_page(env: Env, offset: u32, limit: u32) -> ContractProfilePage {
        let (entries, has_more) =
            Self::active_offset_page(&env, &Self::all_contracts(&env), offset, limit);
        let mut profiles = Vec::new(&env);
        for entry in entries.iter() {
            profiles.push_back(Self::profile_of(&env, entry));
        }
        ContractProfilePage {
            entries: profiles,
            has_more,
        }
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
        let limit = limit.min(MAX_PAGE_SIZE);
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
        let limit = limit.min(MAX_PAGE_SIZE);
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
        let limit = limit.min(MAX_PAGE_SIZE);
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
            env.events().publish(
                (Symbol::new(&env, "contract_expired"),),
                (contract_id.clone(), owner.clone(), current_expiry),
            );
        }

        let new_expiry = current_ledger.max(current_expiry) + EXPIRY_LEDGERS;

        env.storage().persistent().set(&expiry_key, &new_expiry);

        env.events().publish(
            (Symbol::new(&env, "contract_renewed"),),
            (contract_id, owner, new_expiry),
        );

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

        env.events().publish(
            (Symbol::new(&env, "metadata_updated"),),
            (contract_id, owner, name),
        );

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

        env.events().publish(
            (Symbol::new(&env, "metadata_uri_updated"),),
            (contract_id, owner),
        );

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

        env.events().publish(
            (Symbol::new(&env, "ownership_transfer_proposed"),),
            (contract_id, owner, new_owner),
        );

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

        env.events().publish(
            (Symbol::new(&env, "ownership_transfer_canceled"),),
            (contract_id, owner),
        );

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

        env.events().publish(
            (Symbol::new(env, "ownership_transferred"),),
            (contract_id, previous_owner, new_owner),
        );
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
        Self::consume_rate_window(
            env,
            DataKey::RegistrationRateLimit.into_val(env),
            DataKey::RegistrationRateWindow.into_val(env),
            DataKey::RegistrationWindow(owner.clone()).into_val(env),
            REGISTRATION_WINDOW_TTL_THRESHOLD,
            REGISTRATION_WINDOW_TTL_EXTEND_TO,
        )
    }

    /// Count one proposal against `proposer`'s fixed window (#426), the same
    /// way `consume_registration_rate` counts registrations per owner.
    fn consume_proposal_rate(env: &Env, proposer: &Address) -> Result<(), RegistryError> {
        Self::consume_rate_window(
            env,
            ProposalRateKey::ProposalRateLimit.into_val(env),
            ProposalRateKey::ProposalRateWindow.into_val(env),
            ProposalRateKey::ProposalWindow(proposer.clone()).into_val(env),
            PROPOSAL_WINDOW_TTL_THRESHOLD,
            PROPOSAL_WINDOW_TTL_EXTEND_TO,
        )
    }

    /// Count one action against a fixed-window limit: `limit` actions per
    /// `window` ledgers, read from the two instance keys, with the counter
    /// stored as a `RegistrationWindow` under `counter_key`. A zero limit
    /// disables it. Shared by the registration and proposal limits, and kept
    /// non-generic (keys as `Val`) so the wasm carries it once.
    fn consume_rate_window(
        env: &Env,
        limit_key: Val,
        window_key: Val,
        counter_key: Val,
        ttl_threshold: u32,
        ttl_extend_to: u32,
    ) -> Result<(), RegistryError> {
        let limit: u32 = env.storage().instance().get(&limit_key).unwrap_or(0);
        if limit == 0 {
            return Ok(());
        }
        let window: u32 = env.storage().instance().get(&window_key).unwrap_or(0);
        if window == 0 {
            return Err(RegistryError::InvalidRateLimit);
        }
        let now = env.ledger().sequence();
        let mut state: RegistrationWindow =
            env.storage()
                .persistent()
                .get(&counter_key)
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
        env.storage().persistent().set(&counter_key, &state);
        // Keep the counter loadable well past its window: an entry that
        // archives exactly when its window ends would force a restore on the
        // next counted action.
        let extend_to = ttl_extend_to.max(window).min(env.storage().max_ttl());
        let threshold = ttl_threshold.min(extend_to);
        env.storage()
            .persistent()
            .extend_ttl(&counter_key, threshold, extend_to);
        Ok(())
    }

    /// A non-zero limit needs a window in `1..=max_ttl`; a zero limit
    /// disables limiting whatever the window.
    fn validate_rate_limit(env: &Env, limit: u32, window: u32) -> Result<(), RegistryError> {
        if limit > 0 && (window == 0 || window > env.storage().max_ttl()) {
            return Err(RegistryError::InvalidRateLimit);
        }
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
        // #426: count the proposal against the proposer's window before any
        // deposit moves, so a rate-limited call costs nothing.
        Self::consume_proposal_rate(env, &proposer)?;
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
                &env.current_contract_address(),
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
        env.events().publish(
            (Symbol::new(env, "proposal_deposit_refunded"),),
            (proposal_id, proposer.clone(), record.amount),
        );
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
                let was_active = entry.active;
                entry.active = false;
                env.storage()
                    .persistent()
                    .set(&DataKey::Contract(contract_id.clone()), &entry);
                if was_active {
                    Self::start_unbonding(env, contract_id);
                }
                env.events().publish(
                    (Symbol::new(env, "contract_deactivated"),),
                    (contract_id.clone(), Symbol::new(env, "governance")),
                );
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
                    .update_current_contract_wasm(new_wasm_hash.clone());
                // The version being replaced, deliberately — see `upgrade`.
                env.events().publish(
                    (Symbol::new(env, "registry_upgraded"),),
                    (new_wasm_hash.clone(), CONTRACT_VERSION),
                );
            }
            ProposalAction::AddAdmin(new_admin) => {
                let mut admins = Self::admin_index(env);
                if !admins.contains(new_admin) {
                    admins.push_back(new_admin.clone());
                    env.storage().instance().set(&DataKey::Admins, &admins);
                }
                env.events()
                    .publish((Symbol::new(env, "admin_added"),), (new_admin.clone(),));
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
                env.events().publish(
                    (Symbol::new(env, "admin_removed"),),
                    (admin_to_remove.clone(),),
                );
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
                env.events()
                    .publish((Symbol::new(env, "threshold_changed"),), (*new_threshold,));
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
                env.events().publish(
                    (Symbol::new(env, "staking_configured"),),
                    (
                        prev_token,
                        prev_treasury,
                        token_id.clone(),
                        treasury.clone(),
                    ),
                );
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

                env.events().publish(
                    (Symbol::new(env, "verification_set"),),
                    (contract_id.clone(), *verified),
                );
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
                    env.events().publish(
                        (Symbol::new(env, "stake_crossed_minimum"),),
                        (
                            contract_id.clone(),
                            new_stake,
                            minimum,
                            Symbol::new(env, "below"),
                        ),
                    );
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
                // Raise rather than overwrite: an unbonding window already
                // running past this point must not be cut short (#423).
                Self::raise_withdraw_lock(
                    env,
                    contract_id,
                    slashed_at.saturating_add(SLASH_LOCK_LEDGERS),
                );

                env.events().publish(
                    (Symbol::new(env, "stake_slashed"),),
                    (contract_id.clone(), *amount, reason.clone(), treasury),
                );
            }
            ProposalAction::SetAllowlistEnabled(enabled) => {
                env.storage()
                    .instance()
                    .set(&DataKey::AllowlistEnabled, enabled);
                env.events()
                    .publish((Symbol::new(env, "allowlist_mode_changed"),), (*enabled,));
            }
            ProposalAction::SetAllowlisted(owner, allowed) => {
                Self::set_allowlisted(env, owner, *allowed);
                env.events().publish(
                    (Symbol::new(env, "owner_allowlisted"),),
                    (owner.clone(), *allowed),
                );
            }
            ProposalAction::ConfigureRegistrationRateLimit(limit, window) => {
                Self::validate_rate_limit(env, *limit, *window)?;
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateLimit, limit);
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateWindow, window);
                env.events().publish(
                    (Symbol::new(env, "registration_rate_limit_changed"),),
                    (*limit, *window),
                );
            }
            ProposalAction::ConfigureProposalRateLimit(limit, window) => {
                Self::validate_rate_limit(env, *limit, *window)?;
                env.storage()
                    .instance()
                    .set(&ProposalRateKey::ProposalRateLimit, limit);
                env.storage()
                    .instance()
                    .set(&ProposalRateKey::ProposalRateWindow, window);
                env.events().publish(
                    (Symbol::new(env, "proposal_rate_limit_changed"),),
                    (*limit, *window),
                );
            }
            ProposalAction::SetRegistrationFee(fee) => {
                if *fee < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage().instance().set(&DataKey::RegistrationFee, fee);
                env.events()
                    .publish((Symbol::new(env, "registration_fee_set"),), (*fee,));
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
                env.events()
                    .publish((Symbol::new(env, "proposal_deposit_set"),), (*amount,));
            }
            ProposalAction::ConfigureMinimumStake(minimum) => {
                if *minimum < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::MinimumStake, minimum);
                env.events()
                    .publish((Symbol::new(env, "minimum_stake_set"),), (*minimum,));
            }
            ProposalAction::WithdrawFromTreasury(amount) => {
                if *amount <= 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                let (token_id, treasury) = Self::staking_config(env)?;
                token::Client::new(env, &token_id).transfer(
                    &treasury,
                    &env.current_contract_address(),
                    amount,
                );
                env.events()
                    .publish((Symbol::new(env, "treasury_withdrawn"),), (*amount,));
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
                env.events()
                    .publish((Symbol::new(env, "category_migrated"),), (*from, *to));
            }
            ProposalAction::SetPaused(paused) => {
                env.storage().instance().set(&DataKey::Paused, paused);
                env.events()
                    .publish((Symbol::new(env, "paused_set"),), (*paused,));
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
                env.events().publish(
                    (Symbol::new(env, "admin_weight_set"),),
                    (admin.clone(), *weight),
                );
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

    /// Move the withdrawal lock out to `until`, never in. The post-slash lock
    /// and the unbonding window share one ledger, so whichever ends later wins.
    fn raise_withdraw_lock(env: &Env, contract_id: &Address, until: u32) {
        if until > Self::withdraw_locked_until(env, contract_id) {
            Self::set_withdraw_locked_until(env, contract_id, until);
        }
    }

    /// Lock the stake for [`UNBONDING_LEDGERS`] from now (#423).
    fn start_unbonding(env: &Env, contract_id: &Address) {
        let until = env.ledger().sequence().saturating_add(UNBONDING_LEDGERS);
        Self::raise_withdraw_lock(env, contract_id, until);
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

    /// Active `ContractEntry`s in `index` after skipping the first `offset`
    /// active entries, up to `limit`. Also reports whether another active entry
    /// follows the page. `offset` and `limit` both count active entries, so a
    /// caller that advances by `limit` reads each registration exactly once.
    /// Inactive and dead references are skipped without counting toward either.
    fn active_offset_page(
        env: &Env,
        index: &Vec<Address>,
        offset: u32,
        limit: u32,
    ) -> (Vec<ContractEntry>, bool) {
        let limit = limit.min(MAX_PAGE_SIZE);
        let mut entries = Vec::new(env);
        let mut skipped: u32 = 0;
        for contract_id in index.iter() {
            let entry = match env
                .storage()
                .persistent()
                .get::<DataKey, ContractEntry>(&DataKey::Contract(contract_id))
            {
                Some(entry) => entry,
                None => continue,
            };
            if !entry.active {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if entries.len() == limit {
                return (entries, true);
            }
            entries.push_back(entry);
        }
        (entries, false)
    }

    /// Build the `ContractProfile` for an already-loaded active entry.
    fn profile_of(env: &Env, entry: ContractEntry) -> ContractProfile {
        let contract_id = entry.contract_id.clone();
        ContractProfile {
            reputation: Self::reputation_of(env, &contract_id),
            superseded_by: Self::superseded_by_of(env, &contract_id),
            metadata_uri: Self::metadata_uri_of(env, &contract_id),
            registered_at_ts: Self::contract_timestamp(env, &contract_id),
            entry,
        }
    }

    /// Active `ContractEntry`s at or after `cursor` in `index`, up to `limit`.
    fn active_page_after(
        env: &Env,
        index: &Vec<Address>,
        cursor: &Option<Address>,
        limit: u32,
    ) -> Vec<ContractEntry> {
        let limit = limit.min(MAX_PAGE_SIZE);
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
        let limit = limit.min(MAX_PAGE_SIZE);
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
mod test {
    extern crate std;

    use super::*;
    use soroban_sdk::testutils::{
        storage::Persistent as _, Address as _, AuthorizedFunction, AuthorizedInvocation, Events,
        Ledger, MockAuth, MockAuthInvoke,
    };
    use soroban_sdk::{IntoVal, TryFromVal, Val};

    // ── Upgrade-path wasm fixtures ──────────────────────────────────────────

    mod registry_v1_wasm {
        soroban_sdk::contractimport!(file = "../target/wasm32v1-none/release/lumina_registry.wasm");
    }

    mod registry_v2_wasm {
        soroban_sdk::contractimport!(
            file = "../target/wasm32v1-none/release/lumina_registry_v2.wasm"
        );
    }

    // ── Helpers ─────────────────────────────────────────────────────────────

    /// Set up a registry with a 2-of-3 multi-sig admin.
    fn setup_multisig() -> (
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

    fn register_for(env: &Env, client: &LuminaRegistryClient, owner: &Address) -> Address {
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

    fn page_contains(entries: &Vec<ContractEntry>, contract_id: &Address) -> bool {
        entries.iter().any(|e| &e.contract_id == contract_id)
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

    // ── Initialization ──────────────────────────────────────────────────────

    #[test]
    fn initialize_sets_zero_count() {
        let (_, client, _) = setup();
        assert_eq!(client.get_contract_count(), 0);
        assert_eq!(client.get_total_registered(), 0);
        assert_eq!(client.get_active_contract_count(), 0);
    }

    #[test]
    fn initialize_twice_fails() {
        let (env, client, admin) = setup();
        let mut admins = Vec::new(&env);
        admins.push_back(admin.clone());
        let result = client.try_initialize(&admins, &1);
        assert_eq!(result, Err(Ok(RegistryError::AlreadyInitialized)));
    }

    #[test]
    fn second_party_cannot_claim_a_new_deployment() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&admin,));
        let client = LuminaRegistryClient::new(&env, &contract_id);
        let attacker = Address::generate(&env);
        let mut admins = Vec::new(&env);
        admins.push_back(attacker);
        assert_eq!(
            client.try_initialize(&admins, &1),
            Err(Ok(RegistryError::AlreadyInitialized))
        );
    }

    // ── Threshold enforcement ───────────────────────────────────────────────

    #[test]
    fn proposal_cannot_execute_below_threshold() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        // Only a1 approves (threshold is 2).
        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);

        // Advance past timelock — should still fail because threshold not met.
        advance_ledger(&env, TIMELOCK_LEDGERS + 1);
        assert_eq!(
            client.try_execute_proposal(&a1, &pid),
            Err(Ok(RegistryError::ThresholdNotMet))
        );
        // Contract is still active.
        assert!(client.get_contract(&target).active);
    }

    #[test]
    fn proposal_executes_when_threshold_met_and_timelock_elapsed() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);

        advance_ledger(&env, TIMELOCK_LEDGERS + 1);
        client.execute_proposal(&a1, &pid);

        assert!(!client.get_contract(&target).active);
    }

    // ── Timelock enforcement ────────────────────────────────────────────────

    #[test]
    fn proposal_cannot_execute_before_timelock_elapses() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);

        // Advance by one ledger less than required.
        advance_ledger(&env, TIMELOCK_LEDGERS - 1);
        assert_eq!(
            client.try_execute_proposal(&a1, &pid),
            Err(Ok(RegistryError::TimelockNotElapsed))
        );
        assert!(client.get_contract(&target).active);
    }

    #[test]
    fn proposal_executes_exactly_at_timelock_boundary() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);

        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);
        assert!(!client.get_contract(&target).active);
    }

    // ── Duplicate-approval rejection ────────────────────────────────────────

    #[test]
    fn same_admin_approving_twice_is_rejected() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);

        assert_eq!(
            client.try_approve_proposal(&a1, &pid),
            Err(Ok(RegistryError::AlreadyApproved))
        );
    }

    #[test]
    fn double_approval_does_not_count_toward_threshold() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        // First approval succeeds.
        client.approve_proposal(&a1, &pid);
        // Second approval rejected.
        let _ = client.try_approve_proposal(&a1, &pid).unwrap_err();

        advance_ledger(&env, TIMELOCK_LEDGERS + 1);
        // Still below threshold (need 2), so execution must fail.
        assert_eq!(
            client.try_execute_proposal(&a1, &pid),
            Err(Ok(RegistryError::ThresholdNotMet))
        );
    }

    // ── Non-admin cannot propose or approve ─────────────────────────────────

    #[test]
    fn non_admin_cannot_propose() {
        let (env, client, _a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        assert_eq!(
            client.try_propose_deactivate(&stranger, &target),
            Err(Ok(RegistryError::NotAdmin))
        );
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
    fn propose_migrate_category_remaps_registrations_only_on_execution() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let pid =
            client.propose_migrate_category(&admin, &Category::Infrastructure, &Category::Payments);

        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::Infrastructure])
        );
        pass_proposal(&env, &client, &admin, pid);
        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::Payments])
        );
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
    fn non_admin_cannot_approve() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        let pid = client.propose_deactivate(&a1, &target);
        assert_eq!(
            client.try_approve_proposal(&stranger, &pid),
            Err(Ok(RegistryError::NotAdmin))
        );
    }

    // ── Admin-set changes go through governance ─────────────────────────────

    #[test]
    fn add_admin_via_governance() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let new_admin = Address::generate(&env);

        let pid = client.propose_add_admin(&a1, &new_admin);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        let admins = client.get_admins();
        assert!(admins.contains(&new_admin));
    }

    #[test]
    fn remove_admin_via_governance() {
        let (env, client, a1, a2, a3) = setup_multisig();

        // Remove a3 — set goes from 3 to 2, still satisfies threshold=2.
        let pid = client.propose_remove_admin(&a1, &a3);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        let admins = client.get_admins();
        assert!(!admins.contains(&a3));
        assert_eq!(admins.len(), 2);
    }

    #[test]
    fn remove_admin_that_would_violate_threshold_fails() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        // threshold=2, admins=3; removing one leaves 2 which still satisfies.
        // But if we try to remove a second one that'd leave 1 < threshold=2.
        let pid1 = client.propose_remove_admin(&a1, &a2);
        client.approve_proposal(&a1, &pid1);
        // need second approval
        let a3 = client.get_admins().get(2).unwrap();
        client.approve_proposal(&a3, &pid1);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        // Still ok: 3-1=2 >= threshold=2.
        client.execute_proposal(&a1, &pid1);

        // Now admins = {a1, a3}, threshold=2.  Removing a3 would leave 1 < 2.
        let pid2 = client.propose_remove_admin(&a1, &a3);
        client.approve_proposal(&a1, &pid2);
        client.approve_proposal(&a3, &pid2);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        assert_eq!(
            client.try_execute_proposal(&a1, &pid2),
            Err(Ok(RegistryError::AdminSetTooSmall))
        );
    }

    #[test]
    fn change_threshold_via_governance() {
        let (env, client, a1, a2, _a3) = setup_multisig();

        let pid = client.propose_change_threshold(&a1, &1);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        assert_eq!(client.get_threshold(), 1);
    }

    // ── Full realistic scenario ─────────────────────────────────────────────

    #[test]
    fn full_scenario_compromised_admin_removed_via_governance() {
        // 3 admins, 2-of-3 threshold, admin key "a3" compromised.
        // a1 and a2 vote to remove a3.
        let (env, client, a1, a2, a3) = setup_multisig();

        // Confirm a3 is currently an admin.
        assert!(client.get_admins().contains(&a3));

        let pid = client.propose_remove_admin(&a1, &a3);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        // a3 is no longer an admin.
        assert!(!client.get_admins().contains(&a3));

        // a3 can no longer propose anything.
        let (_owner, target) = register_sample(&env, &client);
        assert_eq!(
            client.try_propose_deactivate(&a3, &target),
            Err(Ok(RegistryError::NotAdmin))
        );

        // a1 and a2 can still form a 2-of-2 quorum.
        let pid2 = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid2);
        client.approve_proposal(&a2, &pid2);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid2);
        assert!(!client.get_contract(&target).active);
    }

    // ── Owner self-deactivate is still instant ──────────────────────────────

    #[test]
    fn owner_can_deactivate_own_contract_immediately() {
        let (env, client, _a1, _a2, _a3) = setup_multisig();
        let (owner, target) = register_sample(&env, &client);

        // No proposal needed — owner deactivates directly.
        client.deactivate(&owner, &target);
        assert!(!client.get_contract(&target).active);
    }

    #[test]
    fn deactivate_by_non_owner_is_rejected() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        // Admin attempting to bypass governance.
        assert_eq!(
            client.try_deactivate(&a1, &target),
            Err(Ok(RegistryError::Unauthorized))
        );
    }

    // ── Executed proposal cannot be re-executed ─────────────────────────────

    #[test]
    fn executed_proposal_cannot_execute_again() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        assert_eq!(
            client.try_execute_proposal(&a1, &pid),
            Err(Ok(RegistryError::AlreadyExecuted))
        );
    }

    // ── Existing registry tests (single-admin setup) ────────────────────────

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

    fn register_contract_succeeds() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        assert!(client.is_registered(&target));
        assert_eq!(client.get_contract_count(), 1);
        let entry = client.get_contract(&target);
        assert_eq!(entry.owner, owner);
        assert!(entry.active);
    }

    #[test]
    fn register_contract_rejects_duplicate() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let result = client.try_register_contract(
            &owner,
            &target,
            &String::from_str(&env, "X"),
            &String::from_str(&env, "X"),
            &default_cats(&env),
        );
        assert_eq!(result, Err(Ok(RegistryError::AlreadyRegistered)));
    }

    #[test]
    fn allowlist_mode_is_off_by_default_and_governed() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        let first_target = Address::generate(&env);
        client.register_contract(
            &owner,
            &first_target,
            &String::from_str(&env, "First"),
            &String::from_str(&env, "First"),
            &default_cats(&env),
        );
        let enable = client.propose_set_allowlist_enabled(&admin, &true);
        pass_proposal(&env, &client, &admin, enable);
        let target = Address::generate(&env);
        assert_eq!(
            client.try_register_contract(
                &owner,
                &target,
                &String::from_str(&env, "Blocked"),
                &String::from_str(&env, "Blocked"),
                &default_cats(&env),
            ),
            Err(Ok(RegistryError::NotAllowlisted)),
        );
        let allow = client.propose_set_allowlisted(&admin, &owner, &true);
        pass_proposal(&env, &client, &admin, allow);
        client.register_contract(
            &owner,
            &target,
            &String::from_str(&env, "Allowed"),
            &String::from_str(&env, "Allowed"),
            &default_cats(&env),
        );
        assert!(client.is_registered(&target));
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

    #[test]
    fn allowlisted_ttl_is_extended_on_write() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        allowlist_owner(&env, &client, &admin, &owner);

        assert!(allowlisted_ttl(&env, &client, &owner) >= ALLOWLISTED_TTL_EXTEND_TO - 1);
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
    fn registration_rate_limit_resets_after_governed_window() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        let configure = client.propose_set_rate_limit(&admin, &1, &3);
        pass_proposal(&env, &client, &admin, configure);
        let first = Address::generate(&env);
        client.register_contract(
            &owner,
            &first,
            &String::from_str(&env, "First"),
            &String::from_str(&env, "First"),
            &default_cats(&env),
        );
        let second = Address::generate(&env);
        assert_eq!(
            client.try_register_contract(
                &owner,
                &second,
                &String::from_str(&env, "Second"),
                &String::from_str(&env, "Second"),
                &default_cats(&env),
            ),
            Err(Ok(RegistryError::RegistrationRateLimited)),
        );
        advance_ledger(&env, 3);
        client.register_contract(
            &owner,
            &second,
            &String::from_str(&env, "Second"),
            &String::from_str(&env, "Second"),
            &default_cats(&env),
        );
        assert!(client.is_registered(&second));
    }

    #[test]
    fn bootstrap_admin_can_add_admin_and_raise_threshold_through_governance() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&admin,));
        let client = LuminaRegistryClient::new(&env, &contract_id);
        let second_admin = Address::generate(&env);
        assert_eq!(client.get_admins().len(), 1);
        assert_eq!(client.get_threshold(), 1);
        let add = client.propose_add_admin(&admin, &second_admin);
        pass_proposal(&env, &client, &admin, add);
        let change = client.propose_change_threshold(&admin, &2);
        client.approve_proposal(&admin, &change);
        client.approve_proposal(&second_admin, &change);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &change);
        assert_eq!(client.get_admins().len(), 2);
        assert_eq!(client.get_threshold(), 2);
    }

    #[test]
    fn deactivate_by_owner_succeeds() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        client.deactivate(&owner, &target);
        assert!(!client.get_contract(&target).active);
    }

    #[test]
    fn deactivate_by_unrelated_caller_fails() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_deactivate(&stranger, &target),
            Err(Ok(RegistryError::Unauthorized))
        );
    }

    #[test]
    fn get_contract_not_found_for_unknown_address() {
        let (env, client, _admin) = setup();
        let target = Address::generate(&env);
        assert_eq!(
            client.try_get_contract(&target),
            Err(Ok(RegistryError::ContractNotFound))
        );
    }

    #[test]
    fn get_active_contracts_excludes_deactivated() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        client.deactivate(&owner, &target);
        assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
    }

    #[test]
    fn get_active_contracts_respects_limit_and_offset() {
        let (env, client, _admin) = setup();
        for _ in 0..5 {
            register_sample(&env, &client);
        }
        assert_eq!(client.get_active_contracts(&0, &2).len(), 2);
        assert_eq!(client.get_active_contracts(&2, &2).len(), 2);
        assert_eq!(client.get_active_contracts(&4, &2).len(), 1);
    }

    #[test]
    fn get_contracts_by_owner_returns_only_that_owners_contracts() {
        let (env, client, _admin) = setup();
        let (owner_a, target_a) = register_sample(&env, &client);
        let (owner_b, target_b) = register_sample(&env, &client);
        let target_a2 = register_for(&env, &client, &owner_a);

        let a = client.get_contracts_by_owner(&owner_a, &0, &10);
        assert_eq!(a.len(), 2);
        assert!(page_contains(&a, &target_a));
        assert!(page_contains(&a, &target_a2));
        assert!(!page_contains(&a, &target_b));

        let b = client.get_contracts_by_owner(&owner_b, &0, &10);
        assert_eq!(b.len(), 1);
        assert!(page_contains(&b, &target_b));
    }

    #[test]
    fn update_metadata_by_owner_succeeds() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let name = String::from_str(&env, "Renamed Protocol");
        let desc = String::from_str(&env, "A corrected description");
        client.update_metadata(&owner, &target, &name, &desc);
        assert_eq!(client.get_contract(&target).name, name);
    }

    #[test]
    fn update_metadata_rejects_non_owner() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_update_metadata(
                &stranger,
                &target,
                &String::from_str(&env, "X"),
                &String::from_str(&env, "X"),
            ),
            Err(Ok(RegistryError::NotOwner))
        );
    }

    #[test]
    fn transfer_ownership_moves_entry_between_owner_indices() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let kept = register_for(&env, &client, &owner);
        let new_owner = Address::generate(&env);

        transfer_by_owner(&client, &owner, &target, &new_owner);

        let old_entries = client.get_contracts_by_owner(&owner, &0, &10);
        assert_eq!(old_entries.len(), 1);
        assert!(page_contains(&old_entries, &kept));
        assert!(!page_contains(&old_entries, &target));

        let new_entries = client.get_contracts_by_owner(&new_owner, &0, &10);
        assert_eq!(new_entries.len(), 1);
        assert!(page_contains(&new_entries, &target));
    }

    /// Reassign `target` through governance: propose, approve, wait out the
    /// timelock, execute. Admin transfers have no shortcut.
    fn admin_transfer(
        env: &Env,
        client: &LuminaRegistryClient,
        admin: &Address,
        target: &Address,
        new_owner: &Address,
    ) {
        let pid = client.propose_admin_transfer(admin, target, new_owner);
        pass_proposal(env, client, admin, pid);
    }

    #[test]
    fn admin_transfer_by_governance_succeeds() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        admin_transfer(&env, &client, &admin, &target, &new_owner);

        assert_eq!(client.get_contract(&target).owner, new_owner);
        assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
        assert_eq!(client.get_contracts_by_owner(&new_owner, &0, &10).len(), 1);
    }

    #[test]
    fn admin_transfer_waits_for_the_timelock() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        let pid = client.propose_admin_transfer(&admin, &target, &new_owner);
        assert_eq!(client.get_contract(&target).owner, owner);

        client.approve_proposal(&admin, &pid);
        assert_eq!(
            client.try_execute_proposal(&admin, &pid),
            Err(Ok(RegistryError::TimelockNotElapsed))
        );
        assert_eq!(client.get_contract(&target).owner, owner);

        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &pid);
        assert_eq!(client.get_contract(&target).owner, new_owner);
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

    fn transfer_by_owner(
        client: &LuminaRegistryClient,
        owner: &Address,
        contract_id: &Address,
        new_owner: &Address,
    ) {
        client.propose_ownership_transfer(owner, contract_id, new_owner);
        client.accept_ownership(new_owner, contract_id);
    }

    #[test]
    fn proposed_transfer_changes_nothing_until_accepted() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        client.propose_ownership_transfer(&owner, &target, &new_owner);
        assert_eq!(client.get_pending_owner(&target), Some(new_owner.clone()));
        assert_eq!(client.get_contract(&target).owner, owner);

        client.accept_ownership(&new_owner, &target);
        assert_eq!(client.get_contract(&target).owner, new_owner);
        assert_eq!(client.get_pending_owner(&target), None);
    }

    #[test]
    fn a_mistyped_transfer_can_be_cancelled_before_acceptance() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let typo = Address::generate(&env);

        client.propose_ownership_transfer(&owner, &target, &typo);
        client.cancel_ownership_transfer(&owner, &target);

        assert_eq!(client.get_pending_owner(&target), None);
        assert_eq!(
            client.try_accept_ownership(&typo, &target),
            Err(Ok(RegistryError::NoPendingTransfer))
        );
        assert_eq!(client.get_contract(&target).owner, owner);
        assert_eq!(
            client.try_cancel_ownership_transfer(&owner, &target),
            Err(Ok(RegistryError::NoPendingTransfer))
        );
    }

    #[test]
    fn only_the_pending_owner_can_accept() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);
        let wrong = Address::generate(&env);

        client.propose_ownership_transfer(&owner, &target, &new_owner);

        assert_eq!(
            client.try_accept_ownership(&wrong, &target),
            Err(Ok(RegistryError::Unauthorized))
        );
        assert_eq!(client.get_contract(&target).owner, owner);
        assert_eq!(client.get_pending_owner(&target), Some(new_owner));
    }

    #[test]
    fn only_the_owner_can_propose_or_cancel() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        assert_eq!(
            client.try_propose_ownership_transfer(&stranger, &target, &stranger),
            Err(Ok(RegistryError::NotOwner))
        );
        client.propose_ownership_transfer(&owner, &target, &stranger);
        assert_eq!(
            client.try_cancel_ownership_transfer(&stranger, &target),
            Err(Ok(RegistryError::NotOwner))
        );
    }

    #[test]
    fn owner_cannot_propose_admin_transfer() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        assert_eq!(
            client.try_propose_admin_transfer(&owner, &target, &new_owner),
            Err(Ok(RegistryError::NotAdmin))
        );
        assert_eq!(client.get_contract(&target).owner, owner);
    }

    #[test]
    fn admin_transfer_drops_the_pending_proposal() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let proposed = Address::generate(&env);
        let recovered = Address::generate(&env);

        client.propose_ownership_transfer(&owner, &target, &proposed);
        admin_transfer(&env, &client, &admin, &target, &recovered);

        assert_eq!(client.get_pending_owner(&target), None);
        assert_eq!(
            client.try_accept_ownership(&proposed, &target),
            Err(Ok(RegistryError::NoPendingTransfer))
        );
        assert_eq!(client.get_contract(&target).owner, recovered);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn accept_ownership_without_new_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);
        client.propose_ownership_transfer(&owner, &target, &new_owner);

        env.set_auths(&[]);
        client.accept_ownership(&new_owner, &target);
    }

    #[test]
    fn admin_transfer_to_current_owner_is_noop() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        admin_transfer(&env, &client, &admin, &target, &owner);
        let entries = client.get_contracts_by_owner(&owner, &0, &10);
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn get_version_reports_compiled_version() {
        let (_, client, _) = setup();
        assert_eq!(client.get_version(), CONTRACT_VERSION);
    }

    #[test]
    fn get_admin_returns_first_admin() {
        let (_, client, admin) = setup();
        assert_eq!(client.get_admin(), admin);
    }

    #[test]
    fn unauthorized_owner_management_call_is_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&admin,));
        let client = LuminaRegistryClient::new(&env, &contract_id);
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);
        let new_owner = Address::generate(&env);

        assert_eq!(
            client.try_propose_admin_transfer(&stranger, &target, &new_owner),
            Err(Ok(RegistryError::NotAdmin)),
        );
    }

    // ── Upgrade-path tests ──────────────────────────────────────────────────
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
    fn govern_upgrade(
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

    #[test]
    fn upgrade_swaps_code_and_preserves_registrations() {
        let (env, client, admin) = setup();
        let contract_id = client.address.clone();

        let (owner, kept_active) = register_sample(&env, &client);
        let deactivated = register_for(&env, &client, &owner);
        let (other_owner_addr, other_owner) = register_sample(&env, &client);
        client.deactivate(&owner, &deactivated);

        assert_eq!(client.get_version(), CONTRACT_VERSION);
        assert_eq!(client.get_contract_count(), 3);

        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
        govern_upgrade(&env, &client, &admin, &v2_hash);

        let v2 = registry_v2_wasm::Client::new(&env, &contract_id);
        assert_eq!(v2.get_version(), CONTRACT_VERSION + 1);
        assert_eq!(v2.get_contract_count(), 3);

        let entry = v2.get_contract(&kept_active);
        assert_eq!(entry.owner, owner);
        assert!(entry.active);
        assert!(!v2.get_contract(&deactivated).active);
        assert_ne!(v2.get_contract(&other_owner).owner, owner);
        let _ = other_owner_addr;

        let owned = v2.get_contracts_by_owner(&owner, &0, &10);
        assert_eq!(owned.len(), 2);
        assert_eq!(v2.count_active(), 2);
    }

    #[test]
    fn upgrade_retires_previous_interface() {
        let (env, client, admin) = setup();
        let contract_id = client.address.clone();
        register_sample(&env, &client);
        assert_eq!(client.get_active_contracts(&0, &10).len(), 1);

        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
        govern_upgrade(&env, &client, &admin, &v2_hash);

        // The upgraded contract no longer exports `get_active_contracts`, so
        // invoking it through the old spec fails at the host boundary.
        let after = LuminaRegistryClient::new(&env, &contract_id);
        assert!(after.try_get_active_contracts(&0, &10).is_err());
    }

    #[test]
    fn propose_upgrade_by_non_admin_is_rejected() {
        let (env, client, _admin) = setup();
        let stranger = Address::generate(&env);
        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
        assert_eq!(
            client.try_propose_upgrade(&stranger, &v2_hash),
            Err(Ok(RegistryError::NotAdmin))
        );
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_upgrade_without_admin_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);
        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_upgrade",
                args: (admin.clone(), v2_hash.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_upgrade(&admin, &v2_hash);
    }

    #[test]
    fn propose_upgrade_with_admin_signature_succeeds() {
        let (env, client, admin) = setup();
        let contract_id = client.address.clone();
        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);

        env.mock_auths(&[MockAuth {
            address: &admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_upgrade",
                args: (admin.clone(), v2_hash.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        let pid = client.propose_upgrade(&admin, &v2_hash);
        // Restore blanket mocking for the remaining governance steps.
        env.mock_all_auths();
        client.approve_proposal(&admin, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &pid);

        assert_eq!(
            registry_v2_wasm::Client::new(&env, &contract_id).get_version(),
            CONTRACT_VERSION + 1
        );
    }

    /// Data of the single `registry_upgraded` event emitted by `contract_id`
    /// during the last invocation.
    fn registry_upgraded_data(env: &Env, contract_id: &Address) -> soroban_sdk::Val {
        let topic = Symbol::new(env, "registry_upgraded");
        let mut found: Vec<soroban_sdk::Val> = Vec::new(env);
        for (emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(env, &t).ok());
            if &emitter == contract_id && first == Some(topic.clone()) {
                found.push_back(data);
            }
        }
        assert_eq!(
            found.len(),
            1,
            "expected exactly one registry_upgraded event"
        );
        found.get(0).unwrap()
    }

    // The upgrade event carries the version of the code being *replaced*.
    // Emitting the incoming version would be an equally plausible-looking
    // choice, and it would silently invert every consumer's reading of the
    // field — this test pins the intent so that change cannot slip through.

    #[test]
    fn governance_upgrade_event_reports_the_replaced_version() {
        let (env, client, admin) = setup();
        let contract_id = client.address.clone();
        let replaced = client.get_version();

        let v2_hash = env.deployer().upload_contract_wasm(registry_v2_wasm::WASM);
        govern_upgrade(&env, &client, &admin, &v2_hash);
        // Read the event before any further call: `events().all()` only
        // covers the most recent invocation.
        let (hash, version): (BytesN<32>, u32) =
            registry_upgraded_data(&env, &contract_id).into_val(&env);

        let incoming = registry_v2_wasm::Client::new(&env, &contract_id).get_version();
        assert_ne!(
            replaced, incoming,
            "fixture must make the two versions distinguishable"
        );
        assert_eq!(hash, v2_hash);
        assert_eq!(version, replaced);
        assert_ne!(version, incoming);
    }

    /// Data of the single `topic` event emitted by `contract_id` during the
    /// last invocation, asserting the event carries that topic alone.
    fn single_event_data(env: &Env, contract_id: &Address, topic: &str) -> Val {
        let topic_sym = Symbol::new(env, topic);
        let mut found: Vec<Val> = Vec::new(env);
        for (emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(env, &t).ok());
            if &emitter == contract_id && first == Some(topic_sym.clone()) {
                assert_eq!(topics.len(), 1, "expected {topic} to be the only topic");
                found.push_back(data);
            }
        }
        assert_eq!(found.len(), 1, "expected exactly one {topic} event");
        found.get(0).unwrap()
    }

    // The indexer decodes event payloads by position, so each test below
    // decodes the full payload tuple and compares it in order: reordering
    // or dropping a field fails the comparison or the decode.

    #[test]
    fn category_migrated_event_payload_is_source_then_target() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi]);

        let mut actions = Vec::new(&env);
        actions.push_back(ProposalAction::MigrateCategory(
            Category::DeFi,
            Category::Gaming,
        ));
        let pid = client.propose_batch(&admin, &actions);
        client.approve_proposal(&admin, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &pid);

        // Read the event before any further call: `events().all()` only
        // covers the most recent invocation.
        let payload: (Category, Category) =
            single_event_data(&env, &client.address, "category_migrated").into_val(&env);
        assert_eq!(payload, (Category::DeFi, Category::Gaming));
        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::Gaming])
        );
    }

    #[test]
    fn contract_expired_event_payload_is_contract_owner_previous_expiry() {
        let (env, client, _admin) = setup();
        let registered_at = env.ledger().sequence();
        let (owner, target) = register_sample(&env, &client);
        let previous_expiry = registered_at + EXPIRY_LEDGERS;

        // One ledger past the expiry, so `renew` reports the lapse first.
        advance_ledger(&env, EXPIRY_LEDGERS + 1);
        client.renew(&owner, &target);

        let payload: (Address, Address, u32) =
            single_event_data(&env, &client.address, "contract_expired").into_val(&env);
        assert_eq!(payload, (target, owner, previous_expiry));
    }

    #[test]
    fn contract_renewed_event_payload_is_contract_owner_new_expiry() {
        let (env, client, _admin) = setup();
        let registered_at = env.ledger().sequence();
        let (owner, target) = register_sample(&env, &client);

        // Renewing early extends the current expiry, so the new expiry is
        // two periods after registration, not one period after this call.
        advance_ledger(&env, 5);
        client.renew(&owner, &target);

        let payload: (Address, Address, u32) =
            single_event_data(&env, &client.address, "contract_renewed").into_val(&env);
        assert_eq!(payload, (target, owner, registered_at + 2 * EXPIRY_LEDGERS));
    }

    #[test]
    fn metadata_uri_updated_event_payload_is_contract_then_owner() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);

        client.update_metadata_uri(
            &owner,
            &target,
            &Some(String::from_str(&env, "ipfs://example-metadata")),
        );

        // The published payload is `(contract_id, owner)`; the URI itself
        // is not part of the event.
        let payload: (Address, Address) =
            single_event_data(&env, &client.address, "metadata_uri_updated").into_val(&env);
        assert_eq!(payload, (target, owner));
    }

    #[test]
    fn register_contract_populates_owner_index() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
        let target = register_for(&env, &client, &owner);
        let entries = client.get_contracts_by_owner(&owner, &0, &10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries.get(0).unwrap().contract_id, target);
    }

    #[test]
    fn admin_can_still_deactivate_after_ownership_transfer() {
        // Via governance (propose + approve + execute).
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        transfer_by_owner(&client, &owner, &target, &new_owner);

        // Admin deactivation goes through governance.
        let pid = client.propose_deactivate(&a1, &target);
        client.approve_proposal(&a1, &pid);
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);

        assert!(!client.get_contract(&target).active);
    }

    #[test]
    fn propose_admin_transfer_succeeds_with_real_admin_signature() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_admin_transfer",
                args: (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_admin_transfer(&admin, &target, &new_owner);
        assert_single_auth(
            &env,
            &admin,
            &client.address,
            "propose_admin_transfer",
            (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
            std::vec![],
        );
        assert_eq!(client.get_contract(&target).owner, owner);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_admin_transfer_without_admin_signature_panics() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let new_owner = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &new_owner,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_admin_transfer",
                args: (admin.clone(), target.clone(), new_owner.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_admin_transfer(&admin, &target, &new_owner);
    }

    #[test]
    fn constructor_sets_bootstrap_admin() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&admin,));
        let client = LuminaRegistryClient::new(&env, &contract_id);
        assert_eq!(client.get_admin(), admin);
    }

    #[test]
    fn update_metadata_succeeds_with_real_owner_signature() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let name = String::from_str(&env, "Signed Rename");
        let desc = String::from_str(&env, "Signed Rename");

        env.mock_auths(&[MockAuth {
            address: &owner,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "update_metadata",
                args: (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.update_metadata(&owner, &target, &name, &desc);
        assert_single_auth(
            &env,
            &owner,
            &client.address,
            "update_metadata",
            (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
            std::vec![],
        );
        assert_eq!(client.get_contract(&target).name, name);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn update_metadata_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);
        let name = String::from_str(&env, "Unsigned Rename");
        let desc = String::from_str(&env, "Unsigned Rename");

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "update_metadata",
                args: (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.update_metadata(&owner, &target, &name, &desc);
    }

    // ── Staking, verification & slashing ────────────────────────────────────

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

    // ── Configuration ───────────────────────────────────────────────────────

    #[test]
    fn staking_is_closed_until_governance_opens_it() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);

        assert_eq!(
            client.try_get_staking_config(),
            Err(Ok(RegistryError::StakingNotConfigured)),
        );
        assert_eq!(
            client.try_stake(&owner, &target, &100),
            Err(Ok(RegistryError::StakingNotConfigured)),
        );
    }

    #[test]
    fn configure_staking_records_token_and_treasury() {
        let (_env, client, _admin, token_id, treasury) = setup_staking();
        assert_eq!(client.get_staking_config(), (token_id, treasury));
    }

    #[test]
    fn configure_staking_cannot_be_proposed_by_a_non_admin() {
        let (env, client, _admin) = setup();
        let stranger = Address::generate(&env);
        let token_id = env
            .register_stellar_asset_contract_v2(Address::generate(&env))
            .address();

        assert_eq!(
            client.try_propose_configure_staking(&stranger, &token_id, &stranger),
            Err(Ok(RegistryError::NotAdmin)),
        );
    }

    // ── Staking ─────────────────────────────────────────────────────────────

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

    // ── Verification ────────────────────────────────────────────────────────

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

    // ── Slashing ────────────────────────────────────────────────────────────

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

    fn stake_ttl(env: &Env, client: &LuminaRegistryClient, contract_id: &Address) -> u32 {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Stake(contract_id.clone()))
        })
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

    // ── can_slash sync ──────────────────────────────────────────────────────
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

    // ── Withdrawal ──────────────────────────────────────────────────────────

    #[test]
    fn withdraw_returns_the_full_stake_once_the_owner_has_deactivated() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 750);

        client.deactivate(&owner, &target);
        advance_ledger(&env, UNBONDING_LEDGERS);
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
        advance_ledger(&env, UNBONDING_LEDGERS);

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
        advance_ledger(&env, UNBONDING_LEDGERS);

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

        // Deactivate and unbond first, so the slash lock is the only lock left.
        client.deactivate(&owner, &target);
        advance_ledger(&env, UNBONDING_LEDGERS);

        let reason = String::from_str(&env, "under investigation");
        slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 200, &reason);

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

        // Deactivate and unbond first, so the slash lock is the only lock left.
        client.deactivate(&owner, &target);
        advance_ledger(&env, UNBONDING_LEDGERS);

        let reason = String::from_str(&env, "under investigation");
        slash_and_assert_solvency(&env, &client, &token_id, &admin, &target, 200, &reason);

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

    // ── Unbonding window (#423) ─────────────────────────────────────────────

    #[test]
    fn withdraw_is_locked_until_the_unbonding_window_ends() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

        let deactivated_at = env.ledger().sequence();
        client.deactivate(&owner, &target);

        let reputation = client.get_reputation(&target);
        assert_eq!(
            reputation.withdraw_locked_until,
            deactivated_at + UNBONDING_LEDGERS
        );
        assert!(reputation.withdraw_locked);
        assert_eq!(
            client.try_withdraw_stake(&owner, &target),
            Err(Ok(RegistryError::StakeLocked)),
        );

        // One ledger short of the window is still locked...
        advance_ledger(&env, UNBONDING_LEDGERS - 1);
        assert_eq!(
            client.try_withdraw_stake(&owner, &target),
            Err(Ok(RegistryError::StakeLocked)),
        );

        // ...and the window's last ledger releases it.
        advance_ledger(&env, 1);
        assert_eq!(
            withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
            500
        );
        assert_eq!(balance(&env, &token_id, &owner), 500);
    }

    #[test]
    fn slash_proposed_before_deactivation_still_lands() {
        let (env, client, admin, token_id, treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

        // The slash is proposed and approved, then the owner deactivates in
        // the same ledger to try to pull the stake out from under it.
        let reason = String::from_str(&env, "caught before leaving");
        let pid = client.propose_slash(&admin, &target, &300, &reason);
        client.approve_proposal(&admin, &pid);
        client.deactivate(&owner, &target);

        // Locked for the whole timelock, including the first ledger the slash
        // can execute in.
        advance_ledger(&env, TIMELOCK_LEDGERS);
        assert_eq!(
            client.try_withdraw_stake(&owner, &target),
            Err(Ok(RegistryError::StakeLocked)),
        );

        client.execute_proposal(&admin, &pid);
        assert_eq!(client.get_stake(&target), 700);
        assert_eq!(balance(&env, &token_id, &treasury), 300);
        assert_solvency(&env, &client, &token_id);

        // Only what survived the slash comes back once every lock has passed.
        advance_ledger(&env, UNBONDING_LEDGERS.max(SLASH_LOCK_LEDGERS));
        assert_eq!(
            withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
            700
        );
    }

    #[test]
    fn governance_deactivation_starts_the_unbonding_window() {
        let (env, client, admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

        let pid = client.propose_deactivate(&admin, &target);
        pass_proposal(&env, &client, &admin, pid);
        let deactivated_at = env.ledger().sequence();

        assert_eq!(
            client.get_reputation(&target).withdraw_locked_until,
            deactivated_at + UNBONDING_LEDGERS
        );
        assert_eq!(
            client.try_withdraw_stake(&owner, &target),
            Err(Ok(RegistryError::StakeLocked)),
        );

        advance_ledger(&env, UNBONDING_LEDGERS);
        assert_eq!(
            withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target),
            500
        );
    }

    #[test]
    fn a_slash_does_not_shorten_the_unbonding_window() {
        let (env, client, admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 1_000);

        let reason = String::from_str(&env, "lands mid-unbonding");
        let pid = client.propose_slash(&admin, &target, &100, &reason);
        client.approve_proposal(&admin, &pid);

        advance_ledger(&env, TIMELOCK_LEDGERS / 2);
        let deactivated_at = env.ledger().sequence();
        client.deactivate(&owner, &target);
        let unbonded_at = deactivated_at + UNBONDING_LEDGERS;

        // The slash lock it sets ends before the unbonding window does.
        advance_ledger(&env, TIMELOCK_LEDGERS / 2);
        client.execute_proposal(&admin, &pid);
        assert!(env.ledger().sequence() + SLASH_LOCK_LEDGERS < unbonded_at);
        assert_eq!(
            client.get_reputation(&target).withdraw_locked_until,
            unbonded_at
        );
    }

    #[test]
    fn deactivating_again_does_not_extend_the_window() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_and_stake(&env, &client, &token_id, 500);

        let deactivated_at = env.ledger().sequence();
        client.deactivate(&owner, &target);
        advance_ledger(&env, UNBONDING_LEDGERS / 2);
        client.deactivate(&owner, &target);

        assert_eq!(
            client.get_reputation(&target).withdraw_locked_until,
            deactivated_at + UNBONDING_LEDGERS
        );
    }

    // ── Reputation views ────────────────────────────────────────────────────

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

    // ── End-to-end lifecycle ────────────────────────────────────────────────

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

        // Once both the slash lock and the unbonding window expire the
        // remainder — and only the remainder — comes back.
        advance_ledger(&env, SLASH_LOCK_LEDGERS.max(UNBONDING_LEDGERS));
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

    // ── Stake-token failure ─────────────────────────────────────────────────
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

    #[test]
    fn failed_stake_transfer_records_no_stake() {
        let (env, client, _admin, token, _treasury) = setup_failing_staking();
        let (owner, target) = register_sample(&env, &client);
        token.mint(&owner, &1_000);

        token.set_failing(&true);
        assert!(client.try_stake(&owner, &target, &400).is_err());

        assert_eq!(client.get_stake(&target), 0);
        assert_eq!(client.get_reputation(&target).stake, 0);
        assert_eq!(token.balance(&owner), 1_000);
        assert_accounting_matches_token(&client, &token, &[&target]);

        // Nothing was half-applied, so a retry once the token recovers counts
        // the stake exactly once.
        token.set_failing(&false);
        client.stake(&owner, &target, &400);
        assert_eq!(client.get_stake(&target), 400);
        assert_eq!(token.balance(&owner), 600);
        assert_accounting_matches_token(&client, &token, &[&target]);
    }

    #[test]
    fn failed_top_up_leaves_the_existing_stake_untouched() {
        let (env, client, _admin, token, _treasury) = setup_failing_staking();
        let (owner, target) = register_sample(&env, &client);
        token.mint(&owner, &1_000);
        client.stake(&owner, &target, &400);

        token.set_failing(&true);
        assert!(client.try_stake(&owner, &target, &100).is_err());

        assert_eq!(client.get_stake(&target), 400);
        assert_eq!(token.balance(&owner), 600);
        assert_accounting_matches_token(&client, &token, &[&target]);
    }

    #[test]
    fn stake_beyond_the_owners_balance_records_nothing() {
        // The same guarantee against a real Stellar Asset Contract, whose
        // refusal here is an ordinary insufficient-balance error.
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_sample(&env, &client);
        mint(&env, &token_id, &owner, 100);

        assert!(client.try_stake(&owner, &target, &101).is_err());

        assert_eq!(client.get_stake(&target), 0);
        assert_eq!(balance(&env, &token_id, &owner), 100);
        assert_eq!(balance(&env, &token_id, &client.address), 0);
    }

    #[test]
    fn failed_withdraw_transfer_keeps_the_stake_recorded() {
        let (env, client, _admin, token, _treasury) = setup_failing_staking();
        let (owner, target) = register_sample(&env, &client);
        token.mint(&owner, &750);
        client.stake(&owner, &target, &750);
        client.deactivate(&owner, &target);
        // Past the unbonding window, so the refusal below is the token's.
        advance_ledger(&env, UNBONDING_LEDGERS);

        token.set_failing(&true);
        assert!(client.try_withdraw_stake(&owner, &target).is_err());

        // Zeroing the stake without the tokens leaving would strand them in
        // the registry with no registration able to claim them.
        assert_eq!(client.get_stake(&target), 750);
        assert_eq!(token.balance(&owner), 0);
        assert_accounting_matches_token(&client, &token, &[&target]);

        token.set_failing(&false);
        assert_eq!(client.withdraw_stake(&owner, &target), 750);
        assert_eq!(client.get_stake(&target), 0);
        assert_eq!(token.balance(&owner), 750);
        assert_accounting_matches_token(&client, &token, &[&target]);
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

        // The retried slash applied its lock as normal. Read it directly:
        // deactivating to try a withdrawal would start the unbonding window too.
        let reputation = client.get_reputation(&target);
        assert!(reputation.withdraw_locked);
        assert_eq!(
            reputation.withdraw_locked_until,
            env.ledger().sequence() + SLASH_LOCK_LEDGERS
        );
    }

    #[test]
    fn a_failed_transfer_on_one_registration_does_not_disturb_another() {
        let (env, client, admin, token, _treasury) = setup_failing_staking();
        let (owner_a, a) = register_sample(&env, &client);
        let (owner_b, b) = register_sample(&env, &client);
        token.mint(&owner_a, &500);
        token.mint(&owner_b, &300);
        client.stake(&owner_a, &a, &500);
        client.stake(&owner_b, &b, &300);

        let reason = String::from_str(&env, "spam");
        let pid = client.propose_slash(&admin, &a, &200, &reason);
        client.approve_proposal(&admin, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.deactivate(&owner_b, &b);
        // Past the unbonding window, so `b`'s withdrawal fails on the token.
        advance_ledger(&env, UNBONDING_LEDGERS);

        token.set_failing(&true);
        assert!(client.try_execute_proposal(&admin, &pid).is_err());
        assert!(client.try_withdraw_stake(&owner_b, &b).is_err());

        assert_eq!(client.get_stake(&a), 500);
        assert_eq!(client.get_stake(&b), 300);
        assert_accounting_matches_token(&client, &token, &[&a, &b]);
    }

    // ── Category taxonomy ───────────────────────────────────────────────────

    #[test]
    fn registration_requires_at_least_one_category() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);

        assert_eq!(
            client.try_register_contract(
                &owner,
                &target,
                &String::from_str(&env, "Uncategorized"),
                &String::from_str(&env, "Uncategorized"),
                &Vec::new(&env),
            ),
            Err(Ok(RegistryError::NoCategories)),
        );
        assert!(!client.is_registered(&target));
    }

    #[test]
    fn registration_records_its_categories() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);

        let recorded = client.get_categories(&target);
        assert_eq!(recorded.len(), 2);
        assert!(recorded.contains(Category::DeFi));
        assert!(recorded.contains(Category::Payments));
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

    fn categories_ttl(env: &Env, client: &LuminaRegistryClient, contract_id: &Address) -> u32 {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Categories(contract_id.clone()))
        })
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
    fn categories_survive_a_ledger_advance_past_the_default_ttl() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);
        let default_ttl = env.ledger().get().min_persistent_entry_ttl;

        keep_instance_live_for_categories(&env, &client);
        advance_ledger(&env, default_ttl + 1_000);

        let recorded = client.get_categories(&target);
        assert_eq!(recorded.len(), 2);
        assert!(recorded.contains(Category::DeFi));
        assert!(recorded.contains(Category::Payments));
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
    fn duplicate_categories_are_collapsed() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(
            &env,
            &client,
            &owner,
            &[Category::Gaming, Category::Gaming, Category::Gaming],
        );

        assert_eq!(client.get_categories(&target).len(), 1);
        // And the index lists it once, not three times.
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Gaming, &0, &10)
                .len(),
            1
        );
    }

    #[test]
    fn a_multi_category_registration_is_discoverable_under_each() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

        for category in [Category::DeFi, Category::Oracle] {
            let page = client.get_active_contracts_by_category(&category, &0, &10);
            assert_eq!(page.len(), 1);
            assert_eq!(page.get(0).unwrap().contract_id, target);
        }
    }

    #[test]
    fn multi_category_query_deduplicates_and_paginates_the_combined_result() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let shared = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);
        let defi_only = register_in(&env, &client, &owner, &[Category::DeFi]);
        let payments_only = register_in(&env, &client, &owner, &[Category::Payments]);
        register_in(&env, &client, &owner, &[Category::Gaming]);

        // Repeating a category must not repeat any registration. The first
        // category determines the stable order, then unseen entries from each
        // later category are appended.
        let categories = cats(&env, &[Category::DeFi, Category::Payments, Category::DeFi]);
        let all = client.get_contracts_by_categories(&categories, &0, &10);
        assert_eq!(all.len(), 3);
        assert_eq!(all.get(0).unwrap().contract_id, shared);
        assert_eq!(all.get(1).unwrap().contract_id, defi_only);
        assert_eq!(all.get(2).unwrap().contract_id, payments_only);

        let page = client.get_contracts_by_categories(&categories, &1, &1);
        assert_eq!(page.len(), 1);
        assert_eq!(page.get(0).unwrap().contract_id, defi_only);
        assert_eq!(
            client
                .get_contracts_by_categories(&categories, &2, &10)
                .get(0)
                .unwrap()
                .contract_id,
            payments_only,
        );
        assert_eq!(
            client
                .get_contracts_by_categories(&categories, &3, &1)
                .len(),
            0,
        );
        assert_eq!(
            client.try_get_contracts_by_categories(&Vec::new(&env), &0, &10),
            Err(Ok(RegistryError::NoCategories)),
        );
    }

    #[test]
    fn category_listing_excludes_other_categories() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let defi = register_in(&env, &client, &owner, &[Category::DeFi]);
        let gaming = register_in(&env, &client, &owner, &[Category::Gaming]);

        let defi_page = client.get_active_contracts_by_category(&Category::DeFi, &0, &10);
        assert!(page_contains(&defi_page, &defi));
        assert!(!page_contains(&defi_page, &gaming));

        let gaming_page = client.get_active_contracts_by_category(&Category::Gaming, &0, &10);
        assert!(page_contains(&gaming_page, &gaming));
        assert!(!page_contains(&gaming_page, &defi));
    }

    #[test]
    fn an_unused_category_returns_an_empty_page() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        register_in(&env, &client, &owner, &[Category::DeFi]);

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Dao, &0, &10)
                .len(),
            0
        );
        // Including on a completely empty registry.
        let (_env2, empty, _a) = setup();
        assert_eq!(
            empty
                .get_active_contracts_by_category(&Category::DeFi, &0, &10)
                .len(),
            0
        );
    }

    #[test]
    fn deactivation_removes_a_contract_from_category_browsing() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::Identity]);

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Identity, &0, &10)
                .len(),
            1
        );

        client.deactivate(&owner, &target);

        // Filtered out of browsing, exactly like the global listing...
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Identity, &0, &10)
                .len(),
            0
        );
        assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
        // ...but still recorded against the registration, because `deactivate`
        // does not rewrite category indices.
        assert_eq!(client.get_categories(&target).len(), 1);
    }

    #[test]
    fn category_pagination_matches_the_global_listing() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        for _ in 0..5 {
            register_in(&env, &client, &owner, &[Category::Nft]);
        }
        // A registration in another category must not leak into the pages.
        register_in(&env, &client, &owner, &[Category::Gaming]);

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &0, &10)
                .len(),
            5
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &0, &2)
                .len(),
            2
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &2, &2)
                .len(),
            2
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &4, &2)
                .len(),
            1
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &5, &2)
                .len(),
            0
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Nft, &99, &2)
                .len(),
            0
        );
    }

    #[test]
    fn category_pages_are_in_registration_order() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let first = register_in(&env, &client, &owner, &[Category::Dao]);
        let second = register_in(&env, &client, &owner, &[Category::Dao]);
        let third = register_in(&env, &client, &owner, &[Category::Dao]);

        let at = |offset: u32| {
            client
                .get_active_contracts_by_category(&Category::Dao, &offset, &1)
                .get(0)
                .unwrap()
                .contract_id
        };
        assert_eq!(at(0), first);
        assert_eq!(at(1), second);
        assert_eq!(at(2), third);
    }

    #[test]
    fn category_paging_is_identical_to_the_global_listing_over_the_same_set() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);

        // Every registration goes in one category, so the category index and
        // the global index hold the same addresses in the same order. Any
        // divergence between the two queries is then a real difference in
        // paging semantics rather than a difference in the data.
        let mut registered = Vec::new(&env);
        for _ in 0..6 {
            registered.push_back(register_in(&env, &client, &owner, &[Category::Oracle]));
        }

        // A hole in the middle and one at the very end, so the comparison
        // covers pages that span skipped entries and pages that run off the
        // end of the index.
        client.deactivate(&owner, &registered.get(2).unwrap());
        client.deactivate(&owner, &registered.get(5).unwrap());

        for offset in 0..8u32 {
            for limit in 0..8u32 {
                assert_eq!(
                    client.get_active_contracts_by_category(&Category::Oracle, &offset, &limit),
                    client.get_active_contracts(&offset, &limit),
                    "category paging diverged at offset {offset} limit {limit}",
                );
            }
        }

        // And the shared behaviour is the one worth naming: `offset` indexes
        // the raw index, while deactivated entries are stepped over without
        // consuming `limit`.
        let page = client.get_active_contracts_by_category(&Category::Oracle, &2, &2);
        assert_eq!(page.len(), 2);
        assert_eq!(page.get(0).unwrap().contract_id, registered.get(3).unwrap());
        assert_eq!(page.get(1).unwrap().contract_id, registered.get(4).unwrap());
    }

    // ── set_categories ──────────────────────────────────────────────────────

    #[test]
    fn set_categories_moves_a_registration_between_categories() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi]);

        client.set_categories(&owner, &target, &cats(&env, &[Category::Payments]));

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::DeFi, &0, &10)
                .len(),
            0
        );
        let page = client.get_active_contracts_by_category(&Category::Payments, &0, &10);
        assert_eq!(page.len(), 1);
        assert_eq!(page.get(0).unwrap().contract_id, target);
        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::Payments])
        );
    }

    #[test]
    fn set_categories_keeps_the_ones_that_are_retained() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

        client.set_categories(
            &owner,
            &target,
            &cats(&env, &[Category::DeFi, Category::Dao]),
        );

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::DeFi, &0, &10)
                .len(),
            1
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Dao, &0, &10)
                .len(),
            1
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Oracle, &0, &10)
                .len(),
            0
        );
    }

    #[test]
    fn set_categories_does_not_duplicate_an_unchanged_category() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::Gaming]);

        client.set_categories(&owner, &target, &cats(&env, &[Category::Gaming]));

        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Gaming, &0, &10)
                .len(),
            1
        );
        assert_eq!(client.get_categories(&target).len(), 1);
    }

    #[test]
    fn set_categories_is_owner_only() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi]);
        let stranger = Address::generate(&env);

        assert_eq!(
            client.try_set_categories(&stranger, &target, &cats(&env, &[Category::Gaming])),
            Err(Ok(RegistryError::NotOwner)),
        );
        // Not even the admin — how a project files itself is its own business,
        // exactly as with `update_metadata`.
        assert_eq!(
            client.try_set_categories(&admin, &target, &cats(&env, &[Category::Gaming])),
            Err(Ok(RegistryError::NotOwner)),
        );
        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::DeFi])
        );
    }

    #[test]
    fn set_categories_rejects_an_empty_selection() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi]);

        assert_eq!(
            client.try_set_categories(&owner, &target, &Vec::new(&env)),
            Err(Ok(RegistryError::NoCategories)),
        );
        assert_eq!(client.get_categories(&target).len(), 1);
    }

    #[test]
    fn set_categories_rejects_an_unregistered_contract() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let unregistered = Address::generate(&env);

        assert_eq!(
            client.try_set_categories(&owner, &unregistered, &cats(&env, &[Category::DeFi])),
            Err(Ok(RegistryError::ContractNotFound)),
        );
    }

    #[test]
    fn set_categories_survives_a_transfer_of_ownership() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi]);
        let new_owner = Address::generate(&env);

        transfer_by_owner(&client, &owner, &target, &new_owner);

        // The old owner has lost the right to refile it; the new one has it.
        assert_eq!(
            client.try_set_categories(&owner, &target, &cats(&env, &[Category::Gaming])),
            Err(Ok(RegistryError::NotOwner)),
        );
        client.set_categories(&new_owner, &target, &cats(&env, &[Category::Gaming]));
        assert_eq!(
            client.get_categories(&target),
            cats(&env, &[Category::Gaming])
        );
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
        advance_ledger(&env, UNBONDING_LEDGERS);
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

    // ── Third-party attestations ────────────────────────────────────────────

    #[test]
    fn multiple_parties_can_attest_to_the_same_registration() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);

        let alice = Address::generate(&env);
        let bob = Address::generate(&env);
        let carol = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));
        client.attest(&bob, &target, &String::from_str(&env, "used in production"));
        client.attest(
            &carol,
            &target,
            &String::from_str(&env, "independent review"),
        );

        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 3);

        // Every attester's identity is recorded — the claim is attributable,
        // not anonymous.
        assert!(attestations.iter().any(|a| a.attester == alice));
        assert!(attestations.iter().any(|a| a.attester == bob));
        assert!(attestations.iter().any(|a| a.attester == carol));
    }

    #[test]
    fn attestation_records_the_attester_label_and_ledger() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        let before = env.ledger().sequence();
        client.attest(&alice, &target, &String::from_str(&env, "audited by acme"));

        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 1);
        let attestation = attestations.get(0).unwrap();
        assert_eq!(attestation.attester, alice);
        assert_eq!(attestation.label, String::from_str(&env, "audited by acme"));
        assert_eq!(attestation.created_at, before);
    }

    #[test]
    fn attestations_are_kept_in_the_order_they_were_made() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);
        let bob = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "first"));
        advance_ledger(&env, 5);
        client.attest(&bob, &target, &String::from_str(&env, "second"));

        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.get(0).unwrap().attester, alice);
        assert_eq!(attestations.get(1).unwrap().attester, bob);
    }

    #[test]
    fn attesting_twice_updates_rather_than_duplicating() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "preliminary"));
        advance_ledger(&env, 100);
        client.attest(&alice, &target, &String::from_str(&env, "final audit"));

        // One entry, not two, and the stale label is gone.
        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 1);
        assert_eq!(
            attestations.get(0).unwrap().label,
            String::from_str(&env, "final audit")
        );
    }

    #[test]
    fn an_attester_can_revoke_their_own_attestation() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);
        let bob = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));
        client.attest(&bob, &target, &String::from_str(&env, "audited too"));

        // Returns the number remaining.
        assert_eq!(client.revoke_attestation(&alice, &target), 1);

        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 1);
        // Only Alice's is gone; Bob's is untouched.
        assert_eq!(attestations.get(0).unwrap().attester, bob);
    }

    #[test]
    fn revoking_removes_only_the_callers_own_attestation() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);
        let bob = Address::generate(&env);
        let carol = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "a"));
        client.attest(&bob, &target, &String::from_str(&env, "b"));
        client.attest(&carol, &target, &String::from_str(&env, "c"));

        // Bob revokes; Alice's and Carol's must both survive.
        assert_eq!(client.revoke_attestation(&bob, &target), 2);

        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 2);
        assert!(attestations.iter().any(|a| a.attester == alice));
        assert!(attestations.iter().any(|a| a.attester == carol));
        assert!(!attestations.iter().any(|a| a.attester == bob));
    }

    #[test]
    fn a_caller_cannot_revoke_someone_elses_attestation() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);
        let mallory = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));

        // Mallory has no attestation of her own to revoke.
        assert_eq!(
            client.try_revoke_attestation(&mallory, &target),
            Err(Ok(RegistryError::AttestationNotFound)),
        );

        // Alice's attestation is untouched by the attempt.
        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 1);
        assert_eq!(attestations.get(0).unwrap().attester, alice);
    }

    #[test]
    fn neither_an_admin_nor_the_owner_can_revoke_another_partys_attestation() {
        let (env, client, admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));

        // Privilege confers no standing here: the governance admin set and the
        // registration's owner are both refused, because the record is keyed
        // to the attester and only the attester can withdraw it.
        assert_eq!(
            client.try_revoke_attestation(&admin, &target),
            Err(Ok(RegistryError::AttestationNotFound)),
        );
        assert_eq!(
            client.try_revoke_attestation(&owner, &target),
            Err(Ok(RegistryError::AttestationNotFound)),
        );

        assert_eq!(client.get_attestations(&target).len(), 1);
        assert_eq!(
            client.get_attestations(&target).get(0).unwrap().attester,
            alice
        );
    }

    #[test]
    fn revoking_twice_fails_on_the_second_call() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));
        assert_eq!(client.revoke_attestation(&alice, &target), 0);

        // Idempotence is not offered here: a second revoke is an error rather
        // than a silent no-op, so a caller cannot mistake it for success.
        assert_eq!(
            client.try_revoke_attestation(&alice, &target),
            Err(Ok(RegistryError::AttestationNotFound)),
        );
    }

    #[test]
    fn attesting_is_rejected_for_an_unregistered_contract() {
        let (env, client, _admin) = setup();
        let alice = Address::generate(&env);
        let unregistered = Address::generate(&env);

        assert_eq!(
            client.try_attest(&alice, &unregistered, &String::from_str(&env, "audited")),
            Err(Ok(RegistryError::ContractNotFound)),
        );
        assert_eq!(
            client.try_revoke_attestation(&alice, &unregistered),
            Err(Ok(RegistryError::ContractNotFound)),
        );
    }

    #[test]
    fn attestation_labels_are_length_bounded() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        // Empty labels carry no claim but still cost storage.
        assert_eq!(
            client.try_attest(&alice, &target, &String::from_str(&env, "")),
            Err(Ok(RegistryError::InvalidAttestation)),
        );

        // At the limit: accepted.
        let at_limit = "a".repeat(MAX_ATTESTATION_LABEL_LEN as usize);
        client.attest(&alice, &target, &String::from_str(&env, &at_limit));
        assert_eq!(client.get_attestations(&target).len(), 1);

        // One byte over: rejected.
        let over_limit = "a".repeat(MAX_ATTESTATION_LABEL_LEN as usize + 1);
        let bob = Address::generate(&env);
        assert_eq!(
            client.try_attest(&bob, &target, &String::from_str(&env, &over_limit)),
            Err(Ok(RegistryError::InvalidAttestation)),
        );

        // The rejected attestation left nothing behind.
        let attestations = client.get_attestations(&target);
        assert_eq!(attestations.len(), 1);
        assert_eq!(attestations.get(0).unwrap().attester, alice);
    }

    #[test]
    fn the_number_of_attestations_per_registration_is_bounded() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);

        for i in 0..MAX_ATTESTATIONS_PER_CONTRACT {
            client.attest(
                &Address::generate(&env),
                &target,
                &String::from_str(&env, "audited"),
            );
            // Keep labels distinct from the counter for clarity if it ever fails.
            let _ = i;
        }
        assert_eq!(
            client.get_attestations(&target).len(),
            MAX_ATTESTATIONS_PER_CONTRACT
        );

        // The next distinct attester is refused: the list cannot grow without
        // bound, so a reader's cost stays fixed.
        let overflow = Address::generate(&env);
        assert_eq!(
            client.try_attest(&overflow, &target, &String::from_str(&env, "audited")),
            Err(Ok(RegistryError::InvalidAttestation)),
        );
        assert_eq!(
            client.get_attestations(&target).len(),
            MAX_ATTESTATIONS_PER_CONTRACT
        );

        // An existing attester can still revise their own label at the cap,
        // since that replaces rather than appends.
        let first = client.get_attestations(&target).get(0).unwrap().attester;
        client.attest(&first, &target, &String::from_str(&env, "revised"));
        assert_eq!(
            client.get_attestations(&target).len(),
            MAX_ATTESTATIONS_PER_CONTRACT
        );

        // And revoking frees a slot again.
        client.revoke_attestation(&first, &target);
        client.attest(&overflow, &target, &String::from_str(&env, "audited"));
        assert_eq!(
            client.get_attestations(&target).len(),
            MAX_ATTESTATIONS_PER_CONTRACT
        );
    }

    #[test]
    fn attestations_are_scoped_to_one_registration() {
        let (env, client, _admin) = setup();
        let alice = Address::generate(&env);
        let first = register_for(&env, &client, &alice);
        let second = register_for(&env, &client, &alice);

        client.attest(&alice, &first, &String::from_str(&env, "audited"));
        client.attest(&alice, &second, &String::from_str(&env, "audited"));

        // Same attester, two registrations, one entry each.
        assert_eq!(client.get_attestations(&first).len(), 1);
        assert_eq!(client.get_attestations(&second).len(), 1);

        client.revoke_attestation(&alice, &first);
        assert_eq!(client.get_attestations(&first).len(), 0);
        // Revoking on one registration leaves the other alone.
        assert_eq!(client.get_attestations(&second).len(), 1);
    }

    #[test]
    fn a_registration_with_no_attestations_reports_an_empty_list() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        assert_eq!(client.get_attestations(&target).len(), 0);

        // Unregistered addresses read as empty too, mirroring `get_tags`.
        assert_eq!(client.get_attestations(&Address::generate(&env)).len(), 0);
    }

    #[test]
    fn attesting_does_not_affect_governance_only_verification() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);
        let bob = Address::generate(&env);

        // Attestation is not verification, in either direction.
        client.attest(&alice, &target, &String::from_str(&env, "audited"));
        client.attest(&bob, &target, &String::from_str(&env, "audited"));
        assert!(!client.is_verified(&target));
        assert!(!client.get_reputation(&target).verified);

        // Verified statistics do not move either: attestations are not an
        // input to the verified signal.
        let stats = client.get_registry_stats();
        assert_eq!(stats.verified_count, 0);

        // Only governance can set it, and it still goes through the proposal
        // flow rather than being implied by the attestations.
        let pid = client.propose_set_verified(&admin, &target, &true);
        pass_proposal(&env, &client, &admin, pid);
        assert!(client.is_verified(&target));
        assert_eq!(client.get_registry_stats().verified_count, 1);
        assert_eq!(client.get_attestations(&target).len(), 2);
    }

    #[test]
    fn attesting_does_not_grant_verification_or_privilege_to_the_attester() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));

        // The attester gained nothing: still not verified, and still not an
        // admin, so it cannot propose governance actions.
        assert!(!client.is_verified(&target));
        assert!(!client.get_admins().contains(&alice));
        assert_eq!(
            client.try_propose_set_verified(&alice, &target, &true),
            Err(Ok(RegistryError::NotAdmin)),
        );

        // And it is not the registration's owner, so owner-gated actions
        // remain closed to it.
        assert_ne!(alice, owner);
        assert_eq!(
            client.try_update_metadata(
                &alice,
                &target,
                &String::from_str(&env, "x"),
                &String::from_str(&env, "y")
            ),
            Err(Ok(RegistryError::NotOwner)),
        );
    }

    #[test]
    fn deregistering_removes_the_registrations_attestations() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let alice = Address::generate(&env);

        client.attest(&alice, &target, &String::from_str(&env, "audited"));
        assert_eq!(client.get_attestations(&target).len(), 1);

        client.deactivate(&owner, &target);
        client.deregister(&owner, &target);

        // Opinions about a registration that no longer exists are cleared, so
        // a later re-registration does not inherit them.
        assert!(!client.is_registered(&target));
        assert_eq!(client.get_attestations(&target).len(), 0);

        let fresh = register_for(&env, &client, &owner);
        assert_eq!(client.get_attestations(&fresh).len(), 0);
    }

    // ── Deregistration, pruning & counters ──────────────────────────────────

    #[test]
    fn deregister_removes_every_index_reference_and_decrements_the_live_count() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

        assert_eq!(client.get_contract_count(), 1);
        assert_eq!(client.get_total_registered(), 1);

        client.deactivate(&owner, &target);
        client.deregister(&owner, &target);

        // The entry is gone and the address may be re-registered.
        assert!(!client.is_registered(&target));
        assert_eq!(client.get_contract_count(), 0);
        // Lifetime total is untouched.
        assert_eq!(client.get_total_registered(), 1);
        assert_eq!(client.get_active_contract_count(), 0);

        // No index reference remains: global, owner, and both categories.
        assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
        assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::DeFi, &0, &10)
                .len(),
            0
        );
        assert_eq!(
            client
                .get_active_contracts_by_category(&Category::Oracle, &0, &10)
                .len(),
            0
        );
        assert_eq!(client.get_categories(&target).len(), 0);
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

        advance_ledger(&env, SLASH_LOCK_LEDGERS.max(UNBONDING_LEDGERS));
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target);
        client.deregister(&owner, &target);

        assert_eq!(client.get_slashes(&target).len(), 1);
        assert_solvency(&env, &client, &token_id);
    }

    // ── respond_to_slash ───────────────────────────────────────────────────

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
    fn respond_to_slash_requires_registered_contract() {
        let (env, client, _admin, _token_id, _treasury) = setup_staking();
        let unregistered = Address::generate(&env);
        let owner = Address::generate(&env);
        let response = String::from_str(&env, "No such contract");

        assert_eq!(
            client.try_respond_to_slash(&owner, &unregistered, &0, &response),
            Err(Ok(RegistryError::ContractNotFound))
        );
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
        advance_ledger(&env, SLASH_LOCK_LEDGERS.max(UNBONDING_LEDGERS));
        withdraw_and_assert_solvency(&env, &client, &token_id, &owner, &target);
        client.deregister(&owner, &target);

        let slashes = client.get_slashes(&target);
        assert_eq!(slashes.len(), 1);
        assert_eq!(slashes.get(0).unwrap().response, Some(response));
        assert_solvency(&env, &client, &token_id);
    }

    // ── Category pruning ────────────────────────────────────────────────────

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

    #[test]
    fn contract_count_is_live_and_total_registered_is_lifetime() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let first = register_in(&env, &client, &owner, &[Category::Dao]);
        let _second = register_in(&env, &client, &owner, &[Category::Dao]);

        assert_eq!(client.get_contract_count(), 2);
        assert_eq!(client.get_total_registered(), 2);
        assert_eq!(client.get_active_contract_count(), 2);

        client.deactivate(&owner, &first);
        // Deactivation is not deregistration: the live total still counts it,
        // only the active figure drops.
        assert_eq!(client.get_contract_count(), 2);
        assert_eq!(client.get_total_registered(), 2);
        assert_eq!(client.get_active_contract_count(), 1);

        client.deregister(&owner, &first);
        assert_eq!(client.get_contract_count(), 1);
        assert_eq!(client.get_total_registered(), 2);
        assert_eq!(client.get_active_contract_count(), 1);
    }

    // ── set_superseded_by ───────────────────────────────────────────────────

    #[test]
    fn owner_can_set_superseded_by_and_profile_surfaces_it() {
        let (env, client, _admin) = setup();
        let (owner, old) = register_sample(&env, &client);
        let new_contract = register_for(&env, &client, &owner);

        client.set_superseded_by(&owner, &old, &new_contract);

        let profile = client.get_contract_profile(&old);
        assert_eq!(profile.superseded_by, Some(new_contract));
    }

    #[test]
    fn set_superseded_by_rejects_unregistered_replacement() {
        let (env, client, _admin) = setup();
        let (owner, old) = register_sample(&env, &client);
        let ghost = Address::generate(&env);

        assert_eq!(
            client.try_set_superseded_by(&owner, &old, &ghost),
            Err(Ok(RegistryError::ContractNotFound))
        );
    }

    #[test]
    fn set_superseded_by_is_owner_only() {
        let (env, client, _admin) = setup();
        let (owner, old) = register_sample(&env, &client);
        let new_contract = register_for(&env, &client, &owner);
        let stranger = Address::generate(&env);

        assert_eq!(
            client.try_set_superseded_by(&stranger, &old, &new_contract),
            Err(Ok(RegistryError::NotOwner))
        );
    }

    #[test]
    fn superseded_by_is_none_by_default() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        assert_eq!(client.get_contract_profile(&target).superseded_by, None);
    }

    // ── Governance hardening (#40, #41, #42, #43) ───────────────────────────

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
    fn remove_admin_breaching_min_admins_is_refused() {
        let env = Env::default();
        env.mock_all_auths();
        let a1 = Address::generate(&env);
        let a2 = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&a1,));
        let client = LuminaRegistryClient::new(&env, &contract_id);

        // Add second admin a2 so we have 2 admins with threshold 1
        let add_a2 = client.propose_add_admin(&a1, &a2);
        pass_proposal(&env, &client, &a1, add_a2);
        assert_eq!(client.get_admins().len(), 2);
        assert_eq!(client.get_threshold(), 1);

        // Now propose removing a2. If executed, admin set would shrink to 1 (< MIN_ADMINS)
        let pid = client.propose_remove_admin(&a1, &a2);
        client.approve_proposal(&a1, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        let res = client.try_execute_proposal(&a1, &pid);
        assert_eq!(res, Err(Ok(RegistryError::AdminSetTooSmall)));
    }

    // Issue 3: Prevent adding an admin that is already in the set (#41)
    #[test]
    fn propose_add_admin_rejects_existing_admin() {
        let (_env, client, a1, _a2, _a3) = setup_multisig();
        let res = client.try_propose_add_admin(&a1, &a1);
        assert_eq!(res, Err(Ok(RegistryError::AlreadyAdmin)));
    }

    #[test]
    fn propose_remove_admin_rejects_non_admin() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let stranger = Address::generate(&env);
        let res = client.try_propose_remove_admin(&a1, &stranger);
        assert_eq!(res, Err(Ok(RegistryError::AdminNotFound)));
    }

    // ── Dedicated error-path tests (#284, #285, #286, #287) ─────────────────

    // Issue #285: AdminSetTooSmall — raised when execute_proposal would shrink
    // the admin set below MIN_ADMINS.
    #[test]
    fn admin_set_too_small_error_on_execute() {
        let env = Env::default();
        env.mock_all_auths();
        let a1 = Address::generate(&env);
        let a2 = Address::generate(&env);
        let contract_id = env.register(LuminaRegistry, (&a1,));
        let client = LuminaRegistryClient::new(&env, &contract_id);

        // Add a2 so we have exactly MIN_ADMINS (2) with threshold 1.
        let add_a2 = client.propose_add_admin(&a1, &a2);
        pass_proposal(&env, &client, &a1, add_a2);
        assert_eq!(client.get_admins().len(), 2);

        // Propose removing a2 — would leave 1 admin, violating MIN_ADMINS.
        let pid = client.propose_remove_admin(&a1, &a2);
        client.approve_proposal(&a1, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        let res = client.try_execute_proposal(&a1, &pid);
        assert_eq!(res, Err(Ok(RegistryError::AdminSetTooSmall)));
    }

    // Issue #284: OverlappingAddress — raised when propose_configure_staking
    // receives a token or treasury address that is already a registered contract.
    #[test]
    fn overlapping_address_error_when_token_is_registered_contract() {
        let (env, client, admin) = setup();
        // Register a contract and then try to use it as a staking token.
        let (_owner, registered) = register_sample(&env, &client);
        let treasury = Address::generate(&env);
        let res = client.try_propose_configure_staking(&admin, &registered, &treasury);
        assert_eq!(res, Err(Ok(RegistryError::OverlappingAddress)));
    }

    #[test]
    fn overlapping_address_error_when_treasury_is_registered_contract() {
        let (env, client, admin) = setup();
        // Register a contract and then try to use it as the treasury.
        let (_owner, registered) = register_sample(&env, &client);
        let issuer = Address::generate(&env);
        let token_id = env.register_stellar_asset_contract_v2(issuer).address();
        let res = client.try_propose_configure_staking(&admin, &token_id, &registered);
        assert_eq!(res, Err(Ok(RegistryError::OverlappingAddress)));
    }

    // Issue #286: AlreadyAdmin — raised when propose_add_admin receives an
    // address that is already in the admin set.
    #[test]
    fn already_admin_error_when_adding_existing_admin() {
        let (_env, client, admin) = setup();
        // `admin` is already in the set; trying to add them again must fail.
        let res = client.try_propose_add_admin(&admin, &admin);
        assert_eq!(res, Err(Ok(RegistryError::AlreadyAdmin)));
    }

    // Issue #287: AdminNotFound — raised when propose_remove_admin receives an
    // address that is not currently in the admin set.
    #[test]
    fn admin_not_found_error_when_removing_non_admin() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);
        let res = client.try_propose_remove_admin(&admin, &stranger);
        assert_eq!(res, Err(Ok(RegistryError::AdminNotFound)));
    }

    // Issue 1: Reject proposals for actions that are already true (#43)
    #[test]
    fn propose_change_threshold_rejects_current_threshold() {
        let (_env, client, a1, _a2, _a3) = setup_multisig();
        let current_threshold = client.get_threshold();
        let res = client.try_propose_change_threshold(&a1, &current_threshold);
        assert_eq!(res, Err(Ok(RegistryError::ThresholdAlreadySet)));
    }

    #[test]
    fn propose_set_verified_rejects_noop() {
        let (env, client, a1, _a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);

        // Target is initially unverified (false). Proposing false should fail.
        assert!(!client.is_verified(&target));
        let res_false = client.try_propose_set_verified(&a1, &target, &false);
        assert_eq!(res_false, Err(Ok(RegistryError::AlreadyVerified)));

        // Propose true and execute it
        let pid = client.propose_set_verified(&a1, &target, &true);
        client.approve_proposal(&a1, &pid);
        let a2 = client.get_admins().get(1).unwrap();
        client.approve_proposal(&a2, &pid);
        advance_ledger(&env, TIMELOCK_LEDGERS);
        client.execute_proposal(&a1, &pid);
        assert!(client.is_verified(&target));

        // Now that it is verified, proposing true should fail.
        let res_true = client.try_propose_set_verified(&a1, &target, &true);
        assert_eq!(res_true, Err(Ok(RegistryError::AlreadyVerified)));
    }

    #[test]
    fn propose_configure_staking_rejects_noop() {
        let (env, client, admin) = setup();
        // Must be a real SEP-41 token: `execute_proposal` validates this by
        // calling `decimals()` on it, which a plain generated address fails.
        let issuer = Address::generate(&env);
        let token_id = env.register_stellar_asset_contract_v2(issuer).address();
        let treasury = Address::generate(&env);

        let pid = client.propose_configure_staking(&admin, &token_id, &treasury);
        pass_proposal(&env, &client, &admin, pid);

        // Staking is now configured with token_id and treasury. Proposing identical config must fail.
        let res = client.try_propose_configure_staking(&admin, &token_id, &treasury);
        assert_eq!(res, Err(Ok(RegistryError::StakingAlreadyConfigured)));
    }

    // Issue 2: Emit an event when a proposal's approvals change the ready state (#42)
    #[test]
    fn proposal_approved_and_ready_events_include_extended_state() {
        let (env, client, a1, a2, _a3) = setup_multisig();
        let (_owner, target) = register_sample(&env, &client);
        let pid = client.propose_deactivate(&a1, &target);

        // Approve by a1 (approval count = 1, threshold = 2). Does not reach threshold yet.
        client.approve_proposal(&a1, &pid);

        // Check proposal_approved event
        let approved_topic = Symbol::new(&env, "proposal_approved");
        let mut approved_events = Vec::new(&env);
        for (_emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(&env, &t).ok());
            if first == Some(approved_topic.clone()) {
                approved_events.push_back(data);
            }
        }
        assert_eq!(approved_events.len(), 1);
        let (ev_pid, ev_admin, ev_approvals, ev_threshold): (u32, Address, u32, u32) =
            approved_events.get(0).unwrap().into_val(&env);
        assert_eq!(ev_pid, pid);
        assert_eq!(ev_admin, a1);
        assert_eq!(ev_approvals, 1);
        assert_eq!(ev_threshold, 2);

        // Now second approval by a2 triggers threshold (ready)
        client.approve_proposal(&a2, &pid);

        let ready_topic = Symbol::new(&env, "proposal_ready");
        let mut ready_events = Vec::new(&env);
        for (_emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(&env, &t).ok());
            if first == Some(ready_topic.clone()) {
                ready_events.push_back(data);
            }
        }
        assert_eq!(ready_events.len(), 1);
        let (r_pid, ready_at, executable_from): (u32, u32, u32) =
            ready_events.get(0).unwrap().into_val(&env);
        assert_eq!(r_pid, pid);
        assert_eq!(executable_from, ready_at + TIMELOCK_LEDGERS);
    }

    #[test]
    fn active_contract_count_and_category_count_match_pagination_walk() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);

        // Initially 0
        assert_eq!(client.get_active_contract_count(), 0);
        assert_eq!(client.get_active_category_count(&Category::DeFi), 0);
        assert_eq!(client.get_active_category_count(&Category::Gaming), 0);
        assert_eq!(client.get_active_category_count(&Category::Dao), 0);

        // Register 2 in DeFi, 1 in Gaming, 1 in both DeFi and Gaming
        let defi1 = register_in(&env, &client, &owner, &[Category::DeFi]);
        let defi2 = register_in(&env, &client, &owner, &[Category::DeFi]);
        let _game1 = register_in(&env, &client, &owner, &[Category::Gaming]);
        let both = register_in(&env, &client, &owner, &[Category::DeFi, Category::Gaming]);

        assert_eq!(client.get_active_contract_count(), 4);
        assert_eq!(client.get_active_category_count(&Category::DeFi), 3);
        assert_eq!(client.get_active_category_count(&Category::Gaming), 2);
        assert_eq!(client.get_active_category_count(&Category::Dao), 0);

        // Verify counts match full pagination walks
        let mut walked_active = 0u32;
        let mut offset = 0u32;
        let limit = 2u32;
        loop {
            let page = client.get_active_contracts(&offset, &limit);
            if page.is_empty() {
                break;
            }
            walked_active += page.len();
            offset += limit;
        }
        assert_eq!(client.get_active_contract_count(), walked_active);

        let mut walked_defi = 0u32;
        offset = 0;
        loop {
            let page = client.get_active_contracts_by_category(&Category::DeFi, &offset, &limit);
            if page.is_empty() {
                break;
            }
            walked_defi += page.len();
            offset += limit;
        }
        assert_eq!(
            client.get_active_category_count(&Category::DeFi),
            walked_defi
        );

        // Deactivate one DeFi contract (defi1)
        client.deactivate(&owner, &defi1);

        assert_eq!(client.get_active_contract_count(), 3);
        assert_eq!(client.get_active_category_count(&Category::DeFi), 2);
        assert_eq!(client.get_active_category_count(&Category::Gaming), 2);
        assert_eq!(client.get_active_category_count(&Category::Dao), 0);

        // Deactivate the contract in both (both)
        client.deactivate(&owner, &both);

        assert_eq!(client.get_active_contract_count(), 2);
        assert_eq!(client.get_active_category_count(&Category::DeFi), 1);
        assert_eq!(client.get_active_category_count(&Category::Gaming), 1);

        // Verify full pagination walks again
        let all_active = client.get_active_contracts(&0, &100);
        assert_eq!(client.get_active_contract_count(), all_active.len());

        let defi_active = client.get_active_contracts_by_category(&Category::DeFi, &0, &100);
        assert_eq!(
            client.get_active_category_count(&Category::DeFi),
            defi_active.len()
        );

        let gaming_active = client.get_active_contracts_by_category(&Category::Gaming, &0, &100);
        assert_eq!(
            client.get_active_category_count(&Category::Gaming),
            gaming_active.len()
        );

        // Deregister defi1
        client.deregister(&owner, &defi1);
        assert_eq!(client.get_active_contract_count(), 2);
        assert_eq!(client.get_active_category_count(&Category::DeFi), 1);
        assert!(client.is_registered(&defi2));
    }

    // ── Issue #56: negative auth coverage for every state-changing entrypoint ──
    //
    // A missing `require_auth()` is the highest-severity bug this contract can
    // have, and it is invisible to any test that uses `mock_all_auths` — that
    // helper approves *any* address's authorization, including one the
    // contract never actually asked to authorize, so a dropped
    // `require_auth()` call would not fail a single test above this section.
    //
    // Each test below signs the call as a real, wrong address (never the
    // address the entrypoint's own `require_auth()` checks) via the exact
    // `MockAuth`/`MockAuthInvoke` pattern already used above for
    // `update_metadata`, `propose_admin_transfer` and `upgrade`, and asserts the
    // call panics with `Error(Auth, InvalidAction)`. Removing the
    // corresponding `require_auth()` call from `lib.rs` makes the matching
    // test below pass auth and fail on the `should_panic` expectation instead
    // (or run to completion), which is exactly the regression this section
    // exists to catch.

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn constructor_without_bootstrap_admin_signature_panics() {
        let env = Env::default();
        let bootstrap_admin = Address::generate(&env);
        let stranger = Address::generate(&env);
        let contract_id = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &contract_id,
                fn_name: "__constructor",
                args: (bootstrap_admin.clone(),).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        env.register_at(&contract_id, LuminaRegistry, (&bootstrap_admin,));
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
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_batch_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let mut actions = Vec::new(&env);
        actions.push_back(ProposalAction::SetRegistrationFee(1));
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_batch",
                args: (admin.clone(), actions.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_batch(&admin, &actions);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_deactivate_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_deactivate",
                args: (admin.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_deactivate(&admin, &target);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_add_admin_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let new_admin = Address::generate(&env);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_add_admin",
                args: (admin.clone(), new_admin.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_add_admin(&admin, &new_admin);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_remove_admin_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let other = Address::generate(&env);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_remove_admin",
                args: (admin.clone(), other.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_remove_admin(&admin, &other);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_change_threshold_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_change_threshold",
                args: (admin.clone(), 1u32).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_change_threshold(&admin, &1);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_upgrade_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let new_wasm_hash = BytesN::from_array(&env, &[7u8; 32]);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_upgrade",
                args: (admin.clone(), new_wasm_hash.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_upgrade(&admin, &new_wasm_hash);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_configure_staking_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let token = Address::generate(&env);
        let treasury = Address::generate(&env);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_configure_staking",
                args: (admin.clone(), token.clone(), treasury.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_configure_staking(&admin, &token, &treasury);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_set_verified_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_set_verified",
                args: (admin.clone(), target.clone(), true).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_set_verified(&admin, &target, &true);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_slash_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let reason = String::from_str(&env, "test");
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_slash",
                args: (admin.clone(), target.clone(), 100i128, reason.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_slash(&admin, &target, &100, &reason);
    }

    /// Regression: #314 — only an admin may create this governance proposal.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_set_allowlist_enabled_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_set_allowlist_enabled",
                args: (admin.clone(), true).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_set_allowlist_enabled(&admin, &true);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_set_allowlisted_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let owner = Address::generate(&env);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_set_allowlisted",
                args: (admin.clone(), owner.clone(), true).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_set_allowlisted(&admin, &owner, &true);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_set_rate_limit_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_set_rate_limit",
                args: (admin.clone(), 10u32, 100u32).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_set_rate_limit(&admin, &10, &100);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_set_registration_fee_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_set_registration_fee",
                args: (admin.clone(), 100i128).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_set_registration_fee(&admin, &100);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_configure_minimum_stake_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_configure_minimum_stake",
                args: (admin.clone(), 100i128).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_configure_minimum_stake(&admin, &100);
    }

    /// Regression: #321 — a non-admin cannot authorize a treasury withdrawal proposal.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn propose_withdraw_from_treasury_without_proposer_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_withdraw_from_treasury",
                args: (admin.clone(), 100i128).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.propose_withdraw_from_treasury(&admin, &100);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn approve_proposal_without_admin_signature_panics() {
        let (env, client, admin) = setup();
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "approve_proposal",
                args: (admin.clone(), 0u32).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.approve_proposal(&admin, &0);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn deactivate_without_caller_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "deactivate",
                args: (owner.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.deactivate(&owner, &target);
    }

    // Issue #304: deregister has a negative authorization test.
    // owner.require_auth() is the first statement, so it fires before any
    // state checks. A stranger signing on behalf of the owner must panic
    // with Error(Auth, InvalidAction).
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn deregister_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "deregister",
                args: (owner.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.deregister(&owner, &target);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn register_contract_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);
        let name = String::from_str(&env, "Test Contract");
        let description = String::from_str(&env, "A test contract");
        let categories = default_cats(&env);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "register_contract",
                args: (
                    owner.clone(),
                    target.clone(),
                    name.clone(),
                    description.clone(),
                    categories.clone(),
                )
                    .into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.register_contract(&owner, &target, &name, &description, &categories);
    }

    /// Regression: #325 — batch registration requires every named owner signature.
    /// Regression: #329 — `set_all_contracts_index` rewrites the global index
    /// but is an internal helper, not an exported entrypoint. The only external
    /// path to it is an authenticated registration, so sign as a stranger while
    /// naming the real owner as the caller and assert the auth failure.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn set_all_contracts_index_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);
        let stranger = Address::generate(&env);
        let name = String::from_str(&env, "Unsigned Index Write");
        let description = String::from_str(&env, "Unsigned Index Write");
        let categories = default_cats(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "register_contract",
                args: (
                    owner.clone(),
                    target.clone(),
                    name.clone(),
                    description.clone(),
                    categories.clone(),
                )
                    .into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.register_contract(&owner, &target, &name, &description, &categories);
    }

    /// Regression: #329 — keep the index helper out of the on-chain interface.
    /// An unauthenticated call can therefore never reach it directly.
    #[test]
    fn set_all_contracts_index_is_internal_only() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = std::fs::read_to_string(manifest_dir.join("src/lib.rs"))
            .expect("registry source must be readable");
        let internal_marker = source
            .find("// ─── Internal helpers")
            .expect("internal helpers marker");
        let helper = source
            .find("pub fn set_all_contracts_index(")
            .expect("index helper definition");
        assert!(
            helper > internal_marker,
            "set_all_contracts_index must stay in the internal impl block"
        );
        let interface = std::fs::read_to_string(manifest_dir.join("interface.snap"))
            .expect("interface snapshot must be readable");
        assert!(
            !interface.contains("set_all_contracts_index"),
            "the index helper must never be exported as a contract entrypoint"
        );
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn register_contracts_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);
        let entries = {
            let mut v = Vec::new(&env);
            v.push_back(RegistrationEntry {
                contract_id: target,
                name: String::from_str(&env, "Test Contract"),
                description: String::from_str(&env, "A test contract"),
                categories: default_cats(&env),
            });
            v
        };
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "register_contracts",
                args: (owner.clone(), entries.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.register_contracts(&owner, &entries);
    }

    /// Regression: #330 — category updates require the registered owner or manager.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn set_categories_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let categories = cats(&env, &[Category::Nft]);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "set_categories",
                args: (owner.clone(), target.clone(), categories.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.set_categories(&owner, &target, &categories);
    }

    #[test]
    fn set_tags_succeeds_with_real_owner_signature() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let mut tags = Vec::new(&env);
        tags.push_back(String::from_str(&env, "tag"));

        env.mock_auths(&[MockAuth {
            address: &owner,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "set_tags",
                args: (owner.clone(), target.clone(), tags.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.set_tags(&owner, &target, &tags);
        assert_single_auth(
            &env,
            &owner,
            &client.address,
            "set_tags",
            (owner.clone(), target.clone(), tags.clone()).into_val(&env),
            std::vec![],
        );
        assert_eq!(client.get_tags(&target), tags);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn set_tags_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let mut tags = Vec::new(&env);
        tags.push_back(String::from_str(&env, "tag"));
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "set_tags",
                args: (owner.clone(), target.clone(), tags.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.set_tags(&owner, &target, &tags);
    }

    /// Regression: #331 — a replacement pointer may only be set by the owner.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn set_superseded_by_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let (_other_owner, replacement) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "set_superseded_by",
                args: (owner.clone(), target.clone(), replacement.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.set_superseded_by(&owner, &target, &replacement);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn attest_without_attester_signature_panics() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let attester = Address::generate(&env);
        let label = String::from_str(&env, "trustworthy");
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "attest",
                args: (attester.clone(), target.clone(), label.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.attest(&attester, &target, &label);
    }

    /// Regression: #328 — only the attester may withdraw their own attestation.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn revoke_attestation_without_attester_signature_panics() {
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let attester = Address::generate(&env);
        let label = String::from_str(&env, "trustworthy");
        client.attest(&attester, &target, &label);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "revoke_attestation",
                args: (attester.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.revoke_attestation(&attester, &target);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn stake_without_owner_signature_panics() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_sample(&env, &client);
        mint(&env, &token_id, &owner, 1_000);
        let stranger = Address::generate(&env);
        let amount = 400i128;

        env.mock_auths(&[
            MockAuth {
                address: &stranger,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "stake",
                    args: (owner.clone(), target.clone(), amount).into_val(&env),
                    sub_invokes: &[],
                },
            },
            MockAuth {
                address: &owner,
                invoke: &MockAuthInvoke {
                    contract: &token_id,
                    fn_name: "transfer",
                    args: (owner.clone(), client.address.clone(), amount).into_val(&env),
                    sub_invokes: &[],
                },
            },
        ]);
        client.stake(&owner, &target, &amount);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn withdraw_stake_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "withdraw_stake",
                args: (owner.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.withdraw_stake(&owner, &target);
    }

    /// Regression: #327 — only the registration owner may respond to a slash.
    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn respond_to_slash_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let response = String::from_str(&env, "it was a mistake");
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "respond_to_slash",
                args: (owner.clone(), target.clone(), 0u32, response.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.respond_to_slash(&owner, &target, &0, &response);
    }

    #[test]
    #[should_panic(expected = "Error(Auth, InvalidAction)")]
    fn renew_without_owner_signature_panics() {
        let (env, client, _admin) = setup();
        let (owner, target) = register_sample(&env, &client);
        let stranger = Address::generate(&env);

        env.mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "renew",
                args: (owner.clone(), target.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        client.renew(&owner, &target);
    }

    // ── #280 #281 #282 #283: dedicated error-path tests ───────────────────

    #[test]
    fn test_invalid_attestation_empty_label() {
        // #282: InvalidAttestation — empty label
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let attester = Address::generate(&env);
        let result = client.try_attest(&attester, &target, &String::from_str(&env, ""));
        assert_eq!(result, Err(Ok(RegistryError::InvalidAttestation)));
    }

    #[test]
    fn test_attestation_not_found_on_revoke() {
        // #283: AttestationNotFound — revoking an attestation that doesn't exist
        let (env, client, _admin) = setup();
        let (_owner, target) = register_sample(&env, &client);
        let attester = Address::generate(&env);
        let result = client.try_revoke_attestation(&attester, &target);
        assert_eq!(result, Err(Ok(RegistryError::AttestationNotFound)));
    }

    // ── #277 #278 #279: dedicated error-path tests ──────────────────────

    // ── Error-path coverage: #292 #293 #294 #295 ────────────────────────────────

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

    // #295: StakeOverflow — the variant is defined (value 40) but no code path
    // currently raises it. This test documents the unreachable variant so that
    // future renumbering or removal is caught immediately.
    #[test]
    fn stake_overflow_variant_has_expected_discriminant() {
        // RegistryError is #[repr(u32)]; assert the stable integer value.
        assert_eq!(RegistryError::StakeOverflow as u32, 40);
    }

    #[test]
    fn minimum_stake_set_event_emits_expected_payload() {
        let (env, client, admin) = setup();
        let pid = client.propose_configure_minimum_stake(&admin, &500);
        client.approve_proposal(&admin, &pid);
        env.ledger()
            .with_mut(|l| l.sequence_number += TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &pid);

        let topic = Symbol::new(&env, "minimum_stake_set");
        let mut found = None;
        for (_emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(&env, &t).ok());
            if first == Some(topic.clone()) {
                found = Some(data);
            }
        }
        let (minimum,): (i128,) = found
            .expect("minimum_stake_set event emitted")
            .into_val(&env);
        assert_eq!(minimum, 500);
    }

    #[test]
    fn paused_set_event_emits_expected_payload() {
        let (env, client, admin) = setup();
        let pid = client.propose_set_paused(&admin, &true);
        client.approve_proposal(&admin, &pid);
        env.ledger()
            .with_mut(|l| l.sequence_number += TIMELOCK_LEDGERS);
        client.execute_proposal(&admin, &pid);

        let topic = Symbol::new(&env, "paused_set");
        let mut found = None;
        for (_emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(&env, &t).ok());
            if first == Some(topic.clone()) {
                found = Some(data);
            }
        }
        let (paused,): (bool,) = found.expect("paused_set event emitted").into_val(&env);
        assert!(paused);
    }

    #[test]
    fn superseded_by_event_emits_expected_payload() {
        let (env, client, _admin) = setup();
        let (owner, old) = register_sample(&env, &client);
        let new_contract = register_for(&env, &client, &owner);

        client.set_superseded_by(&owner, &old, &new_contract);

        let topic = Symbol::new(&env, "superseded_by");
        let mut found = None;
        for (_emitter, topics, data) in env.events().all().iter() {
            let first = topics
                .get(0)
                .and_then(|t| Symbol::try_from_val(&env, &t).ok());
            if first == Some(topic.clone()) {
                found = Some(data);
            }
        }
        let (ev_old, ev_new): (Address, Address) =
            found.expect("superseded_by event emitted").into_val(&env);
        assert_eq!(ev_old, old);
        assert_eq!(ev_new, new_contract);
    }

    // ── #431 / #432: deregister cleanup ─────────────────────────────────────

    fn register_fully_populated(
        env: &Env,
        client: &LuminaRegistryClient<'_>,
        admin: &Address,
        owner: &Address,
        contract_id: &Address,
        token_id: &Address,
    ) {
        let replacement = Address::generate(env);
        client.register_contract(
            owner,
            contract_id,
            &String::from_str(env, "Full"),
            &String::from_str(env, "Fully populated"),
            &default_cats(env),
        );
        client.register_contract(
            owner,
            &replacement,
            &String::from_str(env, "Replacement"),
            &String::from_str(env, "Replacement"),
            &default_cats(env),
        );
        client.set_tags(
            owner,
            contract_id,
            &Vec::from_array(env, [String::from_str(env, "tag1")]),
        );
        client.attest(owner, contract_id, &String::from_str(env, "audited"));
        client.update_metadata_uri(
            owner,
            contract_id,
            &Some(String::from_str(env, "ipfs://old-metadata")),
        );
        client.set_superseded_by(owner, contract_id, &replacement);
        mint(env, token_id, owner, 100);
        client.stake(owner, contract_id, &100);
        let pid = client.propose_slash(admin, contract_id, &10, &String::from_str(env, "reason"));
        pass_proposal(env, client, admin, pid);
        client.deactivate(owner, contract_id);
        advance_ledger(env, SLASH_LOCK_LEDGERS.max(UNBONDING_LEDGERS));
        client.withdraw_stake(owner, contract_id);
    }

    #[test]
    fn deregister_clears_metadata_uri_timestamp_and_expiry() {
        let (env, client, admin, token_id, _treasury) = setup_staking();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);
        register_fully_populated(&env, &client, &admin, &owner, &target, &token_id);

        client.deregister(&owner, &target);

        env.as_contract(&client.address, || {
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::Contract(target.clone())));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::MetadataUri(target.clone())));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::ContractTimestamp(target.clone())));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::Expiry(target.clone())));
        });

        // Re-register same address: stale URI/timestamp/expiry must not leak.
        client.register_contract(
            &owner,
            &target,
            &String::from_str(&env, "Fresh"),
            &String::from_str(&env, "Fresh registration"),
            &default_cats(&env),
        );
        let profile = client.get_contract_profile(&target);
        assert_eq!(profile.metadata_uri, None);
        assert_eq!(profile.registered_at_ts, env.ledger().timestamp());
    }

    #[test]
    fn deregister_removes_every_per_registration_key_except_slashes() {
        let (env, client, admin, token_id, _treasury) = setup_staking();
        let owner = Address::generate(&env);
        let target = Address::generate(&env);
        register_fully_populated(&env, &client, &admin, &owner, &target, &token_id);

        client.deregister(&owner, &target);

        env.as_contract(&client.address, || {
            let keys = [
                env.storage()
                    .persistent()
                    .has(&DataKey::Contract(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Stake(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Verified(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::WithdrawLockedUntil(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Categories(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Tags(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::SupersededBy(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Attestations(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::MetadataUri(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::ContractTimestamp(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Expiry(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::PendingOwner(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::Stakers(target.clone())),
                env.storage()
                    .persistent()
                    .has(&DataKey::StakeOf(target.clone(), owner.clone())),
            ];
            assert!(keys.iter().all(|present| !*present));
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::Slashes(target.clone())));
        });
    }

    // ── #433: StakeOverflow ─────────────────────────────────────────────────

    #[test]
    fn stake_returns_overflow_when_total_stake_would_exceed_i128() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_sample(&env, &client);
        mint(&env, &token_id, &owner, 10);

        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .set(&DataKey::Stake(target.clone()), &i128::MAX);
        });

        let before_owner = balance(&env, &token_id, &owner);
        let before_contract = balance(&env, &token_id, &client.address);
        let res = client.try_stake(&owner, &target, &1);
        assert_eq!(res, Err(Ok(RegistryError::StakeOverflow)));
        assert_eq!(client.get_stake(&target), i128::MAX);
        assert_eq!(balance(&env, &token_id, &owner), before_owner);
        assert_eq!(balance(&env, &token_id, &client.address), before_contract);
    }

    #[test]
    fn stake_returns_overflow_when_staker_balance_would_exceed_i128() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_sample(&env, &client);
        mint(&env, &token_id, &owner, 10);

        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .set(&DataKey::Stake(target.clone()), &0i128);
            env.storage()
                .persistent()
                .set(&DataKey::StakeOf(target.clone(), owner.clone()), &i128::MAX);
        });

        let res = client.try_stake(&owner, &target, &1);
        assert_eq!(res, Err(Ok(RegistryError::StakeOverflow)));
        assert_eq!(client.get_stake(&target), 0);
        let staker_stake = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<DataKey, i128>(&DataKey::StakeOf(target.clone(), owner.clone()))
                .unwrap_or(0)
        });
        assert_eq!(staker_stake, i128::MAX);
    }

    #[test]
    fn stake_returns_overflow_when_total_staked_counter_would_exceed_i128() {
        let (env, client, _admin, token_id, _treasury) = setup_staking();
        let (owner, target) = register_sample(&env, &client);
        mint(&env, &token_id, &owner, 10);

        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .set(&DataKey::TotalStaked, &i128::MAX);
        });

        let res = client.try_stake(&owner, &target, &1);
        assert_eq!(res, Err(Ok(RegistryError::StakeOverflow)));
        let total: i128 = env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .get(&DataKey::TotalStaked)
                .unwrap_or(0)
        });
        assert_eq!(total, i128::MAX);
        assert_eq!(client.get_stake(&target), 0);
    }

    // ── #434: MAX_CONTRACTS_PER_OWNER ───────────────────────────────────────

    #[test]
    fn register_contract_rejects_101st_registration_for_owner() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);

        for _ in 0..(MAX_CONTRACTS_PER_OWNER as usize) {
            let contract_id = Address::generate(&env);
            client.register_contract(
                &owner,
                &contract_id,
                &String::from_str(&env, "C"),
                &String::from_str(&env, "D"),
                &default_cats(&env),
            );
        }

        let overflow = Address::generate(&env);
        let res = client.try_register_contract(
            &owner,
            &overflow,
            &String::from_str(&env, "C"),
            &String::from_str(&env, "D"),
            &default_cats(&env),
        );
        assert_eq!(res, Err(Ok(RegistryError::InvalidInput)));
        assert!(!client.is_registered(&overflow));
    }

    #[test]
    fn register_contracts_rejects_batch_that_crosses_owner_cap() {
        let (env, client, _admin) = setup();
        let owner = Address::generate(&env);

        for _ in 0..(MAX_CONTRACTS_PER_OWNER as usize - 1) {
            let contract_id = Address::generate(&env);
            client.register_contract(
                &owner,
                &contract_id,
                &String::from_str(&env, "C"),
                &String::from_str(&env, "D"),
                &default_cats(&env),
            );
        }

        let a = Address::generate(&env);
        let b = Address::generate(&env);
        let entries = Vec::from_array(
            &env,
            [
                RegistrationEntry {
                    contract_id: a.clone(),
                    name: String::from_str(&env, "A"),
                    description: String::from_str(&env, "A"),
                    categories: default_cats(&env),
                },
                RegistrationEntry {
                    contract_id: b.clone(),
                    name: String::from_str(&env, "B"),
                    description: String::from_str(&env, "B"),
                    categories: default_cats(&env),
                },
            ],
        );

        let res = client.try_register_contracts(&owner, &entries);
        assert_eq!(res, Err(Ok(RegistryError::InvalidInput)));
        assert!(!client.is_registered(&a));
        assert!(!client.is_registered(&b));
        assert_eq!(
            client.get_contracts_by_owner(&owner, &0, &200).len(),
            MAX_CONTRACTS_PER_OWNER - 1
        );
    }
}
