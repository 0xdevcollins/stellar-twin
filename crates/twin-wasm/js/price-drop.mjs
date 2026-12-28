/**
 * The price drop and the liquidation of `make demo`, for a web page: the steps
 * of scripts/price_drop.py, with the Stellar JS SDK instead of the Stellar CLI.
 *
 *   const demo = await PriceDrop.start(twin, StellarSdk);
 *   await demo.drop(40);
 *   const { loans } = await demo.survey();
 *   await demo.liquidate(loans[0]);
 *   await demo.undo();
 *
 * `twin` is a Twin of twin-engine.mjs, or anything with its `rpc`. There are
 * no keys: the visitor is a random address that nobody can sign for, and Twin
 * impersonates it.
 */

const XLM = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";
const USDC = "CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75";
const EURC = "CDTKPWPLOURQA2SGTKTUQOWRCBZEORB4BWBOMJ3D3ZTQQSGE5F6JBQLV";
/** The tokens' names, and the assets twin_setBalance knows them by. */
const TOKENS = {
  [XLM]: { name: "XLM", asset: "native" },
  [USDC]: {
    name: "USDC",
    asset: "USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN",
  },
  [EURC]: {
    name: "EURC",
    asset: "EURC:GDHU6WRG4IEQXM5NZ4BMPKOXHW76MZM4Y2IEMFDVXBSDP6SJY4ITNPP2",
  },
};

// Blend's oracle: an aggregator over Reflector, which holds the prices.
const ORACLE = "CCVTVW2CVA7JLH4ROQGP3CU4T3EXVCK66AZGSM4MUQPXAI4QHCZPOATS";
const REFLECTOR = "CAFJZQWSED6YAWZU3GWRTOCNPPCGBN32L7QV43XX5LZLFTK6JLN34DLN";

const FIXED_V2_1 = "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO";
const FIXED_V2 = "CAJJZSGMMM3PD7N33TAPHGBUGTB43OC73HVIK2L2G6BNGGGYOSSYBXBD";

/**
 * The loans of demo/mainnet.json.gz: Blend v2 pools, and who borrowed there.
 * The third cannot be liquidated there: the recording does not hold its pool's
 * token balances.
 */
export const LOANS = [
  { pool: FIXED_V2_1, borrower: "GCWVWZFZH3ARDO3QHMIESHXWZQZVI3GZXY4L2WT3GE6J3XXIQW2SQJGQ" },
  { pool: FIXED_V2_1, borrower: "GDFCGCHYU7IQ626SUSQBFV3NSIKQMFLQUFXYYBTXTF65PCLB27X4RABH" },
  { pool: FIXED_V2, borrower: "GAZXV3PHJ342NLK2UJYAK2VU6DYZGMN5TF2JEEQXEW4MOB6DYDCZLAPL" },
];

/** XLM has 7 decimals, and so have USDC, EURC and the oracle's prices. */
const ONE = 10_000_000n;
/** A Blend auction's lot is complete after 200 ledgers. */
const AUCTION_LEDGERS = 200;
/** Blend's request types for `submit`. */
const WITHDRAW_COLLATERAL = 3;
const REPAY = 5;
const FILL_LIQUIDATION = 6;
/** More than any position: Blend withdraws what there is. */
const ALL = 10n ** 18n;

/** An account's address that nobody has the key of. */
function randomAddress(sdk) {
  return sdk.StrKey.encodeEd25519PublicKey(crypto.getRandomValues(new Uint8Array(32)));
}

export class PriceDrop {
  #twin;
  #sdk;
  #loans;
  #snapshot = null;

  constructor(twin, sdk, loans, visitor) {
    this.#twin = twin;
    this.#sdk = sdk;
    this.#loans = loans;
    /** The visitor's address. */
    this.visitor = visitor;
  }

  /**
   * Makes the visitor, with 10,000 XLM. `sdk` is the Stellar JS SDK. A run for
   * the same `visitor` gives the same numbers again: fees depend a little on
   * the address, so `received` can differ by a few stroops for another.
   */
  static async start(twin, sdk, loans = LOANS, visitor = randomAddress(sdk)) {
    const amount = String(10_000n * ONE);
    await twin.rpc("twin_setBalance", { address: visitor, asset: "native", amount });
    await twin.rpc("twin_impersonate", { address: visitor });
    return new PriceDrop(twin, sdk, loans, visitor);
  }

  /**
   * XLM's price and the loans, as they are now. A loan can be liquidated when
   * its `health` is below 1. `xlmPrice` and `health` are null while Blend's
   * oracle gives no price, as after a drop of more than 60%.
   */
  async survey() {
    const prices = new Map();
    const loans = [];
    for (const { pool, borrower } of this.#loans) {
      loans.push(await this.#loan(pool, borrower, prices));
    }
    return { xlmPrice: await this.#price(XLM, prices), loans };
  }

  /**
   * Drops the price of XLM by `percent` of mainnet's, a whole number. The
   * oracle's own admin posts the new price, and Twin impersonates that admin.
   * An earlier drop, and all that came after it, is undone first. `feeds` are
   * the oracles to post to, when the loans use others than the demo's.
   */
  async drop(percent, feeds = [REFLECTOR]) {
    if (!Number.isInteger(percent) || percent < 1 || percent > 99) {
      throw new RangeError("the drop must be a whole number of percent, from 1 to 99");
    }
    await this.undo();
    this.#snapshot = (await this.#twin.rpc("twin_snapshot")).id;
    const posted = [];
    for (const feed of feeds) posted.push(await this.#lower(feed, percent));
    return posted[0];
  }

  /** Posts one oracle's latest prices again, with XLM's lower. */
  async #lower(feed, percent) {
    const oracle = await this.#instanceStorage(feed);
    const { mask, prices } = oracle.cache[0][1];
    // The prices list holds one price for each asset whose mask bit is set.
    const isSet = (index) => (mask[index >> 3] >> (index & 7)) & 1;
    // One of Reflector's oracles lists XLM by name, and the other by contract.
    const xlm = oracle.XLM ?? oracle[XLM];
    if (!isSet(xlm)) throw new Error("the oracle's latest round has no XLM price");
    let slot = 0;
    for (let index = 0; index < xlm; index++) slot += isSet(index);
    const lower = prices.map(BigInt);
    // Rounded up: a price rounded down has dropped by more than `percent`,
    // and Blend's oracle gives no price after a drop of more than 60%.
    lower[slot] = (lower[slot] * BigInt(100 - percent) + 99n) / 100n;

    // The round's time must not be ahead of the ledger's; move Twin's clock.
    const time = Number(oracle.last_timestamp) + Number(oracle.resolution);
    const { closeTime } = await this.#twin.rpc("getLatestLedger");
    if (Number(closeTime) * 1000 < time) {
      await this.#twin.rpc("twin_warp", { time: Math.floor(time / 1000) });
    }
    const { nativeToScVal, xdr } = this.#sdk;
    const updates = this.#struct({
      mask: xdr.ScVal.scvBytes(mask),
      prices: xdr.ScVal.scvVec(lower.map((price) => this.#i128(price))),
    });
    await this.#twin.rpc("twin_impersonate", { address: oracle.admin });
    const hash = await this.#send(
      feed,
      "set_price",
      updates,
      nativeToScVal(BigInt(time), { type: "u64" }),
    );
    await this.#twin.rpc("twin_stopImpersonating", { address: oracle.admin });
    return { hash, admin: oracle.admin };
  }

  /**
   * Liquidates as much of `loan`, one of `survey`'s, as Blend accepts, with
   * money that Twin gives the visitor. `paid` and `received` are what changed
   * in the visitor's balances, net of the fee.
   */
  async liquidate(loan) {
    const { pool, borrower } = loan;
    const bid = loan.debt.map((held) => held.token);
    const lot = loan.collateral.map((held) => held.token);
    const addresses = (tokens) => this.#sdk.xdr.ScVal.scvVec(tokens.map((t) => this.#address(t)));
    const auction = (percent) => [
      this.#u32(0),
      this.#address(borrower),
      addresses(bid),
      addresses(lot),
      this.#u32(percent),
    ];
    const percent = await this.#largest((p) => this.#read(pool, "new_auction", ...auction(p)));
    if (percent === null) throw new Error("Blend accepts no liquidation of this loan");
    const opened = await this.#send(pool, "new_auction", ...auction(percent));
    await this.#twin.rpc("twin_mine", { count: AUCTION_LEDGERS });

    // The visitor takes on the debt, so pays that back in the same call.
    const offer = await this.#read(pool, "get_auction", this.#u32(0), this.#address(borrower));
    const requests = [this.#request(FILL_LIQUIDATION, borrower, 100n)];
    for (const token of bid) {
      const reserve = await this.#read(pool, "get_reserve", this.#address(token));
      const rate = Number(reserve.data.d_rate) / 1e12;
      const owed = BigInt(Math.floor(Number(offer.bid[token]) * rate * 1.01) + 1);
      if (token !== XLM) await this.#give(token, owed * 2n);
      requests.push(this.#request(REPAY, token, owed));
    }
    for (const token of lot) requests.push(this.#request(WITHDRAW_COLLATERAL, token, ALL));

    const visitor = this.#address(this.visitor);
    const tokens = [...new Set([...lot, ...bid])];
    const before = await this.#balances(tokens);
    const filled = await this.#send(
      pool,
      "submit",
      visitor,
      visitor,
      visitor,
      this.#sdk.xdr.ScVal.scvVec(requests),
    );
    const after = await this.#balances(tokens);
    const changes = tokens.map((token, i) => this.#held(token, Number(after[i] - before[i]) / 1e7));
    return {
      percent,
      opened,
      filled,
      paid: changes.filter((c) => c.amount < 0).map((c) => ({ ...c, amount: -c.amount })),
      received: changes.filter((c) => c.amount > 0),
      loan: await this.#loan(pool, borrower, new Map()),
    };
  }

  /** Every call a transaction made: `text` to show, and `calls` as data. */
  trace(hash) {
    return this.#twin.rpc("twin_trace", { hash });
  }

  /** Goes back to before the drop. Does nothing if there was none. */
  async undo() {
    if (this.#snapshot === null) return;
    await this.#twin.rpc("twin_revert", { id: this.#snapshot });
    this.#snapshot = null;
  }

  /** The largest percentage `attempt` accepts, or null. */
  async #largest(attempt) {
    let [least, most, accepted] = [1, 100, null];
    let percent = most;
    while (least <= most) {
      try {
        await attempt(percent);
        accepted = percent;
        least = percent + 1;
      } catch (e) {
        // Blend's errors for a liquidation that would leave the loan's health
        // above 1.15, or below 1.03.
        if (e.message.includes("Error(Contract, #1213)")) most = percent - 1;
        else if (e.message.includes("Error(Contract, #1214)")) least = percent + 1;
        else throw e;
      }
      percent = Math.floor((least + most) / 2);
    }
    return accepted;
  }

  async #loan(pool, borrower, prices) {
    const reserves = await this.#read(pool, "get_reserve_list");
    const positions = await this.#read(pool, "get_positions", this.#address(borrower));
    const loan = { pool, borrower, health: null, collateral: [], debt: [] };
    let [backing, owed] = [0, 0];
    for (const side of ["collateral", "liabilities"]) {
      for (const [index, amount] of Object.entries(positions[side])) {
        const token = reserves[Number(index)];
        const { config, data } = await this.#read(pool, "get_reserve", this.#address(token));
        const rate = Number(side === "collateral" ? data.b_rate : data.d_rate) / 1e12;
        const held = this.#held(token, (Number(amount) * rate) / 10 ** config.decimals);
        // NaN without a price, and then so is the loan's health.
        const usd = held.amount * ((await this.#price(token, prices)) ?? Number.NaN);
        if (side === "collateral") {
          loan.collateral.push(held);
          backing += (usd * config.c_factor) / 1e7;
        } else {
          loan.debt.push(held);
          owed += usd / (config.l_factor / 1e7);
        }
      }
    }
    const health = owed === 0 ? Number.POSITIVE_INFINITY : backing / owed;
    if (!Number.isNaN(health)) loan.health = health;
    return loan;
  }

  /** The price Blend's oracle gives, in USD, or null. */
  async #price(token, prices) {
    if (!prices.has(token)) {
      const { nativeToScVal, xdr } = this.#sdk;
      const stellar = nativeToScVal("Stellar", { type: "symbol" });
      const asset = xdr.ScVal.scvVec([stellar, this.#address(token)]);
      const found = await this.#read(ORACLE, "lastprice", asset);
      prices.set(token, found ? Number(found.price) / 1e7 : null);
    }
    return prices.get(token);
  }

  #held(token, amount) {
    return { token, name: TOKENS[token]?.name ?? token, amount };
  }

  async #give(token, amount) {
    const asset = TOKENS[token]?.asset;
    if (!asset) throw new Error(`this demo cannot give the visitor ${token}`);
    const params = { address: this.visitor, asset, amount: String(amount) };
    await this.#twin.rpc("twin_setBalance", params);
  }

  async #balances(tokens) {
    const balances = [];
    for (const token of tokens) {
      balances.push(await this.#read(token, "balance", this.#address(this.visitor)));
    }
    return balances;
  }

  /** A contract's instance storage, by name. */
  async #instanceStorage(contract) {
    const { Address, scValToNative, xdr } = this.#sdk;
    const key = xdr.LedgerKey.contractData(
      new xdr.LedgerKeyContractData({
        contract: new Address(contract).toScAddress(),
        key: xdr.ScVal.scvLedgerKeyContractInstance(),
        durability: xdr.ContractDataDurability.persistent,
      }),
    );
    const { storage } = (await this.#entry(key)).contractData.val.instance;
    return Object.fromEntries(
      storage.map((entry) => [String(scValToNative(entry.key)), scValToNative(entry.val)]),
    );
  }

  async #entry(key) {
    const { entries } = await this.#twin.rpc("getLedgerEntries", { keys: [key.toXdr("base64")] });
    if (entries.length === 0) throw new Error("this fork does not hold an entry the demo needs");
    return this.#sdk.xdr.LedgerEntryData.fromXdr(entries[0].xdr, "base64");
  }

  /** A read-only call: simulated, never sent. */
  async #read(contract, fn, ...args) {
    const { scValToNative, xdr } = this.#sdk;
    const { results } = await this.#simulate(this.#transaction("0", contract, fn, args));
    return scValToNative(xdr.ScVal.fromXdr(results[0].xdr, "base64"));
  }

  /** A transaction from the visitor. Gives its hash. */
  async #send(contract, fn, ...args) {
    const { Keypair, rpc, xdr } = this.#sdk;
    const accountId = Keypair.fromPublicKey(this.visitor).xdrAccountId();
    const key = xdr.LedgerKey.account(new xdr.LedgerKeyAccount({ accountId }));
    const { seqNum } = (await this.#entry(key)).account;
    const transaction = this.#transaction(String(seqNum), contract, fn, args);
    const simulated = await this.#simulate(transaction);
    const ready = rpc.assembleTransaction(transaction, simulated).build();
    const sent = await this.#twin.rpc("sendTransaction", { transaction: ready.toXdr("base64") });
    if (sent.status !== "PENDING") throw new Error(`Twin did not accept ${fn}: ${sent.status}`);
    // Twin has applied it by the time it answers.
    const { status } = await this.#twin.rpc("getTransaction", { hash: sent.hash });
    if (status !== "SUCCESS") throw new Error(`${fn} did not succeed: ${status}`);
    return sent.hash;
  }

  async #simulate(transaction) {
    const simulated = await this.#twin.rpc("simulateTransaction", {
      transaction: transaction.toXdr("base64"),
    });
    if (simulated.error) throw new Error(simulated.error);
    return simulated;
  }

  #transaction(sequence, contract, fn, args) {
    const { Account, Contract, Networks, TransactionBuilder } = this.#sdk;
    const options = { fee: "100", networkPassphrase: Networks.PUBLIC };
    return new TransactionBuilder(new Account(this.visitor, sequence), options)
      .addOperation(new Contract(contract).call(fn, ...args))
      .setTimeout(0)
      .build();
  }

  #request(type, address, amount) {
    return this.#struct({
      address: this.#address(address),
      amount: this.#i128(amount),
      request_type: this.#u32(type),
    });
  }

  /** A contract's struct: a map with symbol keys, in order. */
  #struct(fields) {
    const { nativeToScVal, xdr } = this.#sdk;
    return xdr.ScVal.scvMap(
      Object.entries(fields)
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .map(([name, val]) => {
          return new xdr.ScMapEntry({ key: nativeToScVal(name, { type: "symbol" }), val });
        }),
    );
  }

  #address(address) {
    return new this.#sdk.Address(address).toScVal();
  }

  #i128(value) {
    return this.#sdk.nativeToScVal(value, { type: "i128" });
  }

  #u32(value) {
    return this.#sdk.nativeToScVal(value, { type: "u32" });
  }
}
