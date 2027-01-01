#!/usr/bin/env python3
"""Twin demo: a whale, a 40% XLM price drop, and a Blend liquidation.

Runs against a Twin forked from mainnet, now or earlier (a recorded fork);
scripts/price-drop.sh starts one and calls this. Every step happens on the
Twin. Nothing is sent to mainnet.

1. A whale: twin_setBalance gives a dev account 5,000,000 USDC.
2. Real Blend borrowers' health on mainnet's own state and prices.
3. Twin impersonates the oracle's admin, which posts a price round with XLM
   40% lower, through the oracle's own set_price.
4. The borrowers' health again: who can now be liquidated.
5. A liquidation: auction, 200 ledgers mined, the dev account fills it.
6. twin_trace of the fill, then twin_revert back to before the drop.
7. twin_info: how sure Twin is of the entries all this read.

With TWIN_BUNDLE set to a file name, it also saves a bundle of the whole
rehearsal there before the revert, for a receipt anyone can verify.

Needs: python3 (3.9+), the stellar CLI, TWIN_URL and STELLAR_CONFIG_HOME set,
and a network called "twin" in that config.
"""

import json
import os
import re
import subprocess
import sys
import time
import urllib.request

URL = os.environ["TWIN_URL"]
TWIN_HOME = os.environ["TWIN_HOME"]

XLM = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA"
USDC = "CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75"
EURC = "CDTKPWPLOURQA2SGTKTUQOWRCBZEORB4BWBOMJ3D3ZTQQSGE5F6JBQLV"
USDC_ASSET = "USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN"
EURC_ASSET = "EURC:GDHU6WRG4IEQXM5NZ4BMPKOXHW76MZM4Y2IEMFDVXBSDP6SJY4ITNPP2"
NAMES = {XLM: "XLM", USDC: "USDC", EURC: "EURC"}

# Blend's oracle: an aggregator over Reflector, which holds the prices.
ORACLE = "CCVTVW2CVA7JLH4ROQGP3CU4T3EXVCK66AZGSM4MUQPXAI4QHCZPOATS"
REFLECTOR = "CAFJZQWSED6YAWZU3GWRTOCNPPCGBN32L7QV43XX5LZLFTK6JLN34DLN"

# Blend v2 pools on mainnet, and borrowers found through the pools' borrow
# events on mainnet in the week to 15 December 2026. Their positions are read
# from the fork.
POOLS = {
    "CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO": "Blend Fixed v2.1",
    "CAJJZSGMMM3PD7N33TAPHGBUGTB43OC73HVIK2L2G6BNGGGYOSSYBXBD": "Blend Fixed v2",
}
BORROWERS = [
    ("CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO",
     "GCWVWZFZH3ARDO3QHMIESHXWZQZVI3GZXY4L2WT3GE6J3XXIQW2SQJGQ"),
    ("CBAKAZUEJBAFA2DCGBRS2WKJT3FNIMJBHTFL76AY7XMAVEINQNNIQWAO",
     "GDFCGCHYU7IQ626SUSQBFV3NSIKQMFLQUFXYYBTXTF65PCLB27X4RABH"),
    ("CAJJZSGMMM3PD7N33TAPHGBUGTB43OC73HVIK2L2G6BNGGGYOSSYBXBD",
     "GAZXV3PHJ342NLK2UJYAK2VU6DYZGMN5TF2JEEQXEW4MOB6DYDCZLAPL"),
]
DROP = 40  # percent
AUCTION_LEDGERS = 200  # a Blend auction's lot is complete after 200 ledgers
# Blend's errors for a liquidation that would leave the borrower's health
# above 1.15 or below 1.03.
LIQUIDATION_TOO_LARGE = "Error(Contract, #1213)"
LIQUIDATION_TOO_SMALL = "Error(Contract, #1214)"


def step(title):
    print("\n\033[1m== %s\033[0m" % title, flush=True)


def short(address):
    return NAMES.get(address) or "%s…%s" % (address[:4], address[-4:])


def rpc(method, params=None):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    request = urllib.request.Request(
        URL, body.encode(), {"content-type": "application/json"})
    answer = json.load(urllib.request.urlopen(request, timeout=300))
    if "error" in answer:
        raise SystemExit("%s failed: %s" % (method, answer["error"]["message"]))
    return answer["result"]


def stellar(args, stdin=None):
    done = subprocess.run(["stellar"] + args, input=stdin, capture_output=True, text=True)
    if done.returncode != 0:
        lines = [l for l in done.stderr.splitlines() if l.strip()]
        raise CallFailed(lines[-1] if lines else "stellar %s failed" % args[0])
    return done.stdout.strip(), done.stderr


class CallFailed(Exception):
    pass


def invoke_args(contract, source, fn, args, flags=()):
    out = ["contract", "invoke", "--id", contract, "--source", source, "--network", "twin"]
    out += list(flags) + ["--", fn]
    for name, value in args:
        out += ["--" + name, value if isinstance(value, str) else json.dumps(value)]
    return out


def read(contract, fn, *args, source="whale"):
    """A read-only call: simulated, never sent."""
    out, _ = stellar(invoke_args(contract, source, fn, args, ["--send=no"]))
    return json.loads(out) if out else None


def send(contract, source, fn, *args):
    """A transaction from `source`, signed with its key. Returns its hash."""
    _, err = stellar(invoke_args(contract, source, fn, args))
    return tx_hash(err)


def signed_for(contract, source, fn, *args):
    """A transaction from `source` for a call another account authorizes:
    built, simulated, and signed by `source` only."""
    built, _ = stellar(invoke_args(contract, source, fn, args, ["--build-only"]))
    simulated, _ = stellar(["tx", "simulate", "--source-account", source, "--network", "twin"], built)
    signed, _ = stellar(["tx", "sign", "--sign-with-key", source, "--network", "twin"], simulated)
    return signed


def send_for(contract, source, fn, *args):
    """Sends such a transaction. Twin signs the auth entry of an impersonated
    account itself. Returns its hash."""
    _, err = stellar(["tx", "send", "--network", "twin"], signed_for(contract, source, fn, *args))
    return tx_hash(err)


def tx_hash(stderr):
    found = re.findall(r"[0-9a-f]{64}", stderr)
    return found[-1] if found else None


def instance_storage(contract):
    key = ledger_key({"contract_data": {"contract": contract, "key": "ledger_key_contract_instance",
                                        "durability": "persistent"}})
    entry = rpc("getLedgerEntries", {"keys": [key]})["entries"][0]["xdr"]
    data, _ = stellar(["xdr", "decode", "--type", "LedgerEntryData", "--input", "single-base64"],
                      entry)
    storage = json.loads(data)["contract_data"]["val"]["contract_instance"]["storage"] or []
    return {json.dumps(e["key"], sort_keys=True): e["val"] for e in storage}


def ledger_key(value):
    out, _ = stellar(["xdr", "encode", "--type", "LedgerKey"], json.dumps(value))
    return out


# Prices and health.

def price(asset):
    """The oracle's price for `asset`, in USD with 7 decimals."""
    return int(read(ORACLE, "lastprice", ("asset", {"Stellar": asset}))["price"])


def health(pool, user, prices):
    """The user's health factor in `pool` (below 1: liquidatable), with the
    collateral and debt it is computed from."""
    reserves = read(pool, "get_reserve_list")
    positions = read(pool, "get_positions", ("address", user))
    collateral, debt, weighted_c, weighted_d = [], [], 0.0, 0.0
    for side, rows in (("collateral", collateral), ("liabilities", debt)):
        for index, amount in positions[side].items():
            asset = reserves[int(index)]
            reserve = read(pool, "get_reserve", ("asset", asset))
            rate = int(reserve["data"]["b_rate" if side == "collateral" else "d_rate"]) / 1e12
            tokens = int(amount) * rate / 10 ** reserve["config"]["decimals"]
            if asset not in prices:
                prices[asset] = price(asset)
            usd = tokens * prices[asset] / 1e7
            rows.append((asset, tokens))
            if side == "collateral":
                weighted_c += usd * reserve["config"]["c_factor"] / 1e7
            else:
                weighted_d += usd / (reserve["config"]["l_factor"] / 1e7)
    factor = weighted_c / weighted_d if weighted_d else float("inf")
    return factor, collateral, debt


def describe(rows):
    return " + ".join("%s %s" % ("{:,.0f}".format(t), short(a)) for a, t in rows) or "nothing"


def liquidation_percent(pool, user, bid, lot):
    """The largest liquidation Blend accepts for `user` now, or None."""
    least, most, accepted = 1, 100, None
    percent = most
    while least <= most:
        try:
            read(pool, "new_auction", ("auction_type", "0"), ("user", user), ("bid", bid),
                 ("lot", lot), ("percent", str(percent)))
            accepted, least = percent, percent + 1
        except CallFailed as e:
            if LIQUIDATION_TOO_LARGE in str(e):
                most = percent - 1
            elif LIQUIDATION_TOO_SMALL in str(e):
                least = percent + 1
            elif "Error(Contract," in str(e):
                return None  # for another reason, such as an auction already open
            else:
                raise
        percent = (least + most) // 2
    return accepted


def survey(prices):
    found = []
    for pool, user in BORROWERS:
        factor, collateral, debt = health(pool, user, prices)
        flag = "LIQUIDATABLE" if factor < 1 else "healthy"
        print("  %-17s %s  health %.2f  %-12s %s against %s debt" % (
            POOLS[pool], short(user), factor, flag, describe(collateral), describe(debt)))
        found.append((pool, user, factor, collateral, debt))
    return found


def main():
    # A fork continued later has ledgers to catch up with first.
    while True:
        info = rpc("twin_info")
        follower = info["follower"]
        if not follower["following"] or follower["error"]:
            break
        if follower["behind"] is not None and follower["behind"] < 5:
            break
        time.sleep(1)
    fork = info["forkLedger"]
    closed = time.gmtime(int(rpc("getLatestLedger")["closeTime"]))
    print("\nMainnet as it was at ledger %d, closed %s UTC."
          % (fork, time.strftime("%d %B %Y %H:%M", closed)))
    print("Everything below happens on this Twin only. Its transaction hashes are"
          " not on any public network.")

    accounts = json.load(open(os.path.join(TWIN_HOME, "dev-accounts.json")))
    whale = accounts[0]
    stellar(["keys", "add", "whale", "--secret-key"], whale["secret"])

    step("A whale: twin_setBalance gives dev account %s 5,000,000 USDC" % short(whale["address"]))
    rpc("twin_setBalance", {"address": whale["address"], "asset": USDC_ASSET,
                            "amount": str(5_000_000 * 10**7)})
    usdc = int(read(USDC, "balance", ("id", whale["address"])))
    print("  USDC balance, read through mainnet's USDC contract: {:,.2f}".format(usdc / 1e7))

    step("Real Blend borrowers, on mainnet's state and prices")
    before = {}
    print("  XLM price from Blend's oracle: ${:.4f}".format(price(XLM) / 1e7))
    survey(before)

    snapshot = rpc("twin_snapshot")["id"]
    print("\n  twin_snapshot -> %s (taken before the price drop)" % snapshot)

    step("Dropping XLM %d%%: Twin impersonates the oracle's admin" % DROP)
    storage = instance_storage(REFLECTOR)
    admin = storage[json.dumps({"string": "admin"})]["address"]
    xlm_index = storage[json.dumps({"symbol": "XLM"})]["u32"]
    last_ts = int(storage[json.dumps({"string": "last_timestamp"})]["u64"])
    resolution = storage[json.dumps({"string": "resolution"})]["u32"]
    rounds = storage[json.dumps({"string": "cache"})]["vec"]
    latest = {e["key"]["symbol"]: e["val"] for e in rounds[0]["vec"][1]["map"]}
    mask = bytearray.fromhex(latest["mask"]["bytes"])
    prices = [int(p["i128"]) for p in latest["prices"]["vec"]]
    # The prices list holds one price per asset whose mask bit is set.
    slot = sum(bin(b).count("1") for b in mask[: xlm_index // 8])
    slot += bin(mask[xlm_index // 8] & ((1 << (xlm_index % 8)) - 1)).count("1")
    if not mask[xlm_index // 8] >> (xlm_index % 8) & 1:
        raise SystemExit("the oracle's latest round has no XLM price; run the demo again")
    old = prices[slot]
    # Rounded up: a price rounded down has dropped by more than DROP percent,
    # and Blend's oracle gives no price after a drop of more than 60%.
    prices[slot] = (old * (100 - DROP) + 99) // 100
    timestamp = last_ts + resolution
    print("  oracle admin %s (from Reflector's storage)" % short(admin))
    print("  twin_impersonate:", rpc("twin_impersonate", {"address": admin})["impersonating"])
    # The round's time must not be ahead of the ledger's; move Twin's clock.
    latest_ledger = rpc("getLatestLedger")
    if int(latest_ledger.get("closeTime", 0)) * 1000 < timestamp:
        rpc("twin_warp", {"time": timestamp // 1000})
    update = {"mask": mask.hex(), "prices": [str(p) for p in prices]}
    h = send_for(REFLECTOR, "whale", "set_price", ("updates", update), ("timestamp", str(timestamp)))
    rpc("twin_stopImpersonating", {"address": admin})
    print("  set_price sent by the whale, authorized as the admin: tx %s" % h)
    print("  XLM price from Blend's oracle now: ${:.4f}".format(price(XLM) / 1e7))

    step("The same borrowers after the drop")
    after = {}
    found = survey(after)
    target = None
    for pool, user, factor, collateral, debt in found:
        if factor < 1:
            bid = [a for a, _ in debt]
            lot = [a for a, _ in collateral]
            percent = liquidation_percent(pool, user, bid, lot)
            print("  %s: Blend accepts %s" % (
                short(user), "a liquidation of up to %d%%" % percent if percent else "no liquidation"))
            if percent and target is None and set(bid) == {EURC}:
                target = (pool, user, bid, lot, percent)
    if target is None:
        raise SystemExit("no borrower can be liquidated at this price; positions have moved")

    pool, user, bid, lot, percent = target
    step("Liquidating %s in %s, as the whale" % (short(user), POOLS[pool]))
    h = send(pool, "whale", "new_auction", ("auction_type", "0"), ("user", user), ("bid", bid),
             ("lot", lot), ("percent", str(percent)))
    print("  new_auction: tx %s" % h)
    rpc("twin_mine", {"count": AUCTION_LEDGERS})
    print("  twin_mine: %d ledgers, so the auction's whole lot is on offer" % AUCTION_LEDGERS)
    auction = read(pool, "get_auction", ("auction_type", "0"), ("user", user))
    d_rate = int(read(pool, "get_reserve", ("asset", EURC))["data"]["d_rate"]) / 1e12
    owed = int(int(auction["bid"][EURC]) * d_rate * 1.01) + 1
    rpc("twin_setBalance", {"address": whale["address"], "asset": EURC_ASSET,
                            "amount": str(owed * 2)})
    xlm_before = int(read(XLM, "balance", ("id", whale["address"])))
    eurc_before = int(read(EURC, "balance", ("id", whale["address"])))
    requests = [
        {"address": user, "amount": "100", "request_type": 6},  # fill the auction
        {"address": EURC, "amount": str(owed), "request_type": 5},  # repay the debt taken on
    ] + [{"address": a, "amount": str(10**15), "request_type": 3} for a in lot]  # withdraw
    h = send(pool, "whale", "submit", ("from", "whale"), ("spender", "whale"), ("to", "whale"),
             ("requests", requests))
    gained = int(read(XLM, "balance", ("id", whale["address"]))) - xlm_before
    spent = eurc_before - int(read(EURC, "balance", ("id", whale["address"])))
    print("  filled: tx %s" % h)
    print("  the whale paid {:,.2f} EURC (${:,.2f}) and received {:,.2f} XLM (${:,.2f}),"
          " net of the fee".format(spent / 1e7, spent * after[EURC] / 1e14,
                                   gained / 1e7, gained * after[XLM] / 1e14))
    factor, collateral, debt = health(pool, user, after)
    print("  %s now: health %.2f, %s against %s debt" % (
        short(user), factor, describe(collateral), describe(debt)))

    step("twin_trace of the fill")
    print(rpc("twin_trace", {"hash": h})["text"])

    bundle = os.environ.get("TWIN_BUNDLE")
    if bundle:
        step("twin receipt: a bundle of this rehearsal")
        sys.stdout.flush()
        subprocess.run([os.environ.get("TWIN_BIN", "./target/release/twin"), "receipt",
                        "--twin", URL, "--out", bundle], check=True)

    if os.environ.get("PAUSE"):
        input("\nOpen %s/trace to see these transactions in a browser. Enter goes on: " % URL)

    step("twin_revert %s: back to before the price drop" % snapshot)
    rpc("twin_revert", {"id": snapshot})
    print("  XLM price from Blend's oracle: ${:.4f}".format(price(XLM) / 1e7))
    factor, collateral, debt = health(pool, user, {})
    print("  %s: health %.2f, %s against %s debt" % (
        short(user), factor, describe(collateral), describe(debt)))

    step("twin_info: how sure Twin is of what this read from mainnet")
    info = rpc("twin_info")
    marks, missing = info["marks"], info["notInCache"]
    print("  %3d exact       not changed on mainnet since the fork" % marks["exact"])
    print("  %3d recovered   changed since, served as they were at the fork" % marks["recovered"])
    print("  %3d unverified  Twin cannot prove what they held" % (marks["unverified"] - missing))
    if missing:
        print("  %3d not recorded    so taken as absent: they belong to this run's new accounts"
              "\n                      and its one-time nonces" % missing)


if __name__ == "__main__":
    try:
        main()
    except CallFailed as e:
        raise SystemExit("stellar CLI: %s" % e)
