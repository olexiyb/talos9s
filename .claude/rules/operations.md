---
paths:
  - "crates/talos9s-tui/src/audit.rs"
  - "crates/talos9s-tui/src/operations.rs"
  - "crates/talos9s-tui/src/components/operations.rs"
  - "crates/talos9s-core/src/operations.rs"
  - "crates/talos9s-tui/src/components/lifecycle.rs"
  - "crates/talos9s-tui/src/components/wizard.rs"
  - "crates/talos9s-tui/src/components/diagnostics/k8s.rs"
---

# Operations: cordon, drain, reboot, shutdown, upgrade, apply

What talos9s changes on a cluster, and the guards each change needs.

- **Confirm with `y`/`n`** in a dialog naming the target, never with the
  key that opened it or a second Enter: a double press must do nothing.
- **Audit** start, success and failure (`audit::audit_start` …). Entries
  are one line, details escaped (a newline would forge an entry). Check
  the logger is initialized: it once had no caller and nothing was logged.
- **Reboot safety** from `talos9s_core::etcd::EtcdQuorum`: members already
  down count, a failed status call is unknown (never "all healthy"),
  learners don't vote. Rolling reboots check it before each control-plane
  node; decide control plane by role, not by "has an etcd service".
- **Waiting for a node:** it's back when Ready with a new boot ID (or a
  Ready transition after the reboot started), not when a stale Ready=True
  is seen before it went down.
- **Drain** like kubectl (`select_pods_to_evict`): skip mirror pods;
  DaemonSet pods are skipped with `ignore_daemonsets`, otherwise they stop
  the drain (never evicted: their controller recreates them at once). Pods
  with no controller owner (any kind, operators count) stop it unless
  `force`; emptyDir pods unless `delete_emptydir_data`. Finished pods never
  stop it. The blockers are checked before cordoning (`drain_blockers`) and
  again in the drain. The grace period goes into the eviction; the timeout
  is for the whole drain of a node, PDB refusals retry until it, then the
  drain fails naming the pods left.
- **Drain options** are picked in the start dialog
  (`components/drain_options.rs`), a confirmation over the whole view with
  a table of every pod's `Fate` (`PodImpact::fate`, from `SafetyInfo::drain`:
  `drain_preview` on every checked node; unknown when unread, never "none").
  `fate` and `select_pods_to_evict` must agree (`fate_agrees_with_the_drain`). Saved per context in `state.yaml` (`DrainState`),
  never `force`.
- **Upgrade** (one node, `plans/upgrades.md`): starts only on a plan that
  lets the node roll (`Plan::node_target`; failed or unknown stops it), in
  the dialog and again in the run. Pull and write don't disturb the node;
  from the write on, a stop that didn't reboot says the new version boots
  at the next reboot. Done means Ready, the target version reported and,
  on the control plane, etcd healthy; otherwise the node stays cordoned.
  The typed version is text input in a dialog answered with `y`/`n`: while
  it is typed, letters go to the field.
- **Fixes are not operations:** diagnostic fixes and storage remedies are
  shown and copied, never run (`CLAUDE.md`).
- Live tests open these dialogs and cancel with `n`; never confirm one.
- **One engine** (`crate::operations`): cordon,
  uncordon, drain, reboot, shutdown and upgrade on one node or node by node
  (shutdown and upgrade: one node), run in
  the app's `Runs` registry (one per context) so they outlive the view.
  Every step is a line in the run file (masked, flushed); a failure after
  cordoning uncordons again, but only a node this run cordoned (one
  cordoned before stays so, a reboot's end too); cancel acts between
  steps, never inside one.
- **Which nodes can run what:** `operations::blocked` from `NodeFacts`
  (Talos probe, Kubernetes node, pods). Unknown never blocks (no false
  positives); cordon and drain go through Kubernetes, so a dead node can
  be cordoned and drained.
- **Quitting** waits for running operations: a second `Ctrl+C` within
  `QUIT_ANYWAY` quits anyway, and the run shows as interrupted.
- **Run files** (`~/.talos9s/operations/`, 0600): a JSON header, the
  output lines (masked, flushed per line), a JSON end line; no end line
  on the next start shows the run as interrupted. Never deleted
  automatically, only with `D`. The design history is in git
  (`plans/operations.md`, removed once built).
- **CloudNativePG**: a primary's `<cluster>-primary` PDB allows 0 on
  purpose; the operator switches over once the node is cordoned, so a
  primary with replicas isn't a blocker (`PdbHold`). Only a one-instance
  cluster blocks.
