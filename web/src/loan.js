/**
 * The page's loan, on one Twin: what each fall of XLM's price does to it.
 * The worker runs this in the browser, and test/engine.mjs in Node.
 */
import { callLines } from "./calls.js";
import { PriceDrop } from "./price-drop.mjs";

/** Blend's main pool, and the account that owes most of its debt. */
const LOAN = {
  pool: "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO",
  borrower: "GCTSFIICPYZW2R6HWA25IWDHQYSFBJJUAXVYHGUQ7K64G54ZQ6OOJUF6",
};

export class Loan {
  #demo;
  #loan;
  #fall;
  #price;

  constructor(demo) {
    this.#demo = demo;
  }

  /**
   * `twin` is a Twin of twin-engine.mjs, and `sdk` the Stellar JS SDK. Without
   * a `visitor`, it makes a random address.
   */
  static async start(twin, sdk, visitor) {
    return new Loan(await PriceDrop.start(twin, sdk, [LOAN], visitor));
  }

  get visitor() {
    return this.#demo.visitor;
  }

  /**
   * Sets XLM's price `percent` below mainnet's. Whatever was done before is
   * undone first, and 0 only undoes it.
   */
  async fallTo(percent) {
    await (percent === 0 ? this.#demo.undo() : this.#demo.drop(percent));
    const { xlmPrice, loans } = await this.#demo.survey();
    [this.#loan] = loans;
    this.#fall = percent;
    this.#price = xlmPrice;
    return this.#state(this.#loan);
  }

  /** Liquidates as much of the loan as Blend allows. */
  async liquidate() {
    const done = await this.#demo.liquidate(this.#loan);
    const calls = [];
    for (const hash of [done.opened, done.filled]) {
      const trace = await this.#demo.trace(hash);
      calls.push(callLines(trace.calls, this.visitor));
    }
    const { paid, received } = done;
    return { ...this.#state(done.loan), paid: paid[0].amount, received: received[0].amount, calls };
  }

  #state({ health, debt, collateral }) {
    return {
      fall: this.#fall,
      price: this.#price,
      health,
      usdc: debt[0]?.amount ?? 0,
      xlm: collateral[0]?.amount ?? 0,
    };
  }
}
