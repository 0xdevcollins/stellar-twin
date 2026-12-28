/**
 * Loads Twin's engine, twin.wasm, in a browser, a web worker or Node. No
 * dependencies.
 *
 *   const engine = await loadEngine(engineBytes);
 *   const twin = await engine.start(forkBytes);
 *   const ledger = await twin.rpc("getLatestLedger");
 *
 * Each Twin is a private copy of the recorded network, in this page's memory.
 * It has no network access: nothing it does leaves the page. Calls run on the
 * thread they are made from, so use a worker if they must not hold up the page.
 *
 * Never sign for it with a key that controls a mainnet account: Twin refuses
 * those it can recognise, but offline it cannot recognise them all.
 *
 * A page with a Content-Security-Policy needs 'wasm-unsafe-eval' in its
 * script-src.
 */

/**
 * Twin cannot run, or stopped. `reason` is:
 * - "unsupported": this browser cannot run the engine
 * - "file": the engine, fork or bundle is not a file Twin can read
 * - "stopped": the engine failed, and this Twin is gone; start another
 */
export class EngineError extends Error {
  constructor(reason, message, cause) {
    super(message, { cause });
    this.name = "EngineError";
    this.reason = reason;
  }
}

/** Twin answered a call with an error. `code` is the JSON-RPC error code. */
export class RpcError extends Error {
  constructor(method, { code, message }) {
    super(message);
    this.name = "RpcError";
    this.method = method;
    this.code = code;
  }
}

const UPDATE = "Try a current version of Chrome, Edge, Firefox or Safari.";

/**
 * Prepares the engine from the bytes of twin.wasm, plain or gzipped (an
 * ArrayBuffer or a typed array). It can start any number of Twins.
 *
 * Twin takes the time from `now`, in milliseconds since 1970, and its random
 * bytes from `random`, which fills the Uint8Array it is given. `warn` gets its
 * warnings, such as one for each entry that the recording does not hold.
 */
export async function loadEngine(file, options = {}) {
  const page = {
    now: Date.now,
    random: (bytes) => crypto.getRandomValues(bytes),
    warn: (text) => console.warn(`Twin: ${text}`),
    ...options,
  };
  if (typeof WebAssembly !== "object") {
    throw new EngineError(
      "unsupported",
      `This browser cannot run Twin: it has no WebAssembly, or it is turned off. ${UPDATE}`,
    );
  }
  const bytes = await unzip(asBytes(file));
  if (!startsWith(bytes, [0x00, 0x61, 0x73, 0x6d])) {
    throw new EngineError("file", "This file is not Twin's engine, twin.wasm.");
  }
  try {
    return new Engine(await WebAssembly.compile(bytes), page);
  } catch (e) {
    throw new EngineError(
      "unsupported",
      `This browser cannot run Twin's engine (${e.message}). ${UPDATE}`,
      e,
    );
  }
}

class Engine {
  #module;
  #page;

  constructor(module, page) {
    this.#module = module;
    this.#page = page;
  }

  /** Starts a Twin from the bytes of a file that `twin fork --cache` wrote. */
  async start(file) {
    const instance = await this.#instance();
    const problem = instance.call("twin_start", asBytes(file));
    if (problem) throw new EngineError("file", `Twin cannot start from this file: ${problem}`);
    return new Twin(instance);
  }

  /**
   * Repeats a bundle's transactions, from the bytes of its file, apart from
   * any Twin. Gives `{ forkLedger, transactions, same, hashes }`: `same` says
   * whether every result is the recorded one, and `hashes` are those a receipt
   * on testnet names.
   */
  async replay(bundle) {
    const instance = await this.#instance();
    const outcome = JSON.parse(instance.call("twin_replay", asBytes(bundle)));
    if (outcome.error) {
      throw new EngineError("file", `Twin cannot replay this bundle: ${outcome.error}`);
    }
    return outcome;
  }

  async #instance() {
    let memory;
    const { now, random, warn } = this.#page;
    const bytes = (at, length) => new Uint8Array(memory.buffer, at, length);
    const imports = {
      page: {
        now: () => now(),
        random: (at, length) => void random(bytes(at, length)),
        warn: (at, length) => void warn(new TextDecoder().decode(bytes(at, length))),
      },
    };
    // The host's dependencies list imports that Twin never calls.
    for (const { module, name } of WebAssembly.Module.imports(this.#module)) {
      imports[module] ??= {};
      imports[module][name] ??= () => {
        throw new Error(`it called ${module}.${name}, which a page does not have`);
      };
    }
    const { exports } = await WebAssembly.instantiate(this.#module, imports);
    memory = exports.memory;
    return new Instance(exports);
  }
}

class Twin {
  #instance;

  constructor(instance) {
    this.#instance = instance;
  }

  /**
   * Calls one method, a standard Stellar RPC method or one of Twin's own, and
   * gives its result. Throws an `RpcError` if Twin answers with an error.
   */
  async rpc(method, params = {}) {
    const reply = await this.send({ jsonrpc: "2.0", id: 1, method, params });
    if (reply.error) throw new RpcError(method, reply.error);
    return reply.result;
  }

  /**
   * Sends a JSON-RPC message, a request or a batch, and gives the reply as it
   * is, or null if there is none.
   */
  async send(message) {
    const reply = this.#instance.call("twin_rpc", new TextEncoder().encode(JSON.stringify(message)));
    return reply ? JSON.parse(reply) : null;
  }

  /** How much memory this Twin has, in bytes. */
  get memory() {
    return this.#instance.exports.memory.buffer.byteLength;
  }
}

/** The module's exports, which take and give bytes in its memory. */
class Instance {
  #stopped;

  constructor(exports) {
    this.exports = exports;
  }

  call(name, bytes) {
    if (this.#stopped) throw this.#stopped;
    try {
      const at = this.exports.twin_alloc(bytes.length);
      new Uint8Array(this.exports.memory.buffer, at, bytes.length).set(bytes);
      this.exports[name](at, bytes.length);
      return this.#reply();
    } catch (e) {
      // It stopped halfway, so what it holds can no longer be trusted.
      this.#stopped = new EngineError(
        "stopped",
        `Twin's engine stopped (${this.#lastWords() || e.message}). Start a new Twin.`,
        e,
      );
      throw this.#stopped;
    }
  }

  #reply() {
    const { memory, twin_reply, twin_reply_len } = this.exports;
    return new TextDecoder().decode(
      new Uint8Array(memory.buffer, twin_reply(), twin_reply_len()),
    );
  }

  /** What the engine said when it stopped, if it could. */
  #lastWords() {
    try {
      return this.#reply();
    } catch {
      return "";
    }
  }
}

function asBytes(file) {
  return ArrayBuffer.isView(file)
    ? new Uint8Array(file.buffer, file.byteOffset, file.byteLength)
    : new Uint8Array(file);
}

function startsWith(bytes, start) {
  return start.every((byte, i) => bytes[i] === byte);
}

async function unzip(bytes) {
  if (!startsWith(bytes, [0x1f, 0x8b])) return bytes;
  if (typeof DecompressionStream !== "function") {
    throw new EngineError("unsupported", `This browser is too old to unpack Twin. ${UPDATE}`);
  }
  const plain = new Blob([bytes]).stream().pipeThrough(new DecompressionStream("gzip"));
  try {
    return new Uint8Array(await new Response(plain).arrayBuffer());
  } catch (e) {
    throw new EngineError("file", "This file is damaged: it is not gzip to the end.", e);
  }
}
