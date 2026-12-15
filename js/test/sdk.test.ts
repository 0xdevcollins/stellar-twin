/**
 * The Stellar JS SDK, unmodified, against a live Twin. Only the last test
 * calls a `twin_*` method, because it needs an account nobody has the key to.
 */

import assert from "node:assert/strict";
import { after, test } from "node:test";
import {
  Address,
  Asset,
  Contract,
  contract,
  Keypair,
  Networks,
  nativeToScVal,
  Operation,
  rpc,
  StrKey,
  scValToNative,
  TransactionBuilder,
} from "@stellar/stellar-sdk";
import { startTwin } from "../src/index.ts";
import { build, submit, USDC, USDC_CONTRACT, WASM_TOKEN, XLM, XLM_CONTRACT } from "./util.ts";

const twin = await startTwin();
after(() => twin.stop());
const server = new rpc.Server(twin.url, { allowHttp: true });
const [alice, bob] = twin.keypairs as [Keypair, Keypair];

const xlmBalance = async (account: string) => (await server.getAccountEntry(account)).balance;

/** A `transfer` call on mainnet's XLM contract. */
const transferXlm = (from: string, to: string, stroops: bigint) =>
  new Contract(XLM_CONTRACT).call(
    "transfer",
    new Address(from).toScVal(),
    new Address(to).toScVal(),
    nativeToScVal(stroops, { type: "i128" }),
  );

test("health, network, version and latest ledger", async () => {
  const health = await server.getHealth();
  assert.equal(health.status, "healthy");

  const network = await server.getNetwork();
  assert.equal(network.passphrase, Networks.PUBLIC);
  assert.equal(network.friendbotUrl, `${twin.url}/friendbot`);

  const version = await server.getVersionInfo();
  assert.match(version.version, /^twin-/);
  assert.equal(version.protocolVersion, network.protocolVersion);

  const ledger = await server.getLatestLedger();
  assert.equal(ledger.sequence, health.latestLedger);
  assert.equal(ledger.headerXdr.ledgerSeq, ledger.sequence);
});

test("friendbot funds a new account", async () => {
  const account = Keypair.random().publicKey();
  const { friendbotUrl } = await server.getNetwork();
  const response = await fetch(`${friendbotUrl}?addr=${account}`, { method: "POST" });
  assert.equal(response.status, 200);
  assert.equal(await xlmBalance(account), 10_000n * XLM);
});

test("fundAddress and requestAirdrop", async () => {
  const account = Keypair.random().publicKey();
  const funded = await server.fundAddress(account);
  assert.equal(funded.status, "SUCCESS");
  assert.equal(await xlmBalance(account), 10_000n * XLM);
  await assert.rejects(server.fundAddress(account), /already funded/);

  const airdropped = await server.requestAirdrop(Keypair.random().publicKey());
  const { sequence } = await server.getLatestLedger();
  assert.equal(airdropped.sequenceNumber(), (BigInt(sequence) << 32n).toString());
});

test("fundAddress gives a contract XLM", async () => {
  const contract = StrKey.encodeContract(Keypair.random().rawPublicKey());
  const funded = await server.fundAddress(contract);
  assert.equal(funded.status, "SUCCESS");
  const { balanceEntry } = await server.getAssetBalance(contract, Asset.native(), Networks.PUBLIC);
  assert.equal(balanceEntry?.amount, (10_000n * XLM).toString());
});

test("many quick transactions do not outrun the SDK's 30 second limit", async () => {
  const payment = Operation.payment({
    destination: bob.publicKey(),
    asset: Asset.native(),
    amount: "0.0000001",
  });
  for (let i = 0; i < 60; i++) {
    const transaction = await build(server, alice.publicKey(), payment);
    transaction.sign(alice);
    const sent = await server.sendTransaction(transaction);
    assert.equal(sent.status, "PENDING", `transaction ${i}: ${sent.errorResult?.result.type}`);
  }
});

test("a dapp on localhost can call Twin, and other sites cannot", async () => {
  const preflight = (origin: string) =>
    fetch(twin.url, {
      method: "OPTIONS",
      headers: {
        origin,
        "access-control-request-method": "POST",
        "access-control-request-headers": "content-type,x-client-name",
      },
    });
  const local = await preflight("http://localhost:3000");
  assert.equal(local.status, 204);
  assert.equal(local.headers.get("access-control-allow-origin"), "http://localhost:3000");
  assert.equal(local.headers.get("access-control-allow-headers"), "content-type,x-client-name");

  const other = await preflight("https://example.com");
  assert.equal(other.status, 403);
  assert.equal(other.headers.get("access-control-allow-origin"), null);
});

test("a simulated call reads a mainnet token", async () => {
  const call = new Contract(USDC_CONTRACT).call("name");
  const simulation = await server.simulateTransaction(await build(server, alice.publicKey(), call));
  assert(rpc.Api.isSimulationSuccess(simulation) && simulation.result);
  assert.equal(scValToNative(simulation.result.retval), USDC.toString());
});

test("a payment", async () => {
  const [aliceBefore, bobBefore] = [
    await xlmBalance(alice.publicKey()),
    await xlmBalance(bob.publicKey()),
  ];
  const { sequence } = await server.getLatestLedger();

  const payment = Operation.payment({
    destination: bob.publicKey(),
    asset: Asset.native(),
    amount: "12.5",
  });
  const result = await submit(server, await build(server, alice.publicKey(), payment), alice);

  assert.equal(result.ledger, sequence + 1);
  assert.equal(result.resultXdr.result.type, "txSuccess");
  const fee = result.resultXdr.feeCharged;
  assert.equal(await xlmBalance(alice.publicKey()), aliceBefore - 125_000_000n - fee);
  assert.equal(await xlmBalance(bob.publicKey()), bobBefore + 125_000_000n);
});

test("a change-trust", async () => {
  const trust = Operation.changeTrust({ asset: USDC, limit: "1000" });
  await submit(server, await build(server, alice.publicKey(), trust), alice);

  const line = await server.getTrustline(alice.publicKey(), USDC);
  assert.equal(line.limit, 10_000_000_000n);
  assert.equal(line.balance, 0n);
});

test("a rejected transaction carries the network's result code", async () => {
  const payment = Operation.payment({
    destination: bob.publicKey(),
    asset: Asset.native(),
    amount: "1",
  });
  const transaction = await build(server, alice.publicKey(), payment);
  await submit(server, transaction, alice);

  const again = await server.sendTransaction(transaction);
  assert.equal(again.status, "ERROR");
  assert.equal(again.errorResult?.result.type, "txBadSeq");
});

test("a Soroban call, and its events", async () => {
  const before = await xlmBalance(bob.publicKey());
  const call = transferXlm(alice.publicKey(), bob.publicKey(), 3n * XLM);
  const prepared = await server.prepareTransaction(await build(server, alice.publicKey(), call));
  const result = await submit(server, prepared, alice);
  assert.equal(await xlmBalance(bob.publicKey()), before + 3n * XLM);

  const { events } = await server.getEvents({
    startLedger: result.ledger,
    filters: [
      {
        type: "contract",
        contractIds: [XLM_CONTRACT],
        topics: [[nativeToScVal("transfer", { type: "symbol" }).toXdr("base64"), "**"]],
      },
    ],
  });
  const event = events.find((e) => e.txHash === result.txHash);
  assert(event);
  assert.deepEqual(event.topic.map(scValToNative), [
    "transfer",
    alice.publicKey(),
    bob.publicKey(),
    "native",
  ]);
  assert.equal(scValToNative(event.value), 3n * XLM);
});

test("contract.Client on a mainnet Wasm contract", async () => {
  // The client's methods come from the contract's own spec, read through Twin.
  const token = await contract.Client.from<{
    symbol(): Promise<contract.AssembledTransaction<string>>;
    allowance(args: { owner: string; spender: string }): Promise<
      contract.AssembledTransaction<bigint>
    >;
    approve(args: {
      owner: string;
      spender: string;
      amount: bigint;
      live_until_ledger: number;
    }): Promise<contract.AssembledTransaction<null>>;
  }>({
    contractId: WASM_TOKEN,
    rpcUrl: twin.url,
    allowHttp: true,
    networkPassphrase: Networks.PUBLIC,
    publicKey: alice.publicKey(),
    ...contract.basicNodeSigner(alice, Networks.PUBLIC),
  });
  assert.equal((await token.symbol()).result, "xSolvBTC");

  const { sequence } = await server.getLatestLedger();
  const [owner, spender] = [alice.publicKey(), bob.publicKey()];
  const approval = await token.approve({
    owner,
    spender,
    amount: 5n,
    live_until_ledger: sequence + 1000,
  });
  const sent = await approval.signAndSend();
  assert.equal(sent.getTransactionResponse?.status, "SUCCESS");
  assert.equal((await token.allowance({ owner, spender })).result, 5n);
});

test("getFeeStats counts Twin's transactions", async () => {
  const before = await server.getFeeStats();
  const call = transferXlm(alice.publicKey(), bob.publicKey(), 1n);
  const prepared = await server.prepareTransaction(await build(server, alice.publicKey(), call));
  await submit(server, prepared, alice);

  const { sorobanInclusionFee } = await server.getFeeStats();
  assert.equal(sorobanInclusionFee.p50, "100");
  assert.equal(
    Number(sorobanInclusionFee.transactionCount),
    Number(before.sorobanInclusionFee.transactionCount) + 1,
  );
});

// Twin adds 10^18 to the sequence number of every account it copies. Doubles
// that size are 128 or more apart, so one Number() on the way would round it.
test("the sequence-number offset survives the SDK", async () => {
  // The all-zero public key: an account on mainnet that nobody can sign for,
  // so its sequence number there never changes.
  const account = StrKey.encodeEd25519PublicKey(new Uint8Array(32));
  const { upstream, sequenceOffset } = await twin.info();
  assert.ok(upstream);
  const onMainnet = (await new rpc.Server(upstream).getAccountEntry(account)).seqNum;
  const start = onMainnet + BigInt(sequenceOffset);
  assert.equal((await server.getAccountEntry(account)).seqNum, start);
  assert.equal((await server.getAccount(account)).sequenceNumber(), start.toString());

  await twin.impersonate(account);
  const transaction = await build(server, account, transferXlm(account, alice.publicKey(), 1n));
  const prepared = await server.prepareTransaction(transaction);
  const decoded = TransactionBuilder.fromXdr(prepared.toXdr(), Networks.PUBLIC);
  for (const tx of [transaction, prepared, decoded]) {
    assert("sequence" in tx);
    assert.equal(tx.sequence, (start + 1n).toString());
  }

  // Twin accepts exactly the next number, so this fails if any digit is off.
  await submit(server, prepared);
  assert.equal((await server.getAccountEntry(account)).seqNum, start + 1n);
});

test("everything above can be bundled and replayed", async () => {
  const { results } = await twin.bundle();
  assert(results.length > 60);
});
