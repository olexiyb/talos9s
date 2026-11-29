---
paths:
  - "crates/talos9s-core/**"
---

# talos9s-core

Pure logic used by the TUI, with no I/O: no network, filesystem, terminal or
async runtime calls. Everything here has unit tests (doc tests for public
helpers).

| Module | Holds |
|--------|-------|
| `indicators` | `HealthIndicator`, `HasHealth`, `QuorumState`, `SafetyStatus` |
| `async_state` | `AsyncState<T>`: loading, data, error, retry, auto-refresh timing |
| `formatting` | `format_bytes`, `format_kib` (storage, KiB/GiB), `format_eta`, `format_duration_human`, `truncate_string`, `pluralize` |
| `selection` | `SelectableList<T>`, `VisualSelection` (anchor + cursor, for `V`/`y`) |
| `errors` | `format_talos_error`: user-facing error text |
| `namespaces` | namespace warp (`W`): a set of names and `prefix*`es (`matches`), stored comma-joined, recent warps (`push_recent`), picker entries |
| `network` | port → service names, `cidr_contains`, route table and resolv.conf formatting |
| `diagnostics` | `CheckStatus`, `CniType`, `CniInfo`, `PodHealthInfo` |
| `constants` | thresholds, CRD lists, refresh intervals |
| `convert` | saturating numeric conversions (`to_u16`, `float_to_u64`, …) instead of `as`; `parse_quantity` (Kubernetes quantities) |
| `etcd` | `EtcdQuorum`: quorum and whether a node can go down |
| `logparse` | log line timestamp, level and message; JSON and logfmt lines as text (`JsonLine`); search match ranges |
| `stats` | `most_common`, `used_of_total`, `used_pct`, `gib` |
| `version` | `is_newer`, `check_due` (update check) |
| `pod_logs` | which containers' logs to read for a workload, pod or container (`log_sources`), merging timestamped lines (`merge_logs`) |
| `kubernetes` | any object's status (`status`, `is_problem`), Flux and Argo CD details (`flux_info`), search (`Query`), redaction (`redact`), the cross-cluster YAML diff (`for_compare`, `diff_lines`), `printable`, kinds across clusters (`merge_kinds`) |
| `upgrade` | Talos upgrade plans (`plans/upgrades.md`): `path` (version support table, upgrade path), `image` (installer images, schematics, registry challenges), `order`, `config` (the upgrade config file), `cel` (declarative checks), `plan` (facts in, `Plan` with Pass/Fail/Unknown checks out) |
| `workloads` | workload and pod health (`PodFacts::issue`, `pod_health`), pod → workload (`pod_workload`, `place_pods`, `pod_owner`), the nodes of failures, the Workloads rows (`list_rows`, `pod_rows` + `PodSort`, `focus_rows`) and summary; detail pane helpers (`workload_pods`, `state_text`, `latest_event`, copied commands) |

If logic in the TUI can be tested without a terminal or a cluster, it belongs
here.

Bugs that showed up here before:

- Slicing a `&str` at a byte offset found in another string (a lowercased
  copy, a fixed `[..77]`) panics on non-ASCII. Cut at char boundaries or
  match char-wise; `clippy::string_slice` warns, and an `allow` needs a
  comment saying why each index is a boundary.
- Counters go backwards (reboot, PID reuse, `available > total`): use
  saturating math and clamp percentages to 0-100.
- Dates: jiff (`Timestamp`, `SignedDuration`, `civil` for dates without
  a zone), never chrono (unmaintained; only cel still uses it, and its
  timestamps are built through cel's own `timestamp()`) or hand-rolled
  month tables. Keep offsets, and give invalid or zero dates a key that
  sorts below real ones.
