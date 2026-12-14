use clap::Parser;
use std::{io, path::PathBuf};
use super_bridge::McpServer;

#[derive(Parser)]
#[command(version, about = "Serve superd tools over MCP stdio")]
struct Args {
    #[arg(long, env = "SUPERD_SOCKET", default_value = "/tmp/superd.sock")]
    socket: PathBuf,
}

#[tokio::main]
async fn main() -> io::Result<()> {
    McpServer::new(Args::parse().socket)
        .run(tokio::io::stdin(), tokio::io::stdout())
        .await
}
