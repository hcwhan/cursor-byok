//! Remote-host proxy bridge for Cursor BYOK over iroh QUIC with local proxy chaining.
mod http_proxy;

use std::{env, fs, net::SocketAddr, path::PathBuf, sync::Arc};

use remote_link::proxy_tunnel::{ProxyTicket, ProxyTunnelClient};
use tokio::net::TcpListener;

use crate::http_proxy::{ProxyConfig, UpstreamProxy};

const DEFAULT_LISTEN: &str = "127.0.0.1:26510";

struct Args {
    listen: SocketAddr,
    ticket: String,
    upstream: Option<String>,
    no_upstream: bool,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let ticket = match ProxyTicket::parse(&args.ticket) {
        Ok(ticket) => ticket,
        Err(error) => {
            eprintln!("invalid --ticket: {error}");
            std::process::exit(2);
        }
    };

    let upstream_raw = if args.no_upstream {
        None
    } else {
        args.upstream.or_else(detect_env_upstream)
    };
    let upstream = match upstream_raw {
        Some(raw) => match UpstreamProxy::parse(&raw, args.listen) {
            Ok(parsed) => parsed,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let listener = match TcpListener::bind(args.listen).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("cannot bind {}: {error}", args.listen);
            std::process::exit(1);
        }
    };

    let client = match ProxyTunnelClient::bind(ticket).await {
        Ok(client) => client,
        Err(error) => {
            eprintln!("failed to initialize iroh QUIC endpoint: {error}");
            std::process::exit(1);
        }
    };

    tracing::info!(
        listen = %args.listen,
        upstream = upstream.as_ref().map(|u| u.addr.as_str()).unwrap_or("direct"),
        "byok-remote-proxy listening"
    );

    let prewarm = client.clone();
    tokio::spawn(async move {
        match prewarm.connect_now().await {
            Ok(direct) => tracing::info!(direct, "connected to desktop BYOK over iroh QUIC"),
            Err(error) => {
                tracing::warn!(%error, "initial QUIC pre-warm failed; will retry on demand")
            }
        }
    });

    let config = Arc::new(ProxyConfig {
        tunnel: client.clone(),
        upstream,
    });
    let serve_task = tokio::spawn(http_proxy::serve(listener, config));
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down byok-remote-proxy");
    serve_task.abort();
    client.close().await;
}

fn detect_env_upstream() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(value) = env::var(key) {
            let trimmed = value.trim();
            if trimmed.starts_with("http://") {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn parse_args() -> Result<Args, String> {
    let mut listen: SocketAddr = DEFAULT_LISTEN
        .parse()
        .expect("default listen address is valid");
    let mut ticket: Option<String> = None;
    let mut ticket_file: Option<PathBuf> = None;
    let mut upstream: Option<String> = None;
    let mut no_upstream = false;

    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--listen" => {
                let value = iter.next().ok_or_else(|| {
                    "--listen requires an address (e.g. 127.0.0.1:26510)".to_owned()
                })?;
                listen = value
                    .parse()
                    .map_err(|err| format!("invalid --listen address {value}: {err}"))?;
            }
            "--ticket" => {
                ticket = Some(
                    iter.next()
                        .ok_or_else(|| "--ticket requires a byok-tunnel:// value".to_owned())?,
                );
            }
            "--ticket-file" => {
                ticket_file = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--ticket-file requires a path".to_owned())?,
                ));
            }
            "--upstream" => {
                upstream = Some(
                    iter.next()
                        .ok_or_else(|| "--upstream requires an http://host:port URL".to_owned())?,
                );
            }
            "--no-upstream" => {
                no_upstream = true;
            }
            "-h" | "--help" => {
                return Err(usage());
            }
            other => {
                return Err(format!("unknown argument: {other}\n\n{}", usage()));
            }
        }
    }

    let ticket = match (ticket, ticket_file) {
        (Some(t), _) => t,
        (None, Some(path)) => fs::read_to_string(&path)
            .map_err(|err| format!("failed to read ticket file {}: {err}", path.display()))?,
        (None, None) => env::var("BYOK_TUNNEL_TICKET").map_err(|_| {
            format!(
                "missing --ticket, --ticket-file, or BYOK_TUNNEL_TICKET\n\n{}",
                usage()
            )
        })?,
    };

    Ok(Args {
        listen,
        ticket,
        upstream,
        no_upstream,
    })
}

fn usage() -> String {
    "Usage: byok-remote-proxy --ticket <byok-tunnel://...> [--listen 127.0.0.1:26510] [--upstream http://127.0.0.1:7890 | --no-upstream]\n\
     \n\
     Routes Cursor API CONNECT traffic over iroh QUIC to desktop BYOK and chains all other domains to --upstream (or direct)."
        .to_owned()
}
