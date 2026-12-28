// Twin's engine as a web page runs it: the build in target/web-engine/, on the
// fork in demo/. `npm run test:web` builds it first. Needs no network.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { suite, test } from "node:test";
import { gzipSync } from "node:zlib";
import * as StellarSdk from "@stellar/stellar-sdk";

const root = new URL("../../../", import.meta.url);
const built = new URL("target/web-engine/", root);
const { EngineError, RpcError, loadEngine } = await import(new URL("twin-engine.mjs", built));
const { PriceDrop } = await import(new URL("price-drop.mjs", built));

const wasm = await readFile(new URL("twin.wasm", built));
const fork = await readFile(new URL("demo/mainnet.json.gz", root));
const warnings = [];
const engine = await loadEngine(wasm, { warn: (text) => warnings.push(text) });

const refused = (reason, message) => (error) => {
  assert.ok(error instanceof EngineError, String(error));
  assert.equal(error.reason, reason);
  assert.match(error.message, message);
  return true;
};

/** As `make demo` prints it. */
const shown = (amount, digits = 2) =>
  amount.toLocaleString("en-US", { minimumFractionDigits: digits, maximumFractionDigits: digits });
const held = (rows) => rows.map((row) => `${shown(row.amount)} ${row.name}`);
const health = (loans) => loans.map((loan) => shown(loan.health));

suite("the price drop of make demo", async () => {
  const twin = await engine.start(fork);
  const demo = await PriceDrop.start(twin, StellarSdk);

  test("gives the demo's numbers, and goes back", async () => {
    const before = await demo.survey();
    assert.equal(shown(before.xlmPrice, 4), "0.1186");
    assert.deepEqual(health(before.loans), ["1.54", "1.76", "1.39"]);

    await demo.drop(40);
    const dropped = await demo.survey();
    assert.equal(shown(dropped.xlmPrice, 4), "0.0712");
    assert.deepEqual(health(dropped.loans), ["0.93", "1.06", "0.83"]);
    assert.equal(dropped.loans.filter((loan) => loan.health < 1).length, 2);

    const done = await demo.liquidate(dropped.loans[0]);
    assert.equal(done.percent, 66);
    assert.deepEqual(held(done.paid), ["1,277.65 EURC"]);
    assert.deepEqual(held(done.received), ["22,072.72 XLM"]);
    assert.equal(shown(done.loan.health), "1.15");

    const trace = await demo.trace(done.filled);
    assert.equal(trace.status, "SUCCESS");
    assert.match(trace.text, /EURC\.transfer\(/);

    await demo.undo();
    const after = await demo.survey();
    assert.equal(after.xlmPrice, before.xlmPrice);
    assert.deepEqual(health(after.loans), health(before.loans));
    await assert.rejects(demo.trace(done.filled), RpcError);
  });

  test("drops from mainnet's price each time, by up to 60%", async () => {
    const { xlmPrice } = await demo.survey();
    for (const percent of [40, 60]) {
      await demo.drop(percent);
      const now = (await demo.survey()).xlmPrice;
      assert.equal(shown(now, 6), shown((xlmPrice * (100 - percent)) / 100, 6));
    }
    // Past 60% Blend's oracle gives no price, so nobody can be liquidated.
    await demo.drop(61);
    const { xlmPrice: none, loans } = await demo.survey();
    assert.equal(none, null);
    assert.deepEqual(loans.map((loan) => loan.health), [null, null, null]);
    await demo.undo();
    assert.equal((await demo.survey()).xlmPrice, xlmPrice);
  });
});

test("every Twin is a copy of its own", async () => {
  const [mine, yours] = await Promise.all([engine.start(fork), engine.start(fork)]);
  const latest = async (twin) => (await twin.rpc("getLatestLedger")).sequence;
  const forked = await latest(yours);
  await mine.rpc("twin_mine", { count: 3 });
  assert.equal(await latest(mine), forked + 3);
  assert.equal(await latest(yours), forked);
});

test("answers like the server, offline", async () => {
  const twin = await engine.start(fork);
  const info = await twin.rpc("twin_info");
  assert.equal(info.offline, true);
  assert.equal(info.upstream, null);
  assert.equal(info.allowRealKeys, false);
  assert.ok(info.marks.recovered > 0);

  const network = await twin.rpc("getNetwork");
  assert.equal(network.passphrase, StellarSdk.Networks.PUBLIC);
  assert.ok(!("friendbotUrl" in network), "a page has no friendbot to call");

  await assert.rejects(twin.rpc("getNothing"), (error) => {
    assert.ok(error instanceof RpcError);
    assert.equal(error.method, "getNothing");
    assert.equal(error.code, -32601);
    return true;
  });
  // What the recording does not hold is absent, and Twin says so.
  const { Keypair, xdr } = StellarSdk;
  const nobody = Keypair.random().publicKey();
  const accountId = Keypair.fromPublicKey(nobody).xdrAccountId();
  const key = xdr.LedgerKey.account(new xdr.LedgerKeyAccount({ accountId })).toXdr("base64");
  assert.deepEqual((await twin.rpc("getLedgerEntries", { keys: [key] })).entries, []);
  assert.equal((await twin.rpc("twin_info")).notInCache, info.notInCache + 1);
  assert.equal(warnings.at(-1), `not in the cache, so served as absent: account ${nobody}`);

  // History from before the fork is mainnet's, which a page cannot ask.
  await assert.rejects(twin.rpc("getLedgers", { startLedger: info.forkLedger - 5 }), /offline/);

  const request = { jsonrpc: "2.0", id: 7, method: "getHealth" };
  const [reply] = await twin.send([request, { ...request, id: undefined }]);
  assert.equal(reply.id, 7);
  assert.equal(await twin.send({ ...request, id: undefined }), null);
});

test("takes the time and its random bytes from the page", async () => {
  let time = Date.UTC(2027, 0, 1);
  const asked = [];
  const page = {
    now: () => time,
    random: (bytes) => {
      asked.push(bytes.length);
      crypto.getRandomValues(bytes);
    },
  };
  const twin = await (await loadEngine(wasm, page)).start(fork);
  // The keys it signs with for impersonated accounts and for friendbot.
  assert.deepEqual(asked, [32, 32]);

  const latest = await twin.rpc("getLatestLedger");
  const close = async () => Number((await twin.rpc("twin_mine")).latestLedgerCloseTime);
  // A recorded fork goes on from its own time, not from today's.
  const first = await close();
  assert.ok(first - Number(latest.closeTime) <= 10);
  time += 3600_000;
  assert.ok((await close()) - first >= 3600);
});

test("replays receipt 1's bundle to the recorded results", async () => {
  const file = await readFile(new URL("receipts/blend-liquidation.json", root));
  const replay = await engine.replay(file);
  assert.equal(replay.transactions, 3);
  assert.equal(replay.same, true);
  assert.equal(replay.forkLedger, 66006431);
  assert.equal(
    replay.hashes.results,
    "535343cb6f4a05616db077460b4bed86100ad67fed92ac9f1b9a5546e1ae7569",
  );

  const changed = JSON.parse(file);
  changed.results[2].ledger += 1;
  assert.equal((await engine.replay(Buffer.from(JSON.stringify(changed)))).same, false);
  await assert.rejects(engine.replay(Buffer.from("{}")), refused("file", /cannot replay/));
});

test("says what is wrong when it cannot run", async (t) => {
  await assert.rejects(loadEngine(Buffer.from("<!DOCTYPE html>")), refused("file", /twin\.wasm/));
  await assert.rejects(loadEngine(gzipSync(wasm).subarray(0, 5000)), refused("file", /damaged/));
  await assert.rejects(engine.start(Buffer.from("no fork")), refused("file", /not a Twin cache/));
  // An instruction this browser does not know.
  const newer = Buffer.concat([wasm.subarray(0, 8), Buffer.from([0x7f, 0x00])]);
  await assert.rejects(loadEngine(newer), refused("unsupported", /current version of Chrome/));

  const { WebAssembly } = globalThis;
  t.after(() => {
    globalThis.WebAssembly = WebAssembly;
  });
  delete globalThis.WebAssembly;
  await assert.rejects(loadEngine(wasm), refused("unsupported", /no WebAssembly/));
});

test("loads the engine gzipped", async () => {
  const twin = await (await loadEngine(gzipSync(wasm))).start(fork);
  assert.equal((await twin.rpc("getHealth")).status, "healthy");
  assert.ok(twin.memory > 0);
});

test("does not go on after the engine failed", async () => {
  let fail = false;
  const failing = await loadEngine(wasm, {
    now: () => {
      if (fail) throw new Error("no clock");
      return Date.now();
    },
  });
  const twin = await failing.start(fork);
  assert.equal((await twin.rpc("getHealth")).status, "healthy");
  fail = true;
  await assert.rejects(twin.rpc("twin_mine"), refused("stopped", /no clock/));
  fail = false;
  await assert.rejects(twin.rpc("getHealth"), refused("stopped", /Start a new Twin/));
  assert.equal((await (await failing.start(fork)).rpc("getHealth")).status, "healthy");
});
