/**
 * A client for Twin's own JSON-RPC methods (`twin_*`), and `startTwin`, a
 * test fixture that runs a Twin process.
 *
 * Everything else Twin serves is standard Stellar RPC: use `rpc.Server` from
 * `@stellar/stellar-sdk` for it, pointed at the same URL.
 */

import { spawn } from "node:child_process";
import { once } from "node:events";
import { rmSync } from "node:fs";
import { mkdtemp, readFile } from "node:fs/promises";
import { type AddressInfo, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { type Address, type Asset, Keypair, type xdr } from "@stellar/stellar-sdk";

/** An account (`G...`) or contract (`C...`). A `Keypair` stands for its account. */
export type AddressLike = string | Address | Keypair;

/** An amount in the token's smallest unit (stroops for XLM). */
export type Amount = bigint | string;

/** An SDK XDR value, or the same value as base64. */
export type Xdr<T extends { toXdr(format: "base64"): string }> = T | string;

/** A ledger entry Twin wrote or deleted. */
export interface EntryChange {
  /** The entry's `LedgerKey`, base64. */
  key: string;
  describe: string;
  /** The new `LedgerEntryData`, base64. Absent when the entry was deleted. */
  xdr?: string;
  lastModifiedLedgerSeq?: number;
  liveUntilLedgerSeq?: number;
  removed?: true;
}

export interface BalanceChange extends EntryChange {
  address: string;
  asset: string;
  amount: string;
  note: string;
}

export interface Deal {
  token: string;
  address: string;
  previousBalance: string;
  balance: string;
  entry: { key: string; describe: string };
  /** With `adjustSupply`: what happened to the token's total supply. */
  totalSupply?: {
    previous?: string;
    now?: string;
    entry?: { key: string; describe: string };
    note?: string;
  };
}

export interface LedgerClose {
  latestLedger: number;
  /** Unix seconds. */
  latestLedgerCloseTime: string;
}

export interface Impersonation {
  address: string;
  impersonating: boolean;
  /** False if the account already was, or was not, impersonated. */
  changed: boolean;
}

export interface TwinInfo {
  forkLedger: number;
  latestLedger: number;
  /** null when Twin is offline. */
  upstream: string | null;
  /** The file that keeps what Twin copied, if it was started with one. */
  cache: string | null;
  /** The file that keeps the whole Twin, if it was started with one. */
  state: string | null;
  offline: boolean;
  /** The Horizon that lists offers for order books; null if there is none. */
  horizon: string | null;
  networkPassphrase: string;
  protocolVersion: number;
  hostProtocolVersion: number;
  strict: boolean;
  allowRealKeys: boolean;
  /** What Twin adds to the sequence number of every account it copies. */
  sequenceOffset: string;
  ledgersClosed: number;
  impersonating: string[];
  snapshots: number;
  marks: { exact: number; recovered: number; unverified: number; local: number };
  absentKeys: number;
  /** Keys an offline Twin was asked for that its cache does not hold. */
  notInCache: number;
  /**
   * Order books that transactions used before Twin could tell which offers they
   * held at the fork, such as "USDC:G… for native". Those trades may have had
   * another price.
   */
  unprovenBooks: string[];
  upstreamCalls: number;
  /** Twin reads the ledgers the network closes after the fork, unless told not to. */
  follower: {
    following: boolean;
    /** The last ledger read. */
    throughLedger: number;
    /** How many ledgers were left to read at the last look; null before it. */
    behind: number | null;
    /** How many entries the network has changed since the fork. */
    entriesChanged: number;
    /** Why the last read failed, if it did. Twin keeps trying. */
    error: string | null;
  };
}

/** A contract value as JSON, the way the Stellar CLI prints it: `{ i128: "5" }`. */
export type ScValJson = unknown;

/** One contract call in a trace, with the calls it made. */
export interface TraceCall {
  contract: string;
  function: string;
  args: ScValJson[];
  returned: ScValJson | null;
  ok: boolean;
  cpuInsns: number | null;
  memBytes: number | null;
  events: { contract: string | null; topics: ScValJson[]; data: ScValJson }[];
  diagnostics: unknown[];
  calls: TraceCall[];
}

export interface Trace {
  hash: string;
  ledger: number;
  status: "SUCCESS" | "FAILED";
  hostFunction: string | null;
  returnValue: ScValJson | null;
  cpuInsns: number | null;
  memBytes: number | null;
  calls: TraceCall[];
  auth: unknown[];
  /** In stroops. The resource fees are there for Soroban transactions only. */
  fees: { maxFee: string; charged: string; [part: string]: unknown };
  metrics: Record<string, number>;
  diagnostics: unknown[];
  /** The asset codes of the Stellar asset contracts in it, by contract. */
  names: Record<string, string>;
  /** The whole trace as text, for a terminal. */
  text: string;
}

/** A ledger entry in a bundle: XDR in base64. `entry` is null if there was none. */
export interface RecordedEntry {
  key: string;
  entry: string | null;
  liveUntil?: number;
}

/**
 * What a Twin did since the fork, for anyone to replay. It holds no
 * signatures. A receipt records the SHA-256 of `state`, `transactions` and
 * `results`, each as `JSON.stringify` gives it.
 */
export interface Bundle {
  twinVersion: string;
  state: {
    networkPassphrase: string;
    forkLedger: number;
    header: string;
    sequenceOffset: string;
    entries: RecordedEntry[];
  };
  transactions: (
    | {
        type: "transaction";
        /** Its hash when it was signed, so not always the hash of `envelope`. */
        hash: string;
        /** For a fee bump, the hash of the transaction inside it. */
        innerHash?: string;
        envelope: string;
        size: number;
        closeTime: number;
        prngSeed?: string;
        /** Accounts that acted without their signature. */
        impersonated: string[];
      }
    | { type: "write"; entries: RecordedEntry[] }
    | { type: "close"; ledger: number; time: number }
  )[];
  results: { hash: string; ledger: number; meta: string }[];
}

/** An entry Twin has read that the network changed after the fork. */
export interface DriftedEntry {
  /** The entry's `LedgerKey`, base64. */
  key: string;
  /** What it is, in words. */
  entry: string;
  mark: "exact" | "recovered" | "unverified";
  firstChange: number;
  lastChange: number;
}

export interface Drift {
  forkLedger: number;
  /** The last ledger Twin has read. */
  throughLedger: number;
  changed: DriftedEntry[];
  /** Entries whose value is the same and only their TTL was extended. */
  ttlOnly: DriftedEntry[];
  network: { entriesChanged: number; ttlOnlyChanged: number };
}

/** An error Twin answered with. `message` is Twin's own. */
export class TwinError extends Error {
  readonly code: number;

  constructor(message: string, code: number) {
    super(message);
    this.name = "TwinError";
    this.code = code;
  }
}

/** A client for a running Twin's `twin_*` methods. */
export class Twin {
  readonly url: string;

  constructor(url = "http://127.0.0.1:8000") {
    this.url = url;
  }

  /** Calls any JSON-RPC method and returns its result. */
  async rpc<T>(method: string, params: object = {}): Promise<T> {
    const response = await fetch(this.url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    const reply = (await response.json()) as {
      result: T;
      error?: { code: number; message: string };
    };
    if (reply.error) throw new TwinError(reply.error.message, reply.error.code);
    return reply.result;
  }

  /** The fork ledger, upstream, entry marks, impersonated accounts and snapshots. */
  info(): Promise<TwinInfo> {
    return this.rpc("twin_info");
  }

  /** The dev accounts' addresses. */
  accounts(): Promise<string[]> {
    return this.rpc("twin_accounts");
  }

  /**
   * Sets an account's XLM or trust line balance (creating the trust line if it
   * has none), or a contract's balance in the asset's contract.
   */
  setBalance(address: AddressLike, asset: Asset | string, amount: Amount): Promise<BalanceChange> {
    return this.rpc("twin_setBalance", {
      address: strkey(address),
      asset: asset.toString(), // an Asset prints as "native" or "CODE:ISSUER"
      amount: amount.toString(),
    });
  }

  /**
   * Sets a balance in any SEP-41 token. Twin looks for the storage entry the
   * token's `balance()` reads, and fails if it cannot find it.
   */
  deal(
    token: AddressLike,
    address: AddressLike,
    amount: Amount,
    options: { adjustSupply?: boolean } = {},
  ): Promise<Deal> {
    return this.rpc("twin_deal", {
      token: strkey(token),
      address: strkey(address),
      amount: amount.toString(),
      ...options,
    });
  }

  /** Writes one entry of a contract's storage. A `null` value deletes it. */
  setStorage(
    contract: AddressLike,
    key: Xdr<xdr.ScVal>,
    value: Xdr<xdr.ScVal> | null,
    options: {
      /** Default: `persistent`. */
      durability?: "persistent" | "temporary" | "instance";
      liveUntilLedgerSeq?: number;
    } = {},
  ): Promise<EntryChange> {
    return this.rpc("twin_setStorage", {
      contract: strkey(contract),
      key: base64(key),
      value: value === null ? null : base64(value),
      ...options,
    });
  }

  /** Writes any ledger entry. */
  setLedgerEntry(
    entry: Xdr<xdr.LedgerEntry | xdr.LedgerEntryData>,
    options: { liveUntilLedgerSeq?: number } = {},
  ): Promise<EntryChange> {
    return this.rpc("twin_setLedgerEntry", { xdr: base64(entry), ...options });
  }

  /** Deletes a ledger entry. `removed` is false if there was none. */
  removeLedgerEntry(key: Xdr<xdr.LedgerKey>): Promise<{ key: string; removed: boolean }> {
    return this.rpc("twin_removeLedgerEntry", { key: base64(key) });
  }

  /**
   * Replaces a contract's code and keeps its storage. Pass the Wasm itself, or
   * the hash (hex) of Wasm that is already on the network.
   */
  setCode(
    contract: AddressLike,
    code: { wasm: Uint8Array } | { wasmHash: string },
  ): Promise<{ contract: string; wasmHash: string; previousWasmHash: string }> {
    return this.rpc("twin_setCode", {
      contract: strkey(contract),
      ...("wasm" in code ? { wasm: Buffer.from(code.wasm).toString("base64") } : code),
    });
  }

  /**
   * Accepts transactions and contract authorizations from this account without
   * its signature, and contract authorizations from this contract (`C...`)
   * without what its own code would ask for. `revert` does not undo this;
   * `stopImpersonating` does.
   */
  impersonate(account: AddressLike): Promise<Impersonation> {
    return this.rpc("twin_impersonate", { address: strkey(account) });
  }

  stopImpersonating(account: AddressLike): Promise<Impersonation> {
    return this.rpc("twin_stopImpersonating", { address: strkey(account) });
  }

  /** Closes `count` empty ledgers, `interval` seconds apart (default: at least one). */
  mine(count = 1, interval?: number): Promise<LedgerClose & { mined: number }> {
    return this.rpc("twin_mine", { count, interval });
  }

  /**
   * Jumps to a later ledger and time by closing one empty ledger there.
   * `ledger` and `time` (Unix seconds) are absolute, `ledgers` and `seconds`
   * relative; given only ledgers, time moves 5 seconds for each.
   */
  warp(to: {
    ledger?: number;
    time?: number;
    ledgers?: number;
    seconds?: number;
  }): Promise<LedgerClose & { skippedLedgers: number }> {
    return this.rpc("twin_warp", to);
  }

  /** Saves the whole state, for `revert`. */
  snapshot(): Promise<{ id: number; ledger: number }> {
    return this.rpc("twin_snapshot");
  }

  /** Goes back to a snapshot. This uses up that snapshot and any later ones. */
  revert(id: number): Promise<{ reverted: number; latestLedger: number }> {
    return this.rpc("twin_revert", { id });
  }

  /** Runs `run`, then puts the state back as it was, even if `run` throws. */
  async withSnapshot<T>(run: () => Promise<T>): Promise<T> {
    const { id } = await this.snapshot();
    try {
      return await run();
    } finally {
      await this.revert(id);
    }
  }

  /** The call tree, costs and fees of a transaction Twin applied. */
  trace(hash: string): Promise<Trace> {
    return this.rpc("twin_trace", { hash });
  }

  /** The entries Twin has read that the forked network changed after the fork. */
  drift(): Promise<Drift> {
    return this.rpc("twin_drift");
  }

  /**
   * Everything needed to repeat this Twin's transactions offline. Twin replays
   * the bundle first, and fails if the results are not the same.
   */
  bundle(): Promise<Bundle> {
    return this.rpc("twin_bundle");
  }
}

// These look at an argument's shape rather than use `instanceof`, which fails
// when an app has its own copy of the SDK.

function strkey(address: AddressLike): string {
  if (typeof address === "string") return address;
  return "publicKey" in address ? address.publicKey() : address.toString();
}

function base64(value: Xdr<{ toXdr(format: "base64"): string }>): string {
  return typeof value === "string" ? value : value.toXdr("base64");
}

export interface StartOptions {
  /** The `twin` binary. Default: `$TWIN_BIN`, then `twin` on the PATH. */
  bin?: string;
  /** Default: `$TWIN_PORT`, then any free port. */
  port?: number;
  /**
   * More arguments for `twin fork`, for example `["testnet", "--strict"]`.
   * Leave Twin at least one dev account: this waits for their keys.
   */
  args?: string[];
  /** How long to wait for Twin to fork and serve, in milliseconds. Default: 60,000. */
  timeout?: number;
}

/** A Twin process that `startTwin` runs. */
export interface TwinProcess extends Twin {
  /** The dev accounts, each funded with 10,000 XLM. Their keys are new every time. */
  readonly keypairs: Keypair[];
  /** Stops the process and deletes its keys. */
  stop(): Promise<void>;
}

/**
 * Starts `twin fork` and waits until it serves. Call `stop()` when done; a
 * Twin still running when this process exits is stopped then.
 */
export async function startTwin(options: StartOptions = {}): Promise<TwinProcess> {
  const bin = options.bin ?? process.env.TWIN_BIN ?? "twin";
  const port = options.port ?? (Number(process.env.TWIN_PORT) || (await freePort()));
  // A home of its own, so the dev keys in ~/.twin are neither used nor changed.
  const home = await mkdtemp(join(tmpdir(), "twin-"));
  const child = spawn(bin, ["fork", "--port", String(port), ...(options.args ?? [])], {
    // At its default level Twin logs the dev accounts' secret keys.
    env: { ...process.env, TWIN_HOME: home, TWIN_LOG: "warn" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (text: string) => {
      output = (output + text).slice(-4000);
    });
  }

  const kill = () => {
    child.kill();
    rmSync(home, { recursive: true, force: true });
  };
  process.once("exit", kill);
  const stop = async () => {
    process.off("exit", kill);
    const running = child.pid !== undefined && child.exitCode === null && child.signalCode === null;
    const exited = running ? once(child, "exit") : undefined;
    kill();
    await exited;
  };

  let failure: Error | undefined;
  child.once("error", (cause) => {
    failure = new Error(`cannot run ${bin}; set TWIN_BIN to the twin binary`, { cause });
  });
  child.once("exit", (code) => {
    failure ??= new Error(`${bin} exited with code ${code} before serving: ${output.trim()}`);
  });

  const twin = new Twin(`http://127.0.0.1:${port}`);
  const timeout = options.timeout ?? 60_000;
  const deadline = Date.now() + timeout;
  for (;;) {
    const keypairs = await devKeypairs(twin, home).catch(() => undefined);
    if (keypairs) return Object.assign(twin, { keypairs, stop });
    if (Date.now() > deadline) {
      failure ??= new Error(`${bin} did not serve within ${timeout} ms: ${output.trim()}`);
    }
    if (failure) {
      await stop();
      throw failure;
    }
    await sleep(100);
  }
}

/**
 * The dev accounts' keys, once Twin serves them. Twin writes the file when it
 * has forked, just before it starts to serve, so this throws until then. Every
 * home has its own keys, so a match proves this is not another Twin that took
 * the port first.
 */
async function devKeypairs(twin: Twin, home: string): Promise<Keypair[] | undefined> {
  const file = await readFile(join(home, "dev-accounts.json"), "utf8");
  const keys = (JSON.parse(file) as { secret: string }[]).map((a) => Keypair.fromSecret(a.secret));
  const served = await twin.accounts();
  return keys.every((key, i) => key.publicKey() === served[i]) ? keys : undefined;
}

async function freePort(): Promise<number> {
  const probe = createServer().listen(0, "127.0.0.1");
  await once(probe, "listening");
  const { port } = probe.address() as AddressInfo;
  probe.close();
  await once(probe, "close");
  return port;
}
