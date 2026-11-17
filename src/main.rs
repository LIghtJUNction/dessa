use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use dessa::{
    cli::{self, Cli, Command, ServerArgs, Transport},
    http::{self, HttpConfig},
    lifecycle::CliInstallation,
    mcp,
    model::ModelManager,
    session::{EngineConfig, SessionManager},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse_from(cli::normalize_args(std::env::args_os()));
    let filter = match EnvFilter::try_new(&cli.log) {
        Ok(filter) => filter,
        Err(error) => {
            eprintln!("error: invalid log filter: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    match run(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let data_dir = cli.data_dir.map(Ok).unwrap_or_else(default_data_dir)?;
    let models = ModelManager::new(data_dir.clone())?;
    match cli.command {
        Command::Setup(args) => {
            let manifest = args
                .manifest
                .context(dessa::model::OFFICIAL_MODEL_UNAVAILABLE)?;
            let installed = models.setup(&manifest).await?;
            println!("{}", serde_json::to_string_pretty(&installed)?);
        }
        Command::Update(args) => {
            if args.targets.cli && args.manifest.is_some() {
                bail!("--manifest requires --model or --all");
            }
            if args.dry_run {
                println!(
                    "{}",
                    json!({"operation":"update","cli":args.targets.cli || args.targets.all,"model":args.targets.model || args.targets.all,"data_dir":data_dir})
                );
                return Ok(());
            }
            let cli = if args.targets.cli || args.targets.all {
                Some(CliInstallation::current()?)
            } else {
                None
            };
            // Complete model work before replacing the running CLI executable.
            if args.targets.model || args.targets.all {
                let installed = models.update(args.manifest.as_deref()).await?;
                println!("{}", serde_json::to_string_pretty(&installed)?);
            }
            if let Some(cli) = cli {
                cli.update().await?;
            }
        }
        Command::Uninstall(args) => {
            if args.dry_run {
                println!(
                    "{}",
                    json!({"operation":"uninstall","cli":args.targets.cli || args.targets.all,"model":args.targets.model || args.targets.all,"data_dir":data_dir})
                );
                return Ok(());
            }
            // Preflight CLI ownership before an --all operation removes any model.
            let cli = if args.targets.cli || args.targets.all {
                Some(CliInstallation::current()?)
            } else {
                None
            };
            if args.targets.model || args.targets.all {
                models.uninstall()?;
                eprintln!("Model artifacts removed");
            }
            if let Some(cli) = cli {
                cli.uninstall().await?;
            }
        }
        Command::Status => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "cli_version": env!("CARGO_PKG_VERSION"), "data_dir": data_dir,
                "model": models.status()?, "official_model": {"available":false,"checked_at":"2026-11-17","source":dessa::model::OFFICIAL_MODEL_URL}
            }))?
        ),
        Command::Http(args) => serve(args, false, &models).await?,
        Command::Mcp(args) => {
            serve(
                args.server,
                matches!(args.transport, Transport::Stdio),
                &models,
            )
            .await?
        }
    }
    Ok(())
}

fn default_data_dir() -> Result<PathBuf> {
    directories::ProjectDirs::from("io", "LIghtJUNction", "dessa")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .context("no application data directory; set --data-dir or DESSA_DATA_DIR")
}

async fn serve(args: ServerArgs, stdio: bool, models: &ModelManager) -> Result<()> {
    let model_path = models.status()?.map(|model| model.path);
    let engine = args.engine.map(|program| EngineConfig {
        program,
        args: args.engine_args,
        model_path,
    });
    let manager = SessionManager::new(engine);
    let config = HttpConfig {
        host: args.host,
        port: args.port.unwrap_or(if stdio { 0 } else { 8765 }),
        token: args.token,
        allowed_origins: args.allowed_origins,
    };
    // Validate configuration before opening a listener.
    let _ = http::secure_router(axum::Router::new(), &config)?;
    let listener = tokio::net::TcpListener::bind((config.host, config.port))
        .await
        .context("bind HTTP listener")?;
    let address = listener.local_addr()?;
    let advertised_host = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let base_url = args.public_base_url.unwrap_or_else(|| {
        format!(
            "http://{}",
            std::net::SocketAddr::new(advertised_host, address.port())
        )
    });
    let parsed = reqwest::Url::parse(&base_url).context("invalid --public-base-url")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("--public-base-url must be an HTTP(S) URL without credentials, query, or fragment");
    }
    let base_url = base_url.trim_end_matches('/').to_owned();
    let router =
        http::router(manager.clone()).merge(mcp::router(manager.clone(), base_url.clone()));
    let shutdown = CancellationToken::new();
    let server_shutdown = shutdown.clone();
    let mut server = tokio::spawn(http::serve_listener(
        listener,
        router,
        config,
        server_shutdown,
    ));
    eprintln!("HTTP/audio endpoint: {base_url}; MCP HTTP: {base_url}/mcp");
    if !manager.status().engine_configured {
        eprintln!("Inference engine is not configured. See docs/engine-protocol.md and --engine.");
    }

    let result = if stdio {
        tokio::select! {
            result = mcp::run_stdio(manager.clone(), base_url) => result,
            result = &mut server => result.context("HTTP companion task failed")?,
            result = shutdown_signal() => result,
        }
    } else {
        tokio::select! {
            result = &mut server => result.context("HTTP server task failed")?,
            result = shutdown_signal() => result,
        }
    };
    shutdown.cancel();
    manager.shutdown().await;
    if !server.is_finished()
        && tokio::time::timeout(std::time::Duration::from_secs(5), &mut server)
            .await
            .is_err()
    {
        server.abort();
    }
    result
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
