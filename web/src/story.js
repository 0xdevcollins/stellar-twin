/**
 * The page's words and numbers for each state of the loan. A state is what
 * `Loan` in loan.js gives, and `start` is the loan before any fall.
 */

export function story(now, start) {
  return { ...words(now), copyPrice: copyPrice(now), facts: facts(now, start) };
}

/**
 * The title, the text under it and the main button. `does` is what the button
 * does: "drop", "liquidate" or "undo".
 */
function words({ fall, price, health, paid, received }) {
  if (paid !== undefined) {
    return {
      title: "You liquidated it.",
      lead:
        `You paid ${millions(paid)} USDC and received ${millions(received)} XLM, worth ` +
        `$${millions(received * price)}. Blend’s own contracts did this on your copy. ` +
        "Mainnet has not changed.",
      button: { does: "undo", label: "Undo everything" },
    };
  }
  if (fall === 0) {
    return {
      title: "What if XLM\nfell 60%?",
      lead:
        "One account owes 99.3% of everything borrowed from Blend’s main pool. This is a working " +
        "copy of Stellar mainnet. Drop the price and see what happens.",
      button: { does: "drop", label: "Drop XLM 60%" },
    };
  }
  if (price === null) {
    return {
      title: `At ${fall}%,\nnobody can.`,
      lead:
        "Blend’s price guard refuses a fall this large in one update, so it has no XLM price. " +
        "None of this pool’s 29 loans can be liquidated until the next update. It is a side " +
        "effect of a guard, not a bug.",
      button: { does: "undo", label: "Undo" },
    };
  }
  if (health < 1) {
    return {
      title: "Now anyone can liquidate it.",
      lead:
        `Blend counts only part of the XLM’s value. At ${dollars(price)}, that part no longer ` +
        "covers the debt.",
      button: { does: "liquidate", label: "Liquidate this loan" },
    };
  }
  return {
    title: `At ${fall}%, it is safe.`,
    lead:
      `Blend still counts enough XLM to cover the debt. Its health is ${health.toFixed(2)}, ` +
      "above the line at 1.00.",
    button: { does: "drop", label: "Drop XLM 60%" },
  };
}

function copyPrice({ fall, price }) {
  if (fall === 0) return "";
  return price === null ? "no price on" : `${dollars(price)} on`;
}

/** What the loan owes, what backs it and its health. */
function facts({ fall, price, health, usdc, xlm, paid }, start) {
  const liquidated = paid !== undefined;
  const owes = {
    value: `${millions(usdc, 2)} USDC`,
    note: liquidated ? `Was ${millions(start.usdc, 2)} USDC` : "99.3% of all debt in this pool",
    changed: liquidated,
  };

  const worth = `$${millions(start.xlm * start.price)}`;
  const backing = { value: `$${millions(xlm * price)} of XLM`, note: `${millions(xlm)} XLM` };
  if (price === null) {
    backing.value = `${millions(xlm)} XLM`;
    backing.note = "Blend has no price for it";
  } else if (liquidated) {
    backing.note += `, was ${millions(start.xlm)}`;
  } else if (fall > 0) {
    backing.note += `, worth ${worth} on mainnet`;
  }
  backing.changed = fall > 0;

  const safety = { value: "No answer", note: "Blend cannot work it out without a price" };
  if (health !== null) {
    safety.value = health.toFixed(2);
    safety.note = liquidated ? "Safe again, above 1.00" : "Below 1.00, anyone can liquidate it";
  }
  safety.changed = fall > 0;

  return { owes, backing, health: safety };
}

function dollars(price) {
  return `$${price.toFixed(4)}`;
}

function millions(amount, digits = 1) {
  return `${(amount / 1e6).toFixed(digits)}M`;
}
