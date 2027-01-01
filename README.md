# Twin

A writable copy of Stellar mainnet that speaks the standard Stellar RPC. Try a
change on the real contracts, pools and balances before you send it to mainnet,
and see how far you can trust each result.

**Try it in your browser: [what if XLM fell 60%?](https://0xdevcollins.github.io/stellar-twin/)**
Twin's engine runs in the page, on a recorded copy of mainnet.

`twin fork mainnet` starts a local server that answers the same JSON-RPC as
any Stellar RPC node. Point the Stellar CLI, the JS SDK or your own tests at
it, and they run against real mainnet contracts, tokens and balances on your
machine. State is copied from mainnet the first time anything reads it, and
every entry says how sure Twin is that it matches mainnet at the fork ledger.

```bash
make demo
```

runs a price crash and a Blend liquidation on real mainnet state, recorded on
15 December 2026, without a connection to mainnet (see "How to run").

How close is it to mainnet? On 1 January 2027 Twin replayed 843 mainnet
transactions, and all 843 matched mainnet's own record, fees included. Another 157
were skipped, because mainnet's records do not say all that they read.
`twin conformance --count 50` runs the same check on recent transactions.

A receipt for the same liquidation, run on an earlier fork, is on Stellar testnet
for anyone to check: contract
[`CDVOOOD7…BGXHO`](https://stellar.expert/explorer/testnet/contract/CDVOOOD7QPDWSREQERVA4LDVBYAXSN7ORQLWBBL7GCWHNZ4FYBGBGXHO),
transaction
[`314bf50f…`](https://stellar.expert/explorer/testnet/tx/314bf50f0ec14e91bbfe95a5ba58dc9608a223fb49b38f05f1f523836d987f75).
`make verify` checks it.

## Who it is for, and what they do with it

Teams that build on Stellar mainnet and want to see what a change does to real
contracts and balances before they send it.

| You are | You want to know | On Twin | See it |
|---|---|---|---|
| A lending or risk team | Who can be liquidated if a price falls, and does the liquidation work? | Post a lower price through the real oracle, read every loan again, and liquidate one through the protocol's own contracts | [The web page](https://0xdevcollins.github.io/stellar-twin/), or `make demo` |
| A team about to upgrade a contract | What breaks in the contracts that rely on mine? | Act as the real admin account, apply the upgrade, call the contracts around it, then undo it | `make upgrade-demo` |
| A team with an emergency stop | Does our pause work, and can users still leave? | Act as the real admin, even one that is a contract, pause the protocol, try what users would do, then undo it | `make pause-demo` |
| A developer of an app, wallet or script | Does my code work with mainnet's contracts, tokens and order books? | Point the Stellar CLI or JS SDK at Twin, give a test account any balance, and run it | `make deploy-demo`, and the test in [`js/README.md`](js/README.md#example) |
| A reviewer of a proposed change | Did it really do what they say? | Replay the author's rehearsal and compare every result | `make verify` |

`make demo`, `make upgrade-demo` and `make pause-demo` run offline, on recorded
mainnet state. In the second, the upgrade of Blend's price oracle names the wrong
code. The transaction succeeds, so nothing looks wrong, but Blend's main pool no
longer gets a price for XLM and a borrower cannot take out collateral. In the
third, Twin acts as the admin of Blend's main pool, which is a contract, and
pauses it: new deposits fail, and a user can still take their XLM out.

Lending teams have a list to work from. The Stellar Development Foundation's
[DeFi security standards](https://stellar.org/blog/ecosystem/stellar-defi-security-standards-and-best-practices)
ask them for checks that Twin can run on mainnet's own state:

| The standards ask for | With Twin |
|---|---|
| Stress testing and scenario modeling | `make demo` drops XLM by 40% and shows which Blend borrowers can be liquidated |
| Liquidation simulations | The same demo runs a liquidation through Blend's own contracts |
| Oracle manipulation modeling | `twin_impersonate` the oracle's admin and post a wrong price through the oracle's own contract, as the demo does |
| A parameter-change review process | Make the change on a Twin first, then post a receipt that reviewers can replay |
| Rehearsed procedures for emergency action | Practise it as the real admin, then undo it with `twin_revert`, as `make pause-demo` does |

Twin helps with these checks. It is not an audit.

## Where to check each claim

| Claim | Where to check it |
|---|---|
| It works: a price crash, a liquidation, its trace and an undo, in one command | `make demo` |
| It shows what an upgrade breaks before mainnet does | `make upgrade-demo` |
| It can act as an admin that is a contract | `make pause-demo` |
| It trades on mainnet's order books | `make deploy-demo`, which sells XLM for USDC, and `scripts/check-books.py`, which compares trades with Horizon's prices |
| You can see how sure it is: every entry carries a mark, and someone else can repeat a rehearsal | `twin_info` at the end of the demo, then `make verify` |
| It is useful: it runs checks that SDF's security standards ask for | The table above |
| It finds real risk: one account owes 99.3% of Blend's main pool, and a 60% fall in XLM lets anyone liquidate it and 46 other loans, of 95 | [The web page](https://0xdevcollins.github.io/stellar-twin/), and `make test-web`, which counts all 95 again |
| It behaves like mainnet for the operations it applies | `make test`, then `twin conformance --count 50` and the [full report](conformance/2027-01-01.json) |

## What works

Twin was built during Stellar Hacks: Full Orbit (December 2026). What works
today:

- `twin fork mainnet` (or `testnet`, or `--rpc <url>`) pins the fork at the
  upstream's latest ledger. Twin refuses to start if the upstream runs a newer
  protocol than its host supports (protocol 30), rather than run old rules.
- Every standard Stellar RPC method: `getHealth`, `getNetwork`,
  `getVersionInfo`, `getLatestLedger`, `getLedgerEntries`,
  `simulateTransaction`, `sendTransaction`, `getTransaction`,
  `getTransactions`, `getLedgers`, `getEvents` and `getFeeStats`.
- `sendTransaction` applies every Stellar operation, plain or fee-bumped:
  contract calls, and classic ones such as payments, offers, path payments,
  liquidity pools, claimable balances and sponsorships. It works the way
  stellar-core 30 does: the same checks in the same order, signatures and
  thresholds, sequence numbers, fees from the network's on-chain settings,
  refunds, fee events, and v4 meta. Each transaction closes a new ledger, so
  `stellar contract deploy` and `stellar contract invoke` work unchanged.
- Offers and path payments trade with the offers that were on mainnet's order
  books at the fork (see "Order books").
- History reads serve Twin's own ledgers after the fork and pass through to
  mainnet for ledgers at or before it.
- Replay guards, so nothing done on Twin can be replayed on mainnet (see
  "Sending transactions" below).
- A friendbot at `/friendbot`, so `stellar keys fund` and the JS SDK's
  `fundAddress` work unchanged.
- State as it was at the fork, even after mainnet changes it: Twin reads each
  ledger mainnet closes and keeps the value every changed entry had before.
- A mark on every entry served (`twinMark`: `exact`, `recovered`,
  `unverified` or `local`), counts in `twin_info`, and `--strict` to refuse
  unverified entries.
- `twin conformance`, which replays recent mainnet transactions and compares
  every result with mainnet's own record (see "How exact is it?").
- Rehearsal receipts: `twin receipt` saves what you did on a Twin as a bundle
  anyone can replay, and `twin verify` checks one (see "Receipts").
- Cheat methods (`twin_*`, below): set any balance, token holding, contract
  storage, ledger entry or contract code; act as any account or contract
  without its keys; mine ledgers and move time forward (TTLs expire as they would);
  snapshot and revert.
- `twin_trace`: the call tree of any transaction Twin applied, with
  arguments, return values, events, auth, CPU and memory per call, and the
  fee breakdown. Open `/trace` on a running Twin to browse them.
- `--cache <file>` keeps a fork in a file, to continue it later or share it.
  `--state <file>` also keeps what you did on it, so a Twin continues where it
  stopped. `--offline` runs from either file alone.
- Twin's engine also runs inside a web page. `./scripts/build-wasm.sh` builds it
  as WebAssembly into `target/web-engine/`, about 1.5 MB with gzip. Each visitor
  gets a private, offline copy of a recorded fork, which answers the same
  JSON-RPC methods with the same code.
- [A web page](https://0xdevcollins.github.io/stellar-twin/) built on that engine: drop the price of XLM on a copy
  of mainnet and liquidate the largest loan in Blend's main pool, in the browser
  (see "The web page").
- Random dev accounts for each install, funded when Twin forks.
- `js/`: a typed client for the `twin_*` methods and a test fixture that
  starts a Twin, tested with the unmodified Stellar JS SDK 17.4.0.

Not there yet: the web page runs on a recorded fork, not on live mainnet, and
nobody outside the team uses Twin yet.

## How to run

The demo, in one command:

```bash
make demo
```

It needs Rust 1.91 or later, the Stellar CLI (tested with 30.0.1) and python3.
Cargo downloads Twin's dependencies the first time; after that nothing needs a
network. With Docker instead of those three, run `make docker-demo`: it builds
an image, then runs the demo in a container that has no network at all. If you
have installed Twin (see "Install"), `make demo TWIN_BIN=twin` runs that one,
and does not need Rust.

The demo runs on a fork of mainnet recorded in `demo/mainnet.json.gz`:

1. A whale: `twin_setBalance` gives a dev account 5,000,000 USDC through its
   trust line.
2. Real Blend borrowers, with their health factors at mainnet's prices.
3. Twin impersonates the price oracle's admin, which posts a price round
   with XLM 40% lower through the oracle's own `set_price`.
4. The same borrowers: which ones Blend would now liquidate, and how much of
   each position.
5. A liquidation: an auction, 200 ledgers mined with `twin_mine`, and the
   dev account filling it.
6. `twin_trace` of the fill, then `twin_revert` to before the price drop.
7. How sure Twin is of every entry all this read.

`make demo PAUSE=1` waits after the liquidation, so you can open
http://127.0.0.1:8000/trace and look through it in a browser.

`make upgrade-demo` and `make pause-demo` are the upgrade and the pause described
under "Who it is for". They have the same needs, and run offline too. The second
uses a fork recorded on 1 January 2027.

`make demo-live` runs `make demo`'s steps on a new fork, at mainnet's latest ledger.
It takes under two minutes and needs internet access to
`mainnet.sorobanrpc.com`. The borrowers are ones that borrowed in the week
before 15 December 2026. Their positions come from the fork, so the numbers
change as they do on mainnet.

The other demos and checks, which need that access too:

- `make deploy-demo` forks mainnet, funds a new account with Twin's friendbot,
  and uses the Stellar CLI to deploy a small contract (`examples/counter`) and
  call it. It sends 5 XLM to a real mainnet account through mainnet's own XLM
  contract and 1 XLM as a classic payment, sells 100 XLM for USDC to the offers
  on mainnet's order book, and reads the results back with `getTransactions`,
  `getEvents` and `getFeeStats`. It also needs the wasm target
  (`rustup target add wasm32v1-none`) and access to `horizon.stellar.org`.
- `make verify` checks receipt 1 against testnet and mainnet, and replays it
  (see "Receipts").
- `./scripts/compare-demo.sh` runs mainnet contracts through Twin and compares
  Twin's simulations with mainnet's, field by field.
- `./scripts/check-books.py`, run right after `twin fork mainnet`, makes trades on
  Twin and compares them with what Horizon says they give.

The demos use a temporary Stellar CLI config, so your own networks and keys are
untouched. If port 8000 is taken, add `TWIN_PORT=8010`, as in
`make demo TWIN_PORT=8010`.

The Stellar CLI prints stellar.expert and Stellar Lab links after each
transaction, because Twin uses mainnet's network passphrase. Those
transactions exist only on your Twin, so the links do not resolve.

### The web page

It is at https://0xdevcollins.github.io/stellar-twin/. To build it yourself:

```bash
make page
```

builds the page in `target/page/` and serves it at http://127.0.0.1:8080. Twin's
engine runs inside the page, on a fork of mainnet recorded on 28 December 2026
at ledger 66,233,419. Drag the price of XLM down and the page posts the lower
price through the oracle's own contract, asks Blend about the loan again and,
from 57% to 60%, lets you liquidate it. Past 60%, Blend's price guard gives no
price, so nobody can liquidate any of that pool's 29 loans until the next price
update.

The page is static files with no server behind them. It takes no keys and sends
nothing to Stellar, and each visitor has a copy of their own. If the engine
cannot start in a browser, the page says so and shows a saved run of the same
steps, marked "Recording". Building it needs what `scripts/build-wasm.sh` needs,
Rust with the `wasm32-unknown-unknown` target, and Node 22.12 or later.

### Install

On a Mac or Linux, with an Arm or Intel processor, without compiling anything:

```bash
curl -fsSL https://raw.githubusercontent.com/0xdevcollins/stellar-twin/main/scripts/install.sh | sh
```

It downloads `twin` from the latest
[release](https://github.com/0xdevcollins/stellar-twin/releases), checks it
against the release's checksums, and puts it in `~/.local/bin`. Set
`TWIN_INSTALL_DIR` or `TWIN_VERSION` to change where, or which release:
`curl ... | TWIN_VERSION=v0.1.0 sh`. The downloads are not signed with an Apple
certificate, so a Mac blocks one that you download with a browser; the script's
runs.

The latest release, v0.1.0, is older than this page. It does not have order books
and most classic operations, `--state`, or acting as a contract. For those, build
Twin as below.

Or build it, with Rust 1.91 or later. Then type `./target/release/twin` in place
of `twin`:

```bash
cargo build --release
```

### By hand

```bash
twin fork mainnet
```

Then, in another terminal:

```bash
stellar network add twin --rpc-url http://127.0.0.1:8000 \
  --network-passphrase "Public Global Stellar Network ; September 2015"
stellar keys generate alice
stellar keys fund alice --network twin
stellar contract invoke --network twin --source alice --send=no \
  --id CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA \
  -- balance --id alice
```

The last command calls mainnet's native XLM token contract and prints
`"100000000000"`: alice's 10,000 XLM from Twin's friendbot, in stroops.
Drop `--send=no` from a call that changes state and Twin applies it. Then open
http://127.0.0.1:8000/trace to see every call it made.

With Docker:

```bash
docker build -t twin .
docker run --rm -p 127.0.0.1:8000:8000 twin
```

Keep the `127.0.0.1`: without it, Docker opens the port to your network, and
anyone who reaches a Twin can change its state.

`twin fork` options:

| Option | Default | Meaning |
|---|---|---|
| `NETWORK` | `mainnet` | `mainnet` or `testnet` |
| `--rpc <url>` | a public endpoint | The Stellar RPC to fork from (also `TWIN_RPC`) |
| `--horizon <url>` | the network's public one | The Horizon to read from which offers are on the order books (also `TWIN_HORIZON`; see "Order books"). Used only when a transaction trades on one |
| `--host <ip>` | `127.0.0.1` | Address to listen on. The `twin_*` methods have no authentication, so keep this local. |
| `--port <n>` | `8000` | Port to listen on. Twin refuses a port something else already answers on. |
| `--strict` | off | Refuse to serve entries Twin cannot prove are exact at the fork ledger |
| `--cache <file>` | none | Keep what Twin copies from the network in this file, or continue the fork it holds (see "Keeping a fork") |
| `--state <file>` | none | Also keep what you do on the Twin, and continue where it stopped (see "Keeping a fork") |
| `--offline` | off | Never use the network: serve only what the `--cache` or `--state` file holds |
| `--no-follow` | off | Do not read the ledgers mainnet closes after the fork. Saves bandwidth, but entries mainnet changes are then served as they are when read, marked `unverified` |
| `--allow-origin <origin>` | none | Also answer web pages from this site, or `*` for any. Pages on localhost are always answered; Twin refuses other sites, since a browser would let them call it |
| `--allow-real-keys` | off | Accept transactions signed by keys that control mainnet accounts (see below) |
| `--dev-accounts <n>` | `10` | How many dev accounts to fund when Twin forks |
| `--dev-balance <xlm>` | `10000` | XLM each dev account gets |

Logging is set with `TWIN_LOG` (for example `TWIN_LOG=debug`).

### Keeping a fork

```bash
twin fork mainnet --cache fork.json.gz            # make one, or continue it
twin fork mainnet --cache fork.json.gz --offline  # without a network
```

The file holds the fork ledger and every entry Twin has copied from the
network, with its mark, and Twin saves it as it copies more. Started again with
the same file, Twin continues the same fork: the same ledger, the same values,
and a clock that starts at the fork's time. Give the file to someone else, or
to a CI job, and they test against exactly the state you did. What you did on
the Twin itself is not in it. To keep that too, use `--state`:

```bash
twin fork mainnet --state work.json.gz            # make one, or continue it
```

Stop that Twin and start it again with the same file, and your transactions,
balances and changes are there, with the accounts you act as and the ledger it
had reached. Its clock goes on from the time of its last ledger. Snapshots are
not kept. With `--cache` as well, a new `--state` starts from that recorded fork,
and leaves it as it is.

A `--state` file holds your transactions as you signed them, so keep it to
yourself; Twin makes it readable only by you. To share what you did, save a bundle, which has no signatures (see
"Receipts").

Offline, Twin can only serve what the file holds:

- Anything else is reported as absent and marked `unverified`, with a warning
  in the log and a count in `twin_info` (`notInCache`). `--strict` refuses it
  instead. So record a fork by running what you want to repeat. None of this
  goes into the file, so a Twin that continues it online asks the network.
- Twin cannot ask whether a key controls a mainnet account, so it cannot refuse
  signatures from such keys unless the file says so (see "Sending
  transactions"). Use throwaway keys.

### Dev accounts

The first time Twin runs, it makes random keys for its dev accounts and
keeps them in `~/.twin/dev-accounts.json` (readable only by you; set
`TWIN_HOME` to keep them elsewhere). Each fork funds them, and Twin prints
their addresses and secret keys when it starts. `twin accounts` prints them
too. No two installs share keys, and the keys hold nothing on any real
network: never fund them there.

## Cheat methods

These JSON-RPC methods change Twin's state directly, without a transaction.
Amounts are integers in the token's smallest unit (stroops for XLM), as
strings. Contract keys and values are base64 `ScVal` XDR or the JSON the
Stellar CLI prints (`{"symbol": "Admin"}`).

| Method | Params | What it does |
|---|---|---|
| `twin_setBalance` | `address`, `asset` (`native`, or `CODE:ISSUER`), `amount` | An account's XLM, or its trust line balance (created, authorized, if it has none), or a contract's balance in a Stellar asset's contract |
| `twin_deal` | `token`, `address`, `amount`, `adjustSupply` | A balance in any SEP-41 token. Twin finds the storage entry by trying, and keeps a change only if the token's own `balance()` then returns `amount`. With `adjustSupply`, also moves the total supply when the token has one. Best effort |
| `twin_setStorage` | `contract`, `key`, `value` (`null` deletes), `durability` (`persistent`, `temporary` or `instance`), `liveUntilLedgerSeq` | One contract storage entry |
| `twin_setLedgerEntry` | `xdr` (a `LedgerEntry` or `LedgerEntryData`), `liveUntilLedgerSeq` | Any ledger entry |
| `twin_removeLedgerEntry` | `key` (a `LedgerKey`) | Deletes an entry |
| `twin_setCode` | `contract`, `wasm` (base64) or `wasmHash` (hex) | Replaces a contract's code, keeping its storage |
| `twin_impersonate`, `twin_stopImpersonating` | `address` (a `G...` account or `C...` contract) | Lets transactions act as that account or contract without its keys (below) |
| `twin_mine` | `count`, `interval` (seconds) | Closes empty ledgers |
| `twin_warp` | `ledger`, `time`, `ledgers` or `seconds` | Jumps to a later ledger and time in one ledger. Entries whose TTL runs out expire, and a later transaction must restore them, as on mainnet |
| `twin_snapshot` | none | Saves the whole state; returns an `id` |
| `twin_revert` | `id` | Goes back to that snapshot. Like Anvil, it uses up that snapshot and any later ones |
| `twin_trace` | `hash` | The trace of a transaction Twin applied (below) |
| `twin_drift` | none | The entries Twin has read that mainnet changed after the fork, with the ones whose only change is a longer time to live listed apart |
| `twin_bundle` | none | Everything needed to repeat this Twin's transactions offline (see "Receipts") |
| `twin_accounts` | none | The dev accounts' addresses |
| `twin_info` | none | The fork ledger, upstream, entry marks, impersonated accounts and snapshots |

### Acting as any account or contract

After `twin_impersonate`, Twin accepts that account's or contract's
authorization without its keys, and the contracts and the host check everything
else as usual.

A transaction whose source, fee-bump source or operation source is
impersonated needs no signature from that account. For example, acting as
Circle's USDC issuer to send 100 USDC to `carol`:

```bash
ISSUER=GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN
twin_rpc() {
  curl -s http://127.0.0.1:8000 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":$2}"
}

stellar keys generate carol
stellar keys fund carol --network twin

# Act as the issuer, and give carol a USDC trust line with nothing in it.
twin_rpc twin_impersonate "{\"address\":\"$ISSUER\"}"
twin_rpc twin_setBalance "{\"address\":\"$(stellar keys address carol)\",\"asset\":\"USDC:$ISSUER\",\"amount\":\"0\"}"

stellar tx new payment --network twin --build-only \
  --source-account $ISSUER --destination carol \
  --amount 1000000000 --asset USDC:$ISSUER \
  | stellar tx send --network twin
```

Sequence numbers, fees and balances are checked as usual, and a signature
the transaction does carry must still be needed (`txBAD_AUTH_EXTRA`
otherwise).
When a contract asks the account to authorize a call (`require_auth`), the
host checks a signature against the account's signers. So Twin signs that
authorization with a random key of its own and, for that one call, shows the
host the account with that key added as a signer. The key never reaches
Twin's stored state, and it is new every time Twin starts. A transaction sent
by another account can therefore carry an impersonated account's
authorization unsigned: build it, simulate it, sign the envelope only, and
send it. `scripts/price_drop.py` does this with the Stellar CLI
(`--build-only`, `tx simulate`, `tx sign`, `tx send`).

A contract (`C...`) has no keys: its own `__check_auth` decides what it
authorizes, and many admin contracts have none. So for that one call Twin shows
the host the contract's own code with a small check in front, which accepts a
number that only this Twin knows. Everything else in the contract runs as it is,
and the changed code never reaches Twin's stored state.
`scripts/pause_pool.py` pauses Blend's main pool this way. A Stellar asset's
contract has no code to put the check in, so it cannot be impersonated; act as
the asset's issuer instead.

### Traces

Open `/trace` on a running Twin (http://127.0.0.1:8000/trace) to browse the
transactions it applied. The page is part of Twin and loads nothing from
elsewhere. Click a call for its full arguments and memory use; the bar behind a
call's CPU instructions shows its share of the whole.

`twin_trace` returns the same as JSON and as a `text` form. The calls, their arguments,
return values and events come from the host's diagnostic events. The host's
trace hook gives each call's CPU instructions and memory, and the exact
nesting even when a call failed and its caller carried on. Fees come from
the transaction's result and meta.

```
SUCCESS  tx 9e09…  ledger 66005499
invoke_contract   [cpu 4,278,397 · mem 1,491,656]
  ✓ CBAK…QWAO.submit(GCTO…R6PF, GCTO…R6PF, GCTO…R6PF, [{address: GCWV…QJGQ, amount: 100, request_type: 6}, …]) → {collateral: {}, liabilities: {}, supply: {}}
      event [fill_auction, 0, GCWV…QJGQ] = [GCTO…R6PF, 100, {bid: {EURC: 11650994819}, block: 66005299, lot: {XLM: 202235102608, EURC: 92736585}}]
    ✓ EURC.transfer(GCTO…R6PF, CBAK…QWAO, 11824279005) → ()   [cpu 106,538 · mem 16,031]
    ✓ XLM.transfer(CBAK…QWAO, GCTO…R6PF, 202257402962) → ()   [cpu 90,859 · mem 14,079]
auth
  transaction source authorized CBAK…QWAO.submit and 1 call(s) under it
fees (stroops)
  charged 1315429 · inclusion 100 · resources 33593 non-refundable + 1281736 refundable (rent 1277146) · refunded 197319
```

## Sending transactions

Twin applies a transaction the moment it arrives. It checks it against the
ledger it is about to close, as stellar-core would. If the transaction
fails a check, `sendTransaction` returns `ERROR` with stellar-core's
`errorResultXdr` and diagnostic events, and nothing is charged. Otherwise
Twin closes a new ledger holding just that transaction and returns
`PENDING`. `getTransaction` then finds it, so clients that poll for a result
work unchanged. A contract that traps, or runs out of a declared resource,
is applied as `FAILED` and charged, as on mainnet.

Twin uses mainnet's network passphrase, so mainnet contracts behave exactly
as they do on mainnet. That also means a signature made for Twin is valid on
mainnet, so Twin has three guards:

- Twin never forwards a transaction anywhere.
- Every account copied from mainnet has 10^18 added to its sequence number.
  A transaction built against Twin carries that sequence number, so
  mainnet rejects it. A transaction can also name a lower sequence number it
  accepts (`minSeqNum`); Twin refuses one low enough for mainnet to accept.
- A Soroban authorization entry carries no sequence number, so the offset
  does not protect it. Twin therefore refuses any transaction signed by a
  key that controls a mainnet account: the key's own account exists on
  mainnet, or the key is a mainnet signer of the account it signs for. This
  covers transaction signatures and the keys in authorization entries.
  Keys from `stellar keys generate`, funded by Twin's friendbot, are
  accepted. `--allow-real-keys` turns the check off, if you accept the risk.
  With `--offline` Twin cannot ask mainnet, so the check only knows the
  accounts in the cache file.

### Order books

Stellar RPC can read an offer if you know its ID, but cannot list the offers for
a pair of assets. So when a transaction first trades a pair, Twin asks Horizon
which offers there are (`--horizon`), and reads each offer it trades with, and
its seller's balances, from Stellar RPC like any other entry.

The book is the one at the fork. Twin leaves out offers made since, and puts back
the ones mainnet has changed or filled since, as they were, from the ledgers it
reads. If it cannot show yet that a book is complete, as when you continue an old
fork and trade at once, `--strict` refuses the trade. Without `--strict` the trade
goes through with a warning in the log, `twin_info` lists the pair in
`unprovenBooks`, and the transaction cannot go into a bundle. Once Twin has read
enough ledgers, it works the book out again.

The Horizon must be one of the network you forked. Twin asks it which network it
serves, and refuses another one.

A busy pair has thousands of offers, and the first trade on one can take several
seconds. After that it is as fast as any other transaction. Offline, a book that
the file does not hold is served as empty, with a warning.

When an issuer takes away an account's right to hold an asset, the network also
deletes that account's offers and takes its shares out of liquidity pools. Twin
lists those with Horizon too, and checks the list against the account's own
entries. If they do not add up, it stops with an error.

## How exact is it?

Stellar RPC cannot read state at a past ledger, so Twin forks at the latest
ledger and fetches each entry the first time it is read. The fork ledger is
the ledger at which Twin read the network settings when it started, so those
settings are exact by construction.

Every entry records the ledger it was last modified in. If that is at or
before the fork ledger, the value is exactly mainnet's value at the fork, and
Twin marks it `exact`.

Mainnet keeps changing entries after the fork. A ledger's meta holds the value
each entry had before the change, so Twin reads every ledger mainnet closes and
keeps the first such value for each entry. An entry mainnet changed is then
served as it was at the fork, marked `recovered`. If Twin cannot prove a value,
it serves the newest one and marks it `unverified`; `--strict` refuses those
instead. Entries Twin itself writes are marked `local`. `twin_info` reports how
many entries carry each mark, and `twin_drift` lists what mainnet has changed.

Temporary contract entries have one gap. Stellar RPC leaves them out once they
expire, and no ledger's meta records that moment. So a temporary entry mainnet
does not have when Twin first reads it, such as an old oracle price, may have
been there at the fork. Twin serves it as absent and marks it `unverified`.
Reading what you need soon after the fork makes this rare. (Nonces are
temporary too, but random, so a new one was never there.)

`scripts/check-recovery.py` checks this against mainnet: it reads busy entries
from mainnet right after the fork, waits until mainnet has changed them, then
asks Twin. On 15 December 2026 mainnet had changed 22 of them (10 liquidity
pools, 5 trust lines, 4 contract entries and 3 accounts), and Twin returned all
22 as they were at the fork.

### Conformance

`twin conformance` replays transactions mainnet has already applied. It picks
them from recent ledgers, spread over the kinds in the table below and over as
many different contracts as it can. For each one it rebuilds the state it ran on
from mainnet's ledger meta, applies it, and compares the outcome with mainnet's
record byte for byte:

- the result code, return value, events and every entry change;
- separately, every fee charged and refunded, and the fee events.

On 1 January 2027 it picked 1,000 of the 125,228 transactions in ledgers 66295636
to 66296035. Twin replayed 843 of them, calling 126 different contracts. All 843
matched, and so did all 843 fees. The other 157 were skipped, because mainnet's
records do not say all that they read. The
[full report](conformance/2027-01-01.json) lists every transaction.

| Kind | In those ledgers | Replayed | Matched | Fees matched | Skipped |
|---|---|---|---|---|---|
| Contract call | 1,060 | 121 | 121 | 121 | 4 |
| Contract call, fee bump | 22,515 | 120 | 120 | 120 | 4 |
| Contract call, failed | 975 | 107 | 107 | 107 | 17 |
| Restores archived entries | 7 | 5 | 5 | 5 | 2 |
| Extends TTLs | 0 | 0 | 0 | 0 | 0 |
| Offers and path payments | 50,759 | 124 | 124 | 124 | 0 |
| Offers and path payments, failed | 43,378 | 11 | 11 | 11 | 113 |
| Other classic operations | 4,936 | 124 | 124 | 124 | 0 |
| The same, fee bump | 892 | 124 | 124 | 124 | 0 |
| The same, failed | 706 | 107 | 107 | 107 | 17 |

An earlier run, on 15 December 2026, matched 969 of 969, before Twin applied
offers, path payments and most other classic operations
([report](conformance/2026-12-15.json)).

```bash
twin conformance --count 50
```

What this does and does not say:

- Most failed trades cannot be checked. Mainnet's records say which offers a
  trade used, but not which others there were, and that is what most failures
  depend on. So 113 of the 124 picked were skipped.
- For the same reason, a trade is replayed against the offers it used. That
  checks what Twin does with them, not that it would have chosen them from the
  whole book. `scripts/check-books.py` checks that part: it asks Horizon what nine
  trades give at the fork ledger and makes them on Twin. On 1 January 2027, on two
  new forks, all 13 trades that Horizon still priced at the fork ledger agreed: 7
  to the last digit, and 6 but for rounding, where Twin rounds as stellar-core
  does and Horizon's estimate does not.
- No transaction in the sample only extended a TTL, or used AllowTrust,
  BumpSequence, RevokeSponsorship or Inflation, so the rate does not cover those.
- Two things are left out of the comparison, because Stellar RPC does not
  expose them or their order depends on stellar-core's internal state: the
  order of an operation's changes to different entries, and the ledger a TTL
  was last modified in before the transaction.
- Diagnostic events, which carry the CPU and memory counts, are not compared
  either. In a separate check of 75 contract calls, memory matched in all 75.
  Twin's CPU count was higher than mainnet's in 61 and equal in the rest: the
  median difference was 0.16% and the largest 0.49%. Fees were not affected.
- The rate says nothing about two inputs, the random seed and the size of
  mainnet's live state (which sets rent fees). Twin takes both from mainnet's
  records.
- If mainnet's records no longer say what a transaction read, such as a
  temporary entry that has expired since, it is skipped and counted.

### Simulation

Simulation uses soroban-simulation 30.0.1, the crate Stellar RPC 30.0.1 uses,
and follows Stellar RPC's request checks, auth-mode rules, resource
adjustments and response fields.

On 15 December 2026, `scripts/compare-demo.sh` forked mainnet at ledger
66001023 and compared eight calls on three mainnet contracts (the native XLM
token, a stableswap pool and a Wasm token). Seven matched mainnet in every field: return value,
auth, footprint, resources and fee. The eighth, the pool's `get_reserves`,
differed because mainnet traded against the pool after the fork; the script
reports such cases as drift and checks them against mainnet's own records.
That is a sample of eight calls.

## Receipts

A receipt is a short record on a public network that says: from this state of
mainnet, these transactions gave these results. Attach one to a governance
proposal or an upgrade, and anyone can check it without trusting you or
running your setup.

```bash
# 1. Rehearse on a Twin, then save what it did.
twin receipt --out bundle.json --url https://example.com/bundle.json

# 2. Publish bundle.json there, and post the receipt with the command it prints.

# 3. Anyone can check a receipt by its id.
twin verify 1
```

Receipt 1 is the liquidation from the demo, run on an earlier fork with
`TWIN_BUNDLE=<file> ./scripts/price-drop.sh`, which saves the rehearsal as a
bundle. That bundle is
`receipts/blend-liquidation.json`; add `--bundle receipts/blend-liquidation.json`
to check your copy instead of downloading it.

A bundle holds the mainnet entries the transactions read, each with the ledger
it was last modified in, the fork ledger's header, the transactions, and what
each one did. The receipt holds the SHA-256 of each part. `twin verify`

1. reads the receipt, downloads the bundle, and checks the hashes;
2. compares the recorded entries with mainnet. An entry that has changed since
   the fork, or is not there now, cannot be compared, and it says how many
   those are, so check a receipt early. It checks the ledger header too, while
   the endpoint still has that ledger (about a week);
3. replays the transactions offline and compares every result.

It also lists the accounts that were impersonated, the entries that were set
directly, the temporary entries taken as absent, and the order books whose offers
it took from the bundle, so a reader sees what the rehearsal assumed.

Bundles never contain signatures, so no one can submit a rehearsed transaction
to mainnet. A replay therefore takes it that each account signed. That is why
a transaction cannot be bundled if a contract account (`C...`) that Twin was not
acting as, a delegate or an extra signer authorizes it: only the signature would
show the outcome.

A receipt proves that a rehearsal can be repeated from state that matches
mainnet. It does not prove that Twin behaves as mainnet does; that is what the
conformance rate is for.

The contract is `contracts/receipts`. `post(poster, receipt)` needs the
poster's authorization and returns an id, `get(id)` returns the receipt and who
posted it, and `count()` the number posted. It has no owner and cannot be
upgraded, and a receipt cannot be changed.

## What is simulated rather than real

- Which offers are on an order book comes from Horizon, as Stellar RPC cannot
  list them. The offers themselves, and everything else a trade reads, come from
  Stellar RPC and carry a mark.
- A bundle holds the offers a trade met. A replay cannot tell whether the book
  had a better one, so `twin verify` names each book a bundle trades on.
- Friendbot sends real transactions, from an account of Twin's own that it
  fills with XLM as needed.
- The cheat methods write entries directly. No transaction is
  applied, no event is emitted, and XLM or tokens they give do not come from
  any other account. `twin_deal` with `adjustSupply` keeps a token's total
  supply in step; the others do not.
- `twin_mine` and `twin_warp` close empty ledgers. `twin_warp` closes one
  ledger at the target, so the ledgers it skips have no headers in
  `getLedgers`. Time moves only forward.
- `twin_revert` also removes the ledgers and transactions after the snapshot
  from Twin's history.
- To act as an impersonated account, Twin adds a signer of its own to that
  account for the length of one call, as described above. The host runs the
  checks a real signature gets, and recording-mode simulation already budgets
  one signature check per authorizing account. The extra signer makes the
  account entry the host reads slightly larger, so CPU use can differ a
  little from a real signature's.
- To act as an impersonated contract, Twin puts a small check in front of the
  contract's own `__check_auth`, for the length of one call. What the contract's
  own check would have used or refused, such as a spending limit, does not apply.
  If the call also restores that contract's code from the archive, it is not
  charged for compiling it, as it would be on mainnet; simulation does count it.
- Each transaction closes a ledger of its own, at the time on Twin's clock:
  the real time, plus however far `twin_warp` or `twin_mine` moved it.
  Ledgers closed within the same second share their close time. Mainnet
  closes a ledger about every 5 seconds, holding many transactions, and each
  closes later than the last.
- Twin keeps no bucket list, so its ledger headers carry the fork ledger's
  bucket list hash unchanged. Its ledgers have no SCP signatures. Nothing a
  client reads depends on either.
- Twin has no hot archive. A persistent entry that mainnet has evicted
  cannot be read through Stellar RPC, so Twin treats it as absent and cannot
  restore it.
- Twin stores an entry's time to live with the entry. Meta shows TTL
  entries as stellar-core does, but for a TTL Twin has not written, its
  last-modified ledger is the entry's own last-modified ledger.
- stellar-core's order of changes within an operation's meta depends on its
  internal state and cannot be reproduced. For Soroban operations Twin lists
  them in footprint order (read-only first), each entry followed by its
  TTL; for classic operations, in the order the operation first touched
  each entry.
- Where stellar-core would return `txINTERNAL_ERROR` (a failed state read,
  for instance), Twin returns a JSON-RPC error instead.
- `sendTransaction` never returns `DUPLICATE` or `TRY_AGAIN_LATER`, because
  Twin has no queue. Sending a transaction again after it was applied
  returns `ERROR` with `txBAD_SEQ`, as mainnet does.
- `getFeeStats` covers Twin's own ledgers only, so it is all zeros until
  Twin has applied a transaction.
- stellar-core 30.0.0 pins soroban-env-host 30.0.0; Twin uses 30.0.1, whose
  only known difference when enforcing is that it can shorten diagnostic
  events.
- `invoke_time_nsecs` in the `core_metrics` diagnostic events is Twin's own
  timing. The CPU count there can be up to about 0.5% higher than mainnet's, and
  some of the read and write counters differ (see "Conformance").
- `getVersionInfo` names Twin and reports no captive core, since there is none.
- Stellar RPC seeds the host's random number generator at random for each
  simulation; Twin derives the seed from the transaction and the ledger, so
  the same simulation gives the same answer twice.
- `xdrFormat: "json"` is not supported yet; base64 is.
- A fork continued from a `--cache` file starts at the fork ledger's time, not
  now, so recorded oracle prices are as fresh as they were. One continued from a
  `--state` file starts at the time of its own last ledger.
- With `--no-follow`, a key mainnet has no entry for is reported as absent
  even if it existed at the fork and was deleted afterwards, and a longer time
  to live is not seen as a change.
- Twin does not cap a simulation's reads or memory the way Stellar RPC does.
- In a web page Twin is always offline and has no address, so no friendbot. If
  its engine panics, that copy stops, where the server returns an error.

## What Twin focuses on

There are other ways to test against copied Stellar state. Twin's focus is
results you can check:

- It is a server that speaks standard Stellar RPC, so the clients you already
  use work unchanged.
- It runs mainnet's current protocol and copies state as you read it, so there
  is nothing to list up front.
- Every entry says how sure Twin is of it.
- `twin conformance` measures how often Twin matches mainnet, and you can run
  it yourself.
- A receipt lets someone else repeat your rehearsal and compare the results.

## Layout

```
crates/twin-core        state layers, ledger follower, simulation, applying
                        transactions (apply/), conformance, bundles
crates/twin-rpc         JSON-RPC server
crates/twin-cli         the twin binary: fork, conformance, receipt, verify
crates/twin-wasm        the engine for web pages, and the JavaScript that loads it
contracts/receipts      the receipts contract
js/                     TypeScript client and test fixture
conformance/            full reports of published conformance runs
receipts/               the Blend liquidation as a bundle, replayed by the tests
demo/                   the recorded forks that the demos run on
examples/counter        a small contract for make deploy-demo
scripts/                the demos, the installer, and checks against mainnet
site/                   the landing page
assets/logo/            the logo
Makefile, Dockerfile    the commands above, and the images
.github/workflows       runs the tests, publishes the web page, and builds the
                        downloads for each release
```

Run the tests with `cargo test`, here and in `contracts/receipts`. They need no
network. `make test-web` builds the engine for web pages and checks that it gives
the demo's numbers. `js/README.md` says how to run the other JS tests, which need
mainnet.

## On-chain

The receipts contract is on Stellar testnet:

| What | Where |
|---|---|
| Contract | [`CDVOOOD7QPDWSREQERVA4LDVBYAXSN7ORQLWBBL7GCWHNZ4FYBGBGXHO`](https://stellar.expert/explorer/testnet/contract/CDVOOOD7QPDWSREQERVA4LDVBYAXSN7ORQLWBBL7GCWHNZ4FYBGBGXHO) |
| Its code, uploaded | [`0b42bb7c…`](https://stellar.expert/explorer/testnet/tx/0b42bb7c828dd6d2edf2ff8313124a4c237c816a031be4a1b21a0cccfda9ef30) |
| Deployed | [`281bf99a…`](https://stellar.expert/explorer/testnet/tx/281bf99a73b8796476754d0640663524df6eac448b2bba08d2f5b7f47e87c364) |
| Receipt 1 posted | [`314bf50f…`](https://stellar.expert/explorer/testnet/tx/314bf50f0ec14e91bbfe95a5ba58dc9608a223fb49b38f05f1f523836d987f75) |
| Posted by | `GD5NB64RJXNYJMBUJLANBSIMVKQHBIU3C4B7X7O4H7JEXNMKJ225X2FP` |

The code's hash is
`b9e04d9e3b9cc1d82507ecdc685f404029032d59ecf2790bebabbf654e75ca66`, which is
what `stellar contract build` gave for `contracts/receipts` with Stellar CLI
30.0.1. Testnet is reset from time to time, which erases contracts on it.

Twin itself runs on your machine. Transactions applied on a Twin are not on any
public network.

## How Twin was built

Built from scratch during the hackathon, with AI coding help (Claude). The first
commits were made together once the first parts worked, so they sit seconds
apart.

## License

Apache-2.0.

"Stellar" is a trademark of the Stellar Development Foundation. This is
independent software, not affiliated with, sponsored or endorsed by the Stellar
Development Foundation.
