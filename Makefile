.PHONY: check fmt fmt-check lint test test-unit

check: fmt-check lint test

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# The second run keeps the crate building without its optional features.
lint:
	cargo clippy --all-targets --all-features -- -D warnings
	cargo clippy --no-default-features --lib -- -D warnings

test:
	cargo test --all-features

# Tests that need no Docker.
test-unit:
	cargo test --all-features --lib
