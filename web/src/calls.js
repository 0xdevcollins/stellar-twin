/**
 * Turns the calls of `twin_trace` into lines to read. Every call has a line.
 * A line shows the arguments that tell the calls apart, with the amounts and
 * prices written out.
 */

const TOKENS = {
  CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA: "XLM",
  CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75: "USDC",
};

/** Blend's oracle gives prices with 7 decimals, and the feed behind it 14. */
const DECIMALS = { lastprice: 7, price: 14 };

/**
 * `{ depth, who, call, result }` for each call, in order. `who` is the contract
 * or the token, and `result` is "" if there is nothing to show.
 */
export function callLines(calls, visitor, pool = calls[0]?.contract, depth = 0) {
  const lines = [];
  let latest = null; // when the feed's last round was
  for (const call of calls) {
    if (call.function === "last_timestamp") latest = Number(call.returned.u64);
    lines.push({
      depth,
      who: name(call.contract),
      call: `${call.function}(${args(call, { visitor, pool, latest })})`,
      result: result(call),
    });
    lines.push(...callLines(call.calls, visitor, pool, depth + 1));
  }
  return lines;
}

function args({ function: called, args }, { visitor, pool, latest }) {
  const party = ({ address }) =>
    address === visitor ? "you" : address === pool ? "Blend" : name(address);
  switch (called) {
    case "new_auction":
      return `${name(args[1].address)}, ${args[4].u32}%`;
    case "submit":
      return name(args[0].address);
    case "lastprice":
      return name(args.at(-1).address);
    case "price": {
      const minutes = (latest - Number(args[1].u64)) / 60;
      return `${args[0].vec[1].symbol}, ${minutes === 0 ? "now" : `${minutes} min before`}`;
    }
    case "transfer":
      return `${party(args[0])} → ${party(args[1])}, ${amount(args[2].i128)}`;
    default:
      return args.length === 0 ? "" : "…";
  }
}

function result({ function: called, returned, ok }) {
  if (!ok) return "failed";
  if (called === "decimals") return String(returned.u32);
  if (!(called in DECIMALS)) return "";
  const price = returned.map?.find(({ key }) => key.symbol === "price");
  return price ? (Number(price.val.i128) / 10 ** DECIMALS[called]).toFixed(7) : "no price";
}

function amount(stroops) {
  const digits = { minimumFractionDigits: 2, maximumFractionDigits: 2 };
  return (Number(stroops) / 1e7).toLocaleString("en-US", digits);
}

function name(address) {
  return TOKENS[address] ?? `${address.slice(0, 4)}…${address.slice(-4)}`;
}
