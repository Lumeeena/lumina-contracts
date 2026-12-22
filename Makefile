CARGO ?= cargo
STELLAR ?= stellar
# The target we ship: the one `stellar contract build` uses and the upgrade
# tests deploy from. soroban-sdk 30 refuses to build a contract without the
# stellar CLI (its build script checks STELLAR_CLI_VERSION), so the shipped
# wasm is built with `stellar contract build`, never a plain `cargo build`.
WASM_TARGET ?= wasm32v1-none
WASM_PATH ?= target/$(WASM_TARGET)/release/lumina_registry.wasm
WASM_SIZE_BUDGET_FILE ?= wasm-size-budget.txt

CLI_BIN := target/release/registry-cli

.PHONY: build wasm-both test fmt clippy check wasm-size cli


build:
	$(STELLAR) contract build
	CARGO_TARGET_DIR=target $(STELLAR) contract build --manifest-path examples/registry-consumer/Cargo.toml
	CARGO_TARGET_DIR=target $(STELLAR) contract build --manifest-path examples/registry-registrant/Cargo.toml

# The `wasm32-unknown-unknown` "canary" build was removed: soroban-sdk 30's
# build script refuses that target on Rust 1.82 and later, so it cannot be
# built on the pinned toolchain. Its output was only ever used to show that the
# host rejects it; see registry/tests/wasm_targets.rs.
wasm-both: build

test: wasm-both
	$(CARGO) test --workspace

fmt:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

cli:
	$(CARGO) build -p registry-cli --release

	@if [ -z "$$NETWORK" ]; then echo "not running cli smoke test: NETWORK not set"; else $(CLI_BIN) --network "$$NETWORK" help; fi

wasm-size: build
	# Measure the compiled contract wasm size and enforce the committed budget.
	@actual=$$(wc -c < "$(WASM_PATH)" | tr -d ' [:space:]'); \
	budget=$$(grep -v '^#' "$(WASM_SIZE_BUDGET_FILE)" | tr -d ' \r\n'); \
	echo "WASM size: $$actual bytes (budget: $$budget bytes)"; \
	if [ "$$actual" -gt "$$budget" ]; then \
	  echo "ERROR: WASM size $$actual bytes exceeds budget $$budget bytes" >&2; \
	  exit 1; \
	fi

check: fmt clippy test wasm-size
