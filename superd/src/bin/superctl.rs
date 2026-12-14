use clap::{Parser, Subcommand};
use serde_json::Value;
use std::path::PathBuf;
use superd::protocol::{Request, Response};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Parser, Debug)]
#[command(name = "superctl", about = "CLI client for the super-linux superd daemon")]
struct Cli {
    /// Path to the superd Unix socket
    #[arg(long, env = "SUPERD_SOCKET", default_value = "/tmp/superd.sock")]
    socket: PathBuf,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show daemon status, RAM headroom, PSI telemetry, index stats, and LSP pool
    Status,
    /// Manage Copy-on-Write agent workspaces
    Ws {
        #[command(subcommand)]
        action: WsAction,
    },
    /// Zero-shell RAM-cached file read inside an isolated workspace
    Read {
        workspace: String,
        path: String,
        #[arg(long)]
        start: Option<usize>,
        #[arg(long)]
        end: Option<usize>,
    },
    /// Zero-shell atomic exact-match edit inside a workspace
    Edit {
        workspace: String,
        path: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        replacement: String,
    },
    /// Trigram-indexed in-memory search inside a workspace
    Search {
        workspace: String,
        pattern: String,
        #[arg(long)]
        literal: bool,
        #[arg(long, default_value_t = 100)]
        max_results: usize,
    },
    /// List Tree-sitter AST symbols in a file
    Symbols { workspace: String, path: String },
    /// Search AST symbols across the entire workspace
    FindSymbols {
        workspace: String,
        query: String,
        #[arg(long, default_value_t = 50)]
        max_results: usize,
    },
    /// Read a single named symbol's exact source body via Tree-sitter
    ReadSymbol {
        workspace: String,
        path: String,
        symbol: String,
    },
    /// Atomically replace a named symbol's body via Tree-sitter
    ReplaceSymbol {
        workspace: String,
        path: String,
        symbol: String,
        #[arg(long)]
        replacement: String,
    },
    /// Execute a command inside a workspace (use --heavy for builds/tests, --sandbox for bwrap)
    Exec {
        workspace: String,
        #[arg(long)]
        heavy: bool,
        #[arg(long)]
        sandbox: bool,
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        #[arg(required = true, last = true)]
        command: Vec<String>,
    },
    /// Query the shared pooled LSP multiplexer
    Lsp {
        language: String,
        root: String,
        method: String,
        #[arg(long, default_value = "{}")]
        params: String,
    },
}

#[derive(Subcommand, Debug)]
enum WsAction {
    /// Create an O(1) / parallel CoW workspace
    Create { name: String, source: String },
    /// List active workspaces
    List,
    /// Show added/modified/deleted files vs base
    Diff { name: String },
    /// Check for optimistic-concurrency conflicts against concurrent agents
    Conflicts { name: String },
    /// Atomically commit workspace changes back to base
    Commit {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Delete an ephemeral workspace
    Destroy { name: String },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let req = match cli.cmd {
        Command::Status => Request::Status,
        Command::Ws { action } => match action {
            WsAction::Create { name, source } => Request::WorkspaceCreate {
                name,
                source,
                backend: None,
            },
            WsAction::List => Request::WorkspaceList,
            WsAction::Diff { name } => Request::WorkspaceDiff { name },
            WsAction::Conflicts { name } => Request::WorkspaceConflicts { name },
            WsAction::Commit { name, force } => Request::WorkspaceCommit { name, force },
            WsAction::Destroy { name } => Request::WorkspaceDestroy { name },
        },
        Command::Read {
            workspace,
            path,
            start,
            end,
        } => Request::FileRead {
            workspace,
            path,
            start_line: start,
            end_line: end,
        },
        Command::Edit {
            workspace,
            path,
            target,
            replacement,
        } => Request::FileEdit {
            workspace,
            path,
            target,
            replacement,
        },
        Command::Search {
            workspace,
            pattern,
            literal,
            max_results,
        } => Request::Search {
            workspace,
            pattern,
            literal,
            max_results,
        },
        Command::Symbols { workspace, path } => Request::Symbols { workspace, path },
        Command::FindSymbols {
            workspace,
            query,
            max_results,
        } => Request::FindSymbols {
            workspace,
            query,
            max_results,
        },
        Command::ReadSymbol {
            workspace,
            path,
            symbol,
        } => Request::ReadSymbol {
            workspace,
            path,
            symbol,
        },
        Command::ReplaceSymbol {
            workspace,
            path,
            symbol,
            replacement,
        } => Request::ReplaceSymbol {
            workspace,
            path,
            symbol,
            replacement,
        },
        Command::Exec {
            workspace,
            heavy,
            sandbox,
            timeout,
            command,
        } => Request::Exec {
            workspace,
            command,
            heavy,
            sandbox,
            timeout_secs: timeout,
        },
        Command::Lsp {
            language,
            root,
            method,
            params,
        } => Request::LspQuery {
            language,
            root,
            method,
            params: serde_json::from_str::<Value>(&params)?,
        },
    };

    let stream = UnixStream::connect(&cli.socket).await.map_err(|e| {
        format!(
            "could not connect to superd at {}: {e}",
            cli.socket.display()
        )
    })?;
    let (reader, mut writer) = stream.into_split();

    let mut payload = serde_json::to_string(&req)?;
    payload.push('\n');
    writer.write_all(payload.as_bytes()).await?;

    let mut line = String::new();
    BufReader::new(reader).read_line(&mut line).await?;

    let resp: Response = serde_json::from_str(&line)?;
    match resp {
        Response::Ok { data } => {
            println!("{}", serde_json::to_string_pretty(&data)?);
        }
        Response::Error { message } => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }
    Ok(())
}
