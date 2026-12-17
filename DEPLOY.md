# Deploying the Lumina Registry

Deploying the registry is optional — the rest of Lumina (indexer/GraphQL/frontend)
works without it. Deploy (or reuse the existing testnet deployment below) when
you want the indexer to discover contracts from a live on-chain manifest
instead of (or in addition to) a static `INDEXED_CONTRACT_IDS` list.

> **Incident in progress?** Go to the [emergency pause runbook](#emergency-pause-runbook).

## Already deployed on testnet

```
Contract ID: CAYUDQPV3RKPM3EXDFGI3457FV677JLUCJ4OLKWGCUBPRIHYKXK3WFAZ
Admin:       GBWKFFXZ5CJESIHP2EOID5IOXMF472RO5XOJ36X475D5LJGI3AF5R5KY
```

It has one demo entry (itself), registered to verify indexer discovery
end-to-end. Point `lumina-backend` at it directly — see that repo's README
for the `REGISTRY_CONTRACT_ID` / `REGISTRY_READ_ACCOUNT` env vars — or deploy
your own following the steps below.

## Deploying your own

### Prerequisites

- [Stellar CLI](https://developers.stellar.org/docs/tools/stellar-cli) (`stellar`, formerly `soroban`)
- A funded testnet identity

### CLI configuration

The CLI reads the network and contract id from config so they are not repeated
per command. Create `lumina-registry.toml` in the working directory (or set
`LUMINA_REGISTRY_CONFIG` to its path):


```bash
stellar keys generate lumina-deployer --network testnet --fund
```

### Build and deploy

```bash
stellar contract build
stellar contract deploy \
  --wasm target/wasm32v1-none/release/lumina_registry.wasm \
  --source lumina-deployer \
  --network testnet \
  --alias lumina-registry \
  -- --bootstrap_admin lumina-deployer
```

This prints the deployed contract's `C...` address — save it as `REGISTRY_CONTRACT_ID`.
If the deploy step fails with `HostError: Error(Storage, MissingValue)` /
"Wasm does not exist", that's just RPC propagation lag after the upload —
rerun the same `deploy` command a few seconds later; it skips re-uploading
and picks up from the create-contract step.

The registry is initialized atomically by `__constructor` as part of deployment.
The deploying identity must also authorize `bootstrap_admin`; there is no
uninitialized interval for a newly deployed registry.

### Bootstrap multi-sig governance

A new registry starts with one admin and a threshold of one so deployment only
requires one signer. That bootstrap admin can add the remaining admins through
the normal proposal flow, then propose a higher threshold. Until that higher
threshold proposal executes, the registry is effectively single-signer; use a
trusted bootstrap key and complete the transition promptly.

For each additional admin, propose, approve, wait for the timelock, then execute:

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- propose_add_admin \
  --proposer <current-admin-G...> \
  --new_admin <new-admin-G...>

stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- approve_proposal \
  --admin <current-admin-G...> --proposal_id <proposal-id>
# Wait TIMELOCK_LEDGERS (17,280 on network builds), then execute:
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- execute_proposal --proposal_id <proposal-id>
```

After adding the desired admins, propose `change_threshold`, have the required
admins approve it, wait out the timelock, and execute it:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- propose_change_threshold \
  --proposer <current-admin-G...> --new_threshold <threshold>
```

`initialize` remains in the interface for an already-deployed pre-constructor
instance that has not yet been initialized. New deployments use the constructor
flow above; calling `initialize` on them returns `AlreadyInitialized`.

### Registration policy

Registration remains permissionless by default: allowlist mode starts disabled,
and the rate limit starts at zero (disabled). Governance can enable allowlist
mode, add or remove owners from the allowlist, and configure a per-owner count
within a fixed ledger window. Each change uses the standard proposal, approval,
timelock, and execution flow. A zero rate limit disables rate limiting; a
nonzero limit requires a nonzero window. Owners who hit the configured cap
receive `RegistrationRateLimited`, and the counter resets when the window ends.
Windows must fit within the network's maximum persistent-entry TTL so the
counter cannot expire before its configured window.

The governance entrypoints are `propose_set_allowlist_enabled`,
`propose_set_allowlisted`, and `propose_set_rate_limit`.

### Register a contract for indexing

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- register_contract \
  --owner <owner-address-G...> \
  --contract_id <target-contract-C...> \
  --name "My Protocol" \
  --description "A DeFi protocol on Stellar" \
  --categories '["DeFi","Payments"]'
```

`categories` takes at least one of `DeFi`, `Nft`, `Gaming`, `Identity`,
`Infrastructure`, `Payments`, `Oracle`, `Dao`, `Other`. An empty list is
rejected with `NoCategories`; use `Other` if none of them fit. Duplicates are
collapsed, and a contract filed under several categories is discoverable under
each of them.

### Verify discovery works

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- get_active_contracts_after --limit 10
```

`get_active_contracts_after` takes an optional `--cursor <C...>` set to the
`contract_id` of the last entry the previous call returned; repeat until the
result is empty. It is stable if a registration is added mid-walk. The older
`get_active_contracts --offset 0 --limit 10` is deprecated and kept for one
release.

Or browse one category:

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- get_contracts_by_category_after --category DeFi --limit 10
```

### Refile an existing registration

Registrations created before the taxonomy existed carry no categories and so
appear in no category listing. Their owners can classify them in place, without
re-registering — this is also how you change categories later:

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- set_categories \
  --owner <owner-address-G...> \
  --contract_id <target-contract-C...> \
  --categories '["Infrastructure"]'
```

### Manage your registration

List everything one address has registered (deactivated entries included):

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- get_contracts_by_owner \
  --owner <owner-address-G...> --offset 0 --limit 10
```

Correct a name or description — only the registered owner can do this:

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- update_metadata \
  --owner <owner-address-G...> \
  --contract_id <target-contract-C...> \
  --name "My Protocol" \
  --description "An updated description"
```

Hand the registration to a new key — callable by the current owner or the
admin:

```bash
stellar contract invoke \
  --id lumina-registry \
  --source lumina-deployer \
  --network testnet \
  -- transfer_ownership \
  --caller <current-owner-G...> \
  --contract_id <target-contract-C...> \
  --new_owner <new-owner-G...>
```

## Staking, verification and slashing

Registration is free; stake is the optional signal on top of it. Nothing here
works until governance opens staking.

### Opening staking (governance, once)

Name the token stakes are denominated in and the treasury slashed stake goes to.
For native XLM, use the Stellar Asset Contract address for XLM on your network.

```bash
stellar contract invoke \
  --id lumina-registry --source lumina-deployer --network testnet \
  -- propose_configure_staking \
  --proposer <admin-G...> \
  --token <token-C...> \
  --treasury <treasury-G...>
```

That prints a proposal ID. Collect approvals up to the threshold, wait out the
timelock, then execute — the same three-step flow every privileged action uses:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- approve_proposal --admin <admin-G...> --proposal_id <id>
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- execute_proposal --proposal_id <id>
```

Whoever executes this decides where every future slash lands, which is exactly
why it is a proposal and not a setter.

### Posting a stake (registrant)

```bash
stellar contract invoke \
  --id lumina-registry --source lumina-deployer --network testnet \
  -- stake \
  --owner <owner-G...> \
  --contract_id <target-contract-C...> \
  --amount 1000000000
```

Amounts are in the token's own stroops-equivalent base units (7 decimals for
XLM, so `1000000000` is 100 XLM). Calling it again tops the stake up.

### Attesting or revoking verified status (governance)

```bash
stellar contract invoke \
  --id lumina-registry --source lumina-deployer --network testnet \
  -- propose_set_verified \
  --proposer <admin-G...> \
  --contract_id <target-contract-C...> \
  --verified true
```

Then approve and execute as above. There is no direct setter — a registrant
cannot verify themselves.

### Slashing (governance)

```bash
stellar contract invoke \
  --id lumina-registry --source lumina-deployer --network testnet \
  -- propose_slash \
  --proposer <admin-G...> \
  --contract_id <target-contract-C...> \
  --amount 250000000 \
  --reason "misreported contract metadata"
```

The reason is stored permanently and readable later via `get_slashes`. On
execution the amount moves to the treasury, and the registration's *remaining*
stake is frozen for `SLASH_LOCK_LEDGERS` (~24 h) — long enough for a follow-up
slash proposal to clear its own timelock.

A slash for more than the registration has staked passes governance but reverts
at execution with `InsufficientStake`; check `get_stake` before proposing.

A slash will also revert with `ContractBalanceInsufficient` if the registry's
real token balance is less than its tracked total — a sign of accounting drift
(fee-on-transfer token, rounding bug, or tokens moved directly out of the
contract).  Fee-on-transfer tokens are **not supported** as stake tokens.

### Reclaiming a stake (registrant)

Withdrawal requires **good standing**: you are the registered owner, the
registration is deactivated, and no slash has landed inside the lock window.

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- deactivate --caller <owner-G...> --contract_id <C...>
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- withdraw_stake --owner <owner-G...> --contract_id <C...>
```

It returns the full remaining balance in one go. `RegistrationActive` means you
have not deactivated; `StakeLocked` means a slash is still inside its window —
check `get_reputation`'s `withdraw_locked_until` against the current ledger.

### Reading reputation

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_reputation --contract_id <C...>
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_active_profiles --offset 0 --limit 10
```

`get_active_profiles` is `get_active_contracts` with each entry's stake and
verified status attached — one call for a discovery client that wants both.

## Emergency pause runbook

Pausing is a governance action, not an instant switch. It takes a proposal,
threshold approval and the full timelock.

### What pause blocks

| Entrypoint | While paused |
|---|---|
| `register_contract` | **Blocked** with `Paused` (error 45) |
| `set_categories` | **Blocked** with `Paused` (error 45) |
| Every other write, including `register_contracts`, `stake` and `withdraw_stake` | Allowed |
| Governance (`propose_*`, `approve_proposal`, `execute_proposal`) | Allowed, so the registry can be unpaused |
| Reads | Allowed |

Pause does **not** stop new registrations made through `register_contracts`, or
new stake deposits. Do not rely on it to contain an incident in those paths.
The per-entrypoint policy is tracked in
[#427](https://github.com/Lumeeena/lumina-contracts/issues/427).

### Timelock

Pause and unpause both wait `TIMELOCK_LEDGERS` (17,280 ledgers, roughly 24 to
29 hours at 5 to 6 seconds per ledger), counted from the ledger on which
approvals reach the threshold. There is no faster emergency path.

### Pause

Each `--source` must be the identity whose address is passed to that call,
because the registry requires that address to sign. If a
[proposal deposit](./GOVERNANCE_PLAYBOOK.md#7-proposal-deposit) is configured,
the proposer pays it.

```bash
# 1. Propose. Prints the proposal ID.
stellar contract invoke --id lumina-registry --network testnet --source <proposer-identity> \
  -- propose_set_paused --proposer <proposer-G...> --paused true

# 2. Repeat for each admin until the threshold is reached.
stellar contract invoke --id lumina-registry --network testnet --source <admin-identity> \
  -- approve_proposal --admin <admin-G...> --proposal_id <id>

# 3. Read ready_at. 4294967295 means the threshold has not been reached.
stellar contract invoke --id lumina-registry --network testnet --source <any-identity> \
  -- get_proposal --proposal_id <id>

# 4. At ledger ready_at + 17280 or later, execute.
stellar contract invoke --id lumina-registry --network testnet --source <executor-identity> \
  -- execute_proposal --executor <executor-G...> --proposal_id <id>

# 5. Confirm "paused": true.
stellar contract invoke --id lumina-registry --network testnet --source <any-identity> -- get_contract_config
```

### Unpause

Run the same five steps with `--paused false`, then confirm `"paused": false`.
It is a new proposal with its own approvals and timelock.

A ready proposal does not expire, and anyone can execute it once its timelock
has passed. Check for unexecuted pause or unpause proposals so that a stale one
does not reverse your decision later.

## Upgrading a live registry

A Soroban upgrade replaces the contract's **code** and keeps its **address and
storage**. Nothing has to be re-registered, and every `REGISTRY_CONTRACT_ID`
already configured downstream keeps working.

Changing the code is **governance-only**. There is no single-signer `upgrade`
entrypoint: an admin proposes, enough admins approve to reach the threshold, and
after the timelock anyone may execute. Check the current configuration first:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_threshold
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_admins
```

`get_admin` still answers (it falls back to the first admin), but the legacy
`DataKey::Admin` slot it may read is deprecated and grants no authority.

### 1. Check what is live now

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_version
```

### 2. Record the current wasm — this is your rollback target

```bash
stellar contract fetch --id lumina-registry --network testnet \
  --out-file rollback.wasm
sha256sum rollback.wasm   # macOS: shasum -a 256 rollback.wasm
```

Save that hash (and the wasm) somewhere durable *before* upgrading. Rolling back
is just another governance upgrade proposal to that hash — but only if you still
have it.

### 3. Build and upload the new wasm

```bash
stellar contract build
stellar contract upload \
  --wasm target/wasm32v1-none/release/lumina_registry.wasm \
  --source lumina-deployer \
  --network testnet
```

`upload` prints the new wasm hash. Verify it before submitting the upgrade —
the hash is over the exact bytes, so rebuild locally from the commit you intend
to ship and confirm the two agree:

```bash
stellar contract build
sha256sum target/wasm32v1-none/release/lumina_registry.wasm  # macOS: shasum -a 256
```

Build with `wasm32v1-none` (what `stellar contract build` uses). A
`wasm32-unknown-unknown` build of the same source produces different bytes and,
on current Rust, a module the Soroban host refuses to load — and an upgrade to
that hash behind the timelock cannot be recalled, so verify the hash before
proposing.

### 4. Canary: run the new wasm against copied state

Rollback exists but only works once you *notice* the problem — after the live
registry has already been swapped. A canary deploys the new wasm as a separate
instance seeded with representative state and lets you exercise it *before*
touching the live contract. See `UPGRADE_CANARY.md` for the full walkthrough;
the headline is:

```bash
# 1. Deploy a fresh instance from the new wasm hash
stellar contract deploy \
  --wasm-hash <hash-from-upload> \
  --source lumina-deployer --network testnet

# 2. Seed it with a representative subset of registrations and stakes
#    (copied from the live registry via get_active_contracts_after + get_stake)

# 3. Run the smoke suite against the canary
scripts/upgrade_canary_smoke.sh <canary-contract-id>
```

Only proceed to step 5 after the canary passes, and record the canary's
contract id and tx hash in the upgrade ticket so reviewers can audit it.

Treat a failing canary the same as a failing CI job: do not propose the
upgrade. If the canary passes and you still hit a problem on the live
registry, rollback follows the usual path (see "Rollback" below).

### 5. Propose, approve, and execute the upgrade

An upgrade is an ordinary governance proposal. Any admin proposes it:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- propose_upgrade \
  --proposer <admin-G...> \
  --new_wasm_hash <hash-from-upload>
```

`propose_upgrade` returns a proposal ID. Enough admins must approve to reach the
threshold (`get_threshold`); each approval is recorded once:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- approve_proposal \
  --admin <admin-G...> \
  --proposal_id <id>
```

Once the threshold is reached the proposal is *ready*, and after
`TIMELOCK_LEDGERS` (~24 h) anyone may execute it:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- execute_proposal --proposal_id <id>
```

The swap takes effect for the *next* invocation; the call that performs it runs
to completion under the old code and emits a `registry_upgraded` event carrying
the new hash and the version being replaced. Inspect the proposal at any point
with `get_proposal`.

### 6. Verify

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_version
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- get_active_contracts --offset 0 --limit 10
```

`get_version` should report the new value and the registrations should come back
unchanged.

### Staking survives upgrade

Because `StakeToken`, `Treasury`, `PreviousStakeToken`, and `PreviousTreasury`
are stored as `DataKey` entries in instance storage, they persist across a
Soroban upgrade. The new code will decode these entries correctly as long as:

- The `DataKey` enum variant names are preserved (adding new variants is safe,
  renaming breaks entries)
- The `Address` type shape is unchanged (it is — `#[contracttype]` Address is
  just a 32-byte hash)

What breaks it: changing the `StakeToken` or `Treasury` field types or removing
the `DataKey` variants without a migration. The storage compatibility rules in
the previous section apply.

After an upgrade, callers can read the new staking config with
`get_staking_config()` and see the `PreviousStakeToken`/`PreviousTreasury`
values emitted by the `staking_configured` event if a reconfiguration occurred.

### Storage compatibility

Because storage survives the swap, the new code has to decode entries the old
code wrote:

- Adding a `DataKey` variant is safe. Renaming or repurposing one is not —
  `#[contracttype]` enums are keyed by variant name, so a rename orphans every
  entry stored under the old name.
- Adding, removing, renaming or retyping a `ContractEntry` field breaks every
  entry already stored. The struct is encoded as a map keyed by field name, so
  old entries fail to decode rather than picking up defaults.
- A release that must change `ContractEntry` needs a migration: read the old
  shape into a retained `EntryV1`-style type and write the new shape back,
  lazily on first access or through a batched admin-gated `migrate()` — do not
  assume one transaction can touch every entry.
- Bump `CONTRACT_VERSION` in `registry/src/lib.rs` with any such change so
  downstream callers can branch on `get_version()`.

`registry/src/lib.rs`'s test suite deploys the registry from wasm, registers
contracts, drives a governance upgrade to `registry-v2/`, and asserts the
registrations are still readable by the new code.

### Rollback

Rolling back is the same proposal flow, pointed at the hash you recorded in
step 2:

```bash
stellar contract invoke --id lumina-registry --source lumina-deployer \
  --network testnet -- propose_upgrade \
  --proposer <admin-G...> \
  --new_wasm_hash <hash-recorded-in-step-2>
# ... approve to threshold, wait out the timelock, execute.
```

Caveats. Rolling back restores the old *code* only — any storage the new version
wrote stays, so a rollback across a migration needs its own reverse migration.
And because there is no single-signer `upgrade`, a rollback needs the same
governance threshold and timelock as any other upgrade.

## Release gate: testnet upgrade simulation (#243)

Every tagged release must pass the testnet upgrade simulation **against
the exact wasm hash that will be proposed on mainnet** before the release
tag is cut. The `upgrade_persistent_contracts` test proves the mechanism
against the local Soroban host; this gate proves it against a real
deployment with real state, which is the only upgrade that matters.

### What the gate does

`scripts/testnet_upgrade_sim.sh <admin-identity> <current-wasm> <next-wasm>`:

1. Deploys `<current-wasm>` to testnet with `<admin-identity>` as the
   bootstrap admin.
2. Seeds representative state (a registration and the pre-upgrade
   `get_contract_count` / `get_contract_config` snapshots).
3. Installs `<next-wasm>`, submits a governance `propose_upgrade`,
   approves to threshold, waits out the full `TIMELOCK_LEDGERS`, and
   executes.
4. Verifies the seeded state is still intact after the upgrade — the
   contract count is unchanged, `get_contract_config` still resolves,
   and the seeded entry is still readable.

Exit `0` means the release gate passed. Exit `3` is a **release blocker**
— the proposed wasm did not preserve seeded state and MUST NOT be
proposed on mainnet until the issue is fixed.

### Required before cutting a release tag

| Step | Owner | Artefact |
|---|---|---|
| Build current + next wasm reproducibly | release engineer | `target/wasm32-unknown-unknown/release/lumina_registry.wasm` at both commits |
| Run `scripts/testnet_upgrade_sim.sh …` | release engineer | pass/fail output; attach to the release PR |
| Record the `NEXT_HASH` the simulation observed | release engineer | pastes into the release PR description |
| Admin set verifies the `NEXT_HASH` matches the mainnet `propose_upgrade` payload | governance admin | §2.3 "High-risk, consequential" diligence in `GOVERNANCE_PLAYBOOK.md` |

`LUMINA_SIM_FAST_FORWARD` skips the timelock sleep for local iteration only; a
release gate run MUST leave it unset so the full timelock behaviour is on
the critical path.
