// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Registry events, one `#[contractevent]` type per topic.
//!
//! Every type uses `data_format = "vec"`, so the wire encoding matches the
//! tuples the registry published before the move to `#[contractevent]`:
//! topics are `[topic]` and data is the fields in declaration order. The
//! indexer and `EVENTS.md` depend on that shape, so do not reorder, retype or
//! rename a field here without updating those documents.

use soroban_sdk::{contractevent, Address, BytesN, String, Symbol, Vec};

use crate::Category;
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalBatch {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub action_count: u32,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalDeactivate {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub contract_id: Address,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalAdminTransfer {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub transfer: (Address, Address),
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalAddAdmin {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub admin: Address,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalRemoveAdmin {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub admin: Address,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalChangeThreshold {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub threshold: u32,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalUpgrade {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub wasm_hash: BytesN<32>,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalConfigureStaking {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub token: Address,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetVerified {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub contract_id: Address,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalMigrateCategory {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub categories: (Category, Category),
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSlash {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub slash: (Address, i128, String),
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetAllowlist {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub enabled: bool,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetAllowlisted {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub allowlisted: (Address, bool),
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalConfigureRateLimit {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub rate_limit: (u32, u32),
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetRegistrationFee {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub fee: i128,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetProposalDeposit {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub amount: i128,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalConfigureMinimumStake {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub minimum: i128,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalWithdrawFromTreasury {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub amount: i128,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetPaused {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub paused: bool,
}
#[contractevent(topics = ["proposal_proposed"], data_format = "vec")]
pub(crate) struct ProposalSetAdminWeight {
    pub proposal_id: u32,
    pub proposer: Address,
    pub kind: Symbol,
    pub admin: Address,
    pub weight: u32,
}

#[contractevent(topics = ["proposal_deposit_forfeited"], data_format = "vec")]
pub(crate) struct ProposalDepositForfeited {
    pub proposal_id: u32,
    pub treasury: Address,
    pub amount: i128,
}

#[contractevent(topics = ["proposal_deposit_refunded"], data_format = "vec")]
pub(crate) struct ProposalDepositRefunded {
    pub proposal_id: u32,
    pub proposer: Address,
    pub amount: i128,
}

#[contractevent(topics = ["proposal_approved"], data_format = "vec")]
pub(crate) struct ProposalApproved {
    pub proposal_id: u32,
    pub admin: Address,
    pub weight: u32,
    pub threshold: u32,
}

#[contractevent(topics = ["proposal_ready"], data_format = "vec")]
pub(crate) struct ProposalReady {
    pub proposal_id: u32,
    pub ready_at: u32,
    pub executable_from: u32,
}

#[contractevent(topics = ["proposal_executed"], data_format = "vec")]
pub(crate) struct ProposalExecuted {
    pub proposal_id: u32,
    pub current: u32,
    pub executor: Address,
}

#[contractevent(topics = ["contract_deactivated"], data_format = "vec")]
pub(crate) struct ContractDeactivated {
    pub contract_id: Address,
    pub caller: Address,
}

// Same topic as `ContractDeactivated`, for a deactivation made by a proposal.
#[contractevent(topics = ["contract_deactivated"], data_format = "vec")]
pub(crate) struct ContractDeactivatedByGovernance {
    pub contract_id: Address,
    pub caller: Symbol,
}

#[contractevent(topics = ["contract_deregistered"], data_format = "vec")]
pub(crate) struct ContractDeregistered {
    pub contract_id: Address,
    pub owner: Address,
}

#[contractevent(topics = ["contract_registered"], data_format = "vec")]
pub(crate) struct ContractRegistered {
    pub contract_id: Address,
    pub owner: Address,
    pub name: String,
    pub categories: Vec<Category>,
}

#[contractevent(topics = ["categories_updated"], data_format = "vec")]
pub(crate) struct CategoriesUpdated {
    pub contract_id: Address,
    pub owner: Address,
    pub categories: Vec<Category>,
}

#[contractevent(topics = ["tags_updated"], data_format = "vec")]
pub(crate) struct TagsUpdated {
    pub contract_id: Address,
    pub owner: Address,
    pub count: u32,
}

#[contractevent(topics = ["superseded_by"], data_format = "vec")]
pub(crate) struct SupersededBy {
    pub contract_id: Address,
    pub replacement: Address,
}

#[contractevent(topics = ["attestation_updated"], data_format = "vec")]
pub(crate) struct AttestationUpdated {
    pub contract_id: Address,
    pub attester: Address,
    pub recorded: String,
}

#[contractevent(topics = ["attestation_added"], data_format = "vec")]
pub(crate) struct AttestationAdded {
    pub contract_id: Address,
    pub attester: Address,
    pub label: String,
}

#[contractevent(topics = ["attestation_revoked"], data_format = "vec")]
pub(crate) struct AttestationRevoked {
    pub attester: Address,
    pub remaining: u32,
}

#[contractevent(topics = ["stake_crossed_minimum"], data_format = "vec")]
pub(crate) struct StakeCrossedMinimum {
    pub contract_id: Address,
    pub staked: i128,
    pub minimum: i128,
    pub direction: Symbol,
}

#[contractevent(topics = ["stake_deposited"], data_format = "vec")]
pub(crate) struct StakeDeposited {
    pub contract_id: Address,
    pub staker: Address,
    pub amount: i128,
    pub staked: i128,
}

#[contractevent(topics = ["stake_withdrawn"], data_format = "vec")]
pub(crate) struct StakeWithdrawn {
    pub contract_id: Address,
    pub staker: Address,
    pub staked: i128,
}

#[contractevent(topics = ["stake_slashed"], data_format = "vec")]
pub(crate) struct StakeSlashed {
    pub contract_id: Address,
    pub amount: i128,
    pub reason: String,
    pub treasury: Address,
}

#[contractevent(topics = ["slash_response_added"], data_format = "vec")]
pub(crate) struct SlashResponseAdded {
    pub contract_id: Address,
    pub slash_index: u32,
    pub owner: Address,
}

#[contractevent(topics = ["contract_expired"], data_format = "vec")]
pub(crate) struct ContractExpired {
    pub contract_id: Address,
    pub owner: Address,
    pub current_expiry: u32,
}

#[contractevent(topics = ["contract_renewed"], data_format = "vec")]
pub(crate) struct ContractRenewed {
    pub contract_id: Address,
    pub owner: Address,
    pub new_expiry: u32,
}

#[contractevent(topics = ["metadata_updated"], data_format = "vec")]
pub(crate) struct MetadataUpdated {
    pub contract_id: Address,
    pub owner: Address,
    pub name: String,
}

#[contractevent(topics = ["metadata_uri_updated"], data_format = "vec")]
pub(crate) struct MetadataUriUpdated {
    pub contract_id: Address,
    pub owner: Address,
}

#[contractevent(topics = ["ownership_transfer_proposed"], data_format = "vec")]
pub(crate) struct OwnershipTransferProposed {
    pub contract_id: Address,
    pub owner: Address,
    pub new_owner: Address,
}

#[contractevent(topics = ["ownership_transfer_canceled"], data_format = "vec")]
pub(crate) struct OwnershipTransferCanceled {
    pub contract_id: Address,
    pub owner: Address,
}

#[contractevent(topics = ["ownership_transferred"], data_format = "vec")]
pub(crate) struct OwnershipTransferred {
    pub contract_id: Address,
    pub previous_owner: Address,
    pub new_owner: Address,
}

#[contractevent(topics = ["registry_upgraded"], data_format = "vec")]
pub(crate) struct RegistryUpgraded {
    pub new_wasm_hash: BytesN<32>,
    pub version: u32,
}

#[contractevent(topics = ["admin_added"], data_format = "vec")]
pub(crate) struct AdminAdded {
    pub admin: Address,
}

#[contractevent(topics = ["admin_removed"], data_format = "vec")]
pub(crate) struct AdminRemoved {
    pub admin: Address,
}

#[contractevent(topics = ["admin_weight_set"], data_format = "vec")]
pub(crate) struct AdminWeightSet {
    pub admin: Address,
    pub weight: u32,
}

#[contractevent(topics = ["threshold_changed"], data_format = "vec")]
pub(crate) struct ThresholdChanged {
    pub threshold: u32,
}

#[contractevent(topics = ["staking_configured"], data_format = "vec")]
pub(crate) struct StakingConfigured {
    pub prev_token: Option<Address>,
    pub prev_treasury: Option<Address>,
    pub token: Address,
    pub treasury: Address,
}

#[contractevent(topics = ["verification_set"], data_format = "vec")]
pub(crate) struct VerificationSet {
    pub contract_id: Address,
    pub verified: bool,
}

#[contractevent(topics = ["allowlist_mode_changed"], data_format = "vec")]
pub(crate) struct AllowlistModeChanged {
    pub enabled: bool,
}

#[contractevent(topics = ["owner_allowlisted"], data_format = "vec")]
pub(crate) struct OwnerAllowlisted {
    pub owner: Address,
    pub allowed: bool,
}

#[contractevent(topics = ["registration_rate_limit_changed"], data_format = "vec")]
pub(crate) struct RegistrationRateLimitChanged {
    pub limit: u32,
    pub window: u32,
}

#[contractevent(topics = ["registration_fee_set"], data_format = "vec")]
pub(crate) struct RegistrationFeeSet {
    pub fee: i128,
}

#[contractevent(topics = ["proposal_deposit_set"], data_format = "vec")]
pub(crate) struct ProposalDepositSet {
    pub amount: i128,
}

#[contractevent(topics = ["minimum_stake_set"], data_format = "vec")]
pub(crate) struct MinimumStakeSet {
    pub minimum: i128,
}

#[contractevent(topics = ["treasury_withdrawn"], data_format = "vec")]
pub(crate) struct TreasuryWithdrawn {
    pub amount: i128,
}

#[contractevent(topics = ["category_migrated"], data_format = "vec")]
pub(crate) struct CategoryMigrated {
    pub from: Category,
    pub to: Category,
}

#[contractevent(topics = ["category_pruned"], data_format = "vec")]
pub(crate) struct CategoryPruned {
    pub category: Category,
    pub removed: u32,
}

#[contractevent(topics = ["all_contracts_pruned"], data_format = "vec")]
pub(crate) struct AllContractsPruned {
    pub removed: u32,
}

#[contractevent(topics = ["paused_set"], data_format = "vec")]
pub(crate) struct PausedSet {
    pub paused: bool,
}
