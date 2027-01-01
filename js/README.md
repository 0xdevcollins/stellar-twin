# stellar-twin-js

TypeScript helpers for [Twin](../README.md), a writable copy of Stellar
mainnet that runs on your machine.

Twin speaks the standard Stellar RPC, so you use the Stellar JS SDK against it
unmodified. This package adds two things the SDK does not have:

- `Twin`, a typed client for Twin's own `twin_*` methods: set balances and
  storage, act as any account, mine ledgers, move time, snapshot and revert,
  trace a transaction.
- `startTwin`, a test fixture that forks mainnet on a free port, hands you
  funded accounts, and stops Twin when you are done.

## Install

You need Node 22.12 or later and `twin`
([install it](../README.md#install), or run `cargo build --release` in the
repository's root). The package is not on npm, so pack it from this folder:

```bash
npm ci
npm pack
```

Then, in your project:

```bash
npm install @stellar/stellar-sdk@17.4.0 /path/to/stellar-twin/js/stellar-twin-js-0.1.0.tgz
```

## Example

```ts
// usdc.test.ts
import assert from "node:assert/strict";
import { after, test } from "node:test";
import { Asset, Networks, Operation, rpc, TransactionBuilder } from "@stellar/stellar-sdk";
import { startTwin } from "stellar-twin-js";

const USDC = new Asset("USDC", "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN");

const twin = await startTwin();
after(() => twin.stop());
const server = new rpc.Server(twin.url, { allowHttp: true });
const [alice, bob] = twin.keypairs;

test("Alice pays Bob in mainnet's USDC", async () => {
  await twin.setBalance(alice, USDC, 1_000_0000000n); // in the smallest unit
  await twin.setBalance(bob, USDC, 0n); // gives Bob a trust line

  const payment = new TransactionBuilder(await server.getAccount(alice.publicKey()), {
    fee: "100",
    networkPassphrase: Networks.PUBLIC,
  })
    .addOperation(Operation.payment({ destination: bob.publicKey(), asset: USDC, amount: "250" }))
    .setTimeout(30)
    .build();
  payment.sign(alice);
  const { hash } = await server.sendTransaction(payment);
  await server.pollTransaction(hash);

  const { balanceEntry } = await server.getAssetBalance(bob.publicKey(), USDC);
  assert.equal(balanceEntry?.amount, "2500000000");
});
```

```bash
TWIN_BIN=/path/to/stellar-twin/target/release/twin node --test usdc.test.ts
```

(Node 22.12 to 22.17 also needs `--experimental-strip-types`.)

For a Twin that is already running, use `new Twin("http://127.0.0.1:8000")`.

`startTwin` finds the binary from its `bin` option, then `TWIN_BIN`, then
`twin` on your PATH, and the port from its `port` option, then `TWIN_PORT`,
then any free one. It gives Twin a temporary home with new keys, so your own
`~/.twin` is never touched.

## Good to know

- `twin.withSnapshot(async () => { ... })` undoes everything its callback did
  to the state, so tests can share one Twin. It does not undo
  `impersonate`; call `stopImpersonating`.
- `mine` and `warp` put Twin's clock ahead of yours. The SDK's
  `setTimeout(30)` counts from your clock, so Twin can then answer
  `txTooLate`. Use `setTimeout(0)`, or `timeoutInSeconds: 0` with
  `contract.Client`.
- `impersonate` takes a contract (`C...`) too, for a protocol whose admin is one.
- `contract.Client` will not send a call that another account has to authorize
  until that account signs, even if Twin impersonates it. Use
  `server.prepareTransaction` and `server.sendTransaction` for those.
- To fund a new account, use `server.fundAddress(address)`, as on testnet, or
  `twin.setBalance(address, "native", amount)` for any amount.

## Tests

The tests run the unmodified SDK 17.4.0 and this client against a live Twin,
so they need internet access to a mainnet RPC.

```bash
npm ci
TWIN_BIN=/path/to/stellar-twin/target/release/twin npm test
```

Twin forks from a public endpoint, which limits how often it can be called. Set
`TWIN_RPC` to fork from your own.

`npm run test:web` tests Twin's engine for web pages (`crates/twin-wasm`)
instead. It builds that first, so it needs Rust with the
`wasm32-unknown-unknown` target, and no network.

## License

Apache-2.0.
