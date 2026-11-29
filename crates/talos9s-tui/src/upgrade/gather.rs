//! Reading a cluster for an upgrade plan: every fact the plan decides
//! from, each read bounded, each failure kept as that fact's error so the
//! plan says unknown for that part only. Nothing here writes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::Node;
use kube::api::{ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::{Api, Client};
use serde_json::Value;
use talos_rs::{TalosClient, TalosConfig};
use talos9s_core::upgrade::config::{Builtin, Target, UpgradeConfig};
use talos9s_core::upgrade::plan::{
    self, ClusterFacts, Fact, Finding, KubeNode, NodeFacts, ObjectsFact, Observed, Plan,
    PlanOptions, Role, Source,
};

use super::{registry, sources};
use crate::components::diagnostics::k8s;
use crate::kube_list;

/// Talos calls (version, etcd)
const TALOS_TIMEOUT: Duration = Duration::from_secs(10);
/// Connecting to the Talos API
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How many nodes are read at once
const NODE_CONCURRENCY: usize = 8;
/// Objects a declarative check reads at most
const OBJECT_CAP: u32 = 2000;

/// The Lease a running talos9s upgrade holds
pub const LEASE_NAMESPACE: &str = "kube-system";
pub const LEASE_NAME: &str = "talos9s-upgrade";

const TUPPR_GROUP: &str = "tuppr.home-operations.com";
const CNPG_GROUP: &str = "postgresql.cnpg.io";

/// What to plan
pub struct Request<'a> {
    pub context: &'a str,
    /// talosconfig path (`--config`); the default one when `None`
    pub talosconfig: Option<&'a str>,
    pub config: &'a UpgradeConfig,
    /// Where the upgrade config file is: hooks run from there
    pub config_dir: Option<&'a Path>,
    pub opts: &'a PlanOptions,
}

/// Read the cluster and build the plan. `Err` when no plan can be made
/// (the context can't be loaded or dialed, `--nodes` names no node).
pub async fn plan(req: &Request<'_>) -> Result<Plan, String> {
    let mut facts = gather(req).await?;
    // The registry and schematic checks need the targets, which need the
    // other facts
    let images = plan::target_images(&facts, req.config, req.opts);
    let lookups = plan::schematic_lookups(&facts, req.config, req.opts);
    let (images, schematics) = tokio::join!(
        futures::future::join_all(images.into_iter().map(|image| async move {
            let exists = registry::exists(&image).await;
            (image, exists)
        })),
        futures::future::join_all(lookups.into_iter().map(|(id, url)| async move {
            let schematic = registry::schematic(&url).await;
            (id, schematic)
        })),
    );
    facts.images = images;
    facts.schematics = schematics;
    plan::build(&facts, req.config, req.opts).map_err(|e| e.0)
}

/// Every fact but the image checks
pub async fn gather(req: &Request<'_>) -> Result<ClusterFacts, String> {
    let talosconfig = TalosConfig::load(req.talosconfig).map_err(|e| e.to_string())?;
    let ctx = talosconfig
        .get_context(req.context)
        .map_err(|e| e.to_string())?;
    let talos = tokio::time::timeout(CONNECT_TIMEOUT, TalosClient::from_context(ctx))
        .await
        .map_err(|_| {
            format!(
                "no answer from the Talos API within {}s",
                CONNECT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| e.to_string())?;

    // etcd members name the control plane nodes; one of them serves the
    // kubeconfig (never the VIP)
    let members = bounded(TALOS_TIMEOUT, talos.etcd_members()).await;
    let cp_ip = members
        .as_ref()
        .ok()
        .and_then(|m| m.iter().find_map(talos_rs::EtcdMemberInfo::ip_address));
    let kube = k8s::connect(&talos, cp_ip.as_deref())
        .await
        .map(|(client, _)| client);

    let kube_nodes: Fact<Vec<(KubeNode, Option<String>, Role)>> = match &kube {
        Ok(client) => kube_nodes(client).await,
        Err(e) => Err(e.clone()),
    };
    let roster = roster(&kube_nodes, &members);

    let etcd = match members {
        Err(e) => Err(e),
        Ok(members) => {
            let ips: Vec<String> = members
                .iter()
                .filter_map(talos_rs::EtcdMemberInfo::ip_address)
                .collect();
            let statuses = bounded(TALOS_TIMEOUT, talos.etcd_status_for_nodes(&ips))
                .await
                .ok();
            Ok((members, statuses))
        }
    };

    let reads: Vec<_> = roster
        .iter()
        .cloned()
        .map(|(name, ip, role)| {
            let talos = talos.clone();
            let context = req.context.to_string();
            let talosconfig = req.talosconfig.map(str::to_string);
            async move { node_facts(&talos, &context, talosconfig.as_deref(), name, ip, role).await }
        })
        .collect();
    let nodes = futures::stream::iter(reads)
        .buffered(NODE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let rolling: Vec<String> = roster.iter().map(|(n, _, _)| n.clone()).collect();
    let node_ips: HashMap<String, String> = roster
        .iter()
        .map(|(n, ip, _)| (n.clone(), ip.clone()))
        .collect();
    let config = req.config;
    let (kubernetes_version, pdbs, drbd, linstor, zfs, cnpg, tuppr, lease, objects) = match &kube {
        Err(e) => {
            let e = || e.clone();
            (
                Err(e()),
                Err(e()),
                Err(e()),
                Err(e()),
                Err(e()),
                Err(e()),
                Err(e()),
                Err(e()),
                Vec::new(),
            )
        }
        Ok(client) => {
            let skip = |b: Builtin| !config.enabled(b);
            tokio::join!(
                async {
                    kube_list::bounded(client.apiserver_version())
                        .await
                        .map(|v| v.git_version)
                        .map_err(|e| kube_list::error_text(&e))
                },
                async {
                    if skip(Builtin::Pdbs) {
                        Ok(None)
                    } else {
                        pdbs(client, &rolling).await
                    }
                },
                async {
                    if skip(Builtin::Drbd) {
                        Ok(None)
                    } else {
                        drbd(client, &talos, &node_ips).await
                    }
                },
                async {
                    if skip(Builtin::Linstor) {
                        Ok(None)
                    } else {
                        linstor(client).await
                    }
                },
                async {
                    if skip(Builtin::Zfs) {
                        Ok(None)
                    } else {
                        zfs(client).await
                    }
                },
                async {
                    if skip(Builtin::Cnpg) {
                        Ok(None)
                    } else {
                        cnpg(client).await
                    }
                },
                tuppr(client),
                lease(client),
                objects(client, config),
            )
        }
    };

    Ok(ClusterFacts {
        context: req.context.to_string(),
        now: chrono::Utc::now().fixed_offset(),
        nodes,
        kubernetes_version,
        kube_nodes: kube_nodes.map(|nodes| nodes.into_iter().map(|(n, _, _)| n).collect()),
        etcd,
        pdbs,
        drbd,
        linstor,
        zfs,
        cnpg,
        tuppr,
        lease,
        images: Vec::new(),
        schematics: Vec::new(),
        objects,
        hooks: hooks(config, req.config_dir),
    })
}

async fn bounded<T, E: std::fmt::Display>(
    limit: Duration,
    call: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(limit, call).await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err(format!("no answer within {}s", limit.as_secs())),
    }
}

/// Kubernetes nodes with their InternalIP and role
async fn kube_nodes(client: &Client) -> Fact<Vec<(KubeNode, Option<String>, Role)>> {
    let api: Api<Node> = Api::all(client.clone());
    let list = kube_list::list(&api, &ListParams::default())
        .await
        .map_err(|e| kube_list::error_text(&e))?;
    Ok(list
        .items
        .into_iter()
        .filter_map(|node| {
            let name = node.metadata.name.clone()?;
            let labels: BTreeMap<String, String> = node.metadata.labels.clone().unwrap_or_default();
            let status = node.status.as_ref();
            let ready = status
                .and_then(|s| s.conditions.as_ref())
                .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
            let ip = status
                .and_then(|s| s.addresses.as_ref())
                .and_then(|a| a.iter().find(|a| a.type_ == "InternalIP"))
                .map(|a| a.address.clone());
            let role = if labels.contains_key("node-role.kubernetes.io/control-plane") {
                Role::ControlPlane
            } else {
                Role::Worker
            };
            let kubelet_version = status
                .and_then(|s| s.node_info.as_ref())
                .map(|i| i.kubelet_version.clone())
                .unwrap_or_default();
            let unschedulable = node
                .spec
                .as_ref()
                .and_then(|s| s.unschedulable)
                .unwrap_or(false);
            Some((
                KubeNode {
                    name,
                    ready,
                    unschedulable,
                    kubelet_version,
                    labels,
                },
                ip,
                role,
            ))
        })
        .collect())
}

/// Nodes to plan for: the Kubernetes nodes at their InternalIP, else (no
/// Kubernetes) the etcd members, which are only the control plane
fn roster(
    kube_nodes: &Fact<Vec<(KubeNode, Option<String>, Role)>>,
    members: &Result<Vec<talos_rs::EtcdMemberInfo>, String>,
) -> Vec<(String, String, Role)> {
    let mut roster: Vec<(String, String, Role)> = match kube_nodes {
        Ok(nodes) => nodes
            .iter()
            .filter_map(|(n, ip, role)| Some((n.name.clone(), ip.clone()?, *role)))
            .collect(),
        Err(_) => members
            .iter()
            .flatten()
            .filter(|m| !m.is_learner)
            .filter_map(|m| Some((m.hostname.clone(), m.ip_address()?, Role::ControlPlane)))
            .collect(),
    };
    roster.sort_by(|a, b| a.0.cmp(&b.0));
    roster
}

async fn node_facts(
    talos: &TalosClient,
    context: &str,
    talosconfig: Option<&str>,
    name: String,
    ip: String,
    role: Role,
) -> NodeFacts {
    let client = talos.with_node(&ip);
    let (version, config, extensions, status) = tokio::join!(
        bounded(TALOS_TIMEOUT, client.version()),
        talos_rs::get_machine_config_for_node(Some(context), &ip, talosconfig),
        talos_rs::get_extensions_for_node(Some(context), &ip, talosconfig),
        talos_rs::get_machine_status_for_node(Some(context), &ip, talosconfig),
    );
    let version = version.and_then(|v| {
        v.into_iter()
            .next()
            .map(|v| v.version)
            .ok_or_else(|| "no version in the answer".to_string())
    });
    let install_image = config.map_err(|e| e.to_string()).and_then(|c| {
        c.install_image
            .ok_or_else(|| "the config names no installer image".to_string())
    });
    let schematic = extensions.map_err(|e| e.to_string()).map(|exts| {
        exts.into_iter()
            .find(|e| e.name == "schematic")
            .map(|e| e.version)
            .filter(|v| !v.is_empty())
    });
    let machine_ready = status.map_err(|e| e.to_string()).map(|s| {
        if s.stage == "running" && s.ready {
            Ok(())
        } else if s.unmet.is_empty() {
            Err(format!(
                "stage {}, {}",
                s.stage,
                if s.ready { "ready" } else { "not ready" }
            ))
        } else {
            Err(format!("stage {}, unmet: {}", s.stage, s.unmet.join(", ")))
        }
    });
    NodeFacts {
        name,
        ip,
        role,
        version,
        install_image,
        schematic,
        machine_ready,
    }
}

/// PDBs: on each node, pods a PDB holds with no way out
async fn pdbs(client: &Client, nodes: &[String]) -> Source {
    let health = bounded(kube_list_timeout(), k8s::check_pdb_health(client)).await?;
    let reads: Vec<_> = nodes
        .iter()
        .cloned()
        .map(|node| {
            let client = client.clone();
            async move {
                let preview =
                    bounded(kube_list_timeout(), k8s::drain_preview(&client, &node)).await;
                (node, preview)
            }
        })
        .collect();
    let previews = futures::stream::iter(reads)
        .buffered(NODE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let mut observed = Observed::default();
    for (node, preview) in previews {
        match preview {
            Ok(mut pods) => {
                k8s::with_pdbs(&mut pods, &health);
                observed.problems.extend(sources::pdbs(&node, &pods));
            }
            Err(e) => observed
                .unknown
                .push(Finding::new(Some(&node), format!("pods unreadable ({e})"))),
        }
    }
    Ok(Some(observed))
}

fn kube_list_timeout() -> Duration {
    talos9s_core::constants::K8S_REQUEST_TIMEOUT
}

async fn drbd(client: &Client, talos: &TalosClient, node_ips: &HashMap<String, String>) -> Source {
    let Some(mut volumes) = crate::linstor_volumes::fetch_volumes(client).await? else {
        return Ok(None);
    };
    crate::linstor_volumes::observe_drbd(talos, node_ips, &mut volumes).await;
    Ok(Some(sources::drbd(&volumes)))
}

async fn linstor(client: &Client) -> Source {
    match crate::linstor::fetch_linstor(client)
        .await
        .map_err(|e| kube_list::error_text(&e))?
    {
        None => Ok(None),
        Some(crate::linstor::LinstorStatus::Unreachable(e)) => {
            Err(format!("LINSTOR controller: {e}"))
        }
        Some(crate::linstor::LinstorStatus::Nodes(nodes)) => Ok(Some(sources::linstor(&nodes))),
    }
}

async fn zfs(client: &Client) -> Source {
    let volumes = crate::zfs::fetch_zfs_volumes(client)
        .await
        .map_err(|e| kube_list::error_text(&e))?;
    Ok(volumes.map(|v| sources::zfs(&v)))
}

async fn cnpg(client: &Client) -> Source {
    Ok(list_crd(client, CNPG_GROUP, "v1", "Cluster", "clusters")
        .await?
        .map(|clusters| sources::cnpg(&clusters)))
}

async fn tuppr(client: &Client) -> Source {
    let (talos, kubernetes) = tokio::join!(
        list_crd(
            client,
            TUPPR_GROUP,
            "v1alpha1",
            "TalosUpgrade",
            "talosupgrades"
        ),
        list_crd(
            client,
            TUPPR_GROUP,
            "v1alpha1",
            "KubernetesUpgrade",
            "kubernetesupgrades"
        ),
    );
    match (talos?, kubernetes?) {
        (None, None) => Ok(None),
        (talos, kubernetes) => Ok(Some(sources::tuppr(
            &talos.unwrap_or_default(),
            &kubernetes.unwrap_or_default(),
        ))),
    }
}

/// All objects of a custom kind as JSON, `None` when its CRD isn't there
async fn list_crd(
    client: &Client,
    group: &str,
    version: &str,
    kind: &str,
    plural: &str,
) -> Fact<Option<Vec<Value>>> {
    let gvk = GroupVersionKind::gvk(group, version, kind);
    let resource = ApiResource::from_gvk_with_plural(&gvk, plural);
    let api: Api<DynamicObject> = Api::all_with(client.clone(), &resource);
    match kube_list::list(&api, &ListParams::default()).await {
        Ok(list) => Ok(Some(
            list.items
                .iter()
                .filter_map(|o| serde_json::to_value(o).ok())
                .collect(),
        )),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(None),
        Err(e) => Err(kube_list::error_text(&e)),
    }
}

/// The holder of the talos9s upgrade Lease, `None` when it's free: absent,
/// no holder, or expired
async fn lease(client: &Client) -> Fact<Option<String>> {
    let api: Api<Lease> = Api::namespaced(client.clone(), LEASE_NAMESPACE);
    let lease = match kube_list::bounded(api.get_opt(LEASE_NAME)).await {
        Ok(None) => return Ok(None),
        Ok(Some(lease)) => lease,
        Err(e) => return Err(kube_list::error_text(&e)),
    };
    let Some(spec) = lease.spec else {
        return Ok(None);
    };
    let Some(holder) = spec.holder_identity.filter(|h| !h.is_empty()) else {
        return Ok(None);
    };
    let expired = match (
        spec.renew_time.or(spec.acquire_time),
        spec.lease_duration_seconds,
    ) {
        (Some(renewed), Some(secs)) => {
            renewed.0.as_second().saturating_add(i64::from(secs))
                < k8s_openapi::jiff::Timestamp::now().as_second()
        }
        _ => false,
    };
    Ok((!expired).then_some(holder))
}

/// The objects of each declarative check that runs in the plan
async fn objects(client: &Client, config: &UpgradeConfig) -> Vec<ObjectsFact> {
    let checks = config
        .checks
        .iter()
        .filter(|c| c.when.iter().any(|p| p.runs_in_plan()));
    futures::future::join_all(checks.map(|check| async move {
        ObjectsFact {
            check: check.name.clone(),
            objects: list_target(client, &check.target).await,
        }
    }))
    .await
}

/// The objects a check's target names, redacted (Secrets, secret-named
/// values) before any expression sees them
async fn list_target(client: &Client, target: &Target) -> Fact<Vec<Value>> {
    let (group, version) = match target.api_version.split_once('/') {
        Some((group, version)) => (group, version),
        None => ("", target.api_version.as_str()),
    };
    let gvk = GroupVersionKind::gvk(group, version, &target.kind);
    let (resource, caps) = kube_list::bounded(kube::discovery::pinned_kind(client, &gvk))
        .await
        .map_err(|e| {
            format!(
                "{} {}: {}",
                target.api_version,
                target.kind,
                kube_list::error_text(&e)
            )
        })?;
    let mut params = ListParams::default().limit(OBJECT_CAP);
    if let Some(selector) = &target.label_selector {
        params = params.labels(selector);
    }
    if let Some(name) = &target.object_name {
        params = params.fields(&format!("metadata.name={name}"));
    }
    let namespaced = caps.scope == kube::discovery::Scope::Namespaced;
    let apis: Vec<Api<DynamicObject>> = if namespaced && !target.namespaces.is_empty() {
        target
            .namespaces
            .iter()
            .map(|ns| Api::namespaced_with(client.clone(), ns, &resource))
            .collect()
    } else {
        vec![Api::all_with(client.clone(), &resource)]
    };
    let mut objects = Vec::new();
    for api in apis {
        let list = kube_list::list(&api, &params)
            .await
            .map_err(|e| kube_list::error_text(&e))?;
        objects.extend(
            list.items
                .iter()
                .filter_map(|o| serde_json::to_value(o).ok()),
        );
    }
    for o in &mut objects {
        talos9s_core::kubernetes::redact(&target.kind, o);
    }
    Ok(objects)
}

/// Each hook's program exists and is executable. Relative paths are from
/// the config file's directory; a bare name is looked up in `PATH`.
fn hooks(config: &UpgradeConfig, dir: Option<&Path>) -> Vec<(String, Fact<()>)> {
    config
        .hooks
        .iter()
        .map(|hook| {
            let program = hook.run.first().map(String::as_str).unwrap_or_default();
            (hook.name.clone(), program_ok(program, dir))
        })
        .collect()
}

fn program_ok(program: &str, dir: Option<&Path>) -> Fact<()> {
    let candidates: Vec<PathBuf> = if program.contains('/') {
        let path = Path::new(program);
        vec![match dir {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        }]
    } else {
        std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join(program))
                    .collect()
            })
            .unwrap_or_default()
    };
    let found = candidates.iter().find(|p| p.is_file());
    let Some(path) = found else {
        return Err(format!("`{program}` not found"));
    };
    if is_executable(path) {
        Ok(())
    } else {
        Err(format!("`{}` isn't executable", path.display()))
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_programs_are_found_relative_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hooks").join("check.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        assert!(
            program_ok("hooks/check.sh", Some(dir.path()))
                .unwrap_err()
                .contains("executable")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(program_ok("hooks/check.sh", Some(dir.path())), Ok(()));
        assert!(
            program_ok("hooks/missing.sh", Some(dir.path()))
                .unwrap_err()
                .contains("not found")
        );
        assert_eq!(program_ok("sh", None), Ok(()));
    }
}
