// The page's counts of every open loan in Blend's v2 pools. loans.json lists
// them, by pool, as they were at the recording's ledger. Needs no network.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { page, sdk, startTwin } from "./engine.mjs";

const { Account, Address, Contract, Networks, TransactionBuilder } = sdk;
const { nativeToScVal, scValToNative, xdr } = sdk;
const { PriceDrop } = await import(new URL("price-drop.mjs", page));

/** Reflector's two oracles: prices from exchanges, and from Stellar's own markets. */
const FEEDS = [
  "CAFJZQWSED6YAWZU3GWRTOCNPPCGBN32L7QV43XX5LZLFTK6JLN34DLN",
  "CALI2BYU2JE6WVRUFYTS6MSBNEHGJ35P4AVCZYF3B6QOE3QKOB2PLE6M",
];
const MAIN_POOL = "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO";
/** Blend's errors when an auction would take too much of a loan, or too little. */
const WRONG_SIZE = /Error\(Contract, #121[34]\)/;

const loans = JSON.parse(await readFile(new URL("loans.json", import.meta.url)));
const twin = await startTwin();
const demo = await PriceDrop.start(twin, sdk, []);

const address = (text) => new Address(text).toScVal();
const u32 = (number) => nativeToScVal(number, { type: "u32" });

async function read(contract, fn, ...args) {
  const transaction = new TransactionBuilder(new Account(demo.visitor, "0"), {
    fee: "100",
    networkPassphrase: Networks.PUBLIC,
  })
    .addOperation(new Contract(contract).call(fn, ...args))
    .setTimeout(0)
    .build();
  const { error, results } = await twin.rpc("simulateTransaction", {
    transaction: transaction.toXdr("base64"),
  });
  if (error) throw new Error(error);
  return scValToNative(xdr.ScVal.fromXdr(results[0].xdr, "base64"));
}

/** Whether Blend would let anyone start to liquidate this loan now. */
async function canLiquidate(pool, borrower) {
  const reserves = await read(pool, "get_reserve_list");
  const { collateral, liabilities } = await read(pool, "get_positions", address(borrower));
  const tokens = (side) => xdr.ScVal.scvVec(Object.keys(side).map((i) => address(reserves[i])));
  const [bid, lot] = [tokens(liabilities), tokens(collateral)];
  try {
    await read(pool, "new_auction", u32(0), address(borrower), bid, lot, u32(100));
    return true;
  } catch (error) {
    return WRONG_SIZE.test(error.message);
  }
}

test("the counts in the chart are Blend's own answers", async () => {
  const html = String(await readFile(new URL("index.html", page)));
  const rows = [...html.matchAll(/<th scope="row">−?(\d+)%<\/th><td>(\d+) of (\d+)<\/td>/g)];
  assert.equal(rows.length, 5);
  for (const [percent, count, total] of rows.map((row) => row.slice(1).map(Number))) {
    if (percent > 0) await demo.drop(percent, FEEDS);
    const broken = {};
    for (const [pool, borrowers] of Object.entries(loans)) {
      broken[pool] = 0;
      for (const borrower of borrowers) broken[pool] += await canLiquidate(pool, borrower);
    }
    const sum = Object.values(broken).reduce((a, b) => a + b);
    assert.deepEqual([sum, Object.values(loans).flat().length], [count, total], `at ${percent}%`);
    if (percent === 61) assert.deepEqual([broken[MAIN_POOL], loans[MAIN_POOL].length], [0, 29]);
  }
});
