//! `twin conformance`: replays recent mainnet transactions and prints how
//! many came out the same.

use crate::upstream_url;
use anyhow::{Context, Result};
use std::path::PathBuf;
use stellar_twin_core::conformance::{self, Kind, Plan, Report};

#[derive(clap::Args)]
pub struct Args {
    /// The network to replay: mainnet or testnet.
    #[arg(default_value = "mainnet")]
    network: String,
    /// The Stellar RPC endpoint to read from.
    #[arg(long, env = "TWIN_RPC")]
    rpc: Option<String>,
    /// How many transactions to replay.
    #[arg(long, default_value_t = 50)]
    count: usize,
    /// How many of the newest ledgers to choose them from. Rare kinds, such
    /// as restores, need a longer stretch.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=2000))]
    ledgers: u32,
    /// Also write the full report, with every transaction hash, as JSON.
    #[arg(long)]
    report: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<()> {
    let url = upstream_url(&args.network, args.rpc.as_deref())?;
    let plan = Plan {
        count: args.count,
        ledgers: args.ledgers,
    };
    let report = conformance::run(&url, &plan, &|message| tracing::info!("{message}"))
        .context("replaying transactions")?;
    print(&report);
    if let Some(path) = &args.report {
        std::fs::write(path, serde_json::to_string_pretty(&report)? + "\n")
            .with_context(|| format!("writing {}", path.display()))?;
        println!("\nfull report: {}", path.display());
    }
    Ok(())
}

fn print(report: &Report) {
    println!(
        "ledgers {} to {}: {} transactions, {} of kinds Twin applies",
        report.first_ledger,
        report.last_ledger,
        report.transactions,
        report.transactions - report.unsupported
    );
    println!(
        "\n{:<32} {:>9} {:>9} {:>8} {:>6} {:>8}",
        "", "in range", "replayed", "matched", "fees", "skipped"
    );
    for kind in Kind::ALL {
        let of_kind = || report.replayed.iter().filter(move |r| r.kind == kind);
        println!(
            "{:<32} {:>9} {:>9} {:>8} {:>6} {:>8}",
            kind.describe(),
            report.applicable.get(&kind).unwrap_or(&0),
            of_kind().count(),
            of_kind().filter(|r| r.differences.is_empty()).count(),
            of_kind().filter(|r| r.fee_differences.is_empty()).count(),
            report.skipped.iter().filter(|s| s.kind == kind).count(),
        );
    }
    for r in &report.replayed {
        if r.differences.is_empty() && r.fee_differences.is_empty() {
            continue;
        }
        println!("\n{} in ledger {} ({})", r.hash, r.ledger, r.what);
        for d in &r.differences {
            println!("  {d}");
        }
        for d in &r.fee_differences {
            println!("  fee {d}");
        }
    }
    for s in &report.skipped {
        println!("\nskipped {} in ledger {}: {}", s.hash, s.ledger, s.reason);
    }
    // Rounded down, so only a full match reads 100%.
    let percent = |n: usize| (1000 * n / report.replayed.len().max(1)) as f64 / 10.0;
    println!(
        "\nmatched {} of {} ({}%): result, return value, events and entry changes",
        report.matched(),
        report.replayed.len(),
        percent(report.matched())
    );
    println!(
        "fees matched {} of {} ({}%)",
        report.fees_matched(),
        report.replayed.len(),
        percent(report.fees_matched())
    );
}
