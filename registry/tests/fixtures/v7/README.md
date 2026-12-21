# Version 7 upgrade fixture

A frozen version 7 deployment, used by `registry/tests/upgrade_from_v7.rs` to
prove that today's code can read storage an earlier release really wrote.

| File | What it is |
|------|------------|
| `lumina_registry_v7.wasm` | The version 7 contract, as compiled wasm. |
| `storage.json` | The ledger after driving that wasm through its own entrypoints: registrations, stake, a slash, governance settings, and executed and in-flight proposals. It holds every key version 7 writes. |

All addresses are synthetic. Nothing here comes from a live deployment.

## Rebuilding

Do not edit these files by hand. From the repository root:

```bash
./scripts/build-v7-fixture.sh           # rebuild both files
./scripts/build-v7-fixture.sh --check   # rebuild elsewhere and compare
```

The script fetches the pinned commit, builds it with that commit's own
toolchain and `Cargo.lock`, then runs the ignored `write_v7_storage_fixture`
test to drive the wasm and save what it wrote.

The fixture is frozen, so there should rarely be a reason to rebuild it. Changing
`populate_v7` in the test is one: do it when version 7 state worth covering is
missing, and commit the new `storage.json` with it. Changing today's storage
types is not one. If that breaks the test, the code needs a migration or a
compatibility read.

## Which commit is version 7

No version was ever tagged, and none of the commits on `main` that carry
`CONTRACT_VERSION = 7` (`2edeb23` to `9fa6c00`) compile: their manifest depends
on crates that do not exist, and `lib.rs` uses constants and error variants that
are never declared.

The fixture is built from `f8639a8`, the head of pull request #211. Its parent
is `e856fe7`, a version 7 commit on `main`. Outside of tests it adds only what
was missing to make that commit build, and its stored types are the same.

`9fa6c00` also introduced the `MetadataUri` key while the version was still 7.
It is not covered, because no version 7 source containing it ever compiled.

## Known gap after an upgrade from version 7

`ActiveCount`, `CategoryCount` and `StakedCount` did not exist in version 7, and
nothing backfills them from existing registrations. After an upgrade they start
at zero, so `get_active_contract_count`, `get_active_category_count` and
`get_registry_stats` under-report the registrations version 7 made. The
registrations themselves, and every listing, are complete.
