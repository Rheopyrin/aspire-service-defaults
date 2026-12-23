.PHONY: check fmt fmt-check lint test test-unit test-integration test-aspire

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

# The example service against the Aspire dashboard in Docker. ASPIRE_DASHBOARD_PORTS=18888,18889,18890
# (UI, OTLP over gRPC and over HTTP) reuses a running one for the tests without TLS and keys.
test-integration:
	cargo test --all-features --test aspire

# The sample `examples/aspire/AppHost` under the real Aspire. Needs the .NET SDK.
test-aspire:
	cargo test --all-features --test aspire app_host -- --ignored
