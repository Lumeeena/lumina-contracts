# Changelog

All notable changes to the Lumina Registry contract will be documented in this file.

The format is based on [Keep a Changelog](https://keepadhangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## Version 8

### Behaviour Changes
- **Offset listings count active entries** -- `offset` and `limit` on `get_active_contracts`, `get_active_contract_ids`, `get_active_profiles`, `get_active_contracts_by_category` and the `*_page` views now count active registrations, not raw index positions. Advancing `offset` by `limit` no longer re-reads or skips entries.
- **Listing `limit` is capped** -- every listing view clamps `limit` to 100 (`MAX_PAGE_SIZE`) instead of trapping on large values.
- **Checks-effects-interactions in `register_contract` and `stake`** -- state is written before the fee or stake token transfer. The reentrancy guard is kept. A failed transfer rolls the transaction back.
- **`revoke_approval(admin, proposal_id)`** -- an admin can withdraw an approval until the proposal executes. If the weight drops below the threshold, readiness is reset. Emits `proposal_approval_revoked`.

### Interface Changes
- **Admin ownership transfers go through governance** -- `transfer_ownership` is removed. An admin reassigns a registration with `propose_admin_transfer`, then approval, the timelock and `execute_proposal`, like every other action on someone else's registration. The legacy `DataKey::Admin` slot no longer authorises anything (#435, #436).
- **`propose_migrate_category(proposer, from, to)`** -- proposes a category remap through governance, like the other `propose_*` entrypoints (#441).
- **Cursor listings** -- added `get_active_contracts_after`, `get_contracts_by_category_after` and `get_contracts_by_owner_after`. The cursor is the `contract_id` of the last entry returned, so a registration inserted mid-walk neither duplicates nor skips an entry. A cursor whose registration was deregistered ends the walk. The offset listings stay for one release and are deprecated (#26).

### Storage Changes
- **Proposals written before `Proposal.executor` existed decode again** -- adding that field made every proposal stored by version 7 trap in `get_proposal`, `approve_proposal` and `execute_proposal` after an upgrade. `load_proposal` now reads the missing field as `None`. No migration is needed.
- **Stake deposited before per-staker tracking can be withdrawn again** -- version 7 recorded only a registration's total stake, so after an upgrade `withdraw_stake` returned `InsufficientStake` and the tokens were stuck. That stake is now credited to the registration's current owner the first time `stake` or `withdraw_stake` runs on it.

---

## Version 7

### Interface Changes
- **Governance hardening** -- the admin set must keep at least `MIN_ADMINS` (2) members (`AdminSetTooSmall`), an admin cannot be added twice (`AlreadyAdmin`) or removed when absent (`AdminNotFound`), and proposals that would not change anything are rejected (`ThresholdAlreadySet`, `AlreadyVerified`, `StakingAlreadyConfigured`). Error codes 30 to 35 (#40, #41, #43).
- **Approval events carry the ready state** -- `proposal_approved` is now `(proposal_id, admin, approvals_len, threshold)` and `proposal_ready` is `(proposal_id, ready_at, executable_from)` (#42).

---

## Version 6

### Interface Changes
- **Third-party attestations** -- added `attest`, `revoke_attestation` and `get_attestations`, the `Attestation` type, and error codes `InvalidAttestation` (27) and `AttestationNotFound` (28). Each attester holds at most one attestation per registration (#91).
- **Renamed entrypoints** -- `propose_configure_registration_rate_limit` is now `propose_set_rate_limit`, and `get_active_contracts_by_categories` is now `get_contracts_by_categories`, because both names exceeded Soroban's 32-character limit.

### Storage Changes
- Added `DataKey::Attestations`.

---

## Version 5

### Interface Changes
- **Registration fee** -- added `propose_set_registration_fee` and `get_registration_fee`. The fee is charged in the stake token on each registration and sent to the treasury; zero disables it. Error code `InsufficientFee` (25) (#101).
- **Batch registration** -- added `register_contracts` and the `RegistrationEntry` type. A batch holds at most 100 entries and is atomic (#96).
- **Tags** -- added `set_tags` and `get_tags`: at most 10 tags per registration, each at most 16 characters. Error code `InvalidTags` (26) (#98).
- **Registry statistics** -- added `get_registry_stats` and the `RegistryStats` type, served from maintained counters (#99).

### Storage Changes
- Added `DataKey::RegistrationFee`, `Tags`, `TotalStaked` and `VerifiedCount`.

---

## Version 4

### Interface Changes
- **Enhanced `staking_configured` event** -- now emits `(prev_token, prev_treasury, token_id, treasury)` instead of just `(token_id, treasury)`, so a reconfiguration is distinguishable from the first configuration.

### Storage Changes
- **`DataKey::Stake` TTL handling** -- the per-registration stake entry is extended on every write (`stake`, `withdraw_stake`, slash) and on every read via `stake_of` (`get_stake`, `get_reputation`), using `STAKE_TTL_THRESHOLD` (~30 days) and `STAKE_TTL_EXTEND_TO` (~180 days). Previously nothing extended it, so an idle stake could be archived and read as zero while the tokens were still held. No layout change.
- Storage changes are backwards-compatible: new code can decode entries written by old code, and vice-versa, because variant names are preserved.

---

## Version 3

### Interface Changes
-  Added `propose_change_threshold` governance flow for modifying the admin threshold with timelock protection.
-  Enhanced `propose_configure_registration_rate_limit` with explicit rate limit window configuration.

### Storage Changes
-  Added `RegistrationRateWindow` and `RegistrationRateLimit` `DataKey` entries for per-owner rate limiting.
-  Added `TotalRegistered` counter surviving deregistration.

---

## Version 2

### Interface Changes
-  Initial registry-v2 migration with multi-admin governance.
-  Added `initialize` constructor flow and `__constructor` for new deployments.

### Storage Changes
-  Complete rewrite of storage schema with `registry-v2` compatibility layer.
-  Added `Admin`, `Admins`, `Threshold`, `ProposalCount` entries for governance.

---

## Version 1

### Interface Changes
-  Initial Lumina Registry contract deployment.
-  Basic contract registration, metadata, and discovery.

### Storage Changes
- Initial `DataKey` enum: `Admins`, `Threshold`, `ProposalCount`, `ContractCount`, `TotalRegistered`, `Contract`, `OwnerContracts`, `AllContracts`, `StakeToken`, `Treasury`, `Stake`, `Verified`, `Slashes`, `WithdrawLockedUntil`, `Categories`, `ByCategory`, `AllowlistEnabled`, `Allowlisted`, `RegistrationRateLimit`, `RegistrationRateWindow`, `Admin`.
