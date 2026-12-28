/**
 * Runs Twin off the page's own thread, so that the page keeps moving while a
 * contract runs. Answers `{ id, method, args }` with `{ id, result }` or
 * `{ id, error }`, after one `{ ready }` with the loan's first state.
 */
import "./stellar-sdk.min.js";
import { Loan } from "./loan.js";
import { loadEngine } from "./twin-engine.mjs";

const loan = await start();

self.onmessage = async ({ data: { id, method, args } }) => {
  try {
    self.postMessage({ id, result: await loan[method](...args) });
  } catch (error) {
    self.postMessage({ id, error: String(error) });
  }
};

async function start() {
  try {
    const [engine, recording] = await download(["twin.wasm.gz", "mainnet.fork"]);
    // Offline, Twin warns of each entry that the recording does not hold. Here
    // those are the visitor's own, which do not exist on mainnet either.
    const twin = await (await loadEngine(engine, { warn() {} })).start(recording);
    const loan = await Loan.start(twin, self.StellarSdk);
    self.postMessage({ ready: await loan.fallTo(0) });
    return loan;
  } catch (error) {
    self.postMessage({ failed: String(error) });
    throw error;
  }
}

/** Fetches files at once, and tells the page how much of them has arrived. */
async function download(names) {
  const responses = await Promise.all(names.map((name) => fetch(new URL(name, import.meta.url))));
  let [arrived, total] = [0, 0];
  for (const { ok, status, url, headers } of responses) {
    if (!ok) throw new Error(`${url} answered ${status}`);
    total += Number(headers.get("content-length"));
  }
  const counted = responses.map(({ body }) => {
    const counter = new TransformStream({
      transform(chunk, stream) {
        arrived += chunk.length;
        self.postMessage({ progress: total === 0 ? 0 : Math.min(arrived / total, 1) });
        stream.enqueue(chunk);
      },
    });
    return new Response(body.pipeThrough(counter)).arrayBuffer();
  });
  return Promise.all(counted);
}
