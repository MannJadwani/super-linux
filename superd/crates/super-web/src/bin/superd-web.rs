use clap::Parser;
use std::{io, net::SocketAddr, path::PathBuf};
use super_web::{serve, WebConfig};

/// Serve the Micro-OS and expose superd to any browser origin.
#[derive(Parser)]
#[command(version)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:7070")]
    bind: SocketAddr,
    #[arg(long, default_value = "/tmp/superd.sock")]
    socket: PathBuf,
    #[arg(long, default_value = "./web")]
    web_dir: PathBuf,
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let Args {
        bind,
        socket,
        web_dir,
    } = Args::parse();
    serve(WebConfig {
        bind,
        socket,
        web_dir,
    })
    .await
}
