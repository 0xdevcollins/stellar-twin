//! `twin receipt` and `twin verify`: rehearsal receipts.

use crate::{upstream_url, TESTNET_RPC};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;
use stellar_twin_core::bundle::Bundle;
use stellar_twin_core::receipt::{self, Receipt};
use stellar_twin_core::upstream::Upstream;

/// The receipts contract on testnet (contracts/receipts).
const RECEIPTS_CONTRACT: &str = "CDVOOOD7QPDWSREQERVA4LDVBYAXSN7ORQLWBBL7GCWHNZ4FYBGBGXHO";

/// The largest bundle to download.
const MAX_BUNDLE: u64 = 64 * 1024 * 1024;

#[derive(clap::Args)]
pub struct MakeArgs {
    /// The running Twin.
    #[arg(long, default_value = "http://127.0.0.1:8000")]
    twin: String,
    /// Where to save the bundle.
    #[arg(long, default_value = "bundle.json")]
    out: PathBuf,
    /// Where you will publish the bundle, for others to download.
    #[arg(long, value_name = "URL")]
    url: Option<String>,
}

#[derive(clap::Args)]
pub struct VerifyArgs {
    /// The receipt's id.
    id: u32,
    /// The receipts contract.
    #[arg(long, env = "TWIN_RECEIPTS_CONTRACT", default_value = RECEIPTS_CONTRACT)]
    contract: String,
    /// Stellar RPC for the network the contract is on.
    #[arg(long, value_name = "URL", default_value = TESTNET_RPC)]
    receipts_rpc: String,
    /// The bundle, as a file or an address, if not where the receipt says.
    #[arg(long, value_name = "FILE_OR_URL")]
    bundle: Option<String>,
    /// Stellar RPC for the network the rehearsal forked. Defaults to a
    /// public mainnet endpoint.
    #[arg(long, env = "TWIN_RPC")]
    rpc: Option<String>,
}

pub fn make(args: MakeArgs) -> Result<()> {
    let twin = Upstream::new(&args.twin)?;
    let bundle = match twin.forward("twin_bundle", json!({}))? {
        Ok(bundle) => bundle,
        Err(error) => bail!(
            "Twin could not make a bundle: {}",
            error["message"].as_str().unwrap_or_default()
        ),
    };
    let bundle: Bundle = serde_json::from_value(bundle).context("reading the bundle")?;
    let mut text = serde_json::to_string_pretty(&bundle)?;
    text.push('\n');
    std::fs::write(&args.out, text).with_context(|| format!("writing {}", args.out.display()))?;

    let hashes = bundle.hashes()?;
    println!(
        "{}: {} transactions on {} entries of ledger {}",
        args.out.display(),
        bundle.results.len(),
        bundle.state.entries.len(),
        bundle.state.fork_ledger
    );
    print_assumptions(&bundle)?;
    let receipt = json!({
        "bundle": args.url.as_deref().unwrap_or("<where you publish the bundle>"),
        "fork_ledger": bundle.state.fork_ledger,
        "results": hashes.results,
        "state": hashes.state,
        "transactions": hashes.transactions,
        "twin_version": bundle.twin_version,
    });
    println!("\npublish the bundle, then post its receipt with your own testnet key:\n");
    println!(
        "stellar contract invoke --network testnet --source <you> --id {RECEIPTS_CONTRACT} \\"
    );
    println!("  -- post --poster <you> --receipt '{receipt}'");
    Ok(())
}

pub fn verify(args: VerifyArgs) -> Result<()> {
    let receipts = Upstream::new(&args.receipts_rpc)?;
    let receipt = receipt::read(&receipts, &args.contract, args.id)?;
    println!(
        "receipt {}: fork at ledger {}, Twin {}, posted by {} in ledger {}",
        args.id, receipt.fork_ledger, receipt.twin_version, receipt.poster, receipt.ledger
    );
    let from = args.bundle.as_deref().unwrap_or(&receipt.bundle);
    let bundle: Bundle = serde_json::from_slice(&load(from)?)
        .with_context(|| format!("{from} is not a bundle this Twin reads"))?;

    let reproduced = [
        check_hashes(&receipt, &bundle)?,
        check_state(&bundle, args.rpc.as_deref())?,
        check_results(&bundle)?,
    ]
    .iter()
    .all(|ok| *ok);
    print_assumptions(&bundle)?;
    if !reproduced {
        bail!("not reproduced");
    }
    println!("\nreproduced");
    Ok(())
}

fn report(ok: bool, what: &str, detail: &str) -> bool {
    println!("  {} {what}: {detail}", if ok { "ok  " } else { "FAIL" });
    ok
}

fn check_hashes(receipt: &Receipt, bundle: &Bundle) -> Result<bool> {
    let (posted, found) = (&receipt.hashes, bundle.hashes()?);
    let parts = [
        ("state", posted.state == found.state),
        ("transactions", posted.transactions == found.transactions),
        ("results", posted.results == found.results),
        (
            "fork ledger",
            receipt.fork_ledger == bundle.state.fork_ledger,
        ),
        ("Twin version", receipt.twin_version == bundle.twin_version),
    ];
    let wrong: Vec<&str> = parts.iter().filter(|p| !p.1).map(|p| p.0).collect();
    Ok(if wrong.is_empty() {
        report(true, "bundle", "matches the receipt")
    } else {
        let detail = format!("differs from the receipt in: {}", wrong.join(", "));
        report(false, "bundle", &detail)
    })
}

fn check_state(bundle: &Bundle, rpc: Option<&str>) -> Result<bool> {
    let upstream = Upstream::new(&upstream_url("mainnet", rpc)?)?;
    let check = bundle
        .state
        .check(&upstream)
        .context("checking the recorded state")?;
    if check.header == Some(false) {
        let detail = format!("its header is not ledger {}'s", bundle.state.fork_ledger);
        return Ok(report(false, "state", &detail));
    }
    if !check.different.is_empty() {
        let detail = format!(
            "not what the network held at ledger {}: {}",
            bundle.state.fork_ledger,
            check.different.join(", ")
        );
        return Ok(report(false, "state", &detail));
    }
    let detail = format!(
        "{} of {} entries are unchanged on the network since the fork, and equal; {} changed or \
         are not there now, so cannot be compared; the ledger header {}",
        check.equal,
        bundle.state.entries.len(),
        check.unknown,
        match check.header {
            Some(_) => "is the network's",
            None => "is too old to look up",
        }
    );
    Ok(report(true, "state", &detail))
}

fn check_results(bundle: &Bundle) -> Result<bool> {
    let replay = match bundle.replay() {
        Ok(replay) => replay,
        Err(e) => return Ok(report(false, "replay", &format!("{e:#}"))),
    };
    let total = bundle.results.len();
    let mut different = Vec::new();
    for (recorded, ours) in bundle.results.iter().zip(&replay.outcomes) {
        let differences = ours.differences(recorded)?;
        if !differences.is_empty() {
            different.push(format!("{}: {}", recorded.hash, differences.join("; ")));
        }
    }
    let ok = different.is_empty() && replay.outcomes.len() == total;
    let detail = format!(
        "{} of {total} transactions gave the recorded result",
        replay.outcomes.len().min(total) - different.len()
    );
    report(ok, "replay", &detail);
    for d in different {
        println!("       {d}");
    }
    Ok(ok)
}

fn print_assumptions(bundle: &Bundle) -> Result<()> {
    fn list<'a>(title: &str, items: impl ExactSizeIterator<Item = &'a String>) {
        if items.len() > 0 {
            println!("{title}:");
            items.for_each(|item| println!("  {item}"));
        }
    }
    let assumed = bundle.assumptions()?;
    list("acted without their signature", assumed.impersonated.iter());
    list(
        "entries set directly, not by a transaction",
        assumed.written.iter(),
    );
    list(
        "temporary entries taken as absent at the fork (one that expired before Twin looked would \
         look the same)",
        assumed.absent.iter(),
    );
    list(
        "offers of these assets taken from the bundle as all there were (one that was left out \
         would not show, and the trades may then have had a better price)",
        assumed.books.iter(),
    );
    Ok(())
}

/// Reads a file, or downloads an address.
fn load(from: &str) -> Result<Vec<u8>> {
    if !from.contains("://") {
        return std::fs::read(from).with_context(|| format!("reading {from}"));
    }
    if !from.starts_with("https://") {
        bail!("the bundle's address must start with https://, not {from:?}");
    }
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("stellar-twin/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(from)
        .send()
        .and_then(|r| r.error_for_status())
        .with_context(|| {
            format!("downloading the bundle from {from}; if you have it, pass --bundle <file>")
        })?;
    let mut body = Vec::new();
    response.take(MAX_BUNDLE + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_BUNDLE {
        return Err(anyhow!("the bundle at {from} is over {MAX_BUNDLE} bytes"));
    }
    Ok(body)
}
