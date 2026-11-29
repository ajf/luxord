# luxord build/dev tasks. https://github.com/casey/just

default: build

# Debug build.
build:
    cargo build --all-targets

# Release build.
release:
    cargo build --release

# All tests. Hardware-free: everything runs against the simulator.
test:
    cargo test

clippy:
    cargo clippy --all-targets --all-features -- -D warnings

fmt:
    cargo fmt

fmt-check:
    cargo fmt --check

deny:
    cargo deny check licenses

# Everything CI runs; identical to a local invocation.
ci: fmt-check clippy test

# Run a simulated controller on :8080. Point config.toml at it and run the
# real daemon against a controller that isn't there.
sim:
    cargo run --bin simluxor -- --listen 127.0.0.1:8080

# Map a controller's supported methods, with the suffix-collision guard that
# published probe results lack (protocol §1.2). Read-only wordlist.
probe controller:
    cargo run --bin luxor-probe -- --controller {{controller}}

# Capture the official app's traffic. mitmproxy comes from nixpkgs; nothing is
# installed and nothing runs in a container. See capture/README.md.
capture:
    mkdir -p capture/flows capture/.mitm
    nix shell nixpkgs#mitmproxy -c mitmweb \
        --mode wireguard \
        --set confdir=capture/.mitm \
        --set connection_strategy=lazy \
        -s capture/luxor_spec.py \
        -w capture/flows/session.flows

# Regenerate docs/observed-endpoints.json from saved flows, offline.
capture-report file="capture/flows/session.flows":
    nix shell nixpkgs#mitmproxy -c mitmdump -n -r {{file}} -s capture/luxor_spec.py
