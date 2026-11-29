//! What each source says about upgrading now, reduced to the findings a
//! plan judges (`talos9s_core::upgrade::plan::Observed`)
//!
//! The gate is stricter than the views: a resync that the Storage view
//! shows as a warning blocks an upgrade, because rebooting a node while it
//! resyncs takes away a replica that's needed. Capacity doesn't block.

use std::collections::BTreeMap;

use serde_json::Value;
use talos9s_core::upgrade::plan::{Finding, Observed};

use crate::components::diagnostics::k8s::{PdbHold, PodImpact};
use crate::linstor::LinstorNode;
use crate::linstor_volumes::LinstorVolume;
use crate::zfs::ZfsVolume;

/// DRBD: every replica UpToDate and connected, no resync, no StandAlone
/// link, no out-of-sync bits toward the Primary (LINBIT/drbd#153), no
/// suspended I/O. A replica whose kernel state couldn't be read is unknown.
pub fn drbd(volumes: &[LinstorVolume]) -> Observed {
    let mut problems: Vec<Finding> = Vec::new();
    let mut unreadable: BTreeMap<String, usize> = BTreeMap::new();
    let mut push = |node: &str, text: String| {
        let finding = Finding::new(Some(node), text);
        if !problems.contains(&finding) {
            problems.push(finding);
        }
    };
    for volume in volumes.iter().filter(|v| !v.deleting) {
        let name = volume.pvc.as_deref().unwrap_or(&volume.resource);
        let primary = volume.primary().map(|r| r.node.as_str());
        for r in volume.replicas.iter().filter(|r| r.drbd_layer) {
            let node = r.node.as_str();
            if !r.diskless && r.disk_state != "UpToDate" {
                match r.disk_state.as_str() {
                    "" | "Unknown" | "DUnknown" => {
                        *unreadable.entry(r.node.clone()).or_default() += 1;
                    }
                    state => push(node, format!("{name}: disk {state}")),
                }
            }
            for p in &r.peers {
                let observed = r.observed(&p.peer);
                let cs = observed.and_then(|o| o.cs.as_deref());
                if p.message.contains("StandAlone") || cs == Some("StandAlone") {
                    push(node, format!("{name}: StandAlone toward {}", p.peer));
                } else if !p.connected {
                    push(
                        node,
                        format!("{name}: not connected to {} ({})", p.peer, p.message),
                    );
                } else if let Some(rep) = p.replication.as_deref().filter(|r| *r != "Established") {
                    push(node, format!("{name} → {}: {rep}", p.peer));
                }
                if let Some(sync) = observed.and_then(|o| o.sync.as_ref()) {
                    push(node, format!("{name} → {}: {}", p.peer, sync.describe()));
                }
                if primary == Some(p.peer.as_str())
                    && let Some(oos) = observed
                        .and_then(super::super::linstor_volumes::PeerObserved::out_of_sync_kib)
                {
                    push(
                        node,
                        format!(
                            "{name}: {} out of sync toward the Primary {} (LINBIT/drbd#153)",
                            talos9s_core::format_kib(oos),
                            p.peer
                        ),
                    );
                }
            }
            match &r.drbd {
                None => *unreadable.entry(r.node.clone()).or_default() += 1,
                Some(o) if o.io_suspended == Some(true) => {
                    push(node, format!("{name}: I/O suspended"));
                }
                Some(_) => {}
            }
        }
    }
    Observed {
        problems,
        unknown: unreadable
            .into_iter()
            .map(|(node, n)| {
                Finding::new(
                    Some(&node),
                    format!("DRBD state of {n} replica(s) unreadable"),
                )
            })
            .collect(),
    }
}

/// LINSTOR: every satellite online and unflagged
pub fn linstor(nodes: &[LinstorNode]) -> Observed {
    Observed {
        problems: nodes
            .iter()
            .filter(|n| !n.is_online())
            .map(|n| {
                let flags = if n.flags.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", n.flags.join(", "))
                };
                Finding::new(Some(&n.name), format!("satellite {}{flags}", n.state))
            })
            .collect(),
        unknown: Vec::new(),
    }
}

/// ZFS LocalPV: every volume Ready. A volume without a status yet is new,
/// not broken; pool health isn't in the API (ZFSNode has capacity only).
pub fn zfs(volumes: &[ZfsVolume]) -> Observed {
    Observed {
        problems: volumes
            .iter()
            .filter(|v| !matches!(v.state.as_str(), "Ready" | "Unknown" | ""))
            .map(|v| {
                let name = v.pvc.as_deref().unwrap_or(&v.name);
                Finding::new(Some(&v.node), format!("{name}: volume {}", v.state))
            })
            .collect(),
        unknown: Vec::new(),
    }
}

/// CloudNativePG: every Cluster has all instances ready; hibernated ones
/// are exempt
pub fn cnpg(clusters: &[Value]) -> Observed {
    let mut observed = Observed::default();
    for c in clusters {
        let name = object_name(c);
        let hibernated = c
            .pointer("/metadata/annotations/cnpg.io~1hibernation")
            .and_then(Value::as_str)
            == Some("on");
        if hibernated {
            continue;
        }
        let wanted = c.pointer("/spec/instances").and_then(Value::as_u64);
        let ready = c
            .pointer("/status/readyInstances")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        match wanted {
            None => observed
                .unknown
                .push(Finding::new(None, format!("{name}: no spec.instances"))),
            Some(wanted) if ready < wanted => {
                let phase = c
                    .pointer("/status/phase")
                    .and_then(Value::as_str)
                    .unwrap_or("no phase");
                observed.problems.push(Finding::new(
                    None,
                    format!("{name}: {ready}/{wanted} ready ({phase})"),
                ));
            }
            Some(_) => {}
        }
    }
    observed
}

/// tuppr phases in which an upgrade is running
const TUPPR_ACTIVE: &[&str] = &[
    "HealthChecking",
    "PreHook",
    "Draining",
    "Upgrading",
    "Rebooting",
    "PostHook",
];

/// The annotation that tells tuppr to leave an upgrade object alone
pub const TUPPR_SUSPEND: &str = "tuppr.home-operations.com/suspend";

/// tuppr: every `TalosUpgrade` is suspended, and no unsuspended
/// `KubernetesUpgrade` runs. An armed `TalosUpgrade` could start a roll in
/// the middle of this one, or act on the nodes it upgraded.
pub fn tuppr(talos: &[Value], kubernetes: &[Value]) -> Observed {
    fn phase(o: &Value) -> &str {
        o.pointer("/status/phase")
            .and_then(Value::as_str)
            .unwrap_or("")
    }
    let armed = |o: &&Value| {
        o.pointer("/metadata/annotations")
            .and_then(|a| a.get(TUPPR_SUSPEND))
            .and_then(Value::as_str)
            != Some("true")
    };
    let mut problems: Vec<Finding> = talos
        .iter()
        .filter(armed)
        .map(|o| {
            let version = o
                .pointer("/spec/talos/version")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let state = match phase(o) {
                "" => "no phase".to_string(),
                p if TUPPR_ACTIVE.contains(&p) => format!("running, {p}"),
                p => p.to_string(),
            };
            Finding::new(
                None,
                format!(
                    "TalosUpgrade {} not suspended (to {version}, {state}): annotate it {TUPPR_SUSPEND}=true",
                    object_name(o)
                ),
            )
        })
        .collect();
    problems.extend(
        kubernetes
            .iter()
            .filter(armed)
            .filter(|o| TUPPR_ACTIVE.contains(&phase(o)))
            .map(|o| {
                Finding::new(
                    None,
                    format!(
                        "KubernetesUpgrade {} running ({})",
                        object_name(o),
                        phase(o)
                    ),
                )
            }),
    );
    Observed {
        problems,
        unknown: Vec::new(),
    }
}

/// PDBs on one node: pods a PDB holds with no way out. A CloudNativePG
/// primary with replicas isn't one: the operator switches over once the
/// node is cordoned (`PdbHold::Switchover`).
pub fn pdbs(node: &str, pods: &[PodImpact]) -> Vec<Finding> {
    pods.iter()
        .filter_map(|p| match &p.pdb {
            Some(PdbHold::Pdb(pdb)) => Some(format!("{}: PDB {pdb} allows no disruption", p.pod)),
            Some(PdbHold::SingleInstance(c)) => Some(format!(
                "{}: CloudNativePG cluster {c} has one instance, its PDB never lets it go",
                p.pod
            )),
            Some(PdbHold::Switchover(_)) | None => None,
        })
        .map(|text| Finding::new(Some(node), text))
        .collect()
}

fn object_name(o: &Value) -> String {
    let field = |k: &str| o.pointer(&format!("/metadata/{k}")).and_then(Value::as_str);
    match (field("namespace"), field("name")) {
        (Some(ns), Some(name)) => format!("{ns}/{name}"),
        (None, Some(name)) => name.to_string(),
        _ => "(unnamed)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linstor_volumes::{DrbdObserved, PeerLink, PeerObserved, Replica, SyncProgress};
    use serde_json::json;

    fn replica(node: &str, peer: &str, primary: bool) -> Replica {
        let mut observed = DrbdObserved::default();
        observed.peers.insert(
            peer.to_string(),
            PeerObserved {
                cs: Some("Established".to_string()),
                oos_kib: Some(0),
                ..PeerObserved::default()
            },
        );
        Replica {
            node: node.to_string(),
            drbd_layer: true,
            in_use: primary,
            diskless: false,
            disk_state: "UpToDate".to_string(),
            minor: Some(1000),
            peers: vec![PeerLink {
                peer: peer.to_string(),
                connected: true,
                message: "Connected".to_string(),
                replication: Some("Established".to_string()),
            }],
            drbd: Some(observed),
        }
    }

    fn volume(replicas: Vec<Replica>) -> LinstorVolume {
        LinstorVolume {
            resource: "pvc-1".to_string(),
            pvc: Some("db/data".to_string()),
            replicas,
            ..LinstorVolume::default()
        }
    }

    #[test]
    fn healthy_drbd_passes() {
        let v = volume(vec![
            replica("lab1", "lab2", true),
            replica("lab2", "lab1", false),
        ]);
        assert_eq!(drbd(&[v]), Observed::default());
    }

    #[test]
    fn resync_blocks() {
        let mut secondary = replica("lab2", "lab1", false);
        secondary.disk_state = "Inconsistent".to_string();
        secondary.peers[0].replication = Some("SyncTarget".to_string());
        if let Some(o) = secondary
            .drbd
            .as_mut()
            .and_then(|d| d.peers.get_mut("lab1"))
        {
            o.sync = Some(SyncProgress {
                percent: 40.0,
                finish_secs: Some(120),
                ..SyncProgress::default()
            });
        }
        let found = drbd(&[volume(vec![replica("lab1", "lab2", true), secondary])]);
        let texts: Vec<&str> = found.problems.iter().map(|f| f.text.as_str()).collect();
        assert!(texts.contains(&"db/data: disk Inconsistent"), "{texts:?}");
        assert!(texts.contains(&"db/data → lab1: SyncTarget"), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("db/data → lab1: resync 40.0%")),
            "{texts:?}"
        );
    }

    /// The 2026-10-17 shape: LINSTOR says all UpToDate, the kernel has
    /// out-of-sync bits on the Secondary toward the Primary
    #[test]
    fn out_of_sync_toward_the_primary_blocks() {
        let mut secondary = replica("lab2", "lab1", false);
        if let Some(o) = secondary
            .drbd
            .as_mut()
            .and_then(|d| d.peers.get_mut("lab1"))
        {
            o.oos_kib = Some(4096);
        }
        let found = drbd(&[volume(vec![replica("lab1", "lab2", true), secondary])]);
        assert_eq!(found.problems.len(), 1);
        assert!(found.problems[0].text.contains("drbd#153"));
        assert_eq!(found.problems[0].node.as_deref(), Some("lab2"));
    }

    /// The 2026-10-31 shape: a StandAlone link after a split-brain
    #[test]
    fn standalone_blocks() {
        let mut a = replica("lab1", "lab2", true);
        a.peers[0].connected = false;
        a.peers[0].message = "StandAlone".to_string();
        let found = drbd(&[volume(vec![a, replica("lab2", "lab1", false)])]);
        assert_eq!(found.problems[0].text, "db/data: StandAlone toward lab2");
    }

    #[test]
    fn unreadable_kernel_state_is_unknown_not_a_problem() {
        let mut b = replica("lab2", "lab1", false);
        b.drbd = None;
        b.disk_state = String::new();
        let found = drbd(&[volume(vec![replica("lab1", "lab2", true), b])]);
        assert!(found.problems.is_empty(), "{found:?}");
        assert_eq!(
            found.unknown[0].text,
            "DRBD state of 2 replica(s) unreadable"
        );
    }

    #[test]
    fn cnpg_clusters() {
        let cluster = |name: &str, ready: u64, hibernated: bool| {
            let annotations = if hibernated {
                json!({"cnpg.io/hibernation": "on"})
            } else {
                json!({})
            };
            json!({"metadata": {"namespace": "db", "name": name, "annotations": annotations},
                   "spec": {"instances": 3}, "status": {"readyInstances": ready, "phase": "Cluster in healthy state"}})
        };
        let found = cnpg(&[
            cluster("a", 3, false),
            cluster("b", 2, false),
            cluster("c", 0, true),
        ]);
        assert_eq!(found.problems.len(), 1);
        assert!(found.problems[0].text.starts_with("db/b: 2/3 ready"));
    }

    #[test]
    fn tuppr_objects() {
        let talos = json!({"metadata": {"name": "talos"}, "spec": {"talos": {"version": "v1.13.4"}}, "status": {"phase": "Completed"}});
        let k8s_done =
            json!({"metadata": {"name": "kubernetes"}, "status": {"phase": "Completed"}});
        let k8s_running =
            json!({"metadata": {"name": "kubernetes"}, "status": {"phase": "Upgrading"}});
        assert_eq!(
            tuppr(&[], std::slice::from_ref(&k8s_done)),
            Observed::default()
        );
        assert_eq!(tuppr(&[], &[k8s_running]).problems.len(), 1);
        let found = tuppr(std::slice::from_ref(&talos), &[k8s_done]);
        assert!(found.problems[0].text.contains("to v1.13.4, Completed"));

        // Suspended objects are tuppr's promise to stay out of the way
        let suspend = |mut o: Value| {
            o["metadata"]["annotations"] = json!({TUPPR_SUSPEND: "true"});
            o
        };
        let k8s_running =
            json!({"metadata": {"name": "kubernetes"}, "status": {"phase": "Upgrading"}});
        assert_eq!(
            tuppr(&[suspend(talos)], &[suspend(k8s_running)]),
            Observed::default()
        );
    }
}
