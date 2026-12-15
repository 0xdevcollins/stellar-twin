import {
  Asset,
  type Keypair,
  Networks,
  rpc,
  TransactionBuilder,
  type xdr,
} from "@stellar/stellar-sdk";

/** Circle's USDC. Nobody running these tests has its issuer's key. */
export const USDC_ISSUER = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
export const USDC = new Asset("USDC", USDC_ISSUER);

/** Mainnet's contracts for XLM and USDC. */
export const XLM_CONTRACT = Asset.native().contractId(Networks.PUBLIC);
export const USDC_CONTRACT = USDC.contractId(Networks.PUBLIC);

/** xSolvBTC, a mainnet token with its own Wasm, and a stableswap pool that trades it. */
export const WASM_TOKEN = "CAUP7NFABXE5TJRL3FKTPMWRLC7IAXYDCTHQRFSCLR5TMGKHOOQO772J";
export const POOL = "CCNXGPE4AQCSNEBZO3XJDKKDI3CRLYMVS6UWBBTVDLALLWMJEXBORQ2A";

/** 1 XLM, in stroops. */
export const XLM = 10_000_000n;

/** A transaction with one operation, from `source`'s current sequence number. */
export async function build(server: rpc.Server, source: string, operation: xdr.Operation) {
  return new TransactionBuilder(await server.getAccount(source), {
    fee: "100",
    networkPassphrase: Networks.PUBLIC,
  })
    .addOperation(operation)
    .setTimeout(30)
    .build();
}

/** Sends a transaction and polls until it is applied, the way SDK apps do. */
export async function submit(
  server: rpc.Server,
  transaction: Awaited<ReturnType<typeof build>>,
  ...signers: Keypair[]
): Promise<rpc.Api.GetSuccessfulTransactionResponse> {
  transaction.sign(...signers);
  const sent = await server.sendTransaction(transaction);
  if (sent.status !== "PENDING") {
    throw new Error(`${sent.status}: ${sent.errorResult?.result.type}`);
  }
  const result = await server.pollTransaction(sent.hash);
  if (result.status !== rpc.Api.GetTransactionStatus.SUCCESS) {
    throw new Error(`transaction ${sent.hash}: ${result.status}`);
  }
  return result;
}
