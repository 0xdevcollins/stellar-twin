/** The `twin_*` methods through the `Twin` client, checked through the SDK. */

import assert from "node:assert/strict";
import { after, test } from "node:test";
import {
  Address,
  Asset,
  Contract,
  Keypair,
  Networks,
  nativeToScVal,
  Operation,
  rpc,
  scValToNative,
  TransactionBuilder,
  xdr,
} from "@stellar/stellar-sdk";
import { startTwin, TwinError } from "../src/index.ts";
import {
  build,
  POOL,
  submit,
  USDC,
  USDC_ISSUER,
  WASM_TOKEN,
  XLM,
  XLM_CONTRACT,
} from "./util.ts";

const twin = await startTwin();
after(() => twin.stop());
const server = new rpc.Server(twin.url, { allowHttp: true });
const [alice, bob] = twin.keypairs as [Keypair, Keypair];
const XLM_ASSET = Asset.native();

const xlmBalance = async (account: Keypair) =>
  (await server.getAccountEntry(account.publicKey())).balance;
const usdcBalance = async (holder: string) =>
  (await server.getAssetBalance(holder, USDC)).balanceEntry?.amount;

test("info and accounts", async () => {
  const info = await twin.info();
  assert.equal(info.sequenceOffset, (10n ** 18n).toString());
  assert(info.latestLedger >= info.forkLedger);
  assert.deepEqual(
    await twin.accounts(),
    twin.keypairs.map((k) => k.publicKey()),
  );
});

test("Twin's errors keep its message and code", async () => {
  await assert.rejects(twin.setBalance("alice", XLM_ASSET, 1n), (error) => {
    assert(error instanceof TwinError);
    assert.equal(error.code, -32602);
    assert.match(error.message, /"alice" is not an account/);
    return true;
  });
});

test("setBalance: XLM, a trust line, and a contract's balance", async () => {
  await twin.setBalance(bob, XLM_ASSET, 42n * XLM);
  assert.equal(await xlmBalance(bob), 42n * XLM);

  await twin.setBalance(bob, USDC, "5000000");
  assert.equal(await usdcBalance(bob.publicKey()), "5000000");

  await twin.setBalance(new Address(POOL), USDC, 7n);
  assert.equal(await usdcBalance(POOL), "7");
});

test("deal: a balance and the supply of a Wasm token", async () => {
  const read = async (method: string, args = {}) =>
    (await server.queryContract<bigint>(WASM_TOKEN, method, args)).result;

  const deal = await twin.deal(WASM_TOKEN, alice, 1_000n, { adjustSupply: true });
  assert.equal(deal.previousBalance, "0");
  assert.equal(await read("balance", { account: alice.publicKey() }), 1_000n);

  const { previous, now } = deal.totalSupply ?? {};
  assert.equal(BigInt(now ?? 0) - BigInt(previous ?? 0), 1_000n);
  assert.equal((await read("total_supply")).toString(), now);
});

test("setStorage writes an entry, and null deletes it", async () => {
  const key = nativeToScVal("twin", { type: "symbol" });
  await twin.setStorage(WASM_TOKEN, key, nativeToScVal(7, { type: "u32" }));
  const { val } = await server.getContractData(WASM_TOKEN, key);
  assert(val.type === "contractData");
  assert.equal(scValToNative(val.value.val), 7);

  const { removed } = await twin.setStorage(WASM_TOKEN, key, null);
  assert.equal(removed, true);
  await assert.rejects(server.getContractData(WASM_TOKEN, key));
});

test("setLedgerEntry and removeLedgerEntry", async () => {
  const accountId = alice.xdrAccountId();
  const entry = xdr.LedgerEntryData.data(
    new xdr.DataEntry({
      accountId,
      dataName: "twin",
      dataValue: new Uint8Array([1, 2, 3]),
      ext: xdr.DataEntryExt.v0(),
    }),
  );
  const key = xdr.LedgerKey.data(new xdr.LedgerKeyData({ accountId, dataName: "twin" }));

  await twin.setLedgerEntry(entry);
  assert.deepEqual((await server.getLedgerEntry(key)).val.toXdr(), entry.toXdr());
  assert.equal((await twin.removeLedgerEntry(key)).removed, true);
  assert.equal((await server.getLedgerEntries(key)).entries.length, 0);
});

test("setCode replaces a contract's code", async () => {
  const methods = async () => (await server.getContractMethods(WASM_TOKEN)).map((m) => m.name);
  assert(!(await methods()).includes("get_reserves"));

  await twin.withSnapshot(async () => {
    const wasm = await server.getContractWasmByContractId(POOL);
    const { wasmHash, previousWasmHash } = await twin.setCode(WASM_TOKEN, { wasm });
    assert((await methods()).includes("get_reserves"));

    await twin.setCode(WASM_TOKEN, { wasmHash: previousWasmHash });
    assert(!(await methods()).includes("get_reserves"));
    assert.notEqual(wasmHash, previousWasmHash);
  });
});

test("mine and warp move ledgers and time forward", async () => {
  await twin.withSnapshot(async () => {
    const start = await server.getLatestLedger();
    const mined = await twin.mine(3, 5);
    assert.equal(mined.latestLedger, start.sequence + 3);
    assert.equal(Number(mined.latestLedgerCloseTime), Number(start.closeTime) + 15);

    const warped = await twin.warp({ ledgers: 100, seconds: 3600 });
    assert.equal(warped.latestLedger, mined.latestLedger + 100);
    assert.equal(
      Number(warped.latestLedgerCloseTime),
      Number(mined.latestLedgerCloseTime) + 3600,
    );
    assert.equal((await server.getLatestLedger()).sequence, warped.latestLedger);
  });
});

test("impersonate: USDC's issuer pays, unsigned", async () => {
  await twin.setBalance(alice, USDC, 0n);
  const payment = Operation.payment({
    destination: alice.publicKey(),
    asset: USDC,
    amount: "100",
  });
  await assert.rejects(submit(server, await build(server, USDC_ISSUER, payment)), /txBadAuth/);

  await twin.impersonate(USDC_ISSUER);
  await submit(server, await build(server, USDC_ISSUER, payment));
  assert.equal(await usdcBalance(alice.publicKey()), (100n * XLM).toString());

  await twin.stopImpersonating(USDC_ISSUER);
  await assert.rejects(submit(server, await build(server, USDC_ISSUER, payment)), /txBadAuth/);
});

test("impersonate: a contract call the issuer authorizes, sent by Alice", async () => {
  const before = await xlmBalance(bob);
  const call = new Contract(XLM_CONTRACT).call(
    "transfer",
    new Address(USDC_ISSUER).toScVal(),
    new Address(bob.publicKey()).toScVal(),
    nativeToScVal(XLM, { type: "i128" }),
  );
  await twin.impersonate(USDC_ISSUER);
  const prepared = await server.prepareTransaction(await build(server, alice.publicKey(), call));
  const { txHash } = await submit(server, prepared, alice);
  await twin.stopImpersonating(USDC_ISSUER);
  assert.equal(await xlmBalance(bob), before + XLM);

  const trace = await twin.trace(txHash);
  assert.equal(trace.status, "SUCCESS");
  assert.equal(trace.calls[0]?.function, "transfer");
  assert.equal(trace.calls[0].contract, XLM_CONTRACT);
  assert.match(trace.text, /XLM\.transfer/);
});

test("snapshot and revert", async () => {
  const before = { xlm: await xlmBalance(bob), ledger: (await server.getLatestLedger()).sequence };
  const pay = async () => {
    const payment = Operation.payment({
      destination: bob.publicKey(),
      asset: XLM_ASSET,
      amount: "1",
    });
    return submit(server, await build(server, alice.publicKey(), payment), alice);
  };

  const { id } = await twin.snapshot();
  const { txHash } = await pay();
  assert.equal(await xlmBalance(bob), before.xlm + XLM);
  await twin.revert(id);
  assert.equal(await xlmBalance(bob), before.xlm);
  assert.equal((await server.getLatestLedger()).sequence, before.ledger);
  assert.equal((await server.getTransaction(txHash)).status, "NOT_FOUND");

  // withSnapshot reverts when the callback throws, and passes the error on.
  const failing = twin.withSnapshot(async () => {
    await pay();
    throw new Error("stop");
  });
  await assert.rejects(failing, /stop/);
  assert.equal(await xlmBalance(bob), before.xlm);
});

test("drift lists what mainnet changed since the fork", async () => {
  const drift = await twin.drift();
  assert.equal(drift.forkLedger, (await twin.info()).forkLedger);
  assert(drift.throughLedger >= drift.forkLedger);
  for (const { firstChange, lastChange } of [...drift.changed, ...drift.ttlOnly]) {
    assert(drift.forkLedger < firstChange && firstChange <= lastChange);
  }
});

test("a bundle repeats everything these tests did, without signatures", async () => {
  const bundle = await twin.bundle();
  assert(bundle.results.length > 0);
  const transactions = bundle.transactions.filter((step) => step.type === "transaction");
  assert.equal(transactions.length, bundle.results.length);
  assert(transactions.some((t) => t.impersonated.includes(USDC_ISSUER)));
  for (const { envelope } of transactions) {
    const transaction = TransactionBuilder.fromXdr(envelope, Networks.PUBLIC);
    assert.equal(transaction.signatures.length, 0);
  }
});
