//! talos9s: A terminal UI for managing Talos Linux clusters

use clap::Parser;
use color_eyre::Result;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use talos9s_tui::App;
use tracing::Level;
use tracing_subscriber::{EnvFilter, prelude::*};

/// talos9s: Terminal UI for Talos Linux clusters
#[derive(Parser, Debug)]
#[command(name = "talos9s")]
#[command(author, about, long_about = None)]
struct Cli {
    /// Print the version, and a newer release when the last check found one
    #[arg(short = 'V', long)]
    version: bool,

    /// Don't check GitHub for a newer release (done at start, at most
    /// hourly, and daily while running; DO_NOT_TRACK=1 also turns it off)
    // Boolish: the variable may be 1/0, yes/no, on/off as well as true/false
    #[arg(
        long,
        env = "TALOS9S_NO_UPDATE_CHECK",
        action = clap::ArgAction::SetTrue,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_update_check: bool,

    /// Talos context to use (from talosconfig)
    #[arg(short, long, env = "TALOS9S_CONTEXT", global = true)]
    context: Option<String>,

    /// Path to talosconfig file
    #[arg(long, global = true)]
    config: Option<String>,

    /// Use only this kubeconfig for Kubernetes, as its identity (e.g. your
    /// OIDC user), instead of the admin kubeconfig fetched from a control
    /// plane node. The context whose CA matches the cluster is used; with
    /// none, the Kubernetes views show the error
    #[arg(long, env = "TALOS9S_KUBECONFIG", global = true)]
    kubeconfig: Option<std::path::PathBuf>,

    /// Enable debug logging
    #[arg(short, long, global = true)]
    debug: bool,

    /// Log file path (default: <temp_dir>/talos9s-<pid>.log)
    #[arg(long, global = true)]
    log_file: Option<String>,

    /// Number of log lines to fetch (default: 500)
    #[arg(short, long, default_value = "500")]
    tail: i32,

    /// Connect without TLS client certificates (for maintenance mode nodes)
    #[arg(short, long, requires = "endpoint")]
    insecure: bool,

    /// Endpoint to connect to in insecure mode (e.g., 192.168.1.100 or 192.168.1.100:50000)
    #[arg(short, long, requires = "insecure")]
    endpoint: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Talos upgrades
    #[command(subcommand)]
    Upgrade(UpgradeCommand),
}

#[derive(clap::Subcommand, Debug)]
enum UpgradeCommand {
    /// Check whether the cluster can roll to the target now: reads
    /// everything, changes nothing. Exit code 0 ready, 1 a check failed,
    /// 2 only unknowns, 3 couldn't plan
    Plan(PlanArgs),
}

#[derive(clap::Args, Debug)]
struct PlanArgs {
    /// The Talos version every node's config should name (default: the
    /// tag most configs name)
    #[arg(long)]
    talos: Option<String>,

    /// Upgrade config (default: ~/.talos9s/upgrades/<context>.yaml, which
    /// may be missing)
    #[arg(long)]
    upgrade_config: Option<PathBuf>,

    /// Roll nodes whose config names another version to --talos for this
    /// run (the next config apply writes the old image back)
    #[arg(long, requires = "talos")]
    allow_drift: bool,

    /// Only these nodes (comma-separated)
    #[arg(long, value_delimiter = ',')]
    nodes: Vec<String>,

    /// These nodes first, in this order (comma-separated); the rest after
    #[arg(long, value_delimiter = ',')]
    order: Vec<String>,

    #[arg(long, value_enum, default_value = "text")]
    output: Output,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum Output {
    Text,
    Json,
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    // Parse CLI arguments
    let cli = Cli::parse();
    if cli.version {
        print_version();
        return Ok(ExitCode::SUCCESS);
    }

    // Initialize error handling
    color_eyre::install()?;

    // Initialize logging to file (not stdout, which would corrupt TUI)
    let log_file = match cli.log_file {
        Some(path) => File::create(path)?,
        None => {
            prune_old_logs(&std::env::temp_dir(), LOG_MAX_AGE);
            create_private_file(&resolve_log_path(None))?
        }
    };

    // Build filter: set base level, but quiet down noisy HTTP/gRPC libraries
    let filter = if cli.debug {
        ["h2", "hyper", "tower", "tonic", "rustls"]
            .iter()
            .filter_map(|target| format!("{target}=info").parse().ok())
            .fold(
                EnvFilter::from_default_env().add_directive(Level::DEBUG.into()),
                EnvFilter::add_directive,
            )
    } else {
        EnvFilter::from_default_env().add_directive(Level::INFO.into())
    };

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(log_file)
                .with_ansi(true)
                .with_target(false),
        )
        .with(filter)
        .init();

    tracing::info!("Starting talos9s");

    if cli.insecure {
        tracing::info!("Insecure mode enabled");
        if let Some(ep) = &cli.endpoint {
            tracing::info!("Endpoint: {}", ep);
        }
    } else {
        if let Some(ctx) = &cli.context {
            tracing::info!("Using context: {}", ctx);
        }
        if let Some(cfg) = &cli.config {
            tracing::info!("Using config: {}", cfg);
        }
    }

    if let Some(path) = cli.kubeconfig {
        // Fail before the TUI starts: a typo would otherwise show up as an
        // error in every Kubernetes view
        if let Err(e) = std::fs::metadata(&path) {
            color_eyre::eyre::bail!("--kubeconfig {}: {e}", path.display());
        }
        tracing::info!("Using kubeconfig: {}", path.display());
        talos9s_tui::components::diagnostics::k8s::set_kubeconfig_override(path);
    }

    if let Some(Command::Upgrade(UpgradeCommand::Plan(args))) = cli.command {
        return Ok(upgrade_plan(cli.context, cli.config, args).await);
    }

    // Run the TUI
    let mut app = App::new(
        cli.config,
        cli.context,
        cli.tail,
        cli.insecure,
        cli.endpoint,
    );
    if cli.no_update_check {
        app.disable_update_check();
    }
    app.enable_self_update();
    app.run().await?;

    tracing::info!("Goodbye!");
    Ok(ExitCode::SUCCESS)
}

/// Couldn't make a plan (context, config, cluster unreachable)
const EXIT_NO_PLAN: u8 = 3;

/// `talos9s upgrade plan`: the plan on stdout, the exit code says the outcome
#[allow(clippy::print_stdout, clippy::print_stderr)] // a CLI command: printing is the point
async fn upgrade_plan(
    context: Option<String>,
    talosconfig: Option<String>,
    args: PlanArgs,
) -> ExitCode {
    use talos9s_core::upgrade::plan::PlanOptions;
    use talos9s_tui::upgrade::{gather, report};

    let context = match context.map_or_else(|| current_context(talosconfig.as_deref()), Ok) {
        Ok(context) => context,
        Err(e) => {
            eprintln!("talos9s upgrade plan: {e}");
            return ExitCode::from(EXIT_NO_PLAN);
        }
    };
    let (config, source) = match report::load_config(&context, args.upgrade_config.as_deref()) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("talos9s upgrade plan: {e}");
            return ExitCode::from(EXIT_NO_PLAN);
        }
    };
    let opts = PlanOptions {
        talos: args.talos,
        allow_drift: args.allow_drift,
        nodes: args.nodes,
        order: args.order,
    };
    let config_dir = source.path.as_deref().and_then(Path::parent);
    let request = gather::Request {
        context: &context,
        talosconfig: talosconfig.as_deref(),
        config: &config,
        config_dir,
        opts: &opts,
    };
    tracing::info!("Planning an upgrade of {}", context);
    match gather::plan(&request).await {
        Ok(plan) => {
            match args.output {
                Output::Text => print!("{}", report::text(&plan, &source)),
                Output::Json => println!("{}", report::json(&plan, &source)),
            }
            ExitCode::from(plan.outcome.exit_code())
        }
        Err(e) => {
            eprintln!("talos9s upgrade plan: {e}");
            ExitCode::from(EXIT_NO_PLAN)
        }
    }
}

/// The talosconfig's current context
fn current_context(talosconfig: Option<&str>) -> std::result::Result<String, String> {
    let config = talos_rs::TalosConfig::load(talosconfig).map_err(|e| e.to_string())?;
    Some(config.context)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| "no --context and no current context in the talosconfig".to_string())
}

/// `talos9s 0.2.0`, and the newer release the last daily check found
#[allow(clippy::print_stdout)] // runs before the TUI starts: printing is the point
fn print_version() {
    use talos9s_tui::update::{RELEASES_URL, VERSION};
    println!("talos9s {VERSION}");
    let newer = talos9s_tui::state::default_path()
        .map(|path| talos9s_tui::state::load(&path).update)
        .and_then(|check| check.newer().map(str::to_string));
    if let Some(newer) = newer {
        println!("{newer} is available: {RELEASES_URL}");
    }
}

/// Default logs older than this are removed at startup
const LOG_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Resolve the log file path, falling back to the platform temp directory.
///
/// The default name carries the process id, so starting another instance
/// never wipes the log of one that is still running.
fn resolve_log_path(log_file: Option<String>) -> PathBuf {
    match log_file {
        Some(path) => PathBuf::from(path),
        None => std::env::temp_dir().join(default_log_name(std::process::id())),
    }
}

fn default_log_name(pid: u32) -> String {
    format!("talos9s-{pid}.log")
}

/// Whether `name` is a default log name (`talos9s-<pid>.log`)
fn is_default_log_name(name: &str) -> bool {
    name.strip_prefix("talos9s-")
        .and_then(|rest| rest.strip_suffix(".log"))
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove default logs in `dir` not written to for `max_age`, so per-instance
/// logs don't pile up. Only regular files are removed (never what a symlink
/// points to), and failures are ignored: another user's file in a shared
/// temp dir simply stays.
fn prune_old_logs(dir: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_default_log_name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if meta.is_file() && stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Create a fresh log file readable only by the current user.
///
/// The temp dir may be shared (`/tmp` on Linux), so a fixed name there could be
/// pre-created by another user as a symlink or as a file they can read. Remove
/// any previous file, then create exclusively: `create_new` (O_EXCL) never
/// follows a symlink and fails if someone re-creates the path in between.
fn create_private_file(path: &Path) -> std::io::Result<File> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_log_path_uses_temp_dir() {
        let path = resolve_log_path(None);
        let expected = std::env::temp_dir().join(format!("talos9s-{}.log", std::process::id()));
        assert_eq!(path, expected);
    }

    #[test]
    fn recognises_default_log_names() {
        assert!(is_default_log_name(&default_log_name(86727)));
        assert!(!is_default_log_name("talos9s.log"));
        assert!(!is_default_log_name("talos9s-.log"));
        assert!(!is_default_log_name("talos9s-12x.log"));
        assert!(!is_default_log_name("other-12.log"));
    }

    #[test]
    fn prunes_only_old_default_logs() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("talos9s-1.log");
        let fresh = dir.path().join("talos9s-2.log");
        let other = dir.path().join("notes-3.log");
        for path in [&old, &fresh, &other] {
            std::fs::write(path, "x").unwrap();
        }
        let week_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        for path in [&old, &other] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(week_ago)
                .unwrap();
        }

        prune_old_logs(dir.path(), LOG_MAX_AGE);

        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[test]
    fn default_log_path_parent_exists() {
        let path = resolve_log_path(None);
        assert!(
            path.parent().unwrap().exists(),
            "default log path parent directory does not exist: {}",
            path.display()
        );
    }

    #[test]
    fn private_file_replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("talos9s.log");
        std::fs::write(&path, "old").unwrap();

        create_private_file(&path).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_file_does_not_follow_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.path().join("talos9s.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        create_private_file(&link).unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    #[test]
    fn explicit_log_path_is_used() {
        let custom = "/some/custom/path.log".to_string();
        let path = resolve_log_path(Some(custom.clone()));
        assert_eq!(path, PathBuf::from(custom));
    }
}
