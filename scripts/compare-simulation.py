#!/usr/bin/env python3
"""Send the same transaction to Twin and to a real Stellar RPC, and compare
the simulateTransaction answers field by field.

Each call is built once with `stellar contract invoke --build-only` against
the real RPC, so both sides simulate the identical envelope.

    scripts/compare-simulation.py --twin http://127.0.0.1:8000 \
        --source G... "CONTRACT function [args...]" ...

Needs python3 and the stellar CLI. Exits non-zero if any call differs in its
result, auth, error or footprint that mainnet's own changes do not explain.

A difference is marked DRIFT, not DIFFER, when an entry the call reads
changed on mainnet after Twin's fork ledger: Twin keeps the copy it read,
and mainnet has moved on. Resource and fee differences are reported but
tolerated, since they also move with mainnet.
"""

import argparse
import json
import subprocess
import sys
import urllib.request

MAINNET_RPC = "https://mainnet.sorobanrpc.com"
MAINNET_PASSPHRASE = "Public Global Stellar Network ; September 2015"


def rpc(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(
        url, body, {"content-type": "application/json", "user-agent": "stellar-twin-compare"}
    )
    with urllib.request.urlopen(request, timeout=60) as r:
        reply = json.load(r)
    if "error" in reply:
        raise RuntimeError(f"{method} on {url}: {reply['error']}")
    return reply["result"]


def decode(kind, b64):
    out = subprocess.run(
        ["stellar", "xdr", "decode", "--type", kind, "--output", "json"],
        input=b64, capture_output=True, text=True, check=True,
    )
    return json.loads(out.stdout)


def build(args, call):
    contract, *rest = call.split()
    cmd = [
        "stellar", "contract", "invoke", "--id", contract,
        "--source-account", args.source,
        "--rpc-url", args.mainnet, "--network-passphrase", args.passphrase,
        "--build-only", "--", *rest,
    ]
    out = subprocess.run(cmd, capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"building {call!r} failed: {out.stderr.strip()}")
    return out.stdout.strip().splitlines()[-1]


def drifted(args, footprints, fork_ledger):
    """Entries in either side's footprint that mainnet changed after the fork."""
    keys = set()
    for footprint in footprints:
        for kind in ("read_only", "read_write"):
            for key in (footprint or {}).get(kind, []):
                keys.add(subprocess.run(
                    ["stellar", "xdr", "encode", "--type", "LedgerKey"],
                    input=json.dumps(key), capture_output=True, text=True, check=True,
                ).stdout.strip())
    keys = sorted(keys)
    if not keys:
        return []
    entries = rpc(args.mainnet, "getLedgerEntries", {"keys": keys}).get("entries") or []
    return [e for e in entries if e["lastModifiedLedgerSeq"] > fork_ledger]


def summary(sim):
    s = {
        "error": sim.get("error"),
        "result": None,
        "auth": None,
        "footprint": None,
        "resources": None,
        "minResourceFee": sim.get("minResourceFee"),
        "stateChanges": len(sim.get("stateChanges") or []),
    }
    results = sim.get("results") or []
    if results:
        s["result"] = decode("ScVal", results[0]["xdr"])
        s["auth"] = results[0].get("auth") or []
    if sim.get("transactionData"):
        data = decode("SorobanTransactionData", sim["transactionData"])
        res = data["resources"]
        s["footprint"] = res.pop("footprint")
        s["resources"] = res
    return s


STRICT = ["error", "result", "auth", "footprint", "stateChanges"]
LOOSE = ["resources", "minResourceFee"]


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--twin", default="http://127.0.0.1:8000")
    p.add_argument("--mainnet", default=MAINNET_RPC)
    p.add_argument("--passphrase", default=MAINNET_PASSPHRASE)
    p.add_argument("--source", required=True, help="an account that exists on mainnet (G...)")
    p.add_argument("calls", nargs="+", help='"CONTRACT function [args...]"')
    args = p.parse_args()

    fork_ledger = rpc(args.twin, "twin_info", {})["forkLedger"]
    print(f"Twin forked at ledger {fork_ledger}; comparing with {args.mainnet}\n")
    failed = drift = 0
    for call in args.calls:
        envelope = build(args, call)
        twin = summary(rpc(args.twin, "simulateTransaction", {"transaction": envelope}))
        real = summary(rpc(args.mainnet, "simulateTransaction", {"transaction": envelope}))
        strict_diff = [f for f in STRICT if twin[f] != real[f]]
        loose_diff = [f for f in LOOSE if twin[f] != real[f]]
        changed = drifted(args, [twin["footprint"], real["footprint"]], fork_ledger) if strict_diff else []
        verdict = "MATCH" if not strict_diff else ("DRIFT" if changed else "DIFFER")
        print(f"{verdict:6}  {call}")
        if changed:
            latest = max(e["lastModifiedLedgerSeq"] for e in changed)
            print(f"        mainnet changed {len(changed)} of the entries this call reads after the fork "
                  f"(latest in ledger {latest})")
        if twin["result"] is not None:
            print(f"        result: {json.dumps(twin['result'])}")
        for f in strict_diff + loose_diff:
            tag = "differs" if f in strict_diff else "differs (tolerated)"
            print(f"        {f} {tag}:\n          twin:    {json.dumps(twin[f])}\n          mainnet: {json.dumps(real[f])}")
        failed += verdict == "DIFFER"
        drift += verdict == "DRIFT"
    matched = len(args.calls) - failed - drift
    print(f"\n{matched} of {len(args.calls)} calls match mainnet; "
          f"{drift} differ because mainnet changed after the fork; {failed} differ unexplained")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
