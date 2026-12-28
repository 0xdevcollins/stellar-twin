// What the page shows, from the files in target/page/. `npm test` builds them
// first. Needs no network.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { gzipSync } from "node:zlib";
import { page, record } from "./engine.mjs";

const { story } = await import(new URL("story.js", page));
const read = (name) => readFile(new URL(name, page));
const recorded = JSON.parse(await read("recorded.json"));
const { falls, liquidations } = recorded;
const start = falls[0];

/** What a visitor reads in one state, each fact on a line. */
const shown = (state) => {
  const { title, lead, button, copyPrice, facts } = story(state, start);
  const lines = Object.values(facts).map(({ value, note }) => `${value} (${note})`);
  return { title, lead, button: button.label, copyPrice, facts: lines };
};

test("the saved run is what the engine gives", async () => {
  // Each run makes a new address for the visitor, and one call shows it.
  const anyone = ({ visitor, ...run }) => {
    const short = `${visitor.slice(0, 4)}…${visitor.slice(-4)}`;
    return JSON.parse(JSON.stringify(run).replaceAll(short, "visitor"));
  };
  assert.deepEqual(anyone(await record()), anyone(recorded));
});

test("a fall of 60% can be liquidated", () => {
  const dropped = shown(falls[60]);
  assert.equal(dropped.title, "Now anyone can liquidate it.");
  assert.match(dropped.lead, /At \$0\.0440, that part no longer covers the debt/);
  assert.equal(dropped.button, "Liquidate this loan");
  assert.equal(dropped.copyPrice, "$0.0440 on");
  assert.deepEqual(dropped.facts, [
    "23.76M USDC (99.3% of all debt in this pool)",
    "$30.7M of XLM (698.5M XLM, worth $76.9M on mainnet)",
    "0.92 (Below 1.00, anyone can liquidate it)",
  ]);

  const liquidated = shown(liquidations[60]);
  assert.equal(liquidated.title, "You liquidated it.");
  assert.match(liquidated.lead, /paid 15\.9M USDC and received 413\.5M XLM, worth \$18\.2M/);
  assert.equal(liquidated.button, "Undo everything");
  assert.deepEqual(liquidated.facts, [
    "7.84M USDC (Was 23.76M USDC)",
    "$12.5M of XLM (285.0M XLM, was 698.5M)",
    "1.14 (Safe again, above 1.00)",
  ]);
});

test("the loan is safe up to 56%, and has no price from 61%", () => {
  assert.equal(shown(falls[56]).title, "At 56%, it is safe.");
  assert.match(shown(falls[56]).lead, /health is 1\.01/);
  assert.equal(shown(falls[57]).title, "Now anyone can liquidate it.");
  assert.deepEqual(Object.keys(liquidations), ["57", "58", "59", "60"]);
  for (const state of falls.slice(61)) {
    const { title, copyPrice, facts } = shown(state);
    assert.equal(title, `At ${state.fall}%,\nnobody can.`);
    assert.equal(copyPrice, "no price on");
    assert.match(facts[2], /^No answer/);
  }
});

test("the calls are the ones Blend made", () => {
  const lines = liquidations[60].calls.map((calls) =>
    calls.map(({ depth, who, call, result }) => {
      return `${"  ".repeat(depth)}${who} ${call}${result ? ` → ${result}` : ""}`;
    }),
  );
  const [opened, taken] = lines;
  assert.equal(opened[0], "CBAK…QWAO new_auction(GCTS…JUF6, 67%)");
  assert.ok(opened.includes("    CAFJ…4DLN price(XLM, 5 min before) → 0.1100469"));
  assert.match(taken[0], /^CBAK…QWAO submit\(G/);
  assert.deepEqual(taken.slice(1), [
    "  USDC transfer(you → Blend, 16,078,293.85)",
    "  XLM transfer(Blend → you, 413,537,353.51)",
    "  USDC transfer(Blend → you, 159,191.03)",
  ]);
});

test("the page starts with the words and numbers it has with Twin", async () => {
  const html = String(await read("index.html"));
  const { title, lead, facts } = shown(start);
  assert.ok(html.includes(`>${title}</h1>`));
  assert.ok(html.includes(`>${lead}</p>`));
  for (const fact of facts) {
    const [, value, note] = fact.match(/^(.*) \((.*)\)$/);
    assert.ok(html.includes(`"value">${value}</dd><dd class="note">${note}</dd>`), fact);
  }
  // Health is 1 where the price has fallen by as much as the health is above 1.
  assert.ok(html.includes(`Liquidation line<br>$${(start.price / start.health).toFixed(4)}<`));
  assert.ok(html.includes(`>$${start.price.toFixed(4)}<br>on mainnet<`));
});

test("the page says how much it downloads", async () => {
  const files = await Promise.all(["twin.wasm.gz", "mainnet.fork", "stellar-sdk.min.js"].map(read));
  // Web servers compress the SDK. The other two are compressed files.
  files.push(gzipSync(files.pop()));
  const size = files.reduce((sum, file) => sum + file.length, 0);
  assert.match(String(await read("index.html")), new RegExp(`Loading your copy, ${(size / 1e6).toFixed(1)} MB`));
});
