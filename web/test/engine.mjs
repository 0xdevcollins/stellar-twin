/** The page's Twin and its loan in Node, on the files of target/page/. */
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";

export const page = new URL("../../target/page/", import.meta.url);
export const sdk = createRequire(import.meta.url)("@stellar/stellar-sdk");

/** The clock stands still, so that each run gives the same numbers. */
export async function startTwin() {
  const { loadEngine } = await import(new URL("twin-engine.mjs", page));
  const [wasm, recording] = await Promise.all(
    ["twin.wasm.gz", "mainnet.fork"].map((name) => readFile(new URL(name, page))),
  );
  return (await loadEngine(wasm, { now: () => 0, warn() {} })).start(recording);
}

/**
 * Every fall the handle can reach, and every liquidation Blend accepts. The
 * same `visitor` gives the same run; without one, it is a random address.
 */
export async function record(visitor) {
  const { Loan } = await import(new URL("loan.js", page));
  const loan = await Loan.start(await startTwin(), sdk, visitor);
  const falls = [];
  const liquidations = {};
  for (let percent = 0; percent <= 70; percent++) {
    const state = await loan.fallTo(percent);
    falls.push(state);
    if (state.health !== null && state.health < 1) liquidations[percent] = await loan.liquidate();
  }
  return { visitor: loan.visitor, falls, liquidations };
}
