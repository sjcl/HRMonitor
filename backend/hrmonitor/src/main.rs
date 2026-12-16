//! `hrmonitor`: the single binary for every backend role.
//!
//! The role crates (`api-backend`, `ws-gateway`, `pulsoid-ingest`,
//! `history-writer`, `migration`) stay separate libraries, so their module boundaries are
//! unchanged; this binary only picks which of them to start. Roles talk to
//! each other over NATS exactly as they do when deployed apart, so
//! `hrmonitor all` behaves like `api` + `ws` + `ingest` + `history-writer` in
//! four processes.
//!
//! Process-wide concerns live here and only here: log initialisation, the
//! Prometheus recorder, the internal `:9090` admin listener (`/metrics`,
//! `/healthz`) and the shutdown signal. A role gets a `CancellationToken` and
//! returns once it has drained.

use std::process::ExitCode;

use common::signal::shutdown_signal;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const USAGE: &str = "\
usage: hrmonitor <command>

Long-running roles (each also serves /metrics and /healthz on :9090):
  all                     api + ws + ingest + history-writer in one process
  api                     HTTP API and token-authenticated ingest (:3001)
  ws                      WebSocket fan-out (:3002); validates sessions, never issues them
  ingest                  Pulsoid WebSocket workers, token refresher, history publisher (JetStream)
  history-writer          JetStream history consumer -> TimescaleDB (any number of instances)

One-shot commands:
  migrate                 apply database migrations and exit
  history-dlq list [N]    show history dead letters
  history-dlq replay SEQ  re-inject row dead letters into the history stream
";

/// A long-running role. Several can share one process (`all`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Api,
    Ws,
    Ingest,
    HistoryWriter,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Api => "api",
            Role::Ws => "ws",
            Role::Ingest => "ingest",
            Role::HistoryWriter => "history-writer",
        }
    }

    /// Whether this build contains the role (see the features in Cargo.toml).
    fn compiled_in(self) -> bool {
        match self {
            Role::Api => cfg!(feature = "api"),
            Role::Ws => cfg!(feature = "ws"),
            Role::Ingest => cfg!(feature = "ingest"),
            Role::HistoryWriter => cfg!(feature = "history-writer"),
        }
    }

    /// The role's crate name, as `RUST_LOG` targets spell it.
    fn log_target(self) -> &'static str {
        match self {
            Role::Api => "api_backend",
            Role::Ws => "ws_gateway",
            Role::Ingest => "pulsoid_ingest",
            Role::HistoryWriter => "history_writer",
        }
    }

    /// Start the role on its own task. A role that panics (a missing env var
    /// at startup, say) or returns before `shutdown` is cancelled takes the
    /// whole process down, so `all` never limps on with a role missing.
    ///
    /// A build with no long-running role at all (only `migrate`) never calls
    /// this, and every arm is compiled out.
    #[cfg_attr(
        not(any(
            feature = "api",
            feature = "ws",
            feature = "ingest",
            feature = "history-writer"
        )),
        allow(unused_variables)
    )]
    fn start(self, shutdown: CancellationToken) -> JoinHandle<()> {
        #[cfg(any(
            feature = "api",
            feature = "ws",
            feature = "ingest",
            feature = "history-writer"
        ))]
        use common::signal::spawn_critical_task as critical;
        match self {
            #[cfg(feature = "api")]
            Role::Api => critical(
                "api role",
                Some(shutdown.clone()),
                api_backend::run(shutdown),
            ),
            #[cfg(feature = "ws")]
            Role::Ws => critical("ws role", Some(shutdown.clone()), ws_gateway::run(shutdown)),
            #[cfg(feature = "ingest")]
            Role::Ingest => critical(
                "ingest role",
                Some(shutdown.clone()),
                pulsoid_ingest::run(shutdown),
            ),
            #[cfg(feature = "history-writer")]
            Role::HistoryWriter => critical(
                "history-writer role",
                Some(shutdown.clone()),
                history_writer::run(shutdown),
            ),
            #[allow(unreachable_patterns)]
            _ => unreachable!("{self:?} is not compiled in; checked by compiled_in()"),
        }
    }
}

/// What `hrmonitor all` runs.
const ALL_ROLES: [Role; 4] = [Role::Api, Role::Ws, Role::Ingest, Role::HistoryWriter];

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Serve(Vec<Role>),
    Migrate,
    HistoryDlq(Vec<String>),
    Help,
}

/// Parse the arguments after the program name. `Err` carries the message to
/// print before the usage text.
fn parse_args(args: &[String]) -> Result<Command, String> {
    let rest = args.get(1..).unwrap_or_default();
    let command = match args.first().map(String::as_str) {
        // Takes its own sub-arguments.
        Some("history-dlq") => return Ok(Command::HistoryDlq(rest.to_vec())),
        Some("all") => Command::Serve(ALL_ROLES.to_vec()),
        Some("api") => Command::Serve(vec![Role::Api]),
        Some("ws") => Command::Serve(vec![Role::Ws]),
        Some("ingest") => Command::Serve(vec![Role::Ingest]),
        Some("history-writer") => Command::Serve(vec![Role::HistoryWriter]),
        Some("migrate") => Command::Migrate,
        Some("help" | "-h" | "--help") => Command::Help,
        Some(other) => return Err(format!("unknown command {other:?}")),
        None => return Err("missing command".into()),
    };
    if !rest.is_empty() {
        return Err(format!("unexpected arguments: {}", rest.join(" ")));
    }
    Ok(command)
}

/// Default log filter when `RUST_LOG` is unset: `info` for this binary and
/// for each role that runs.
fn default_log_filter(roles: &[Role]) -> String {
    std::iter::once("hrmonitor")
        .chain(roles.iter().map(|r| r.log_target()))
        .map(|target| format!("{target}=info"))
        .collect::<Vec<_>>()
        .join(",")
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&args) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("hrmonitor: {msg}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    match command {
        Command::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Serve(roles) => serve(&roles).await,
        // One-shot commands run before any logging or listener setup so they
        // never bind :9090.
        Command::Migrate => {
            #[cfg(feature = "migrate")]
            {
                migration::run().await;
                ExitCode::SUCCESS
            }
            #[cfg(not(feature = "migrate"))]
            not_compiled_in("migrate", "migrate")
        }
        Command::HistoryDlq(args) => {
            #[cfg(feature = "history-writer")]
            {
                ExitCode::from(history_writer::admin::main(&args).await)
            }
            #[cfg(not(feature = "history-writer"))]
            {
                let _ = args;
                not_compiled_in("history-dlq", "history-writer")
            }
        }
    }
}

fn not_compiled_in(command: &str, feature: &str) -> ExitCode {
    eprintln!("hrmonitor: `{command}` is not in this build (enable the `{feature}` feature)");
    ExitCode::from(2)
}

/// Run `roles` in this process until SIGTERM/SIGINT, then wait for every role
/// to drain before stopping the admin listener.
async fn serve(roles: &[Role]) -> ExitCode {
    // Before any role starts: the first TLS connection would otherwise panic.
    install_crypto_provider();
    if let Some(missing) = roles.iter().find(|r| !r.compiled_in()) {
        let name = missing.name();
        return not_compiled_in(name, name);
    }

    common::telemetry::init_tracing(&default_log_filter(roles));
    let metrics_handle = common::telemetry::install_metrics_recorder();

    // One admin listener for the whole process, so `/metrics` carries every
    // role's series. It has its own token and is stopped last: a scrape during
    // the drain still answers.
    let admin_shutdown = CancellationToken::new();
    let admin =
        common::telemetry::serve_admin(metrics_handle, admin_shutdown.clone().cancelled_owned())
            .await;
    let admin_task = tokio::spawn(admin);

    // One shutdown token shared by every role.
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            tracing::info!("Received shutdown signal");
            shutdown.cancel();
        }
    });

    let names: Vec<&str> = roles.iter().map(|r| r.name()).collect();
    tracing::info!(roles = ?names, "hrmonitor starting");

    // All roles run concurrently on their own tasks; awaiting the handles in
    // turn is a join, since none of them can finish before `shutdown` fires.
    let tasks: Vec<(Role, JoinHandle<()>)> = roles
        .iter()
        .map(|&role| (role, role.start(shutdown.clone())))
        .collect();
    for (role, task) in tasks {
        if let Err(e) = task.await {
            tracing::error!(role = role.name(), "role task failed: {e}");
        }
    }

    admin_shutdown.cancel();
    let _ = admin_task.await;

    tracing::info!(roles = ?names, "hrmonitor shut down gracefully");
    ExitCode::SUCCESS
}

/// Pick rustls' process-wide `CryptoProvider` before any role opens a TLS
/// connection. Called once at the top of `serve`; the one-shot `migrate`
/// command opens no TLS connection.
///
/// Linking the roles into one binary unifies their dependencies' features,
/// and that turns on both of rustls' backends: `reqwest`'s default TLS brings
/// `aws-lc-rs`, `async-nats`' defaults bring `ring`. With two compiled in,
/// rustls refuses to guess, and anything calling `ClientConfig::builder()`
/// without an explicit provider panics on first use; `tokio-tungstenite` does
/// exactly that for the Pulsoid `wss://` connection (`reqwest` and `redis`
/// also fall back to the default when one is set).
///
/// `aws-lc-rs` because it offers post-quantum key exchange (X25519MLKEM768);
/// rustls deprecated its `ring` provider for lacking it. Installing fails only
/// if a provider is already set, which leaves a usable default either way.
fn install_crypto_provider() {
    #[cfg(any(feature = "api", feature = "ws", feature = "ingest"))]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "api", feature = "ws", feature = "ingest"))]
    #[test]
    fn crypto_provider_is_usable_with_both_backends_compiled_in() {
        install_crypto_provider();
        // Called twice (e.g. by another test) must not panic either.
        install_crypto_provider();
        // tokio-tungstenite's wss:// path builds its ClientConfig from the
        // process default and panicked when none was installed: check that
        // one is set and usable with rustls' default protocol versions.
        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("a process-default crypto provider")
            .clone();
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("default provider supports the default protocol versions");
    }

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn modes_map_to_roles() {
        assert_eq!(
            parse(&["all"]),
            Ok(Command::Serve(vec![
                Role::Api,
                Role::Ws,
                Role::Ingest,
                Role::HistoryWriter
            ]))
        );
        assert_eq!(
            parse(&["history-writer"]),
            Ok(Command::Serve(vec![Role::HistoryWriter]))
        );
        assert_eq!(
            parse(&["history-dlq", "replay", "3"]),
            Ok(Command::HistoryDlq(vec!["replay".into(), "3".into()]))
        );
        assert_eq!(parse(&["api"]), Ok(Command::Serve(vec![Role::Api])));
        assert_eq!(parse(&["ws"]), Ok(Command::Serve(vec![Role::Ws])));
        assert_eq!(parse(&["ingest"]), Ok(Command::Serve(vec![Role::Ingest])));
        assert_eq!(parse(&["migrate"]), Ok(Command::Migrate));
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
    }

    #[test]
    fn rejects_unknown_missing_and_extra_arguments() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["serve"]).is_err());
        assert!(parse(&["all", "--verbose"]).is_err());
        // The JWT key generators went away with JWTs.
        assert!(parse(&["gen-keys"]).is_err());
        assert!(parse(&["gen-jwt-key", "--kid", "k2"]).is_err());
    }

    #[test]
    fn log_filter_covers_running_roles_only() {
        assert_eq!(
            default_log_filter(&[Role::Ws]),
            "hrmonitor=info,ws_gateway=info"
        );
        assert_eq!(
            default_log_filter(&ALL_ROLES),
            "hrmonitor=info,api_backend=info,ws_gateway=info,pulsoid_ingest=info,history_writer=info"
        );
    }
}
