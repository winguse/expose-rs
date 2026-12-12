use clap::Parser;
use expose_client::{
    run_client_loop, CapacityConfig, HeartbeatConfig, DEFAULT_HEARTBEAT_INTERVAL_SECS,
    DEFAULT_HEARTBEAT_MAX_MISSED, DEFAULT_MAX_PENDING_MESSAGES_PER_CONNECTION,
};
use std::time::Duration;
use tokio::task::JoinSet;

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "expose-rs client — protocol-neutral TCP tunnel"
)]
struct Args {
    /// Tunnel WebSocket URL(s) (`ws://` or `wss://`). Repeat with `--upstream` to expose multiple upstreams.
    #[arg(long, required = true)]
    server: Vec<String>,

    /// Upstream TCP address(es) (`host:port`), paired positionally with `--server`.
    #[arg(long, required = true)]
    upstream: Vec<String>,

    #[arg(long, default_value_t = DEFAULT_MAX_PENDING_MESSAGES_PER_CONNECTION)]
    max_pending_messages_per_connection: usize,

    /// Seconds between WebSocket ping frames sent for heartbeating (0 = disabled).
    #[arg(long, default_value_t = DEFAULT_HEARTBEAT_INTERVAL_SECS)]
    heartbeat_interval: u64,

    /// Number of consecutive missed pongs before the connection is closed.
    #[arg(long, default_value_t = DEFAULT_HEARTBEAT_MAX_MISSED)]
    heartbeat_max_missed: u32,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "expose_client=info".into()),
        )
        .init();

    let args = Args::parse();
    if args.server.len() != args.upstream.len() {
        eprintln!(
            "Error: number of --server flags ({}) must match number of --upstream flags ({})",
            args.server.len(),
            args.upstream.len()
        );
        std::process::exit(2);
    }

    let heartbeat_config = HeartbeatConfig {
        interval: Duration::from_secs(args.heartbeat_interval),
        max_missed: args.heartbeat_max_missed,
    };
    let capacity_config = CapacityConfig {
        max_pending_messages_per_connection: args.max_pending_messages_per_connection,
    };

    let mut tasks = JoinSet::new();
    for (server, upstream) in args.server.into_iter().zip(args.upstream.into_iter()) {
        tasks.spawn(run_client_loop(
            server,
            upstream,
            capacity_config,
            heartbeat_config,
        ));
    }
    while tasks.join_next().await.is_some() {}
}
