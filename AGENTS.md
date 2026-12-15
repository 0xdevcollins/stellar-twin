# AGENTS.md

Notes for anyone, human or agent, working in this repository.

## The one demo command

```bash
./scripts/demo.sh
```

Needs Rust with the `wasm32v1-none` target (`rustup target add
wasm32v1-none`), the Stellar CLI, python3, curl and internet access to
`mainnet.sorobanrpc.com`. Set `TWIN_PORT` if port 8000 is taken. The script
uses a temporary Stellar CLI config and stops Twin when it exits.

`./scripts/price-drop.sh` is the cheat-method demo: a whale, a 40% XLM
price drop through the oracle's impersonated admin, and a real Blend
position liquidated, traced and reverted (steps in `scripts/price_drop.py`).

`./scripts/compare-demo.sh` compares Twin's simulations with mainnet's,
field by field.

`./target/release/twin conformance --count 50` replays recent mainnet
transactions and compares every result with mainnet's record. Run it after any
change under `crates/twin-core/src/apply`; a mismatch is a bug.

## Build and test

```bash
cargo build
cargo test
cargo fmt --all
cargo clippy --all-targets
```

The tests need no network. `contracts/receipts` is its own workspace: run
`cargo test` there too. The JS tests start a Twin that forks mainnet:
`cd js && npm ci && TWIN_BIN=../target/release/twin npm test`.

To check against mainnet, run Twin and then
`scripts/compare-simulation.py --twin <url> --source <G...> "<CONTRACT> <fn> [args]"`
for simulation, or `scripts/check-recovery.py --twin <url>` right after the
fork for recovered entries. The public endpoint limits how often it can be
called, so leave a minute between runs, or set `TWIN_RPC` to your own.

## Layout

- `crates/twin-core`: state layers (`state.rs`), upstream client
  (`upstream.rs`), simulation (`simulate.rs`), network settings
  (`network.rs`), Twin's own ledgers (`chain.rs`), event filters
  (`events.rs`), the `Twin` type and `send_transaction` (`lib.rs`),
  friendbot (`friendbot.rs`), the cheat methods (`cheats.rs`), impersonation
  (`impersonate.rs`) and `twin_trace` (`trace.rs`).
  `follow.rs` reads the ledgers mainnet closes after the fork and keeps what
  changed entries held before. `conformance.rs` replays mainnet transactions.
  `bundle.rs` records and replays what a Twin did, and `receipt.rs` reads
  receipts from the contract.
- `crates/twin-core/src/apply`: applying a transaction. `validate.rs` holds
  stellar-core's checks in its order, `signatures.rs` its signature
  algorithm, `fees.rs` resource fees, `soroban.rs` the three Soroban
  operations and their meta, `classic.rs` the classic subset (CreateAccount,
  Payment, ChangeTrust; tests in `classic_tests.rs`), `realkeys.rs` the
  real-key guard, `modules.rs` the compiled-contract cache, `working.rs` the writes of the ledger being
  closed, and `mod.rs` the order of a ledger close.
- `crates/twin-rpc`: the JSON-RPC server (axum); `history.rs` serves
  getTransaction(s), getLedgers and getEvents, `fee_stats.rs` getFeeStats,
  `cheats.rs` the `twin_*` methods' parameters, `origins.rs` which web pages
  may call Twin.
- `crates/twin-cli`: the `twin` binary; `dev_accounts.rs` makes and keeps
  the random dev account keys, `conformance.rs` and `receipt.rs` the commands
  of those names.
- `contracts/receipts`: the receipts contract, built like the example below.
  `receipt.rs` in twin-core decodes its storage, so change both together.
- `js`: a typed client for the `twin_*` methods and a test fixture.
- `receipts/blend-liquidation.json`: a recorded rehearsal that
  `crates/twin-core/tests/replay.rs` replays offline. Receipt 1 on testnet
  names this file and holds its hashes, so never change, move or delete it. To
  record another, run `TWIN_BUNDLE=receipts/<name>.json ./scripts/price-drop.sh`.
- `examples/counter`: a small contract for the demo. It is its own Cargo
  workspace, built for wasm with `stellar contract build`.

## Rules of the codebase

- Simulation and execution use the network's own crates
  (soroban-simulation and soroban-env-host 30.0.1). Applying a transaction
  follows stellar-core 30: the order of its checks, its result codes, its
  fees and refunds, and its meta. Where Twin's behaviour differs from
  stellar-core 30 or Stellar RPC 30.0.1, say so in the README's "What is
  simulated rather than real" section.
- Twin never forwards a transaction anywhere. Keep the replay guards (the
  sequence-number offset, the `minSeqNum` check and the real-key check) on by
  default.
- Every entry Twin serves carries a mark: `exact`, `recovered`, `unverified`
  or `local`. Do not serve state without one, and never upgrade a mark without
  proof from a ledger's meta.
- Every change to Twin's state goes into the journal (`Twin::log`), or a
  bundle will not replay. `Edit::commit` does this for direct writes.
- Bundles never contain signatures. Keep reading the bundle format of posted
  receipts: they cannot be changed.
- Twin listens on localhost by default and refuses web pages from other sites.
  Keep it that way: the `twin_*` methods have no authentication.
- Dev account keys are random for each install. Never add fixed or
  well-known keys.
- Impersonation must never write Twin's signer into stored state.
