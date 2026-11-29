//! The plan as text (headless `upgrade plan`) and the config file it was
//! made with

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use talos9s_core::upgrade::config::{self, UpgradeConfig};
use talos9s_core::upgrade::plan::{Check, NodeStep, Outcome, Plan, Role, Verdict};

/// The upgrade config a plan uses: where it came from and its SHA-256
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConfigSource {
    /// `None` when there's no file (the default path doesn't exist)
    pub path: Option<PathBuf>,
    pub sha256: Option<String>,
}

/// `~/.talos9s/upgrades/<context>.yaml`
pub fn default_config_path(context: &str) -> Option<PathBuf> {
    dirs_next::home_dir().map(|home| {
        home.join(".talos9s")
            .join("upgrades")
            .join(format!("{context}.yaml"))
    })
}

/// Load the config: `given` must exist; the default path may be missing
/// (an empty config)
pub fn load_config(
    context: &str,
    given: Option<&Path>,
) -> Result<(UpgradeConfig, ConfigSource), String> {
    let path = match given {
        Some(path) => path.to_path_buf(),
        None => match default_config_path(context) {
            Some(path) if path.exists() => path,
            _ => {
                return Ok((
                    UpgradeConfig::default(),
                    ConfigSource {
                        path: None,
                        sha256: None,
                    },
                ));
            }
        },
    };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let config = config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let sha256 = digest.as_ref().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    Ok((
        config,
        ConfigSource {
            path: Some(path),
            sha256: Some(sha256),
        },
    ))
}

fn mark(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "ok",
        Verdict::Fail => "FAIL",
        Verdict::Unknown => "??",
    }
}

/// The one-line outcome: `ready`, what stops it, or nothing to roll
pub fn summary(plan: &Plan) -> String {
    let c = plan.counts;
    if plan.nothing_to_roll() {
        return match (c.fail, c.unknown) {
            (0, 0) => format!("nothing to roll: all {} checks pass", c.pass),
            (fail, 0) => format!("nothing to roll ({fail} failed, which would stop a roll)"),
            (0, unknown) => format!("nothing to roll ({unknown} unknown, which would stop a roll)"),
            (fail, unknown) => format!(
                "nothing to roll ({fail} failed and {unknown} unknown, which would stop a roll)"
            ),
        };
    }
    match plan.outcome {
        Outcome::Ready => format!("ready: all {} checks pass", c.pass),
        Outcome::Failed if c.unknown > 0 => {
            format!("not ready: {} failed, {} unknown", c.fail, c.unknown)
        }
        Outcome::Failed => format!("not ready: {} failed", c.fail),
        Outcome::Unknown => format!("not ready: {} unknown (nothing failed)", c.unknown),
    }
}

fn role(role: Role) -> &'static str {
    match role {
        Role::ControlPlane => "control-plane",
        Role::Worker => "worker",
    }
}

fn step(step: NodeStep) -> &'static str {
    match step {
        NodeStep::Rolls => "rolls",
        NodeStep::Current => "current",
        NodeStep::Excluded => "excluded",
        NodeStep::Undecided => "undecided",
    }
}

fn check_line(out: &mut String, c: &Check) {
    let subject = match &c.node {
        Some(node) => format!("{} · {node}", c.title),
        None => c.title.clone(),
    };
    let _ = writeln!(out, "  {:<4} {subject:<38} {}", mark(c.verdict), c.reason);
    for d in &c.details {
        let _ = writeln!(out, "         {d}");
    }
}

/// The plan as text: header, nodes, checks (failures and unknowns first,
/// with details), what runs later, what's turned off
pub fn text(plan: &Plan, source: &ConfigSource) -> String {
    let mut out = String::new();
    let target = plan.target.as_deref().unwrap_or("(no target)");
    let _ = writeln!(
        out,
        "Upgrade plan: {} → {target}: {}",
        plan.context,
        summary(plan)
    );
    match (&source.path, &source.sha256) {
        (Some(path), Some(sha)) => {
            let _ = writeln!(
                out,
                "Config: {} (sha256 {})",
                path.display(),
                sha.chars().take(12).collect::<String>()
            );
        }
        _ => {
            let _ = writeln!(out, "Config: none (built-in checks only)");
        }
    }
    let _ = writeln!(out);

    let name_w = plan
        .nodes
        .iter()
        .map(|n| n.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let _ = writeln!(
        out,
        "  {:>3}  {:<name_w$}  {:<13}  {:<9}  {:<9}  TARGET IMAGE",
        "#", "NODE", "ROLE", "RUNNING", "STEP"
    );
    let mut nodes: Vec<_> = plan.nodes.iter().collect();
    nodes.sort_by_key(|n| (n.order.is_none(), n.order, n.name.clone()));
    for n in nodes {
        let order = n
            .order
            .map(|o| o.to_string())
            .unwrap_or_else(|| "-".to_string());
        let image = n.target_image.as_deref().unwrap_or("-");
        let drift = if n.drift { " (drift)" } else { "" };
        let _ = writeln!(
            out,
            "  {order:>3}  {:<name_w$}  {:<13}  {:<9}  {:<9}  {image}{drift}",
            n.name,
            role(n.role),
            n.running.as_deref().unwrap_or("?"),
            step(n.step),
        );
    }

    for (title, verdict) in [
        ("Failed", Verdict::Fail),
        ("Unknown", Verdict::Unknown),
        ("Passed", Verdict::Pass),
    ] {
        let checks: Vec<&Check> = plan
            .checks
            .iter()
            .filter(|c| c.verdict == verdict)
            .collect();
        if checks.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{title} ({})", checks.len());
        for c in checks {
            check_line(&mut out, c);
        }
    }

    if !plan.deferred.is_empty() {
        let _ = writeln!(out, "\nLater (listed, not run by a plan)");
        for d in &plan.deferred {
            let _ = writeln!(out, "  {:<13} {:<24} {}", d.when.name(), d.name, d.what);
        }
    }
    if !plan.disabled.is_empty() {
        let off: Vec<&str> = plan.disabled.iter().map(|b| b.name()).collect();
        let _ = writeln!(out, "\nTurned off by the config: {}", off.join(", "));
    }
    out
}

/// `--output json`: the plan and the config it was made with
pub fn json(plan: &Plan, source: &ConfigSource) -> String {
    #[derive(serde::Serialize)]
    struct Out<'a> {
        #[serde(flatten)]
        plan: &'a Plan,
        config: &'a ConfigSource,
    }
    serde_json::to_string_pretty(&Out {
        plan,
        config: source,
    })
    .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_default_config_is_empty_and_a_given_one_must_exist() {
        let (config, source) = load_config("talos9s-test-no-such-context", None).unwrap();
        assert_eq!(config, UpgradeConfig::default());
        assert_eq!(source.path, None);
        assert!(load_config("lab", Some(Path::new("/nonexistent/lab.yaml"))).is_err());
    }

    #[test]
    fn config_hash_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.yaml");
        std::fs::write(&path, "disable: [zfs]\n").unwrap();
        let (config, source) = load_config("lab", Some(&path)).unwrap();
        assert!(!config.enabled(talos9s_core::upgrade::config::Builtin::Zfs));
        assert_eq!(source.sha256.as_deref().map(str::len), Some(64));
        std::fs::write(&path, "disable: [dns]\n").unwrap();
        assert!(
            load_config("lab", Some(&path))
                .unwrap_err()
                .contains("lab.yaml")
        );
    }
}
