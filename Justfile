set shell := ["bash", "-euo", "pipefail", "-c"]

# Run all workspace unit & integration tests
test:
    cargo test --workspace

# Regenerate prost/serde types and descriptor set from proto/rotko/v1/cloud.proto
rotko-proto-gen:
    cargo run --manifest-path rotko-client/Cargo.toml --features proto-gen --bin rotko-proto-gen

# Verify rotko-client proto definitions stay in sync with https://api.rotko.net/v1/openapi.json
rotko-proto-lint *args:
    python3 scripts/ci/rotko-openapi-proto-lint.py {{args}}
