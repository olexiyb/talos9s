//! The upgrade plan: facts gathered from a cluster in, nodes, order and
//! check verdicts out
//!
//! Every check ends Pass, Fail or Unknown. Unknown blocks the plan (a gate
//! must prove it's safe) but is never shown as a failure. A source that
//! isn't installed (no LINSTOR, no CNPG, no tuppr) passes: absence is a
//! known state.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use serde_json::Value as Json;
use talos_rs::{EtcdMemberInfo, EtcdMemberStatus};

use super::cel::Vars;
use super::config::{Builtin, DeclarativeCheck, HookKind, Point, Test, UpgradeConfig};
use super::image::{DEFAULT_SCHEMATIC, InstallImage, Schematic};
use super::order::{Orderable, rollout_order};
use super::path::{PathCheck, Version, kubernetes_supported, upgrade_path};
use crate::SafetyStatus;
use crate::etcd::EtcdQuorum;

/// A gathered fact, or why it couldn't be read
pub type Fact<T> = Result<T, String>;

/// Something wrong (or undecidable) that a source reports
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// The node it concerns, when it's one node's
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub text: String,
}

impl Finding {
    pub fn new(node: Option<&str>, text: impl Into<String>) -> Self {
        Finding {
            node: node.map(str::to_string),
            text: text.into(),
        }
    }

    fn line(&self) -> String {
        match &self.node {
            Some(node) => format!("{node}: {}", self.text),
            None => self.text.clone(),
        }
    }
}

/// What a source (DRBD, LINSTOR, ZFS, CNPG, PDBs, tuppr) says, already
/// reduced to what blocks an upgrade
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    /// The state says it isn't safe
    pub problems: Vec<Finding>,
    /// Parts that couldn't be read or decided
    pub unknown: Vec<Finding>,
}

/// A source's state: `Ok(None)` when it isn't installed
pub type Source = Fact<Option<Observed>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    ControlPlane,
    Worker,
}

/// One Talos node
#[derive(Debug, Clone, PartialEq)]
pub struct NodeFacts {
    pub name: String,
    /// Talos API address (never the VIP)
    pub ip: String,
    pub role: Role,
    /// Running Talos version; an error means unreachable
    pub version: Fact<String>,
    /// `machine.install.image` of the config in effect
    pub install_image: Fact<String>,
    /// Image Factory schematic the node runs; `None` when it reports none
    /// (booted from a plain installer)
    pub schematic: Fact<Option<String>>,
    /// MachineStatus: stage `running` and ready, or what's unmet
    pub machine_ready: Fact<Result<(), String>>,
}

/// One Kubernetes node
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KubeNode {
    pub name: String,
    pub ready: bool,
    pub unschedulable: bool,
    pub kubelet_version: String,
    pub labels: BTreeMap<String, String>,
}

/// The objects a declarative check read
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectsFact {
    pub check: String,
    pub objects: Fact<Vec<Json>>,
}

/// Everything a plan decides from
#[derive(Debug, Clone)]
pub struct ClusterFacts {
    pub context: String,
    pub now: DateTime<FixedOffset>,
    pub nodes: Vec<NodeFacts>,
    /// API server version
    pub kubernetes_version: Fact<String>,
    pub kube_nodes: Fact<Vec<KubeNode>>,
    /// Members, and statuses (`None` when the status call failed)
    pub etcd: Fact<(Vec<EtcdMemberInfo>, Option<Vec<EtcdMemberStatus>>)>,
    pub pdbs: Source,
    pub drbd: Source,
    pub linstor: Source,
    pub zfs: Source,
    pub cnpg: Source,
    /// Active or unsuspended tuppr upgrades
    pub tuppr: Source,
    /// Holder of the talos9s upgrade Lease, `None` when free or absent
    pub lease: Fact<Option<String>>,
    /// Whether each target image exists in its registry
    pub images: Vec<(InstallImage, Fact<bool>)>,
    /// What each schematic involved holds (from Image Factory), by ID
    pub schematics: Vec<(String, Fact<Schematic>)>,
    pub objects: Vec<ObjectsFact>,
    /// Hook programs that are missing or not executable, by hook
    pub hooks: Vec<(String, Fact<()>)>,
}

/// What the operator asked for
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// `--talos`: the version expected in every config
    pub talos: Option<String>,
    pub allow_drift: bool,
    /// `--nodes`: a subset (all when empty)
    pub nodes: Vec<String>,
    /// `--order`, else the config's order
    pub order: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    // Worst first: sorting puts failures on top
    Fail,
    Unknown,
    Pass,
}

impl crate::HasHealth for Verdict {
    fn health(&self) -> crate::HealthIndicator {
        match self {
            Verdict::Pass => crate::HealthIndicator::Healthy,
            Verdict::Fail => crate::HealthIndicator::Error,
            Verdict::Unknown => crate::HealthIndicator::Unknown,
        }
    }
}

/// One check's result
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Stable key, e.g. `upgrade-path`, `drbd`, `config:cnpg-ready`
    pub id: String,
    pub title: String,
    /// The node it's about; `None` for cluster-wide checks
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub verdict: Verdict,
    pub reason: String,
    /// Which objects, replicas or nodes
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeStep {
    /// Rolls, at `order`
    Rolls,
    /// Already runs the target
    Current,
    /// Not in `--nodes` or the config's selector
    Excluded,
    /// Its target couldn't be decided (see its checks)
    Undecided,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanNode {
    pub name: String,
    pub ip: String,
    pub role: Role,
    pub running: Option<String>,
    pub target_image: Option<String>,
    /// The config names another version; this run swaps the tag
    pub drift: bool,
    pub step: NodeStep,
    /// 1-based position in the rollout
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<usize>,
}

/// Something the plan shows but doesn't run now
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Deferred {
    pub name: String,
    pub when: Point,
    pub what: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ready,
    Failed,
    Unknown,
}

impl Outcome {
    /// Exit code of `talos9s upgrade plan`; 3 (couldn't plan) is the
    /// caller's
    pub fn exit_code(self) -> u8 {
        match self {
            Outcome::Ready => 0,
            Outcome::Failed => 1,
            Outcome::Unknown => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub pass: usize,
    pub fail: usize,
    pub unknown: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub context: String,
    /// The version the rollout goes to, when one is decided
    pub target: Option<String>,
    pub nodes: Vec<PlanNode>,
    /// Failures first, then unknowns, then passes
    pub checks: Vec<Check>,
    pub deferred: Vec<Deferred>,
    pub disabled: Vec<Builtin>,
    pub counts: Counts,
    pub outcome: Outcome,
}

/// What one node rolls to, when the plan lets it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeTarget {
    /// The installer image to write
    pub image: String,
    /// Its Talos version (`v1.14.6`)
    pub version: String,
    pub running: Option<String>,
    /// The machine config names another version (see [`PlanNode::drift`])
    pub drift: bool,
}

impl Plan {
    /// The upgrade of `node`, or why it can't start now: the node doesn't
    /// roll, or a check fails or is unknown. Unknown stops it as a failure
    /// does: a write and a reboot aren't started on a guess.
    pub fn node_target(&self, node: &str) -> Result<NodeTarget, String> {
        let Some(n) = self.nodes.iter().find(|n| n.name == node) else {
            return Err(format!("{node} is not in the plan"));
        };
        let stopping: Vec<&Check> = self
            .checks
            .iter()
            .filter(|c| c.verdict != Verdict::Pass)
            .collect();
        let why = |checks: &[&Check]| {
            use std::fmt::Write as _;
            let mut text = checks
                .iter()
                .take(3)
                .map(|c| format!("{}: {}", c.title, c.reason))
                .collect::<Vec<_>>()
                .join("; ");
            if checks.len() > 3 {
                let _ = write!(text, "; and {} more", checks.len() - 3);
            }
            text
        };
        match n.step {
            NodeStep::Current => {
                return Err(format!(
                    "{node} already runs {}: nothing to upgrade",
                    n.running.as_deref().unwrap_or("its target")
                ));
            }
            NodeStep::Excluded => return Err(format!("{node} is excluded from the plan")),
            NodeStep::Undecided => {
                let own: Vec<&Check> = stopping
                    .iter()
                    .copied()
                    .filter(|c| c.node.as_deref() == Some(node))
                    .collect();
                return Err(format!("no target for {node}: {}", why(&own)));
            }
            NodeStep::Rolls => {}
        }
        if !stopping.is_empty() {
            let (failed, unknown) = (self.counts.fail, self.counts.unknown);
            return Err(format!(
                "the plan isn't ready ({failed} failed, {unknown} unknown): {}",
                why(&stopping)
            ));
        }
        match (&n.target_image, &self.target) {
            (Some(image), Some(version)) => Ok(NodeTarget {
                image: image.clone(),
                version: version.clone(),
                running: n.running.clone(),
                drift: n.drift,
            }),
            _ => Err(format!("no target image for {node}")),
        }
    }

    /// No node rolls and none is undecided: the cluster already runs what
    /// its configs name. Checks may still fail; they'd stop the next roll.
    pub fn nothing_to_roll(&self) -> bool {
        !self
            .nodes
            .iter()
            .any(|n| matches!(n.step, NodeStep::Rolls | NodeStep::Undecided))
    }
}

/// Why no plan could be made at all (exit code 3)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError(pub String);

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether `labels` match a Kubernetes equality selector (`k=v`, `k==v`,
/// `k!=v`, `k`, `!k`, comma-separated). `Err` for set-based selectors.
pub fn selector_matches(selector: &str, labels: &BTreeMap<String, String>) -> Result<bool, String> {
    let mut all = true;
    for term in selector.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if term.contains(" in ") || term.contains(" notin ") || term.contains('(') {
            return Err(format!(
                "selector `{selector}`: only equality selectors are supported"
            ));
        }
        let ok = if let Some((k, v)) = term.split_once("!=") {
            labels.get(k.trim()).is_none_or(|l| l != v.trim())
        } else if let Some((k, v)) = term.split_once("==").or_else(|| term.split_once('=')) {
            labels.get(k.trim()).is_some_and(|l| l == v.trim())
        } else if let Some(k) = term.strip_prefix('!') {
            !labels.contains_key(k.trim())
        } else {
            labels.contains_key(term)
        };
        all &= ok;
    }
    Ok(all)
}

/// A kind of check: its stable id and title
#[derive(Clone, Copy)]
struct Kind {
    id: &'static str,
    title: &'static str,
}

const REACHABLE: Kind = Kind::new("reachable", "Talos API");
const PATH: Kind = Kind::new("upgrade-path", "Upgrade path");
const IMAGE: Kind = Kind::new("install-image", "Configured image");
const SCHEMATIC: Kind = Kind::new("schematic", "Schematic");
const MACHINE: Kind = Kind::new("machine-status", "Machine status");
const SELECTOR: Kind = Kind::new("node-selector", "Node selector");
const KUBERNETES: Kind = Kind::new("kubernetes-support", "Kubernetes support");
const IMAGE_EXISTS: Kind = Kind::new("image-exists", "Image exists");
const TUPPR: Kind = Kind::new("tuppr", "tuppr upgrades");
const LEASE: Kind = Kind::new("lease", "Upgrade lease");
const NODES_READY: Kind = Kind::new("nodes-ready", "Nodes ready");
const ETCD: Kind = Kind::new("etcd", "etcd members");
const ETCD_QUORUM: Kind = Kind::new("etcd-quorum", "etcd quorum without the node");

impl Kind {
    const fn new(id: &'static str, title: &'static str) -> Self {
        Kind { id, title }
    }

    fn at(self, node: Option<&str>, verdict: Verdict, reason: impl Into<String>) -> Check {
        Check {
            id: self.id.to_string(),
            title: self.title.to_string(),
            node: node.map(str::to_string),
            verdict,
            reason: reason.into(),
            details: Vec::new(),
        }
    }

    fn pass(self, node: Option<&str>, reason: impl Into<String>) -> Check {
        self.at(node, Verdict::Pass, reason)
    }

    fn fail(self, node: Option<&str>, reason: impl Into<String>) -> Check {
        self.at(node, Verdict::Fail, reason)
    }

    fn unknown(self, node: Option<&str>, reason: impl Into<String>) -> Check {
        self.at(node, Verdict::Unknown, reason)
    }
}

impl Check {
    fn with_details(mut self, details: Vec<String>) -> Check {
        self.details = details;
        self
    }
}

/// What the plan decides about one node's target before any check
struct Targeting {
    image: Option<InstallImage>,
    drift: bool,
    check: Check,
}

/// The tag most configs name (ties: the newest), for a plan without `--talos`
fn common_tag<'a>(images: impl Iterator<Item = &'a InstallImage>) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for image in images {
        *counts.entry(image.tag.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| Version::parse(a.0).cmp(&Version::parse(b.0)))
        })
        .map(|(tag, _)| tag.to_string())
}

fn configured_image(node: &NodeFacts) -> Option<InstallImage> {
    InstallImage::parse(node.install_image.as_ref().ok()?).ok()
}

fn targeting(node: &NodeFacts, expected: Option<&str>, opts: &PlanOptions) -> Targeting {
    let name = Some(node.name.as_str());
    let undecided = |check| Targeting {
        image: None,
        drift: false,
        check,
    };
    let configured = match &node.install_image {
        Err(e) => {
            return undecided(IMAGE.unknown(name, format!("machine config unreadable ({e})")));
        }
        Ok(text) => match InstallImage::parse(text) {
            Ok(image) => image,
            Err(e) => return undecided(IMAGE.fail(name, format!("{e}: `{text}`"))),
        },
    };
    let Some(expected) = expected else {
        return undecided(IMAGE.unknown(name, "no target version"));
    };
    let tag = &configured.tag;
    if tag == expected {
        return Targeting {
            check: IMAGE.pass(name, configured.to_string()),
            image: Some(configured),
            drift: false,
        };
    }
    if opts.allow_drift && opts.talos.is_some() {
        return Targeting {
            check: IMAGE.pass(
                name,
                format!("drift: the config names {tag}, this run uses {expected}; the next config apply writes {tag} back"),
            ),
            image: Some(configured.with_tag(expected)),
            drift: true,
        };
    }
    undecided(IMAGE.fail(
        name,
        if opts.talos.is_some() {
            format!("the config names {tag}, not {expected}: update the config, or --allow-drift for this run")
        } else {
            format!("the config names {tag}, most nodes {expected}: pass --talos to choose")
        },
    ))
}

fn source_check(kind: Kind, source: &Source, healthy: &str) -> Check {
    let lines = |f: &[Finding]| f.iter().map(Finding::line).collect::<Vec<_>>();
    match source {
        Err(e) => kind.unknown(None, format!("couldn't read ({e})")),
        Ok(None) => kind.pass(None, "not installed"),
        // Details only when the reason doesn't already say it all
        Ok(Some(o)) if !o.problems.is_empty() => {
            let details = [lines(&o.problems), lines(&o.unknown)].concat();
            kind.fail(None, summarize(&o.problems))
                .with_details(if details.len() > 1 {
                    details
                } else {
                    Vec::new()
                })
        }
        Ok(Some(o)) if !o.unknown.is_empty() => {
            let details = lines(&o.unknown);
            kind.unknown(None, summarize(&o.unknown))
                .with_details(if details.len() > 1 {
                    details
                } else {
                    Vec::new()
                })
        }
        Ok(Some(_)) => kind.pass(None, healthy),
    }
}

/// The first finding, and how many more
fn summarize(findings: &[Finding]) -> String {
    match findings {
        [] => String::new(),
        [one] => one.line(),
        [first, rest @ ..] => format!("{} (+{} more)", first.line(), rest.len()),
    }
}

/// The nodes that roll: `--nodes`, then the config's selector. A node
/// without Kubernetes labels to match stays in, with an Unknown check.
fn included<'a>(
    facts: &'a ClusterFacts,
    config: &UpgradeConfig,
    opts: &PlanOptions,
    checks: &mut Vec<Check>,
) -> Result<Vec<&'a NodeFacts>, PlanError> {
    let mut included = Vec::new();
    for node in &facts.nodes {
        if !opts.nodes.is_empty() && !opts.nodes.contains(&node.name) {
            continue;
        }
        if let Some(selector) = &config.node_selector {
            let labels = facts
                .kube_nodes
                .as_ref()
                .ok()
                .and_then(|k| k.iter().find(|k| k.name == node.name))
                .map(|k| &k.labels);
            match labels {
                Some(labels) if !selector_matches(selector, labels).map_err(PlanError)? => continue,
                Some(_) => {}
                None => checks.push(SELECTOR.unknown(
                    Some(&node.name),
                    format!("no Kubernetes labels to match `{selector}`"),
                )),
            }
        }
        included.push(node);
    }
    Ok(included)
}

/// One rolling node's own checks (API, path, image, schematic, machine
/// status) and its row
fn node_plan(
    node: &NodeFacts,
    target: Option<&Version>,
    opts: &PlanOptions,
    schematics: &[(String, Fact<Schematic>)],
    checks: &mut Vec<Check>,
) -> PlanNode {
    let name = Some(node.name.as_str());
    let t = targeting(node, target.map(ToString::to_string).as_deref(), opts);
    checks.push(t.check);

    let mut step = NodeStep::Undecided;
    match (&node.version, target) {
        (Err(e), _) => checks.push(REACHABLE.unknown(name, format!("unreachable ({e})"))),
        (Ok(v), target) => match (Version::parse(v), target) {
            (None, _) => checks.push(REACHABLE.unknown(name, format!("version `{v}` unreadable"))),
            (Some(running), target) => {
                checks.push(REACHABLE.pass(name, format!("runs {running}")));
                checks.push(
                    match target.map(|target| (target, upgrade_path(&running, target))) {
                        None => PATH.unknown(name, "no target version"),
                        Some((target, PathCheck::Current)) => {
                            step = NodeStep::Current;
                            PATH.pass(name, format!("already on {target}"))
                        }
                        Some((target, PathCheck::Ok)) => {
                            if t.image.is_some() {
                                step = NodeStep::Rolls;
                            }
                            PATH.pass(name, format!("{running} → {target}"))
                        }
                        Some((_, PathCheck::Refused(r))) => PATH.fail(name, r),
                        Some((_, PathCheck::Unknown(r))) => PATH.unknown(name, r),
                    },
                );
            }
        },
    }

    if let Some(image) = &t.image {
        checks.push(schematic_check(name, image, &node.schematic, schematics));
    }

    checks.push(match &node.machine_ready {
        Err(e) => MACHINE.unknown(name, format!("couldn't read ({e})")),
        Ok(Err(unmet)) => MACHINE.fail(name, unmet.clone()),
        Ok(Ok(())) => MACHINE.pass(name, "running, ready"),
    });

    PlanNode {
        name: node.name.clone(),
        ip: node.ip.clone(),
        role: node.role,
        running: node.version.as_ref().ok().cloned(),
        target_image: t.image.as_ref().map(ToString::to_string),
        drift: t.drift,
        step,
        order: None,
    }
}

/// The image keeps the node's extensions. The same schematic passes; a
/// different one passes unless it drops an extension the node runs, which
/// needs what Image Factory says each holds.
fn schematic_check(
    name: Option<&str>,
    image: &InstallImage,
    running: &Fact<Option<String>>,
    schematics: &[(String, Fact<Schematic>)],
) -> Check {
    let running = match running {
        Err(e) => return SCHEMATIC.unknown(name, format!("extensions unreadable ({e})")),
        Ok(running) => running.as_deref().unwrap_or(DEFAULT_SCHEMATIC),
    };
    let wanted = image.effective_schematic();
    if wanted == running {
        return SCHEMATIC.pass(name, "the image carries the running schematic");
    }
    let lookup = |id: &str| -> Option<Result<Schematic, String>> {
        if id == DEFAULT_SCHEMATIC {
            return Some(Ok(Schematic::default()));
        }
        schematics
            .iter()
            .find(|(s, _)| s == id)
            .map(|(_, f)| f.clone())
    };
    let (now, next) = match (lookup(running), lookup(wanted)) {
        (Some(Ok(now)), Some(Ok(next))) => (now, next),
        (Some(Err(e)), _) | (_, Some(Err(e))) => {
            return SCHEMATIC.unknown(
                name,
                format!(
                    "schematic {}… → {}…, contents unreadable ({e})",
                    short(running),
                    short(wanted)
                ),
            );
        }
        _ => {
            return SCHEMATIC.unknown(
                name,
                format!(
                    "schematic {}… → {}…, contents unknown",
                    short(running),
                    short(wanted)
                ),
            );
        }
    };
    let dropped = now.dropped_by(&next);
    if !dropped.is_empty() {
        return SCHEMATIC.fail(
            name,
            format!(
                "the image drops extension(s) the node runs: {}",
                dropped.join(", ")
            ),
        );
    }
    let mut changes: Vec<String> = Vec::new();
    let added = now.added_by(&next);
    if !added.is_empty() {
        changes.push(format!("adds {}", added.join(", ")));
    }
    if now.kernel_args != next.kernel_args {
        changes.push("kernel arguments change".to_string());
    }
    if changes.is_empty() {
        changes.push("same extensions and kernel arguments".to_string());
    }
    SCHEMATIC.pass(
        name,
        format!("new schematic {}…: {}", short(wanted), changes.join("; ")),
    )
}

type EtcdView<'a> = Result<(&'a Vec<EtcdMemberInfo>, EtcdQuorum), &'a String>;

/// etcd: members match the control plane, no learners, a leader, all
/// healthy; and quorum holds with each rolling control plane node gone
fn etcd_checks(
    etcd: &EtcdView<'_>,
    facts: &ClusterFacts,
    rolling: &[&NodeFacts],
    checks: &mut Vec<Check>,
) {
    let (members, q) = match etcd {
        Err(e) => return checks.push(ETCD.unknown(None, format!("couldn't read ({e})"))),
        Ok((members, q)) => (*members, q),
    };
    let control_planes = facts
        .nodes
        .iter()
        .filter(|n| n.role == Role::ControlPlane)
        .count();
    let learners: Vec<String> = members
        .iter()
        .filter(|m| m.is_learner)
        .map(|m| m.hostname.clone())
        .collect();
    checks.push(if !learners.is_empty() {
        ETCD.fail(
            None,
            format!(
                "{} learner(s): a member join hasn't finished",
                learners.len()
            ),
        )
        .with_details(learners)
    } else if q.voters != control_planes {
        ETCD.fail(
            None,
            format!("{} members, {control_planes} control plane nodes", q.voters),
        )
    } else if q.healthy.is_none() {
        ETCD.unknown(None, "member status unreadable")
    } else if !q.has_leader() {
        ETCD.fail(None, "no leader")
    } else if q.healthy != Some(q.voters) {
        ETCD.fail(
            None,
            format!("{}/{} members healthy", q.healthy.unwrap_or(0), q.voters),
        )
    } else {
        ETCD.pass(None, format!("{} members healthy, a leader", q.voters))
    });
    for node in rolling.iter().filter(|n| n.role == Role::ControlPlane) {
        let name = Some(node.name.as_str());
        checks.push(match q.removal_safety(members, &node.ip) {
            SafetyStatus::Safe => ETCD_QUORUM.pass(name, "keeps quorum"),
            SafetyStatus::Warning(w) => ETCD_QUORUM.pass(name, w),
            SafetyStatus::Unsafe(r) => ETCD_QUORUM.fail(name, r),
            SafetyStatus::Unknown => ETCD_QUORUM.unknown(name, "member health unknown"),
        });
    }
}

/// Cluster-wide checks that don't depend on the target
fn cluster_checks(facts: &ClusterFacts, config: &UpgradeConfig, checks: &mut Vec<Check>) {
    for (image, exists) in &facts.images {
        checks.push(match exists {
            Ok(true) => IMAGE_EXISTS.pass(None, image.to_string()),
            Ok(false) => IMAGE_EXISTS.fail(None, format!("{image} not found in the registry")),
            Err(e) => IMAGE_EXISTS.unknown(None, format!("{image}: registry unreachable ({e})")),
        });
    }

    checks.push(source_check(
        TUPPR,
        &facts.tuppr,
        "none active, all suspended",
    ));
    checks.push(match &facts.lease {
        Err(e) => LEASE.unknown(None, format!("couldn't read ({e})")),
        Ok(Some(holder)) => LEASE.fail(
            None,
            format!("held by {holder}: another talos9s upgrade runs"),
        ),
        Ok(None) => LEASE.pass(None, "free"),
    });

    for (hook, ok) in &facts.hooks {
        let kind = Kind::new("hook", "Hook program");
        checks.push(match ok {
            Ok(()) => kind.pass(None, format!("{hook}: found")),
            Err(e) => kind.fail(None, format!("{hook}: {e}")),
        });
    }

    checks.push(match &facts.kube_nodes {
        Err(e) => NODES_READY.unknown(None, format!("couldn't list nodes ({e})")),
        Ok(nodes) => {
            let bad: Vec<String> = nodes
                .iter()
                .filter_map(|n| match (n.ready, n.unschedulable) {
                    (true, false) => None,
                    (false, true) => Some(format!("{}: NotReady, cordoned", n.name)),
                    (false, false) => Some(format!("{}: NotReady", n.name)),
                    (true, true) => Some(format!("{}: cordoned", n.name)),
                })
                .collect();
            if bad.is_empty() {
                NODES_READY.pass(None, format!("{} Ready, none cordoned", nodes.len()))
            } else {
                NODES_READY
                    .fail(
                        None,
                        format!("{} of {} not Ready or cordoned", bad.len(), nodes.len()),
                    )
                    .with_details(bad)
            }
        }
    });

    let sources = [
        (
            Builtin::Pdbs,
            Kind::new("pdbs", "PodDisruptionBudgets"),
            "every node's pods can be evicted",
            &facts.pdbs,
        ),
        (
            Builtin::Drbd,
            Kind::new("drbd", "DRBD"),
            "no resync, all UpToDate and connected",
            &facts.drbd,
        ),
        (
            Builtin::Linstor,
            Kind::new("linstor", "LINSTOR satellites"),
            "all online",
            &facts.linstor,
        ),
        (
            Builtin::Zfs,
            Kind::new("zfs", "ZFS volumes"),
            "all Ready",
            &facts.zfs,
        ),
        (
            Builtin::Cnpg,
            Kind::new("cnpg", "CloudNativePG clusters"),
            "all ready",
            &facts.cnpg,
        ),
    ];
    for (builtin, kind, healthy, source) in sources {
        if config.enabled(builtin) {
            checks.push(source_check(kind, source, healthy));
        }
    }
}

/// Build the plan. `Err` only when no plan can be made (a node named in
/// `--nodes` or `--order` doesn't exist, `--talos` isn't a version, a
/// selector can't be evaluated).
pub fn build(
    facts: &ClusterFacts,
    config: &UpgradeConfig,
    opts: &PlanOptions,
) -> Result<Plan, PlanError> {
    if let Some(unknown) = opts
        .nodes
        .iter()
        .find(|n| !facts.nodes.iter().any(|f| &f.name == *n))
    {
        return Err(PlanError(format!(
            "--nodes names `{unknown}`, which isn't a node of {}",
            facts.context
        )));
    }
    let wanted = match &opts.talos {
        Some(t) => Some(
            Version::parse(t)
                .ok_or_else(|| PlanError(format!("--talos `{t}` isn't a version like v1.14.6")))?,
        ),
        None => None,
    };

    let mut checks: Vec<Check> = Vec::new();
    let included = included(facts, config, opts, &mut checks)?;

    // The target: --talos, else the tag most configs name
    let target = wanted.or_else(|| {
        common_tag(
            included
                .iter()
                .filter_map(|n| configured_image(n))
                .collect::<Vec<_>>()
                .iter(),
        )
        .and_then(|t| Version::parse(&t))
    });

    let mut nodes: Vec<PlanNode> = facts
        .nodes
        .iter()
        .map(|node| {
            if included.iter().any(|n| n.name == node.name) {
                node_plan(node, target.as_ref(), opts, &facts.schematics, &mut checks)
            } else {
                PlanNode {
                    name: node.name.clone(),
                    ip: node.ip.clone(),
                    role: node.role,
                    running: node.version.as_ref().ok().cloned(),
                    target_image: None,
                    drift: false,
                    step: NodeStep::Excluded,
                    order: None,
                }
            }
        })
        .collect();

    // Order: --order must name rolling nodes; the config's order may name
    // nodes outside this run (--nodes, already current)
    let etcd: EtcdView<'_> = facts
        .etcd
        .as_ref()
        .map(|(members, statuses)| (members, EtcdQuorum::assess(members, statuses.as_deref())));
    let rolling: Vec<Orderable<'_>> = nodes
        .iter()
        .filter(|n| n.step == NodeStep::Rolls)
        .map(|n| Orderable {
            name: &n.name,
            control_plane: n.role == Role::ControlPlane,
            etcd_leader: etcd
                .as_ref()
                .is_ok_and(|(members, q)| q.is_leader(members, &n.ip)),
        })
        .collect();
    let explicit: Vec<String> = if opts.order.is_empty() {
        config
            .order
            .iter()
            .filter(|n| rolling.iter().any(|r| r.name == n.as_str()))
            .cloned()
            .collect()
    } else {
        opts.order.clone()
    };
    let order = rollout_order(&rolling, &explicit).map_err(PlanError)?;
    for (i, name) in order.iter().enumerate() {
        if let Some(n) = nodes.iter_mut().find(|n| &n.name == name) {
            n.order = Some(i + 1);
        }
    }

    if let Some(target) = &target {
        checks.push(match &facts.kubernetes_version {
            Err(e) => KUBERNETES.unknown(None, format!("API server version unreadable ({e})")),
            Ok(k) => match Version::parse(k) {
                None => KUBERNETES.unknown(None, format!("version `{k}` unreadable")),
                Some(k) => match kubernetes_supported(target, &k) {
                    PathCheck::Ok | PathCheck::Current => {
                        KUBERNETES.pass(None, format!("Talos {target} runs Kubernetes {k}"))
                    }
                    PathCheck::Refused(r) => KUBERNETES.fail(None, r),
                    PathCheck::Unknown(r) => KUBERNETES.unknown(None, r),
                },
            },
        });
    }
    cluster_checks(facts, config, &mut checks);
    if config.enabled(Builtin::Etcd) {
        etcd_checks(&etcd, facts, &included, &mut checks);
    }

    // Declarative checks whose points run in the plan; the rest are listed
    let mut deferred: Vec<Deferred> = Vec::new();
    let order_names: Vec<&str> = order.iter().map(String::as_str).collect();
    for decl in &config.checks {
        for &when in decl.when.iter().filter(|p| !p.runs_in_plan()) {
            deferred.push(Deferred {
                name: decl.name.clone(),
                when,
                what: "check".to_string(),
            });
        }
        if decl.when.iter().any(|p| p.runs_in_plan()) {
            let objects = facts
                .objects
                .iter()
                .find(|o| o.check == decl.name)
                .map(|o| &o.objects);
            checks.extend(declarative(decl, objects, facts.now, &order_names));
        }
    }
    for hook in &config.hooks {
        let what = match hook.kind {
            HookKind::Check => "hook (check)".to_string(),
            HookKind::Action => format!("hook (action): {}", hook.run.join(" ")),
        };
        deferred.push(Deferred {
            name: hook.name.clone(),
            when: hook.when,
            what,
        });
    }
    deferred.sort_by(|a, b| a.when.cmp(&b.when).then_with(|| a.name.cmp(&b.name)));

    checks.sort_by_key(|c| c.verdict);
    let mut counts = Counts::default();
    for c in &checks {
        match c.verdict {
            Verdict::Pass => counts.pass += 1,
            Verdict::Fail => counts.fail += 1,
            Verdict::Unknown => counts.unknown += 1,
        }
    }
    let outcome = if counts.fail > 0 {
        Outcome::Failed
    } else if counts.unknown > 0 {
        Outcome::Unknown
    } else {
        Outcome::Ready
    };

    Ok(Plan {
        context: facts.context.clone(),
        target: target.map(|v| v.to_string()),
        nodes,
        checks,
        deferred,
        disabled: config.disabled.clone(),
        counts,
        outcome,
    })
}

fn short(schematic: &str) -> String {
    schematic.chars().take(8).collect()
}

/// The plan without the facts that depend on its targets (images,
/// schematics): what the gatherer needs to know what else to read
fn preview(facts: &ClusterFacts, config: &UpgradeConfig, opts: &PlanOptions) -> Option<Plan> {
    let facts = ClusterFacts {
        images: Vec::new(),
        schematics: Vec::new(),
        ..facts.clone()
    };
    build(&facts, config, opts).ok()
}

/// The target images of the nodes that will roll, deduplicated: what the
/// registry check needs before the plan is built
pub fn target_images(
    facts: &ClusterFacts,
    config: &UpgradeConfig,
    opts: &PlanOptions,
) -> Vec<InstallImage> {
    let mut images: Vec<InstallImage> = preview(facts, config, opts)
        .map(|plan| {
            plan.nodes
                .iter()
                .filter(|n| n.step == NodeStep::Rolls)
                .filter_map(|n| {
                    n.target_image
                        .as_deref()
                        .and_then(|t| InstallImage::parse(t).ok())
                })
                .collect()
        })
        .unwrap_or_default();
    images.sort();
    images.dedup();
    images
}

/// Schematics to look up, as (ID, Image Factory URL): each node's running
/// and target schematic where they differ, deduplicated
pub fn schematic_lookups(
    facts: &ClusterFacts,
    config: &UpgradeConfig,
    opts: &PlanOptions,
) -> Vec<(String, String)> {
    let Some(plan) = preview(facts, config, opts) else {
        return Vec::new();
    };
    let mut lookups: Vec<(String, String)> = Vec::new();
    for n in &plan.nodes {
        let Some(image) = n
            .target_image
            .as_deref()
            .and_then(|t| InstallImage::parse(t).ok())
        else {
            continue;
        };
        let Some(Ok(running)) = facts
            .nodes
            .iter()
            .find(|f| f.name == n.name)
            .map(|f| f.schematic.clone())
        else {
            continue;
        };
        let running = running.unwrap_or_else(|| DEFAULT_SCHEMATIC.to_string());
        let wanted = image.effective_schematic().to_string();
        if running == wanted {
            continue;
        }
        for id in [running, wanted] {
            if id != DEFAULT_SCHEMATIC && !lookups.iter().any(|(s, _)| *s == id) {
                let url = super::image::factory_url(&image, &id);
                lookups.push((id, url));
            }
        }
    }
    lookups
}

/// A declarative check's verdicts: one, or one per rolling node when the
/// expression reads `node` or the check is about pods on the node
fn declarative(
    decl: &DeclarativeCheck,
    objects: Option<&Fact<Vec<Json>>>,
    now: DateTime<FixedOffset>,
    rolling: &[&str],
) -> Vec<Check> {
    let at = |node: Option<&str>, verdict, reason: String| Check {
        id: format!("config:{}", decl.name),
        title: decl
            .description
            .clone()
            .unwrap_or_else(|| decl.name.clone()),
        node: node.map(str::to_string),
        verdict,
        reason,
        details: Vec::new(),
    };
    let kind = &decl.target.kind;
    let objects = match objects {
        None => return vec![at(None, Verdict::Unknown, "not read".to_string())],
        Some(Err(e)) => {
            return vec![at(
                None,
                Verdict::Unknown,
                format!("couldn't list {kind} ({e})"),
            )];
        }
        Some(Ok(objects)) => objects,
    };
    let per_node = match &decl.test {
        Test::Expr(expr) => expr.uses_node(),
        Test::PodsReady => false,
        Test::NoPodsOnNode => true,
    };
    let nodes: Vec<Option<&str>> = if per_node {
        rolling.iter().copied().map(Some).collect()
    } else {
        vec![None]
    };
    nodes
        .into_iter()
        .map(|node| {
            // A selector matching nothing fails, as in tuppr, except for
            // "no pods on the node", where nothing is the goal
            if objects.is_empty() && decl.test != Test::NoPodsOnNode {
                return at(node, Verdict::Fail, format!("no {kind} matches"));
            }
            let failing: Vec<String> = match &decl.test {
                Test::Expr(expr) => objects
                    .iter()
                    .filter_map(|o| {
                        let vars = Vars {
                            object: o,
                            now,
                            node: node.unwrap_or_default(),
                            last_node_ready: None,
                        };
                        match expr.eval(&vars) {
                            Ok(true) => None,
                            Ok(false) => Some(object_name(o)),
                            Err(e) => Some(format!("{}: {e}", object_name(o))),
                        }
                    })
                    .collect(),
                Test::PodsReady => objects
                    .iter()
                    .filter(|p| !pod_ready(p))
                    .map(object_name)
                    .collect(),
                Test::NoPodsOnNode => objects
                    .iter()
                    .filter(|p| node.is_some() && pod_node(p) == node && !pod_finished(p))
                    .map(object_name)
                    .collect(),
            };
            if failing.is_empty() {
                let reason = match decl.test {
                    Test::NoPodsOnNode => "no matching pod on the node".to_string(),
                    _ => format!("{} {kind} pass", objects.len()),
                };
                at(node, Verdict::Pass, reason)
            } else {
                let mut c = at(
                    node,
                    Verdict::Fail,
                    format!("{} of {} fail", failing.len(), objects.len()),
                );
                c.details = failing;
                c
            }
        })
        .collect()
}

fn object_name(o: &Json) -> String {
    let meta = o.get("metadata");
    let field = |k: &str| meta.and_then(|m| m.get(k)).and_then(Json::as_str);
    match (field("namespace"), field("name")) {
        (Some(ns), Some(name)) => format!("{ns}/{name}"),
        (None, Some(name)) => name.to_string(),
        _ => "(unnamed)".to_string(),
    }
}

fn pod_node(p: &Json) -> Option<&str> {
    p.get("spec")?.get("nodeName")?.as_str()
}

fn pod_finished(p: &Json) -> bool {
    matches!(
        p.get("status")
            .and_then(|s| s.get("phase"))
            .and_then(Json::as_str),
        Some("Succeeded" | "Failed")
    )
}

fn pod_ready(p: &Json) -> bool {
    crate::kubernetes::array_at(p, &["status", "conditions"]).any(|c| {
        c.get("type").and_then(Json::as_str) == Some("Ready")
            && c.get("status").and_then(Json::as_str) == Some("True")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::config;
    use serde_json::json;

    const SCHEMATIC: &str = "ce4c980550dd2ab1b17bbf2b08801c7eb59418eafe8f279833297925d67c7515";

    fn image(tag: &str) -> String {
        format!("factory.talos.dev/installer/{SCHEMATIC}:{tag}")
    }

    fn node(name: &str, ip: &str, role: Role, running: &str, configured: &str) -> NodeFacts {
        NodeFacts {
            name: name.to_string(),
            ip: ip.to_string(),
            role,
            version: Ok(running.to_string()),
            install_image: Ok(image(configured)),
            schematic: Ok(Some(SCHEMATIC.to_string())),
            machine_ready: Ok(Ok(())),
        }
    }

    fn member(id: u64, name: &str, ip: &str) -> EtcdMemberInfo {
        EtcdMemberInfo {
            id,
            hostname: name.to_string(),
            peer_urls: vec![format!("https://{ip}:2380")],
            client_urls: vec![],
            is_learner: false,
        }
    }

    fn status(member_id: u64, leader_id: u64) -> EtcdMemberStatus {
        EtcdMemberStatus {
            node: String::new(),
            member_id,
            protocol_version: String::new(),
            db_size: 0,
            db_size_in_use: 0,
            leader_id,
            raft_index: 0,
            raft_term: 0,
            raft_applied_index: 0,
            errors: vec![],
            is_learner: false,
        }
    }

    fn kube_node(name: &str) -> KubeNode {
        KubeNode {
            name: name.to_string(),
            ready: true,
            unschedulable: false,
            kubelet_version: "v1.34.2".to_string(),
            labels: BTreeMap::new(),
        }
    }

    /// Three control plane nodes (cp1 the etcd leader) and two workers on
    /// v1.13.4, configs naming v1.14.6, everything healthy
    fn healthy() -> ClusterFacts {
        let cps = [
            ("lab-cp1", "192.0.2.11"),
            ("lab-cp2", "192.0.2.12"),
            ("lab-cp3", "192.0.2.13"),
        ];
        let mut nodes: Vec<NodeFacts> = cps
            .iter()
            .map(|(n, ip)| node(n, ip, Role::ControlPlane, "v1.13.4", "v1.14.6"))
            .collect();
        nodes.push(node(
            "lab-w1",
            "192.0.2.21",
            Role::Worker,
            "v1.13.4",
            "v1.14.6",
        ));
        nodes.push(node(
            "lab-w2",
            "192.0.2.22",
            Role::Worker,
            "v1.13.4",
            "v1.14.6",
        ));
        let members: Vec<EtcdMemberInfo> = cps
            .iter()
            .zip(1u64..)
            .map(|((n, ip), id)| member(id, n, ip))
            .collect();
        let statuses = (1..=3).map(|id| status(id, 1)).collect();
        ClusterFacts {
            context: "lab".to_string(),
            now: DateTime::parse_from_rfc3339("2026-11-19T12:00:00Z").unwrap(),
            kube_nodes: Ok(nodes.iter().map(|n| kube_node(&n.name)).collect()),
            nodes,
            kubernetes_version: Ok("v1.34.2".to_string()),
            etcd: Ok((members, Some(statuses))),
            pdbs: Ok(Some(Observed::default())),
            drbd: Ok(Some(Observed::default())),
            linstor: Ok(Some(Observed::default())),
            zfs: Ok(None),
            cnpg: Ok(None),
            tuppr: Ok(None),
            lease: Ok(None),
            images: vec![(InstallImage::parse(&image("v1.14.6")).unwrap(), Ok(true))],
            schematics: Vec::new(),
            objects: Vec::new(),
            hooks: Vec::new(),
        }
    }

    fn plan_of(facts: &ClusterFacts) -> Plan {
        build(facts, &UpgradeConfig::default(), &PlanOptions::default()).unwrap()
    }

    fn verdict(plan: &Plan, id: &str, node: Option<&str>) -> Verdict {
        plan.checks
            .iter()
            .find(|c| c.id == id && c.node.as_deref() == node)
            .unwrap_or_else(|| panic!("no check {id} {node:?}: {:#?}", plan.checks))
            .verdict
    }

    #[test]
    fn healthy_cluster_is_ready() {
        let plan = plan_of(&healthy());
        let not_passing: Vec<_> = plan
            .checks
            .iter()
            .filter(|c| c.verdict != Verdict::Pass)
            .collect();
        assert!(not_passing.is_empty(), "{not_passing:#?}");
        assert_eq!(plan.outcome, Outcome::Ready);
        assert_eq!(plan.outcome.exit_code(), 0);
        assert_eq!(plan.target.as_deref(), Some("v1.14.6"));
        // Workers first, the etcd leader last
        let mut order: Vec<(usize, &str)> = plan
            .nodes
            .iter()
            .filter_map(|n| Some((n.order?, n.name.as_str())))
            .collect();
        order.sort_unstable();
        let names: Vec<&str> = order.into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["lab-w1", "lab-w2", "lab-cp2", "lab-cp3", "lab-cp1"]);
        // Absent sources pass as not installed
        let cnpg = plan.checks.iter().find(|c| c.id == "cnpg").unwrap();
        assert_eq!(cnpg.reason, "not installed");
    }

    #[test]
    fn unreachable_node_is_unknown_not_fail() {
        let mut facts = healthy();
        facts.nodes[4].version = Err("connection refused".to_string());
        let plan = plan_of(&facts);
        assert_eq!(
            verdict(&plan, "reachable", Some("lab-w2")),
            Verdict::Unknown
        );
        assert_eq!(plan.counts.fail, 0);
        assert_eq!(plan.outcome, Outcome::Unknown);
        assert_eq!(plan.outcome.exit_code(), 2);
        let w2 = plan.nodes.iter().find(|n| n.name == "lab-w2").unwrap();
        assert_eq!(w2.step, NodeStep::Undecided);
        assert_eq!(w2.order, None);
    }

    #[test]
    fn failures_sort_first_and_set_the_exit_code() {
        let mut facts = healthy();
        facts.drbd = Ok(Some(Observed {
            problems: vec![Finding::new(
                Some("lab-w1"),
                "pvc-1: resync 40% toward lab-w2",
            )],
            unknown: vec![Finding::new(
                Some("lab-w2"),
                "pvc-2: kernel state unreadable",
            )],
        }));
        let plan = plan_of(&facts);
        let drbd = &plan.checks[0];
        assert_eq!((drbd.id.as_str(), drbd.verdict), ("drbd", Verdict::Fail));
        assert_eq!(drbd.reason, "lab-w1: pvc-1: resync 40% toward lab-w2");
        assert_eq!(drbd.details.len(), 2);
        assert_eq!(plan.outcome.exit_code(), 1);
    }

    #[test]
    fn current_nodes_are_skipped() {
        let mut facts = healthy();
        facts.nodes[3].version = Ok("v1.14.6".to_string());
        let plan = plan_of(&facts);
        let w1 = plan.nodes.iter().find(|n| n.name == "lab-w1").unwrap();
        assert_eq!((w1.step, w1.order), (NodeStep::Current, None));
        assert_eq!(plan.outcome, Outcome::Ready);
    }

    /// One node's upgrade starts only on a ready plan, and only for a
    /// node that rolls; unknown stops it like a failure
    #[test]
    fn node_target_gates_a_single_upgrade() {
        let mut facts = healthy();
        let target = plan_of(&facts).node_target("lab-w1").unwrap();
        assert_eq!(target.image, image("v1.14.6"));
        assert_eq!(target.version, "v1.14.6");
        assert_eq!(target.running.as_deref(), Some("v1.13.4"));
        assert!(!target.drift);
        assert!(plan_of(&facts).node_target("lab-w9").is_err());

        facts.tuppr = Ok(Some(Observed {
            problems: vec![Finding::new(None, "TalosUpgrade talos not suspended")],
            unknown: vec![],
        }));
        let why = plan_of(&facts).node_target("lab-w1").unwrap_err();
        assert!(
            why.contains("1 failed") && why.contains("not suspended"),
            "{why}"
        );

        let mut facts = healthy();
        facts.drbd = Err("timed out".to_string());
        let why = plan_of(&facts).node_target("lab-w1").unwrap_err();
        assert!(why.contains("1 unknown"), "{why}");

        let mut facts = healthy();
        facts.nodes[3].version = Ok("v1.14.6".to_string());
        let why = plan_of(&facts).node_target("lab-w1").unwrap_err();
        assert!(why.contains("already runs v1.14.6"), "{why}");
    }

    #[test]
    fn drift_needs_allow_drift() {
        let mut facts = healthy();
        facts.nodes[0].install_image = Ok(image("v1.14.5"));
        let opts = PlanOptions {
            talos: Some("v1.14.6".to_string()),
            ..PlanOptions::default()
        };
        let refused = build(&facts, &UpgradeConfig::default(), &opts).unwrap();
        assert_eq!(
            verdict(&refused, "install-image", Some("lab-cp1")),
            Verdict::Fail
        );

        let allowed = build(
            &facts,
            &UpgradeConfig::default(),
            &PlanOptions {
                allow_drift: true,
                ..opts
            },
        )
        .unwrap();
        assert_eq!(
            verdict(&allowed, "install-image", Some("lab-cp1")),
            Verdict::Pass
        );
        let cp1 = allowed.nodes.iter().find(|n| n.name == "lab-cp1").unwrap();
        assert!(cp1.drift);
        assert_eq!(cp1.target_image.as_deref(), Some(image("v1.14.6").as_str()));
    }

    #[test]
    fn without_talos_the_common_tag_wins_and_others_fail() {
        let mut facts = healthy();
        facts.nodes[0].install_image = Ok(image("v1.14.5"));
        let plan = plan_of(&facts);
        assert_eq!(plan.target.as_deref(), Some("v1.14.6"));
        assert_eq!(
            verdict(&plan, "install-image", Some("lab-cp1")),
            Verdict::Fail
        );
    }

    #[test]
    fn schematic_changes() {
        // A node on a plain installer moving to a factory image: unknown
        // until Image Factory says what the new one holds, then it only gains
        let mut facts = healthy();
        facts.nodes[3].schematic = Ok(None);
        assert_eq!(
            verdict(&plan_of(&facts), "schematic", Some("lab-w1")),
            Verdict::Unknown
        );
        let lookups = schematic_lookups(&facts, &UpgradeConfig::default(), &PlanOptions::default());
        let url = format!("https://factory.talos.dev/schematics/{SCHEMATIC}");
        assert_eq!(lookups, [(SCHEMATIC.to_string(), url)]);
        let zfs = Schematic {
            extensions: vec!["siderolabs/zfs".to_string()],
            kernel_args: vec![],
        };
        facts.schematics = vec![(SCHEMATIC.to_string(), Ok(zfs))];
        assert_eq!(
            verdict(&plan_of(&facts), "schematic", Some("lab-w1")),
            Verdict::Pass
        );

        let running = "a".repeat(64);
        let ext = |names: &[&str]| Schematic {
            extensions: names.iter().map(std::string::ToString::to_string).collect(),
            kernel_args: Vec::new(),
        };
        let mut facts = healthy();
        facts.nodes[3].schematic = Ok(Some(running.clone()));
        facts.schematics = vec![
            (running, Ok(ext(&["siderolabs/mdadm", "siderolabs/zfs"]))),
            (SCHEMATIC.to_string(), Ok(ext(&["siderolabs/zfs"]))),
        ];
        let plan = plan_of(&facts);
        let c = plan
            .checks
            .iter()
            .find(|c| c.id == "schematic" && c.node.as_deref() == Some("lab-w1"))
            .unwrap();
        assert_eq!(c.verdict, Verdict::Fail);
        assert!(c.reason.contains("siderolabs/mdadm"), "{}", c.reason);

        // Adding an extension is fine
        facts.schematics[0].1 = Ok(ext(&[]));
        assert_eq!(
            verdict(&plan_of(&facts), "schematic", Some("lab-w1")),
            Verdict::Pass
        );

        // Image Factory unreachable: unknown, not a failure
        facts.schematics[0].1 = Err("timeout".to_string());
        assert_eq!(
            verdict(&plan_of(&facts), "schematic", Some("lab-w1")),
            Verdict::Unknown
        );
        facts.schematics.clear();
        assert_eq!(
            verdict(&plan_of(&facts), "schematic", Some("lab-w1")),
            Verdict::Unknown
        );
    }

    #[test]
    fn etcd_quorum_and_learners() {
        let mut facts = healthy();
        // cp3 not answering: 2/3 healthy, so cp1 and cp2 can't go
        if let Ok((_, Some(statuses))) = &mut facts.etcd {
            statuses.retain(|s| s.member_id != 3);
        }
        let plan = plan_of(&facts);
        assert_eq!(verdict(&plan, "etcd", None), Verdict::Fail);
        assert_eq!(
            verdict(&plan, "etcd-quorum", Some("lab-cp1")),
            Verdict::Fail
        );
        assert_eq!(
            verdict(&plan, "etcd-quorum", Some("lab-cp3")),
            Verdict::Pass
        );

        let mut facts = healthy();
        facts.etcd = Err("timeout".to_string());
        let plan = plan_of(&facts);
        assert_eq!(verdict(&plan, "etcd", None), Verdict::Unknown);
    }

    #[test]
    fn tuppr_lease_and_cordoned_nodes() {
        let mut facts = healthy();
        facts.tuppr = Ok(Some(Observed {
            problems: vec![Finding::new(None, "TalosUpgrade talos: not suspended")],
            unknown: vec![],
        }));
        facts.lease = Ok(Some("operator@host".to_string()));
        if let Ok(nodes) = &mut facts.kube_nodes {
            nodes[3].unschedulable = true;
        }
        let plan = plan_of(&facts);
        assert_eq!(verdict(&plan, "tuppr", None), Verdict::Fail);
        assert_eq!(verdict(&plan, "lease", None), Verdict::Fail);
        assert_eq!(verdict(&plan, "nodes-ready", None), Verdict::Fail);
    }

    #[test]
    fn path_and_kubernetes_refusals() {
        let mut facts = healthy();
        facts.kubernetes_version = Ok("v1.31.0".to_string());
        facts.nodes[3].version = Ok("v1.12.9".to_string());
        let plan = plan_of(&facts);
        assert_eq!(verdict(&plan, "kubernetes-support", None), Verdict::Fail);
        assert_eq!(
            verdict(&plan, "upgrade-path", Some("lab-w1")),
            Verdict::Fail
        );
    }

    #[test]
    fn options_and_order() {
        let facts = healthy();
        let config = config::parse("nodes:\n  order: [lab-cp1, lab-x9]\n").unwrap();
        let opts = PlanOptions {
            nodes: vec!["lab-cp1".to_string(), "lab-w1".to_string()],
            ..PlanOptions::default()
        };
        let plan = build(&facts, &config, &opts).unwrap();
        let rolling: Vec<(&str, Option<usize>)> = plan
            .nodes
            .iter()
            .filter(|n| n.step == NodeStep::Rolls)
            .map(|n| (n.name.as_str(), n.order))
            .collect();
        assert_eq!(rolling, [("lab-cp1", Some(1)), ("lab-w1", Some(2))]);

        let bad = PlanOptions {
            order: vec!["lab-x9".to_string()],
            ..PlanOptions::default()
        };
        assert!(build(&facts, &config, &bad).is_err());
        let bad = PlanOptions {
            talos: Some("latest".to_string()),
            ..PlanOptions::default()
        };
        assert!(build(&facts, &config, &bad).is_err());
    }

    #[test]
    fn node_selector() {
        let mut facts = healthy();
        if let Ok(nodes) = &mut facts.kube_nodes {
            nodes[3]
                .labels
                .insert("example.com/provider".to_string(), "bare-metal".to_string());
        }
        let config =
            config::parse("nodes:\n  selector: example.com/provider=bare-metal\n").unwrap();
        let plan = build(&facts, &config, &PlanOptions::default()).unwrap();
        let rolling: Vec<&str> = plan
            .nodes
            .iter()
            .filter(|n| n.step == NodeStep::Rolls)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(rolling, ["lab-w1"]);

        let labels: BTreeMap<String, String> = [("a".to_string(), "1".to_string())].into();
        assert_eq!(selector_matches("a=1", &labels), Ok(true));
        assert_eq!(selector_matches("a==1,b", &labels), Ok(false));
        assert_eq!(selector_matches("a!=2,!b", &labels), Ok(true));
        assert!(selector_matches("a in (1)", &labels).is_err());
    }

    #[test]
    fn declarative_checks() {
        let config = config::parse(
            r#"
checks:
  - name: cnpg-ready
    when: [pre-node]
    apiVersion: postgresql.cnpg.io/v1
    kind: Cluster
    expr: object.status.readyInstances == object.spec.instances
  - name: sessions
    when: [after-cordon]
    noPodsOnNode: { selector: app=session }
  - name: on-node
    when: [pre-node]
    apiVersion: v1
    kind: ConfigMap
    expr: object.data.node != node
  - name: empty
    when: [settle]
    apiVersion: v1
    kind: ConfigMap
    expr: "true"
hooks:
  - name: clickhouse
    when: post-node
    kind: action
    run: [hooks/clickhouse.sh]
"#,
        )
        .unwrap();
        let mut facts = healthy();
        let cluster = |name: &str, ready: u64| json!({"metadata": {"namespace": "db", "name": name}, "spec": {"instances": 3}, "status": {"readyInstances": ready}});
        facts.objects = vec![
            ObjectsFact {
                check: "cnpg-ready".to_string(),
                objects: Ok(vec![cluster("a", 3), cluster("b", 2)]),
            },
            ObjectsFact {
                check: "on-node".to_string(),
                objects: Ok(vec![
                    json!({"metadata": {"name": "c"}, "data": {"node": "lab-w1"}}),
                ]),
            },
            ObjectsFact {
                check: "empty".to_string(),
                objects: Ok(vec![]),
            },
        ];
        let plan = build(&facts, &config, &PlanOptions::default()).unwrap();
        let cnpg = plan
            .checks
            .iter()
            .find(|c| c.id == "config:cnpg-ready")
            .unwrap();
        assert_eq!(cnpg.verdict, Verdict::Fail);
        assert_eq!(cnpg.details, ["db/b"]);
        // `node` in the expression: one verdict per rolling node
        assert_eq!(
            verdict(&plan, "config:on-node", Some("lab-w1")),
            Verdict::Fail
        );
        assert_eq!(
            verdict(&plan, "config:on-node", Some("lab-w2")),
            Verdict::Pass
        );
        // A selector matching nothing fails
        assert_eq!(verdict(&plan, "config:empty", None), Verdict::Fail);
        // after-cordon checks and hooks are listed, not run
        assert!(!plan.checks.iter().any(|c| c.id == "config:sessions"));
        let deferred: Vec<(&str, Point)> = plan
            .deferred
            .iter()
            .map(|d| (d.name.as_str(), d.when))
            .collect();
        assert_eq!(
            deferred,
            [
                ("sessions", Point::AfterCordon),
                ("clickhouse", Point::PostNode)
            ]
        );
    }

    #[test]
    fn target_images_are_deduplicated() {
        let facts = healthy();
        let images = target_images(&facts, &UpgradeConfig::default(), &PlanOptions::default());
        assert_eq!(
            images.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [image("v1.14.6")]
        );
    }

    #[test]
    fn plan_serializes() {
        let json = serde_json::to_value(plan_of(&healthy())).unwrap();
        assert_eq!(json["outcome"], "ready");
        assert_eq!(json["nodes"][0]["role"], "control-plane");
        assert_eq!(json["checks"][0]["verdict"], "pass");
    }
}
