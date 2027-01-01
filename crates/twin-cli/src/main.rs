mod conformance;
mod dev_accounts;
mod receipt;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use stellar_twin_core::state::SEQUENCE_OFFSET;
use stellar_twin_core::xdr::AccountId;
use stellar_twin_core::{host_protocol, Twin, TwinConfig};

const MAINNET_RPC: &str = "https://mainnet.sorobanrpc.com";
const TESTNET_RPC: &str = "https://soroban-testnet.stellar.org";

#[derive(Parser)]
#[command(
    name = "twin",
    version,
    about = "A writable copy of Stellar mainnet that speaks the standard Stellar RPC"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fork a network at its latest ledger and serve the copy over JSON-RPC.
    Fork(ForkArgs),
    /// Replay recent transactions and compare the outcome with the network's
    /// own records.
    Conformance(conformance::Args),
    /// Save what a running Twin did as a bundle anyone can replay, and print
    /// the receipt to post for it.
    Receipt(receipt::MakeArgs),
    /// Check a posted receipt: its bundle's hashes, the recorded state
    /// against the real network, and the results by replaying them.
    Verify(receipt::VerifyArgs),
    /// Print the dev accounts every fork funds, with their secret keys.
    Accounts {
        /// How many to print.
        #[arg(long, default_value_t = 10)]
        count: usize,
    },
}

#[derive(clap::Args)]
struct ForkArgs {
    /// The network to fork: mainnet or testnet.
    #[arg(default_value = "mainnet")]
    network: String,
    /// The Stellar RPC endpoint to fork from. Defaults to a public endpoint
    /// for the network.
    #[arg(long, env = "TWIN_RPC")]
    rpc: Option<String>,
    /// The Horizon to read from which offers are on the network's order
    /// books; Stellar RPC cannot list them. Used only when a transaction
    /// trades on a book. Defaults to the network's public one.
    #[arg(long, env = "TWIN_HORIZON", value_name = "URL")]
    horizon: Option<String>,
    /// Address to listen on. Cheat methods have no authentication, so Twin
    /// listens on localhost unless you change this.
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,
    #[arg(long, default_value_t = 8000)]
    port: u16,
    /// Refuse to serve entries Twin cannot prove are exact at the fork ledger.
    #[arg(long)]
    strict: bool,
    /// Do not read the ledgers the network closes after the fork. Saves
    /// bandwidth, but entries that change after the fork are then served as
    /// they are when read, marked unverified.
    #[arg(long)]
    no_follow: bool,
    /// Keep what Twin copies from the network in this file. If the file
    /// exists, continue the fork it holds: the same ledger, entries and time.
    /// What you did on the Twin is not kept; see --state.
    #[arg(long, value_name = "FILE")]
    cache: Option<PathBuf>,
    /// Keep the whole Twin in this file, with your transactions and changes.
    /// If the file exists, continue where that Twin stopped. If not, start as
    /// usual; a --cache given too is then where to start from, and is only
    /// read.
    #[arg(long, value_name = "FILE")]
    state: Option<PathBuf>,
    /// Never use the network: serve what --cache or --state holds. Anything
    /// else is served as absent, marked unverified, with a warning.
    #[arg(long)]
    offline: bool,
    /// Accept signatures from keys that control accounts on mainnet. A
    /// signature made for Twin with such a key could be replayed on mainnet,
    /// so Twin refuses them unless you pass this.
    #[arg(long)]
    allow_real_keys: bool,
    /// Also answer web pages from this origin, such as https://example.com,
    /// or * for any site. Pages on localhost are always answered. Repeatable.
    #[arg(long, value_name = "ORIGIN")]
    allow_origin: Vec<String>,
    /// How many dev accounts to fund. Their keys are random, made once per
    /// install; `twin accounts` prints them.
    #[arg(long, default_value_t = 10)]
    dev_accounts: usize,
    /// XLM each dev account starts with.
    #[arg(long, default_value_t = 10_000)]
    dev_balance: i64,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("TWIN_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::Fork(args) => fork(args),
        Command::Conformance(args) => conformance::run(args),
        Command::Receipt(args) => receipt::make(args),
        Command::Verify(args) => receipt::verify(args),
        Command::Accounts { count } => accounts(count),
    }
}

/// The endpoint to read `network` from: `rpc` if given, else a public one.
fn upstream_url(network: &str, rpc: Option<&str>) -> Result<String> {
    Ok(match (rpc, network) {
        (Some(url), _) => url.to_string(),
        (None, "mainnet") => MAINNET_RPC.to_string(),
        (None, "testnet") => TESTNET_RPC.to_string(),
        (None, other) => bail!("unknown network {other:?}; use mainnet or testnet, or pass --rpc"),
    })
}

fn accounts(count: usize) -> Result<()> {
    let accounts = dev_accounts::load(count)?;
    println!(
        "Dev accounts (keys in {}):",
        dev_accounts::path()?.display()
    );
    for (i, a) in accounts.iter().enumerate() {
        println!("({i}) {}  {}", a.address, a.secret);
    }
    println!(
        "These keys are random and local to this install. They hold nothing on any real \
         network; never fund them there."
    );
    Ok(())
}

fn fork(args: ForkArgs) -> Result<()> {
    let upstream_url = upstream_url(&args.network, args.rpc.as_deref())?;
    let addr = SocketAddr::new(args.host, args.port);
    // Binding can succeed beside a server already listening on every
    // interface, and would then take its local traffic. Refuse instead.
    let probe = if args.host.is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], args.port))
    } else {
        addr
    };
    if std::net::TcpStream::connect_timeout(&probe, Duration::from_millis(300)).is_ok() {
        bail!(
            "something is already listening on port {}; stop it or pass --port",
            args.port
        );
    }
    let continued = args.state.as_ref().filter(|state| state.exists());
    let (continues, file) = (continued.is_some(), continued.or(args.cache.as_ref()));
    match file {
        Some(file) if args.offline => {
            tracing::info!("offline, from {}", file.display());
        }
        Some(file) if file.exists() => tracing::info!(
            "continuing the fork in {}, with {upstream_url}",
            file.display()
        ),
        _ => tracing::info!("forking {} from {upstream_url}", args.network),
    }
    let twin = Twin::fork(TwinConfig {
        upstream_url,
        strict: args.strict,
        allow_real_keys: args.allow_real_keys,
        sequence_offset: SEQUENCE_OFFSET,
        follow: !args.no_follow,
        cache: args.cache,
        state: args.state,
        horizon: args.horizon,
        offline: args.offline,
    })
    .context("starting the fork")?;
    let dev = dev_accounts::load(args.dev_accounts)?;
    let ids = dev
        .iter()
        .map(|a| AccountId::from_str(&a.address))
        .collect::<Result<Vec<_>, _>>()?;
    let balance = args
        .dev_balance
        .checked_mul(10_000_000)
        .context("--dev-balance is too large")?;
    twin.create_accounts(&ids, balance)
        .context("funding the dev accounts")?;
    let fork = twin.fork_ledger();
    tracing::info!(
        "forked at ledger {} (protocol {}, host protocol {})",
        fork.sequence,
        fork.protocol_version,
        host_protocol()
    );
    let latest = twin.ledger().sequence;
    if continues {
        tracing::info!("continued at ledger {latest}, where that Twin stopped");
    }
    if args.offline {
        tracing::warn!(
            "offline, Twin cannot tell whether a key controls a mainnet account: do not sign \
             with one that does"
        );
    }
    if !args.host.is_loopback() {
        tracing::warn!(
            "listening on {}: anyone who can reach this address can use Twin's methods",
            args.host
        );
    }
    tracing::info!("serving Stellar RPC at http://{addr}, and traces at http://{addr}/trace");
    tracing::info!("network passphrase: {}", twin.passphrase());
    if !dev.is_empty() {
        tracing::info!(
            "dev accounts, {} XLM each (keys in {}):",
            args.dev_balance,
            dev_accounts::path()?.display()
        );
        for (i, a) in dev.iter().enumerate() {
            tracing::info!("  ({i}) {}  {}", a.address, a.secret);
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let origins = stellar_twin_rpc::Origins::new(args.allow_origin);
    let twin = Arc::new(twin);
    runtime.block_on(stellar_twin_rpc::serve(twin.clone(), addr, origins))?;
    twin.save_cache()
}
