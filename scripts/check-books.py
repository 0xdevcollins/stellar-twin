#!/usr/bin/env python3
"""Check that Twin trades on mainnet's order books as mainnet would.

Asks Horizon what several trades would give at Twin's fork ledger, makes the same
trades on Twin, and compares the amounts. Start it right after the fork, while
Horizon is still at that ledger:

    twin fork mainnet --port 8000     # in one terminal
    scripts/check-books.py            # in another, as soon as it serves

Horizon only answers for the present, so a trade it prices at a later ledger is
not compared. Trades go through the order book or the liquidity pool, whichever
gives more, as on mainnet.

The two can differ in the last digits. When a trade uses up a whole offer,
stellar-core rounds what the buyer pays down and Horizon's estimate rounds it up,
so each offer used can make Twin's amount higher by what one smallest unit of the
asset sold buys. A larger difference counts as an error.

Needs: python3 (3.9+) and the stellar CLI. It uses a temporary CLI config.
"""

import argparse
import concurrent.futures
import json
import os
import subprocess
import tempfile
import time
import urllib.parse
import urllib.request

USDC = "USDC:GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN"
EURC = "EURC:GDHU6WRG4IEQXM5NZ4BMPKOXHW76MZM4Y2IEMFDVXBSDP6SJY4ITNPP2"
AQUA = "AQUA:GBNZILSTVQZ4R7IKQDGHYGY2QXL5QOFJYQMXPKWRRM5PAV7Y4M67AQUA"
PASSPHRASE = "Public Global Stellar Network ; September 2015"
# What to sell, how much of it, and what for.
TRADES = [
    ("native", 100, USDC), ("native", 1_000, USDC), ("native", 50_000, USDC),
    (USDC, 100, "native"), (USDC, 5_000, "native"),
    (EURC, 100, USDC), (USDC, 100, EURC),
    ("native", 1_000, AQUA), (AQUA, 100_000, "native"),
]


def quote(horizon, ledger, trade):
    """What Horizon says a trade gives at `ledger`, or None once it is past it."""
    sell, amount, buy = trade
    query = {"source_amount": amount, "destination_assets": buy}
    if sell == "native":
        query["source_asset_type"] = "native"
    else:
        code, issuer = sell.split(":")
        query.update(source_asset_type="credit_alphanum4", source_asset_code=code,
                     source_asset_issuer=issuer)
    url = "%s/paths/strict-send?%s" % (horizon, urllib.parse.urlencode(query))
    for _ in range(40):
        request = urllib.request.Request(url, headers={"user-agent": "check-books"})
        with urllib.request.urlopen(request, timeout=20) as answer:
            at, body = int(answer.headers["Latest-Ledger"]), json.load(answer)
        if at > ledger:
            return None
        if at == ledger:
            direct = [p for p in body["_embedded"]["records"] if not p["path"]]
            return units(direct[0]["destination_amount"]) if direct else 0
        time.sleep(0.3)
    return None


def units(amount):
    whole, _, part = amount.partition(".")
    return int(whole) * 10**7 + int(part.ljust(7, "0"))


class Twin:
    def __init__(self, url):
        self.url = url

    def rpc(self, method, params=None):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
        request = urllib.request.Request(self.url, body.encode(),
                                         {"content-type": "application/json"})
        answer = json.load(urllib.request.urlopen(request, timeout=300))
        if "error" in answer:
            raise SystemExit("%s failed: %s" % (method, answer["error"]["message"]))
        return answer["result"]

    def trade(self, account, trade):
        """Makes the trade, and undoes it. Returns what it gave, and how many offers
        it used."""
        sell, amount, buy = trade
        snapshot = self.rpc("twin_snapshot")["id"]
        built = stellar("tx", "new", "path-payment-strict-send", "--source", "trader",
                        "--send-asset", sell, "--send-amount", str(amount * 10**7),
                        "--destination", account, "--dest-asset", buy, "--dest-min", "1",
                        "--network", "twin", "--build-only")
        signed = stellar("tx", "sign", "--sign-with-key", "trader", "--network", "twin",
                         stdin=built)
        sent = self.rpc("sendTransaction", {"transaction": signed})
        done = self.rpc("getTransaction", {"hash": sent["hash"]})
        self.rpc("twin_revert", {"id": snapshot})
        if done["status"] != "SUCCESS":
            return 0, 0
        result = json.loads(stellar("xdr", "decode", "--type", "TransactionResult", "--input",
                                    "single-base64", stdin=done["resultXdr"]))
        op = result["result"]["tx_success"][0]["op_inner"]["path_payment_strict_send"]
        offers = [o for o in op["success"]["offers"] if "liquidity_pool" not in o]
        return int(op["success"]["last"]["amount"]), len(offers)


def stellar(*args, stdin=None):
    done = subprocess.run(["stellar", *args], input=stdin, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit("stellar %s: %s" % (args[0], done.stderr.strip().splitlines()[-1]))
    return done.stdout.strip()


def main():
    options = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    options.add_argument("--twin", default="http://127.0.0.1:8000")
    twin = Twin(options.parse_args().twin)
    info = twin.rpc("twin_info")
    fork, horizon = info["forkLedger"], info["horizon"]
    with concurrent.futures.ThreadPoolExecutor(len(TRADES)) as pool:
        quotes = list(pool.map(lambda t: quote(horizon, fork, t), TRADES))

    with tempfile.TemporaryDirectory() as config:
        os.environ["STELLAR_CONFIG_HOME"] = config
        stellar("network", "add", "twin", "--rpc-url", twin.url, "--network-passphrase", PASSPHRASE)
        stellar("keys", "generate", "trader")
        account = stellar("keys", "address", "trader")
        for asset in ("native", USDC, EURC, AQUA):
            twin.rpc("twin_setBalance", {"address": account, "asset": asset,
                                         "amount": str(10**6 * 10**7)})
        agreed = compared = 0
        for trade, expected in zip(TRADES, quotes):
            sell, amount, buy = (t.split(":")[0] if isinstance(t, str) else t for t in trade)
            label = "{:>7,} {:<6} for {:<6}".format(amount, sell, buy)
            if expected is None:
                print("  %s  not compared: Horizon is past ledger %d" % (label, fork))
                continue
            got, offers = twin.trade(account, trade)
            rounding = offers * (got / (amount * 10**7) + 1)
            verdict = ("same" if got == expected else
                       "same but for rounding" if 0 < got - expected <= rounding else "DIFFERENT")
            compared += 1
            agreed += verdict != "DIFFERENT"
            print("  {}  Twin {:>18,.7f}  Horizon {:>18,.7f}  offers used {:>3}  {}".format(
                label, got / 1e7, expected / 1e7, offers, verdict))
    print("%d of %d trades agreed at ledger %d" % (agreed, compared, fork))
    raise SystemExit(agreed != compared or not compared)


if __name__ == "__main__":
    main()
