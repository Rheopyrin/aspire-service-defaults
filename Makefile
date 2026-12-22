.PHONY: check fmt fmt-check lint test test-unit

check: fmt-check lint test

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# The other runs keep the crate building without its optional features and with each alone.
lint:
	cargo clippy --all-targets --all-features -- -D warnings
	cargo clippy --no-default-features --lib -- -D warnings
	cargo clippy --no-default-features --features axum --lib -- -D warnings
	cargo clippy --no-default-features --features reqwest --lib -- -D warnings

test:
	cargo test --all-features

# Tests that need no Docker.
test-unit:
	cargo test --all-features --lib
