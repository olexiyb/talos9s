//! The upgrade config file (`~/.talos9s/upgrades/<context>.yaml` or
//! `--upgrade-config`): node order, timeouts, declarative checks, hooks.
//!
//! Parsing and validation are here; whether hook programs exist is the
//! caller's (it needs the filesystem).

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

use super::cel::Expr;

/// Where in a rollout a check or hook runs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Point {
    PreRun,
    PreNode,
    AfterCordon,
    PostNode,
    Settle,
    PostRun,
    OnFailure,
}

impl Point {
    const ALL: [Point; 7] = [
        Point::PreRun,
        Point::PreNode,
        Point::AfterCordon,
        Point::PostNode,
        Point::Settle,
        Point::PostRun,
        Point::OnFailure,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Point::PreRun => "pre-run",
            Point::PreNode => "pre-node",
            Point::AfterCordon => "after-cordon",
            Point::PostNode => "post-node",
            Point::Settle => "settle",
            Point::PostRun => "post-run",
            Point::OnFailure => "on-failure",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == text)
    }

    /// Checks at these points run in the plan; `after-cordon` ones would
    /// fail by design before a cordon, so the plan only lists them
    pub fn runs_in_plan(self) -> bool {
        matches!(self, Point::PreRun | Point::PreNode | Point::Settle)
    }
}

/// A built-in check that a site can turn off (the plan lists what's off)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Builtin {
    Etcd,
    Pdbs,
    Drbd,
    Linstor,
    Zfs,
    Cnpg,
}

impl Builtin {
    const ALL: [Builtin; 6] = [
        Builtin::Etcd,
        Builtin::Pdbs,
        Builtin::Drbd,
        Builtin::Linstor,
        Builtin::Zfs,
        Builtin::Cnpg,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Builtin::Etcd => "etcd",
            Builtin::Pdbs => "pdbs",
            Builtin::Drbd => "drbd",
            Builtin::Linstor => "linstor",
            Builtin::Zfs => "zfs",
            Builtin::Cnpg => "cnpg",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeouts {
    pub reboot: Duration,
    pub drain: Duration,
    pub settle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            reboot: Duration::from_secs(15 * 60),
            drain: Duration::from_secs(10 * 60),
            settle: Duration::from_secs(60 * 60),
        }
    }
}

/// Which objects a declarative check reads
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub api_version: String,
    pub kind: String,
    /// Empty: all namespaces (or a cluster-scoped kind)
    pub namespaces: Vec<String>,
    pub object_name: Option<String>,
    pub label_selector: Option<String>,
    /// Only pods on the node being upgraded (`noPodsOnNode`)
    pub on_node: bool,
}

/// What a declarative check asks of the objects
#[derive(Debug, Clone, PartialEq)]
pub enum Test {
    /// Every object passes the expression
    Expr(Expr),
    /// Every pod is Ready
    PodsReady,
    /// No pod is on the node
    NoPodsOnNode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeclarativeCheck {
    pub name: String,
    pub description: Option<String>,
    pub when: Vec<Point>,
    pub target: Target,
    pub test: Test,
    pub timeout: Duration,
    pub interval: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HookKind {
    /// Only reads; may run in the plan's dry-run
    Check,
    /// Changes something; runs only in a confirmed rollout
    Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub name: String,
    pub when: Point,
    pub kind: HookKind,
    pub needs_kubernetes: bool,
    /// Program and arguments, run without a shell from the config's directory
    pub run: Vec<String>,
    pub env: Vec<(String, String)>,
    pub interval: Duration,
    pub timeout: Duration,
}

/// A parsed, validated upgrade config
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UpgradeConfig {
    /// Label selector for the nodes that roll (all when `None`)
    pub node_selector: Option<String>,
    pub order: Vec<String>,
    pub timeouts: Timeouts,
    pub disabled: Vec<Builtin>,
    pub checks: Vec<DeclarativeCheck>,
    pub hooks: Vec<Hook>,
}

impl UpgradeConfig {
    pub fn enabled(&self, builtin: Builtin) -> bool {
        !self.disabled.contains(&builtin)
    }
}

/// Why a config can't be used; the plan stops at it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// The file as written; typos are errors, not silently ignored settings
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawConfig {
    #[serde(default)]
    nodes: RawNodes,
    #[serde(default)]
    timeouts: RawTimeouts,
    /// Phase 4; accepted so a config written for it already loads
    #[serde(default)]
    silences: Option<serde_json::Value>,
    #[serde(default)]
    disable: Vec<String>,
    #[serde(default)]
    checks: Vec<RawCheck>,
    #[serde(default)]
    hooks: Vec<RawHook>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawNodes {
    selector: Option<String>,
    #[serde(default)]
    order: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawTimeouts {
    reboot: Option<String>,
    drain: Option<String>,
    settle: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawCheck {
    name: String,
    description: Option<String>,
    #[serde(default)]
    when: Vec<String>,
    api_version: Option<String>,
    kind: Option<String>,
    namespace: Option<String>,
    object_name: Option<String>,
    label_selector: Option<String>,
    expr: Option<String>,
    pods_ready: Option<RawPods>,
    no_pods_on_node: Option<RawPods>,
    timeout: Option<String>,
    interval: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPods {
    selector: String,
    #[serde(default)]
    namespaces: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHook {
    name: String,
    when: String,
    kind: String,
    #[serde(default)]
    needs: Vec<String>,
    run: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    interval: Option<String>,
    timeout: Option<String>,
}

const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);

/// `90s`, `30m`, `1h`, `1h30m`
pub fn parse_duration(text: &str) -> Option<Duration> {
    let mut total = 0u64;
    let mut number = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return None,
        };
        let n: u64 = number.parse().ok()?;
        total = total.checked_add(n.checked_mul(unit)?)?;
        number.clear();
    }
    (number.is_empty() && total > 0).then(|| Duration::from_secs(total))
}

/// Parse and validate a config file's text
pub fn parse(text: &str) -> Result<UpgradeConfig, ConfigError> {
    // An empty file (or only comments) is an empty config
    let raw: RawConfig = if text.lines().all(|l| {
        let l = l.trim();
        l.is_empty() || l.starts_with('#')
    }) {
        RawConfig::default()
    } else {
        serde_saphyr::from_str(text).map_err(|e| ConfigError(e.to_string()))?
    };
    let _ = raw.silences;

    let duration = |what: &str, text: Option<&String>, default: Duration| match text {
        None => Ok(default),
        Some(t) => parse_duration(t).ok_or_else(|| {
            ConfigError(format!(
                "{what}: `{t}` isn't a duration (e.g. 90s, 30m, 1h)"
            ))
        }),
    };
    let defaults = Timeouts::default();
    let timeouts = Timeouts {
        reboot: duration(
            "timeouts.reboot",
            raw.timeouts.reboot.as_ref(),
            defaults.reboot,
        )?,
        drain: duration(
            "timeouts.drain",
            raw.timeouts.drain.as_ref(),
            defaults.drain,
        )?,
        settle: duration(
            "timeouts.settle",
            raw.timeouts.settle.as_ref(),
            defaults.settle,
        )?,
    };

    let disabled = raw
        .disable
        .iter()
        .map(|name| {
            Builtin::ALL
                .into_iter()
                .find(|b| b.name() == name)
                .ok_or_else(|| {
                    ConfigError(format!(
                        "disable: unknown check `{name}` (one of {})",
                        Builtin::ALL.map(Builtin::name).join(", ")
                    ))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let named = raw
        .checks
        .iter()
        .map(|c| (c.name.as_str(), "check"))
        .chain(raw.hooks.iter().map(|h| (h.name.as_str(), "hook")));
    let mut names: Vec<&str> = Vec::new();
    for (name, what) in named {
        if name.trim().is_empty() {
            return Err(ConfigError(format!("{what} without a name")));
        }
        if names.contains(&name) {
            return Err(ConfigError(format!(
                "{what} `{name}`: the name is used twice"
            )));
        }
        names.push(name);
    }

    let checks = raw
        .checks
        .iter()
        .map(|c| {
            let at = |m: String| ConfigError(format!("check `{}`: {m}", c.name));
            let when = points(&c.when, &[Point::PostRun, Point::OnFailure]).map_err(at)?;
            let (target, test) = check_body(c).map_err(at)?;
            Ok(DeclarativeCheck {
                name: c.name.clone(),
                description: c.description.clone(),
                when,
                target,
                test,
                timeout: duration(
                    &format!("check `{}` timeout", c.name),
                    c.timeout.as_ref(),
                    DEFAULT_CHECK_TIMEOUT,
                )?,
                interval: duration(
                    &format!("check `{}` interval", c.name),
                    c.interval.as_ref(),
                    DEFAULT_INTERVAL,
                )?,
            })
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;

    let hooks = raw
        .hooks
        .iter()
        .map(|h| {
            let at = |m: String| ConfigError(format!("hook `{}`: {m}", h.name));
            let when = Point::parse(&h.when)
                .filter(|p| *p != Point::Settle)
                .ok_or_else(|| at(format!("unknown point `{}`", h.when)))?;
            let kind = match h.kind.as_str() {
                "check" => HookKind::Check,
                "action" => HookKind::Action,
                other => return Err(at(format!("kind `{other}` isn't check or action"))),
            };
            let mut needs_kubernetes = false;
            for need in &h.needs {
                match need.as_str() {
                    "kubernetes" => needs_kubernetes = true,
                    other => return Err(at(format!("unknown need `{other}`"))),
                }
            }
            if h.run.first().is_none_or(|p| p.trim().is_empty()) {
                return Err(at("run is empty".to_string()));
            }
            Ok(Hook {
                name: h.name.clone(),
                when,
                kind,
                needs_kubernetes,
                run: h.run.clone(),
                env: h.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                interval: duration(
                    &format!("hook `{}` interval", h.name),
                    h.interval.as_ref(),
                    DEFAULT_INTERVAL,
                )?,
                timeout: duration(
                    &format!("hook `{}` timeout", h.name),
                    h.timeout.as_ref(),
                    DEFAULT_CHECK_TIMEOUT,
                )?,
            })
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;

    Ok(UpgradeConfig {
        node_selector: raw.nodes.selector.filter(|s| !s.trim().is_empty()),
        order: raw.nodes.order,
        timeouts,
        disabled,
        checks,
        hooks,
    })
}

fn points(names: &[String], refused: &[Point]) -> Result<Vec<Point>, String> {
    if names.is_empty() {
        return Err("`when` names no point".to_string());
    }
    names
        .iter()
        .map(|n| {
            Point::parse(n)
                .filter(|p| !refused.contains(p))
                .ok_or_else(|| format!("unknown point `{n}`"))
        })
        .collect()
}

fn check_body(c: &RawCheck) -> Result<(Target, Test), String> {
    let pods = |p: &RawPods, on_node: bool| Target {
        api_version: "v1".to_string(),
        kind: "Pod".to_string(),
        namespaces: p.namespaces.clone(),
        object_name: None,
        label_selector: Some(p.selector.clone()),
        on_node,
    };
    match (&c.expr, &c.pods_ready, &c.no_pods_on_node) {
        (Some(expr), None, None) => {
            let (Some(api_version), Some(kind)) = (&c.api_version, &c.kind) else {
                return Err("an `expr` check needs `apiVersion` and `kind`".to_string());
            };
            let expr = Expr::compile(expr).map_err(|e| format!("expr doesn't compile: {e}"))?;
            Ok((
                Target {
                    api_version: api_version.clone(),
                    kind: kind.clone(),
                    namespaces: c.namespace.iter().cloned().collect(),
                    object_name: c.object_name.clone(),
                    label_selector: c.label_selector.clone(),
                    on_node: false,
                },
                Test::Expr(expr),
            ))
        }
        (None, Some(p), None) => Ok((pods(p, false), Test::PodsReady)),
        (None, None, Some(p)) => Ok((pods(p, true), Test::NoPodsOnNode)),
        _ => Err("needs exactly one of `expr`, `podsReady`, `noPodsOnNode`".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROD: &str = r#"
nodes:
  selector: example.com/provider=bare-metal
  order: [prod-w4, prod-w1, prod-cp1]
timeouts: { reboot: 15m, drain: 10m, settle: 1h }
disable: [zfs]
checks:
  - name: cnpg-ready
    when: [pre-node, settle]
    apiVersion: postgresql.cnpg.io/v1
    kind: Cluster
    expr: object.status.readyInstances == object.spec.instances
    timeout: 30m
  - name: sessions
    when: [after-cordon]
    noPodsOnNode: { selector: app=session }
    timeout: 3h
hooks:
  - name: clickhouse-dns
    when: post-node
    kind: action
    needs: [kubernetes]
    run: [hooks/with-api.sh, python3, hooks/hooks.py, clickhouse]
    env: { WAIT_S: "1800" }
    timeout: 32m
"#;

    #[test]
    fn parses_a_full_config() {
        let config = parse(PROD).unwrap();
        assert_eq!(
            config.node_selector.as_deref(),
            Some("example.com/provider=bare-metal")
        );
        assert_eq!(config.order, ["prod-w4", "prod-w1", "prod-cp1"]);
        assert_eq!(config.timeouts.settle, Duration::from_secs(3600));
        assert!(!config.enabled(Builtin::Zfs));
        assert!(config.enabled(Builtin::Drbd));
        let [cnpg, sessions] = config.checks.as_slice() else {
            panic!()
        };
        assert_eq!(cnpg.when, [Point::PreNode, Point::Settle]);
        assert!(matches!(cnpg.test, Test::Expr(_)));
        assert_eq!(cnpg.timeout, Duration::from_secs(1800));
        assert_eq!(sessions.test, Test::NoPodsOnNode);
        assert!(sessions.target.on_node);
        assert_eq!(
            sessions.target.label_selector.as_deref(),
            Some("app=session")
        );
        let [hook] = config.hooks.as_slice() else {
            panic!()
        };
        assert_eq!(hook.kind, HookKind::Action);
        assert!(hook.needs_kubernetes);
        assert_eq!(hook.env, [("WAIT_S".to_string(), "1800".to_string())]);
    }

    #[test]
    fn empty_config_is_default() {
        assert_eq!(parse("").unwrap(), UpgradeConfig::default());
        assert_eq!(parse("# nothing yet\n").unwrap(), UpgradeConfig::default());
    }

    #[test]
    fn syntax_errors_say_where() {
        let err = parse("nodes:\n  order: [a, b\n").unwrap_err();
        assert!(err.0.contains("line 2"), "{err}");
        let typo = parse("nodes:\n  oder: [a]\n").unwrap_err();
        assert!(typo.0.contains("oder"), "{typo}");
    }

    #[test]
    fn invalid_checks_and_hooks() {
        let err = |text: &str| parse(text).unwrap_err().0;
        assert!(err("checks:\n  - name: x\n    when: [pre-node]\n    apiVersion: v1\n    kind: Pod\n    expr: 'object.('\n").contains("doesn't compile"));
        assert!(
            err("checks:\n  - name: x\n    when: [pre-node]\n    expr: 'true'\n")
                .contains("apiVersion")
        );
        assert!(
            err("checks:\n  - name: x\n    when: [someday]\n    podsReady: {selector: a=b}\n")
                .contains("someday")
        );
        assert!(
            err("checks:\n  - name: x\n    when: [post-run]\n    podsReady: {selector: a=b}\n")
                .contains("post-run")
        );
        assert!(err("checks:\n  - name: x\n    podsReady: {selector: a=b}\n").contains("no point"));
        assert!(err("checks:\n  - name: x\n    when: [pre-node]\n    timeout: soon\n    podsReady: {selector: a=b}\n").contains("soon"));
        assert!(
            err("hooks:\n  - name: h\n    when: post-node\n    kind: maybe\n    run: [a]\n")
                .contains("maybe")
        );
        assert!(
            err("hooks:\n  - name: h\n    when: post-node\n    kind: check\n    run: []\n")
                .contains("empty")
        );
        assert!(
            err("hooks:\n  - name: h\n    when: settle\n    kind: check\n    run: [a]\n")
                .contains("settle")
        );
        assert!(err("checks:\n  - name: h\n    when: [pre-node]\n    podsReady: {selector: a=b}\nhooks:\n  - name: h\n    when: post-node\n    kind: check\n    run: [a]\n").contains("twice"));
        assert!(err("disable: [dns]\n").contains("dns"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("30"), None);
        assert_eq!(parse_duration("0s"), None);
        assert_eq!(parse_duration("1d"), None);
    }
}
