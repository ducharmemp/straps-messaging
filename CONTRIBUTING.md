# Contributing to straps-messaging

This file lists the test suites for each component and how to run them.

## Run the component tests

Run the Rust tests using [the Rust README](rust/README.md) and the relay tests using [the relay README](relay/README.md). The extension tests load Straps from a sibling `../straps` checkout. Set `STRAPS_ROOT` to its absolute path if it lives elsewhere. From the repository root, run:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
nix shell "$ref#python3" "$ref#neovim" -c python3 tests/plugin/run.py
```

The command exits with status 0 and its last line reports that every inverted assertion failed at the intended assertion.

`rust/tests/fixtures/known-answer.json`, `rust/tests/fixtures/known-answer-v2.json`, `rust/tests/fixtures/known-answer-v3.json`, `rust/tests/fixtures/known-answer-v4.json` and `rust/tests/fixtures/known-answer-v5.json` contain v1 to v5 protocol test vectors with public test keys. The v4 and v5 vectors use the key of the v2 vector, because the Android checks decode every vector with that key; `interop encode` and `interop encode-roster` wrote them, and the v5 vector holds `roster` where the others hold `payload`. The `kotlin_v4` test in `rust/tests/contract.rs` decodes a v4 vector written by the Android app's codec. The Android repository's JVM checks write that vector to `build/kotlin-v4.json` (see its CONTRIBUTING.md); this repository holds no copy, so the test passes without checking anything unless `KOTLIN_V4` names the file. To check the vector, run the Android JVM checks without `-Dcounterfactual` (a counterfactual run fails before it writes the file), set `KOTLIN_V4` to the file's absolute path, run `cargo test --locked --manifest-path rust/Cargo.toml --test contract kotlin_v4`, and expect `1 passed`; then run the same command with `STRAPS_COUNTERFACTUAL=kotlin_v4` and expect `1 failed`. A skipped test also reports `1 passed`, so only the `1 failed` result shows that the test read the vector. `rust/tests/fixtures/pairing-known-answer.json` contains a deterministic pairing session, built on FIPS 203 ML-KEM-768 known-answer vector 0, and negative cases; `cargo run --locked --manifest-path rust/Cargo.toml --example interop pair-vector` regenerates every member except `kat`, which holds the FIPS 203 vector and which the contract test copies from the fixture. The component suites do not run a message exchange against the Android app; `kotlin_v4` decodes one envelope that the Android codec wrote. The `relay-pairing` NixOS check runs a full pairing between `straps-message-client pair` and the Rust app-side responder, approves the routes in a browser, and exchanges a message each way. It then checks the helper's `wait` command through the HTTPS proxy: a send wakes a waiting `wait`, an empty mailbox returns after the full wait, `send` runs while `wait` holds no state lock, and a killed `wait` frees its relay slot. Last, it runs `sync` for a session, reads the session list from the latest slot through the proxy and decodes it with `interop decode-roster`, sends a v4 message from the app side and checks that `sync` lists it in `deliver`, and checks that the proxy passes `/latest` requests to the relay.

## Continuous integration

`.github/workflows/ci.yml` runs the extension tests against a pinned Straps revision on Neovim from nixpkgs and on a pinned Neovim nightly, and builds the helper and relay packages, whose builds run the Rust tests, on each push and pull request. A manual run (`workflow_dispatch`) also runs the NixOS checks below. When the extension needs a newer Straps, update the revision in the workflow.

## Run the NixOS checks

From the repository root, run `nix flake check --no-write-lock-file path:. -L` to build the relay and the Rust client and run the NixOS VM checks, including `relay-pairing`, which pairs a machine and a test responder through the relay, approves the routes in a browser, checks waiting receives through the HTTPS proxy, and checks the session list slot and v4 delivery through `sync`.

## Documentation

Behavior changes go in `doc/straps-messenger.txt` in the same change. Change `README.md` only when the change alters the pitch, the requirements, the install steps, the quick start, the headline features or a data disclosure; the README holds no full option reference, limits or edge cases. Relay and helper behavior changes go in `relay/README.md` and `rust/README.md`, and protocol changes go in `PROTOCOL.md`.
