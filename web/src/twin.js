/**
 * The page's Twin: the real one in a worker, or the saved run of recorded.json
 * where that cannot start. Both have `start`, the loan before any fall, and
 * `fallTo(percent)` and `liquidate()`, which give the states loan.js describes.
 */

/** With nothing new from the worker for this long, it is not going to start. */
const STALLED_MS = 20_000;

/**
 * Starts Twin in a worker. Calls `onProgress` with how much of it has arrived,
 * from 0 to 1. Fails with an error whose `reason` is "start", "slow" or "stop".
 */
export function startTwin(onProgress) {
  const worker = new Worker(new URL("twin-worker.js", import.meta.url), { type: "module" });
  const calls = new Map();
  let lastId = 0;
  let failure = null;

  const call = (method, ...args) =>
    new Promise((resolve, reject) => {
      if (failure) return reject(failure);
      calls.set(++lastId, { resolve, reject });
      worker.postMessage({ id: lastId, method, args });
    });

  return new Promise((resolve, reject) => {
    let timer;
    const fail = (reason, message) => {
      clearTimeout(timer);
      worker.terminate();
      failure = Object.assign(new Error(message), { reason });
      reject(failure);
      for (const waiting of calls.values()) waiting.reject(failure);
      calls.clear();
    };
    const wait = () => {
      clearTimeout(timer);
      timer = setTimeout(() => fail("slow", "Twin took too long to start"), STALLED_MS);
    };
    wait();

    worker.onerror = (event) => fail("start", event.message ?? "the worker did not start");
    worker.onmessage = ({ data }) => {
      if (data.failed) {
        fail("start", data.failed);
      } else if (data.ready) {
        clearTimeout(timer);
        resolve({
          start: data.ready,
          fallTo: (percent) => call("fallTo", percent),
          liquidate: () => call("liquidate"),
        });
      } else if (data.progress !== undefined) {
        wait();
        onProgress(data.progress);
      } else if (data.error) {
        fail("stop", data.error);
      } else {
        calls.get(data.id)?.resolve(data.result);
        calls.delete(data.id);
      }
    };
  });
}

/** The saved run. record.mjs made it with the engine this page runs. */
export async function openRecording() {
  const response = await fetch(new URL("recorded.json", import.meta.url));
  if (!response.ok) throw new Error(`the recording answered ${response.status}`);
  const { falls, liquidations } = await response.json();
  let fall = 0;
  return {
    start: falls[0],
    async fallTo(percent) {
      fall = percent;
      return falls[percent];
    },
    async liquidate() {
      return liquidations[fall];
    },
  };
}
