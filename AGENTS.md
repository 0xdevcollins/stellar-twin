# AGENTS.md

Notes for anyone, human or agent, working in this repository.

## The one demo command

```bash
make demo
```

Needs Rust 1.91 or later, the Stellar CLI and python3. It runs on the fork of mainnet
recorded in `demo/mainnet.json.gz`, so once Cargo has Twin's dependencies it
needs no network, and it exits with 0 only if every step worked. Set the port
with `make demo TWIN_PORT=8010` if 8000 is taken. The script uses a temporary
Stellar CLI config and stops Twin when it exits. `make docker-demo` needs only
Docker.

It shows a whale, a 40% XLM price drop through the oracle's impersonated admin,
and a Blend borrower's position liquidated, traced and reverted
(`scripts/price-drop.sh`, with the steps in `scripts/price_drop.py`).
`make demo-live` runs the same on a new fork, which needs internet access to
`mainnet.sorobanrpc.com`.

`make upgrade-demo` is a second demo on the same recorded fork, also offline: an
upgrade of Blend's price oracle, as the oracle's admin, that succeeds and leaves
Blend without a price (`scripts/bad_upgrade.py`, which uses `price_drop.py`'s
helpers and the same launcher). `make pause-demo` is a third, on a fork of its
own, `demo/blend-pool.json.gz`: Blend's main pool paused as its admin, a
contract (`scripts/pause_pool.py`).

## Other checks

These need that access too.

`make deploy-demo` deploys and calls a contract with the Stellar CLI, and trades
on mainnet's order book. It also needs the wasm target
(`rustup target add wasm32v1-none`) and `horizon.stellar.org`; set `TWIN_HORIZON`
to use another Horizon.

`./scripts/compare-demo.sh` compares Twin's simulations with mainnet's,
field by field. `scripts/check-books.py`, run right after a fork, compares
trades with what Horizon says they give; run it after a change to order books.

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

`make check` runs the last two as they must pass, and `make test` all the Rust
tests, which need no network. `contracts/receipts` is its own workspace: run
`cargo test` there too, if you do not use `make test`. The JS tests start a
Twin that forks mainnet:
`cd js && npm ci && TWIN_BIN=../target/release/twin npm test`.

`make test-web` lints Twin's engine for web pages, builds it and tests it in Node
against `make demo`'s numbers, then builds and tests the web page. It needs Node 22.12 or later, the
`wasm32-unknown-unknown` target, and network access only for `npm ci`. If the
demo's numbers change, change them in `js/test/web/engine.test.mjs` too. The
plain `cargo` commands above skip that crate.

`.github/workflows/checks.yml` runs `make check`, `make test`, `make test-web`,
`make demo`, `make upgrade-demo` and `make pause-demo` on every push to GitHub. `.github/workflows/pages.yml` runs
`make test-web` on every push to `main`, then publishes `target/page/` at
https://0xdevcollins.github.io/stellar-twin/.

To check against mainnet, run Twin and then
`scripts/compare-simulation.py --twin <url> --source <G...> "<CONTRACT> <fn> [args]"`
for simulation, or `scripts/check-recovery.py --twin <url>` right after the
fork for recovered entries. The public endpoint limits how often it can be
called, so leave a minute between runs, or set `TWIN_RPC` to your own.

## Releases

Pushing a tag `v<version>`, the version in `Cargo.toml`, runs
`.github/workflows/release.yml`. It builds Twin for Mac and Linux, on Arm and
Intel (`scripts/package.sh`), runs `make demo` with each build, and publishes
them as a GitHub release if all pass. `scripts/install.sh` installs from there,
so keep its file names and the workflow's the same. To try a build without a
release, run `./scripts/package.sh <target>`.

## Layout

- `crates/twin-core`: state layers (`state.rs`), upstream client
  (`upstream.rs`), simulation (`simulate.rs`), network settings
  (`network.rs`), Twin's own ledgers (`chain.rs`), event filters
  (`events.rs`), the `Twin` type and `send_transaction` (`lib.rs`),
  friendbot (`friendbot.rs`), the cheat methods (`cheats.rs`), impersonation
  (`impersonate/`, where `wasm.rs` puts a check in front of a contract's own)
  and `twin_trace` (`trace.rs`).
  `books.rs` holds the order books at the fork, and `horizon.rs` asks Horizon
  which offers are in them, as Stellar RPC cannot list any.
  `follow.rs` reads the ledgers mainnet closes after the fork and keeps what
  changed entries held before. `conformance.rs` replays mainnet transactions.
  `bundle.rs` records and replays what a Twin did, and `receipt.rs` reads
  receipts from the contract. `cache.rs` is the `--cache` file, to which
  `session.rs` adds what was done on the Twin for `--state`. `platform.rs` is
  what Twin needs from the machine (the time, random bytes, a deep stack), with
  a version for web pages.
- `crates/twin-core/src/apply`: applying a transaction. `validate.rs` holds
  stellar-core's checks in its order, `signatures.rs` its signature
  algorithm, `fees.rs` resource fees, `soroban.rs` the three Soroban
  operations and their meta, `classic/` every other operation (`mod.rs` runs
  them, `offers.rs`, `exchange.rs` and `pools.rs` trade, `sponsorship.rs` counts
  reserves, `tracked.rs` records what each one changes; tests in
  `classic_tests/`), `realkeys.rs` the
  real-key guard, `modules.rs` the compiled-contract cache, `working.rs` the writes of the ledger being
  closed, and `mod.rs` the order of a ledger close.
- `crates/twin-rpc`: the JSON-RPC methods (`lib.rs`) and the HTTP server that
  serves them (`server.rs`, axum); `history.rs` serves
  getTransaction(s), getLedgers and getEvents, `fee_stats.rs` getFeeStats,
  `cheats.rs` the `twin_*` methods' parameters, `origins.rs` which web pages
  may call Twin, and `trace.html` the page at `/trace`.
- `crates/twin-cli`: the `twin` binary; `dev_accounts.rs` makes and keeps
  the random dev account keys, `conformance.rs` and `receipt.rs` the commands
  of those names.
- `crates/twin-wasm`: the engine for web pages, built by
  `scripts/build-wasm.sh`. `js/twin-engine.mjs` there loads it, and
  `js/price-drop.mjs` does the demo's steps on it. It is not a default member of
  the workspace, so `cargo build` skips it.
- `web`: the web page, plain HTML, CSS and JavaScript, which
  `scripts/build-page.sh` puts in `target/page/` with the engine, the Stellar JS
  SDK and the fonts. `page.js` is what the visitor does and sees, `story.js` the
  words and numbers for each state, `twin.js` and `twin-worker.js` run the
  engine off the page's thread, and `loan.js` does the steps on it.
  `mainnet.json.gz` is a fork from 28 December 2026 that holds every open loan in
  Blend's v2 pools (`test/loans.json` lists them), made with `twin fork mainnet
  --cache`. `recorded.json` is the saved run for browsers that cannot run the
  engine. If the steps or the engine's numbers change, make it again with
  `npm --prefix web run record`, never by hand.
- `contracts/receipts`: the receipts contract, built like the example below.
  `receipt.rs` in twin-core decodes its storage, so change both together.
- `js`: a typed client for the `twin_*` methods and a test fixture.
- `receipts/blend-liquidation.json`: a recorded rehearsal that
  `crates/twin-core/tests/replay.rs` replays offline. Receipt 1 on testnet
  names this file and holds its hashes, so never change, move or delete it. To
  record another, run `TWIN_BUNDLE=receipts/<name>.json ./scripts/price-drop.sh`.
- `demo/mainnet.json.gz`: the fork `make demo` runs on, recorded with
  `make record-demo`. If you change the cache format, or what the demo reads,
  record it again. `crates/twin-core/tests/demo_fork.rs` checks it still loads.
- `demo/blend-pool.json.gz`: the fork `make pause-demo` runs on. To record it again,
  delete it and run the same target without `TWIN_OFFLINE`, as in
  `TWIN_STEPS=scripts/pause_pool.py TWIN_CACHE=demo/blend-pool.json.gz ./scripts/price-drop.sh`.
- `examples/counter`: a small contract for `make deploy-demo`. It is its own Cargo
  workspace, built for wasm with `stellar contract build`.
- `site`: the landing page, one HTML file with no build step: open it in a
  browser. Its facts and commands come from `README.md`, so change both together.
- `assets/logo`: the logo as SVG. `on-light`, `on-dark` and `on-orange` say what
  to put it on. The colours are `#ff6a1a`, `#161514` and white. The orange half
  is the copy; on orange it is white.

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
- The web page loads nothing from other sites, asks for no key and works without
  a server; its Content-Security-Policy says so. What the engine did not just
  work out is marked "Recording". The numbers of its first view and of its chart
  are plain text in `index.html`, so `web/test` checks them against the engine.
- `trace.html` shows values that contracts chose, so it puts them on the page
  as text only, and it loads nothing from other sites.
- Offline, what is not in the cache file is reported as absent, marked
  `unverified`, counted and warned about. Never serve it as certain, and never
  save it: a later Twin would take it for what the network said.
- `scripts/price_drop.py` and `crates/twin-wasm/js/price-drop.mjs` do the same
  steps. Change both together.
- Dev account keys are random for each install. Never add fixed or
  well-known keys.
- Impersonation must never write Twin's signer, or the code it adds to a
  contract, into stored state.
- An order book counts as known only if Horizon listed it at or after the fork
  and Twin has read every ledger up to that listing. `--strict` refuses any other;
  without it, a transaction that used one is warned about, listed in `twin_info`
  and never bundled.
- A `--state` file holds signed transactions. Keep it out of the repository, and
  never make a command that publishes one; a bundle is what people share.
