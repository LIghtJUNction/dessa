use std::{ffi::OsString, net::IpAddr, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Model lifecycle and full-duplex speech services.
#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
pub struct Cli {
    /// Application data directory (model files are stored below its models/ directory).
    #[arg(long, global = true, env = "DESSA_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Rust log filter. Logs always go to stderr, including in MCP mode.
    #[arg(long, global = true, env = "DESSA_LOG", default_value = "info")]
    pub log: String,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install model artifacts from a verified manifest; interrupted downloads resume.
    Setup(SetupArgs),
    /// Update the CLI, model, or both.
    Update(UpdateArgs),
    /// Uninstall only the selected components.
    Uninstall(UninstallArgs),
    /// Show installed model and upstream availability as JSON.
    Status,
    /// Serve the HTTP API, full-duplex audio WebSocket, and MCP endpoint.
    Http(ServerArgs),
    /// Serve MCP over stdio or Streamable HTTP, with a companion audio endpoint.
    Mcp(McpArgs),
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Local JSON manifest or HTTPS URL. Required until official weights are released.
    #[arg(long, env = "DESSA_MANIFEST")]
    pub manifest: Option<String>,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct Targets {
    /// Select only the CLI executable installed by Cargo.
    #[arg(long)]
    pub cli: bool,
    /// Select only model artifacts, leaving the CLI installed.
    #[arg(long)]
    pub model: bool,
    /// Select both CLI and model artifacts.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[command(flatten)]
    pub targets: Targets,
    /// Updated model manifest; defaults to the installed model's recorded source.
    #[arg(long, env = "DESSA_MANIFEST")]
    pub manifest: Option<String>,
    /// Report selected operations without changing files or making network requests.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    #[command(flatten)]
    pub targets: Targets,
    /// Report selected operations without removing files.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ServerArgs {
    /// Bind address; exposing a non-loopback address requires DESSA_TOKEN.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: IpAddr,
    /// Listen port (HTTP default 8765; stdio companion default 0, assigned by the OS).
    #[arg(long)]
    pub port: Option<u16>,
    /// Bearer token for HTTP, MCP over HTTP, and audio WebSocket requests.
    #[arg(long, env = "DESSA_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Exact allowed browser Origin; repeat for additional origins.
    #[arg(long = "allow-origin")]
    pub allowed_origins: Vec<String>,
    /// Inference engine executable implementing the documented NDJSON protocol.
    #[arg(long, env = "DESSA_ENGINE")]
    pub engine: Option<PathBuf>,
    /// Literal engine argument; repeat as --engine-arg=VALUE. No shell is invoked.
    #[arg(long = "engine-arg", allow_hyphen_values = true, requires = "engine")]
    pub engine_args: Vec<String>,
    /// Client-visible HTTP(S) base URL, useful behind a reverse proxy.
    #[arg(long)]
    pub public_base_url: Option<String>,
}

#[derive(Clone, Debug, ValueEnum)]
pub enum Transport {
    Stdio,
    #[value(alias = "streamable-http")]
    Http,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    #[arg(long, value_enum, default_value = "stdio")]
    pub transport: Transport,
    #[command(flatten)]
    pub server: ServerArgs,
}

/// Accept the requested `-all` spelling only where it denotes a lifecycle target.
/// All other arguments, including literal engine arguments, remain unchanged.
pub fn normalize_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.into_iter().collect();
    let lifecycle = args.iter().position(|x| x == "update" || x == "uninstall");
    if let Some(command) = lifecycle {
        let mut previous_is_value = false;
        for item in args.iter_mut().skip(command + 1) {
            if item == "--" {
                break;
            }
            if previous_is_value {
                previous_is_value = false;
                continue;
            }
            if item == "-all" {
                *item = "--all".into();
            }
            previous_is_value = item == "--manifest" || item == "--data-dir" || item == "--log";
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(normalize_args(args.iter().map(OsString::from)))
    }

    #[test]
    fn lifecycle_requires_one_explicit_target() {
        for command in ["update", "uninstall"] {
            assert!(parse(&["dessa", command]).is_err());
            assert!(parse(&["dessa", command, "--cli", "--model"]).is_err());
            for target in ["--cli", "--model", "--all", "-all"] {
                assert!(parse(&["dessa", command, target]).is_ok());
            }
        }
    }

    #[test]
    fn server_transports_and_engine_arguments_parse() {
        assert!(parse(&["dessa", "mcp"]).is_ok());
        assert!(parse(&["dessa", "mcp", "--transport", "streamable-http"]).is_ok());
        let cli = parse(&[
            "dessa",
            "http",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--engine",
            "engine",
            "--engine-arg=--model",
            "--engine-arg=/models/a",
        ])
        .unwrap();
        let Command::Http(server) = cli.command else {
            panic!("wrong command")
        };
        assert_eq!(server.engine_args, ["--model", "/models/a"]);
        assert!(parse(&["dessa", "http", "--port", "65536"]).is_err());
    }

    #[test]
    fn alias_does_not_change_manifest_values() {
        assert_eq!(
            normalize_args(
                ["dessa", "update", "--manifest", "-all", "--model"].map(OsString::from)
            )[3],
            "-all"
        );
        assert_eq!(
            normalize_args(["dessa", "http", "--engine-arg=-all"].map(OsString::from))[2],
            "--engine-arg=-all"
        );
    }
}
