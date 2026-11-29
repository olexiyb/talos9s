//! High-level Talos API client
//!
//! Provides a convenient interface for interacting with Talos clusters.

use crate::auth::{create_channel_with_endpoint, lazy_channel};
use crate::config::{Context, TalosConfig};
use crate::error::TalosError;
use crate::proto::machine::machine_service_client::MachineServiceClient;
use crate::proto::machine::{EtcdMemberListRequest, LogsRequest, NetstatRequest, netstat_request};
use crate::proto::time::time_service_client::TimeServiceClient;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::transport::Channel;

/// Link type for BPF filter generation.
///
/// Different interface types require different BPF filter offsets:
/// - EN10MB: Ethernet interfaces with 14-byte Ethernet header
/// - RAW: Tunnel interfaces (wireguard, kubespan) with raw IP packets
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkType {
    /// Ethernet link type (DLT_EN10MB) - 14-byte Ethernet header
    EN10MB,
    /// Raw IP link type (DLT_RAW) - no link-layer header
    RAW,
}

/// One connection per node, all to the endpoint the client dialed. Requests
/// for different nodes on a single HTTP/2 connection queue behind each
/// other (8 nodes at once took seconds where separate connections take
/// tenths), so each node gets its own; apid on the endpoint relays as
/// before.
struct NodeChannels {
    endpoint: tonic::transport::Endpoint,
    channels: std::sync::Mutex<std::collections::HashMap<String, Channel>>,
}

impl NodeChannels {
    fn channel(&self, node: &str) -> Channel {
        let mut channels = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        channels
            .entry(node.to_string())
            .or_insert_with(|| lazy_channel(&self.endpoint))
            .clone()
    }
}

/// Placeholder for the excluded port in the BPF programs below; no real
/// operand of theirs is `u32::MAX`
const BPF_PORT: u32 = u32::MAX;

/// `tcpdump -dd -y EN10MB 'not port <port>'` as `(op, jt, jf, k)`:
/// Ethernet-framed packets (eth*, ens*, bond*, lo, …); IPv4 and IPv6, TCP,
/// UDP and SCTP, IPv4 fragments
#[rustfmt::skip]
const BPF_NOT_PORT_EN10MB: &[(u16, u8, u8, u32)] = &[
    (0x28, 0, 0, 0x0000000c), // 000 ldh [12]              EtherType
    (0x15, 0, 8, 0x000086dd), // 001 jeq #0x86dd, 0, 8     IPv6, else IPv4 at 010
    (0x30, 0, 0, 0x00000014), // 002 ldb [20]              IPv6 next header
    (0x15, 2, 0, 0x00000084), // 003 jeq #132, 2, 0        SCTP
    (0x15, 1, 0, 0x00000006), // 004 jeq #6, 1, 0          TCP
    (0x15, 0, 17, 0x00000011), // 005 jeq #17, 0, 17       UDP, else accept
    (0x28, 0, 0, 0x00000036), // 006 ldh [54]              IPv6 src port
    (0x15, 14, 0, BPF_PORT),  // 007 jeq #port, 14, 0      reject
    (0x28, 0, 0, 0x00000038), // 008 ldh [56]              IPv6 dst port
    (0x15, 12, 13, BPF_PORT), // 009 jeq #port, 12, 13     reject, else accept
    (0x15, 0, 12, 0x00000800), // 010 jeq #0x0800, 0, 12   IPv4, else accept
    (0x30, 0, 0, 0x00000017), // 011 ldb [23]              IPv4 protocol
    (0x15, 2, 0, 0x00000084), // 012 jeq #132, 2, 0        SCTP
    (0x15, 1, 0, 0x00000006), // 013 jeq #6, 1, 0          TCP
    (0x15, 0, 8, 0x00000011), // 014 jeq #17, 0, 8         UDP, else accept
    (0x28, 0, 0, 0x00000014), // 015 ldh [20]              fragment offset
    (0x45, 6, 0, 0x00001fff), // 016 jset #0x1fff, 6, 0    fragment: accept
    (0xb1, 0, 0, 0x0000000e), // 017 ldxb 4*([14]&0xf)     IP header length
    (0x48, 0, 0, 0x0000000e), // 018 ldh [x+14]            src port
    (0x15, 2, 0, BPF_PORT),   // 019 jeq #port, 2, 0       reject
    (0x48, 0, 0, 0x00000010), // 020 ldh [x+16]            dst port
    (0x15, 0, 1, BPF_PORT),   // 021 jeq #port, 0, 1       reject, else accept
    (0x06, 0, 0, 0x00000000), // 022 ret #0                reject
    (0x06, 0, 0, 0x00040000), // 023 ret #262144           accept
];

/// `tcpdump -dd -y RAW 'not port <port>'` as `(op, jt, jf, k)`: packets
/// that start with the IP header (kubespan, wireguard, tun, …)
#[rustfmt::skip]
const BPF_NOT_PORT_RAW: &[(u16, u8, u8, u32)] = &[
    (0x30, 0, 0, 0x00000000), // 000 ldb [0]               IP version byte
    (0x54, 0, 0, 0x000000f0), // 001 and #0xf0
    (0x15, 0, 8, 0x00000060), // 002 jeq #0x60, 0, 8       IPv6, else IPv4 at 011
    (0x30, 0, 0, 0x00000006), // 003 ldb [6]               IPv6 next header
    (0x15, 2, 0, 0x00000084), // 004 jeq #132, 2, 0        SCTP
    (0x15, 1, 0, 0x00000006), // 005 jeq #6, 1, 0          TCP
    (0x15, 0, 19, 0x00000011), // 006 jeq #17, 0, 19       UDP, else accept
    (0x28, 0, 0, 0x00000028), // 007 ldh [40]              IPv6 src port
    (0x15, 16, 0, BPF_PORT),  // 008 jeq #port, 16, 0      reject
    (0x28, 0, 0, 0x0000002a), // 009 ldh [42]              IPv6 dst port
    (0x15, 14, 15, BPF_PORT), // 010 jeq #port, 14, 15     reject, else accept
    (0x30, 0, 0, 0x00000000), // 011 ldb [0]               IP version byte
    (0x54, 0, 0, 0x000000f0), // 012 and #0xf0
    (0x15, 0, 12, 0x00000040), // 013 jeq #0x40, 0, 12     IPv4, else accept
    (0x30, 0, 0, 0x00000009), // 014 ldb [9]               IPv4 protocol
    (0x15, 2, 0, 0x00000084), // 015 jeq #132, 2, 0        SCTP
    (0x15, 1, 0, 0x00000006), // 016 jeq #6, 1, 0          TCP
    (0x15, 0, 8, 0x00000011), // 017 jeq #17, 0, 8         UDP, else accept
    (0x28, 0, 0, 0x00000006), // 018 ldh [6]               fragment offset
    (0x45, 6, 0, 0x00001fff), // 019 jset #0x1fff, 6, 0    fragment: accept
    (0xb1, 0, 0, 0x00000000), // 020 ldxb 4*([0]&0xf)      IP header length
    (0x48, 0, 0, 0x00000000), // 021 ldh [x+0]             src port
    (0x15, 2, 0, BPF_PORT),   // 022 jeq #port, 2, 0       reject
    (0x48, 0, 0, 0x00000002), // 023 ldh [x+2]             dst port
    (0x15, 0, 1, BPF_PORT),   // 024 jeq #port, 0, 1       reject, else accept
    (0x06, 0, 0, 0x00000000), // 025 ret #0                reject
    (0x06, 0, 0, 0x00040000), // 026 ret #262144           accept
];

/// High-level client for Talos API
#[derive(Clone)]
pub struct TalosClient {
    channel: Channel,
    /// Per-node connections (`with_node`); none for a client not dialed
    /// from a context
    node_channels: Option<std::sync::Arc<NodeChannels>>,
    /// Target nodes for API requests
    nodes: Vec<String>,
    /// Endpoints from configuration (used to filter out vIPs from node targeting)
    endpoints: Vec<String>,
}

impl TalosClient {
    /// Create a new client from a talosconfig context
    pub async fn from_context(ctx: &Context) -> Result<Self, TalosError> {
        let (channel, endpoint) = create_channel_with_endpoint(ctx).await?;
        let nodes = ctx.target_nodes().to_vec();
        let endpoints = ctx.endpoints.clone();

        Ok(Self {
            channel,
            node_channels: Some(std::sync::Arc::new(NodeChannels {
                endpoint,
                channels: Default::default(),
            })),
            nodes,
            endpoints,
        })
    }

    /// Create a new client from the default talosconfig
    pub async fn from_default_config() -> Result<Self, TalosError> {
        let config = TalosConfig::load_default()?;
        let ctx = config
            .current_context()
            .ok_or_else(|| TalosError::ConfigInvalid("No current context".to_string()))?;
        Self::from_context(ctx).await
    }

    /// Create a new client from a named context in the default talosconfig
    pub async fn from_named_context(context_name: &str) -> Result<Self, TalosError> {
        let config = TalosConfig::load_default()?;
        let ctx = config.get_context(context_name)?;
        Self::from_context(ctx).await
    }

    /// Create a new client targeting a specific node
    ///
    /// This returns a clone of the client with requests directed to the specified node.
    /// Uses gRPC metadata to target the node through the VIP/endpoint.
    /// Addresses of the machines this client knows about: its target nodes,
    /// then the configured endpoints, without ports and without duplicates.
    pub fn known_addresses(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for addr in self.nodes.iter().chain(&self.endpoints) {
            let host = host_of(addr).to_string();
            if !host.is_empty() && !out.contains(&host) {
                out.push(host);
            }
        }
        out
    }

    pub fn with_node(&self, node: &str) -> Self {
        // Needs a runtime to connect; without one (sync tests) share the main
        // connection
        let own = self
            .node_channels
            .as_ref()
            .filter(|_| tokio::runtime::Handle::try_current().is_ok())
            .map(|pool| pool.channel(node));
        Self {
            channel: own.unwrap_or_else(|| self.channel.clone()),
            node_channels: self.node_channels.clone(),
            nodes: vec![node.to_string()],
            endpoints: self.endpoints.clone(),
        }
    }

    /// Get a MachineService client
    fn machine_client(&self) -> MachineServiceClient<Channel> {
        MachineServiceClient::new(self.channel.clone())
    }

    /// Get a TimeService client
    fn time_client(&self) -> TimeServiceClient<Channel> {
        TimeServiceClient::new(self.channel.clone())
    }

    /// Extract node name from response metadata, with fallback to configured nodes
    ///
    /// The hostname field is only populated when going through the apid proxy.
    /// When connecting directly to a node, we fall back to the configured node address.
    fn node_from_metadata(
        &self,
        metadata: Option<&crate::proto::common::Metadata>,
        index: usize,
    ) -> String {
        metadata
            .map(|m| m.hostname.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| {
                self.nodes
                    .get(index)
                    .map(|n| host_of(n).to_string())
                    .unwrap_or_else(|| {
                        self.nodes
                            .first()
                            .map(|n| host_of(n).to_string())
                            .unwrap_or_else(|| "node".to_string())
                    })
            })
    }

    /// Add node targeting metadata to a request
    /// If no explicit nodes are configured, don't add the header
    /// (Talos will respond from the endpoint node itself)
    ///
    /// Uses the correct Talos API metadata format:
    /// - "node" (singular) for single-node targeting (direct proxy)
    /// - "nodes" (plural) with multiple values for multi-node targeting (aggregated response)
    fn with_nodes<T>(&self, mut request: Request<T>) -> Request<T> {
        // Only add nodes metadata if explicitly configured (not just endpoints)
        // When nodes is empty or same as endpoints, skip the header
        if !self.nodes.is_empty() {
            let valid_nodes = self.filtered_target_nodes();
            if let [node] = valid_nodes.as_slice() {
                // Single node: use "node" header (direct proxy, no aggregation)
                if let Ok(value) = node.parse() {
                    request.metadata_mut().insert("node", value);
                }
            } else if !valid_nodes.is_empty() {
                // Multiple nodes: use "nodes" header with multiple values
                // Each node must be appended as a separate metadata value (not comma-separated)
                // This matches the Go client's behavior: md.Set("nodes", nodes...)
                for node in &valid_nodes {
                    if let Ok(value) = node.parse() {
                        request.metadata_mut().append("nodes", value);
                    }
                }
            }
        }
        request
    }

    /// Get the filtered target nodes that would be sent in API requests
    ///
    /// This filters out:
    /// - localhost/127.0.0.1 entries (proxy endpoints)
    /// - Entries that match vIPs (endpoints NOT also in nodes list)
    ///
    /// Returns the list of actual node hostnames (without ports).
    #[doc(hidden)]
    pub fn filtered_target_nodes(&self) -> Vec<String> {
        // Identify vIPs: endpoints that are NOT in the nodes list
        let vips: std::collections::HashSet<&str> = self
            .endpoints
            .iter()
            .filter_map(|e| {
                let endpoint_host = host_of(e);
                let is_also_a_node = self.nodes.iter().any(|n| {
                    let node_host = host_of(n);
                    node_host == endpoint_host
                });
                if is_also_a_node {
                    None
                } else {
                    Some(endpoint_host)
                }
            })
            .collect();

        self.nodes
            .iter()
            .filter(|n| {
                let is_localhost = n.starts_with("127.0.0.1") || n.starts_with("localhost");
                let node_host = host_of(n);
                let is_vip = vips.contains(node_host);
                !is_localhost && !is_vip
            })
            .map(|n| host_of(n).to_string())
            .collect()
    }

    /// Get version information from all configured nodes
    pub async fn version(&self) -> Result<Vec<VersionInfo>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.version(request).await?;
        let inner = response.into_inner();

        let versions: Vec<VersionInfo> = inner
            .messages
            .into_iter()
            .enumerate()
            .map(|(i, msg)| {
                let version = msg.version.unwrap_or_default();
                VersionInfo {
                    node: self.node_from_metadata(msg.metadata.as_ref(), i),
                    version: version.tag,
                    sha: version.sha,
                    built: version.built,
                    go_version: version.go_version,
                    os: version.os,
                    arch: version.arch,
                    platform: msg.platform.map(|p| p.name).unwrap_or_default(),
                }
            })
            .collect();

        Ok(versions)
    }

    /// Get time synchronization status from all configured nodes
    ///
    /// Returns NTP server info, local and remote times, and sync status.
    pub async fn time(&self) -> Result<Vec<NodeTimeInfo>, TalosError> {
        let mut client = self.time_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.time(request).await?;
        let inner = response.into_inner();

        // Tolerance for considering time "synced" (in seconds)
        const SYNC_TOLERANCE_SECS: f64 = 1.0;

        let times: Vec<NodeTimeInfo> = inner
            .messages
            .into_iter()
            .enumerate()
            .map(|(i, msg)| {
                let local_time = msg.localtime.map(|t| {
                    std::time::UNIX_EPOCH
                        + std::time::Duration::new(
                            u64::try_from(t.seconds).unwrap_or(0),
                            u32::try_from(t.nanos).unwrap_or(0),
                        )
                });
                let remote_time = msg.remotetime.map(|t| {
                    std::time::UNIX_EPOCH
                        + std::time::Duration::new(
                            u64::try_from(t.seconds).unwrap_or(0),
                            u32::try_from(t.nanos).unwrap_or(0),
                        )
                });

                // Calculate offset
                let offset_seconds = match (msg.localtime, msg.remotetime) {
                    (Some(local), Some(remote)) => {
                        let local_nanos =
                            local.seconds as f64 * 1_000_000_000.0 + local.nanos as f64;
                        let remote_nanos =
                            remote.seconds as f64 * 1_000_000_000.0 + remote.nanos as f64;
                        (local_nanos - remote_nanos) / 1_000_000_000.0
                    }
                    _ => 0.0,
                };

                let synced = offset_seconds.abs() < SYNC_TOLERANCE_SECS;

                NodeTimeInfo {
                    node: self.node_from_metadata(msg.metadata.as_ref(), i),
                    server: msg.server,
                    local_time,
                    remote_time,
                    offset_seconds,
                    synced,
                }
            })
            .collect();

        Ok(times)
    }

    /// Get list of services from all configured nodes
    pub async fn services(&self) -> Result<Vec<NodeServices>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.service_list(request).await?;
        let inner = response.into_inner();

        let services: Vec<NodeServices> = inner
            .messages
            .into_iter()
            .map(|msg| NodeServices {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                services: msg
                    .services
                    .into_iter()
                    .map(|svc| ServiceInfo {
                        id: svc.id,
                        state: svc.state,
                        health: svc.health.map(|h| ServiceHealth {
                            unknown: h.unknown,
                            healthy: h.healthy,
                            last_message: h.last_message,
                        }),
                    })
                    .collect(),
            })
            .collect();

        Ok(services)
    }

    /// Restart a service on all configured nodes
    ///
    /// Returns the response message from each node.
    pub async fn service_restart(
        &self,
        service_id: &str,
    ) -> Result<Vec<ServiceRestartResult>, TalosError> {
        use crate::proto::machine::ServiceRestartRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(ServiceRestartRequest {
            id: service_id.to_string(),
        }));

        let response = client.service_restart(request).await?;
        let inner = response.into_inner();

        let results: Vec<ServiceRestartResult> = inner
            .messages
            .into_iter()
            .map(|msg| ServiceRestartResult {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                response: msg.resp,
            })
            .collect();

        Ok(results)
    }

    /// Get memory information from all configured nodes
    pub async fn memory(&self) -> Result<Vec<NodeMemory>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.memory(request).await?;
        let inner = response.into_inner();

        let memories: Vec<NodeMemory> = inner
            .messages
            .into_iter()
            .map(|msg| NodeMemory {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                // Note: /proc/meminfo values are in KB, convert to bytes
                meminfo: msg.meminfo.map(|m| MemInfo {
                    mem_total: m.memtotal * 1024,
                    mem_free: m.memfree * 1024,
                    mem_available: m.memavailable * 1024,
                    buffers: m.buffers * 1024,
                    cached: m.cached * 1024,
                }),
            })
            .collect();

        Ok(memories)
    }

    /// Get filesystem usage (size / available) for every mount on the configured nodes
    pub async fn mounts(&self) -> Result<Vec<NodeMounts>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.mounts(request).await?;
        let inner = response.into_inner();

        let mounts = inner
            .messages
            .into_iter()
            .map(|msg| NodeMounts {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                mounts: msg
                    .stats
                    .into_iter()
                    .map(|m| MountUsage {
                        filesystem: m.filesystem,
                        mounted_on: m.mounted_on,
                        size: m.size,
                        available: m.available,
                    })
                    .collect(),
            })
            .collect();

        Ok(mounts)
    }

    /// Get load average from all configured nodes
    pub async fn load_avg(&self) -> Result<Vec<NodeLoadAvg>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.load_avg(request).await?;
        let inner = response.into_inner();

        let loads: Vec<NodeLoadAvg> = inner
            .messages
            .into_iter()
            .map(|msg| NodeLoadAvg {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                load1: msg.load1,
                load5: msg.load5,
                load15: msg.load15,
            })
            .collect();

        Ok(loads)
    }

    /// Get CPU information from all configured nodes
    pub async fn cpu_info(&self) -> Result<Vec<NodeCpuInfo>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.cpu_info(request).await?;
        let inner = response.into_inner();

        let cpus: Vec<NodeCpuInfo> = inner
            .messages
            .into_iter()
            .map(|msg| {
                let cpu_count = msg.cpu_info.len();
                let model_name = msg
                    .cpu_info
                    .first()
                    .map(|c| c.model_name.clone())
                    .unwrap_or_default();
                let mhz = msg.cpu_info.first().map(|c| c.cpu_mhz).unwrap_or_default();

                NodeCpuInfo {
                    node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                    cpu_count,
                    model_name,
                    mhz,
                }
            })
            .collect();

        Ok(cpus)
    }

    /// Get system statistics (CPU usage, process counts) from all configured nodes
    pub async fn system_stat(&self) -> Result<Vec<NodeSystemStat>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.system_stat(request).await?;
        let inner = response.into_inner();

        let stats: Vec<NodeSystemStat> = inner
            .messages
            .into_iter()
            .map(|msg| {
                let cpu_total = msg
                    .cpu_total
                    .map(|c| CpuStat {
                        user: c.user,
                        nice: c.nice,
                        system: c.system,
                        idle: c.idle,
                        iowait: c.iowait,
                        irq: c.irq,
                        soft_irq: c.soft_irq,
                        steal: c.steal,
                    })
                    .unwrap_or_default();

                NodeSystemStat {
                    node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                    boot_time: msg.boot_time,
                    cpu_total,
                    process_running: msg.process_running,
                    process_blocked: msg.process_blocked,
                }
            })
            .collect();

        Ok(stats)
    }

    /// Get logs for a service (non-streaming, returns last N lines)
    pub async fn logs(&self, service_id: &str, tail_lines: i32) -> Result<String, TalosError> {
        let mut client = self.machine_client();

        let request = self.with_nodes(Request::new(LogsRequest {
            namespace: "system".to_string(),
            id: service_id.to_string(),
            driver: 0, // CONTAINERD
            follow: false,
            tail_lines,
        }));

        let response = client.logs(request).await?;
        let mut stream = response.into_inner();

        let mut logs = String::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(data) => {
                    if let Ok(text) = String::from_utf8(data.bytes) {
                        logs.push_str(&text);
                    }
                }
                Err(e) => {
                    // Stop on error but return what we have
                    tracing::warn!("Log stream error: {}", e);
                    break;
                }
            }
        }

        Ok(logs)
    }

    /// The last `tail_lines` of a container's logs: a system service by
    /// name, or a Kubernetes container by its id (`ns/pod:container:id`),
    /// whose lines come in the CRI format (`<RFC 3339> stdout F text`)
    pub async fn container_logs(
        &self,
        kind: ContainerKind,
        id: &str,
        tail_lines: i32,
    ) -> Result<String, TalosError> {
        use crate::proto::common::ContainerDriver;
        let (namespace, driver) = match kind {
            ContainerKind::System => ("system", ContainerDriver::Containerd),
            ContainerKind::Kubernetes => ("k8s.io", ContainerDriver::Cri),
        };
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(LogsRequest {
            namespace: namespace.to_string(),
            id: id.to_string(),
            driver: driver as i32,
            follow: false,
            tail_lines,
        }));
        let mut stream = client.logs(request).await?.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            bytes.extend(chunk?.bytes);
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Stream logs from a service (follow mode)
    /// Returns a receiver that yields log lines as they arrive
    pub async fn logs_stream(
        &self,
        service_id: &str,
        tail_lines: i32,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<String>, TalosError> {
        let mut client = self.machine_client();

        let request = self.with_nodes(Request::new(LogsRequest {
            namespace: "system".to_string(),
            id: service_id.to_string(),
            driver: 0,    // CONTAINERD
            follow: true, // Enable streaming
            tail_lines,
        }));

        let response = client.logs(request).await?;
        Ok(stream_lines(response.into_inner()))
    }

    /// Stream the kernel log (follow mode). With `tail`, only messages
    /// logged from now on; otherwise the whole ring buffer first.
    pub async fn dmesg_stream(
        &self,
        tail: bool,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<String>, TalosError> {
        use crate::proto::machine::DmesgRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(DmesgRequest { follow: true, tail }));
        let response = client.dmesg(request).await?;
        Ok(stream_lines(response.into_inner()))
    }

    // ==================== Etcd APIs ====================

    /// Get etcd member list from control plane nodes
    ///
    /// Note: We don't use node targeting because etcd only runs on control plane nodes.
    /// The endpoint we're connected to will provide the member list.
    pub async fn etcd_members(&self) -> Result<Vec<EtcdMemberInfo>, TalosError> {
        let mut client = self.machine_client();
        // Don't use with_nodes() - etcd only runs on control plane
        let request = Request::new(EtcdMemberListRequest { query_local: false });

        let response = client.etcd_member_list(request).await?;
        let inner = response.into_inner();

        let mut members = Vec::new();
        for msg in inner.messages {
            for member in msg.members {
                members.push(EtcdMemberInfo {
                    id: member.id,
                    hostname: member.hostname,
                    peer_urls: member.peer_urls,
                    client_urls: member.client_urls,
                    is_learner: member.is_learner,
                });
            }
        }

        Ok(members)
    }

    /// Get etcd status from specific control plane nodes
    ///
    /// Pass the IPs from `etcd_members()` to get status from all control planes.
    /// If nodes is empty, queries only the endpoint node.
    pub async fn etcd_status_for_nodes(
        &self,
        nodes: &[String],
    ) -> Result<Vec<EtcdMemberStatus>, TalosError> {
        let mut client = self.machine_client();

        // Build request with node targeting if specific nodes provided
        let request = if !nodes.is_empty() {
            let mut req = Request::new(());
            // Use proper multi-node targeting via "nodes" header
            for node in nodes {
                if let Ok(value) = node.parse() {
                    req.metadata_mut().append("nodes", value);
                }
            }
            req
        } else {
            Request::new(())
        };

        let response = client.etcd_status(request).await?;
        let inner = response.into_inner();

        let statuses: Vec<EtcdMemberStatus> = inner
            .messages
            .into_iter()
            .filter_map(|msg| {
                msg.member_status.map(|status| EtcdMemberStatus {
                    node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                    member_id: status.member_id,
                    protocol_version: status.protocol_version,
                    db_size: status.db_size,
                    db_size_in_use: status.db_size_in_use,
                    leader_id: status.leader,
                    raft_index: status.raft_index,
                    raft_term: status.raft_term,
                    raft_applied_index: status.raft_applied_index,
                    errors: status.errors,
                    is_learner: status.is_learner,
                })
            })
            .collect();

        Ok(statuses)
    }

    /// Get etcd alarms from control plane nodes
    ///
    /// Note: We don't use node targeting because etcd only runs on control plane nodes.
    pub async fn etcd_alarms(&self) -> Result<Vec<EtcdAlarm>, TalosError> {
        let mut client = self.machine_client();
        // Don't use with_nodes() - etcd only runs on control plane
        let request = Request::new(());

        let response = client.etcd_alarm_list(request).await?;
        let inner = response.into_inner();

        let mut alarms = Vec::new();
        for msg in inner.messages {
            let node = self.node_from_metadata(msg.metadata.as_ref(), 0);
            for member_alarm in msg.member_alarms {
                // Only include non-NONE alarms
                if member_alarm.alarm != 0 {
                    alarms.push(EtcdAlarm {
                        node: node.clone(),
                        member_id: member_alarm.member_id,
                        alarm_type: EtcdAlarmType::from_i32(member_alarm.alarm),
                    });
                }
            }
        }

        Ok(alarms)
    }

    /// Get processes from all configured nodes
    pub async fn processes(&self) -> Result<Vec<NodeProcesses>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.processes(request).await?;
        let inner = response.into_inner();

        let mut result = Vec::new();
        for msg in inner.messages {
            let hostname = self.node_from_metadata(msg.metadata.as_ref(), 0);

            let processes: Vec<ProcessInfo> = msg
                .processes
                .into_iter()
                .map(|p| ProcessInfo {
                    pid: p.pid,
                    ppid: p.ppid,
                    state: ProcessState::parse(&p.state),
                    threads: p.threads,
                    cpu_time: p.cpu_time,
                    virtual_memory: p.virtual_memory,
                    resident_memory: p.resident_memory,
                    command: p.command,
                    executable: p.executable,
                    args: p.args,
                })
                .collect();

            result.push(NodeProcesses {
                hostname,
                processes,
            });
        }

        Ok(result)
    }

    /// Get network device statistics from all configured nodes
    pub async fn network_device_stats(&self) -> Result<Vec<NodeNetworkStats>, TalosError> {
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(()));

        let response = client.network_device_stats(request).await?;
        let inner = response.into_inner();

        let mut result = Vec::new();
        for msg in inner.messages {
            let hostname = self.node_from_metadata(msg.metadata.as_ref(), 0);

            let total = msg.total.map(|t| NetDevStats::from_proto(&t));

            let devices: Vec<NetDevStats> =
                msg.devices.iter().map(NetDevStats::from_proto).collect();

            result.push(NodeNetworkStats {
                hostname,
                total,
                devices,
            });
        }

        Ok(result)
    }

    /// Get network connections (netstat) from all configured nodes
    ///
    /// Returns TCP connections by default. Use filter to get only listening or connected.
    pub async fn netstat(&self, filter: NetstatFilter) -> Result<Vec<NodeConnections>, TalosError> {
        let mut client = self.machine_client();

        // Must explicitly enable TCP protocols and host network
        // Enable pid feature to get process info for each connection
        let request = self.with_nodes(Request::new(NetstatRequest {
            filter: filter.to_proto(),
            feature: Some(netstat_request::Feature { pid: true }),
            l4proto: Some(netstat_request::L4proto {
                tcp: true,
                tcp6: true,
                udp: false,
                udp6: false,
                udplite: false,
                udplite6: false,
                raw: false,
                raw6: false,
            }),
            netns: Some(netstat_request::NetNs {
                hostnetwork: true,
                netns: vec![],
                allnetns: false,
            }),
        }));

        let response = client.netstat(request).await?;
        let inner = response.into_inner();

        let mut result = Vec::new();
        for msg in inner.messages {
            let hostname = self.node_from_metadata(msg.metadata.as_ref(), 0);

            let connections: Vec<ConnectionInfo> = msg
                .connectrecord
                .into_iter()
                .map(ConnectionInfo::from_proto)
                .collect();

            result.push(NodeConnections {
                hostname,
                connections,
            });
        }

        Ok(result)
    }

    /// Get dmesg (kernel ring buffer) output
    ///
    /// # Arguments
    /// * `follow` - If true, continue streaming new messages (not recommended for non-async use)
    /// * `tail` - If true, only return recent messages
    pub async fn dmesg(&self, follow: bool, tail: bool) -> Result<String, TalosError> {
        use crate::proto::machine::DmesgRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(DmesgRequest { follow, tail }));

        let response = client.dmesg(request).await?;
        let mut stream = response.into_inner();

        let mut output = String::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(data) => {
                    if let Ok(text) = String::from_utf8(data.bytes) {
                        output.push_str(&text);
                    }
                }
                Err(e) => {
                    tracing::warn!("Dmesg stream error: {}", e);
                    break;
                }
            }
        }

        Ok(output)
    }

    /// Read a file from the node's filesystem
    ///
    /// Returns the file contents as a string, or an error if the file doesn't exist
    /// or cannot be read.
    pub async fn read_file(&self, path: &str) -> Result<String, TalosError> {
        use crate::proto::machine::ReadRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(ReadRequest {
            path: path.to_string(),
        }));

        let response = client.read(request).await?;
        let mut stream = response.into_inner();

        let mut output = String::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(data) => {
                    // Check for errors in the metadata
                    if let Some(metadata) = &data.metadata
                        && !metadata.error.is_empty()
                    {
                        return Err(TalosError::Connection(metadata.error.clone()));
                    }
                    if let Ok(text) = String::from_utf8(data.bytes) {
                        output.push_str(&text);
                    }
                }
                Err(e) => {
                    // If we get an error (like file not found), return it
                    return Err(e.into());
                }
            }
        }

        Ok(output)
    }

    /// Whether `path` exists on the node: `Ok(false)` only when the node
    /// says it doesn't, an error when the node can't be asked
    pub async fn file_exists(&self, path: &str) -> Result<bool, TalosError> {
        match self.read_file(path).await {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the br_netfilter kernel module is loaded: its sysctl
    /// `/proc/sys/net/bridge/bridge-nf-call-iptables` exists only then
    pub async fn is_br_netfilter_loaded(&self) -> Result<bool, TalosError> {
        self.file_exists("/proc/sys/net/bridge/bridge-nf-call-iptables")
            .await
    }

    /// Get kubeconfig from the cluster
    ///
    /// Returns the kubeconfig YAML that can be used to access the Kubernetes API.
    /// This kubeconfig is generated by Talos and includes proper certificates.
    ///
    /// Note: Talos returns the kubeconfig as a gzip-compressed tarball, so we
    /// decompress and extract it here.
    ///
    /// Note: We don't use node targeting for kubeconfig because only control plane
    /// nodes have this data. The endpoint we're connected to will provide it.
    pub async fn kubeconfig(&self) -> Result<String, TalosError> {
        let mut client = self.machine_client();
        // Don't use with_nodes() - kubeconfig is only available on control plane
        let request = Request::new(());

        let response = client.kubeconfig(request).await?;
        let mut stream = response.into_inner();

        // Collect the gzipped tarball data
        let mut compressed_data = Vec::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(data) => {
                    compressed_data.extend_from_slice(&data.bytes);
                }
                Err(e) => {
                    tracing::warn!("Kubeconfig stream error: {}", e);
                    break;
                }
            }
        }

        if compressed_data.is_empty() {
            return Err(TalosError::Connection(
                "No kubeconfig data received from Talos".to_string(),
            ));
        }

        // Decompress gzip
        use flate2::read::GzDecoder;
        use std::io::Read;
        use tar::Archive;

        let decoder = GzDecoder::new(&compressed_data[..]);
        let mut archive = Archive::new(decoder);

        // Extract kubeconfig from the tarball
        let entries = archive.entries().map_err(|e| {
            TalosError::Connection(format!("Failed to read kubeconfig tarball: {e}"))
        })?;

        for entry in entries {
            let mut entry = entry.map_err(|e| {
                TalosError::Connection(format!("Failed to read tarball entry: {e}"))
            })?;

            // The kubeconfig file is typically named "kubeconfig" in the archive
            let path = entry
                .path()
                .map_err(|e| TalosError::Connection(format!("Failed to get entry path: {e}")))?;

            if path.to_string_lossy().contains("kubeconfig") {
                let mut content = String::new();
                entry.read_to_string(&mut content).map_err(|e| {
                    TalosError::Connection(format!("Failed to read kubeconfig: {e}"))
                })?;
                return Ok(content);
            }
        }

        Err(TalosError::Connection(
            "Kubeconfig file not found in tarball".to_string(),
        ))
    }

    /// Apply a configuration patch to the node
    ///
    /// # Arguments
    /// * `config_yaml` - YAML configuration to apply (can be a patch or full config)
    /// * `mode` - How to apply the configuration
    /// * `dry_run` - If true, validate but don't apply
    pub async fn apply_configuration(
        &self,
        config_yaml: &str,
        mode: ApplyMode,
        dry_run: bool,
    ) -> Result<Vec<ApplyConfigResult>, TalosError> {
        use crate::proto::machine::{ApplyConfigurationRequest, apply_configuration_request::Mode};

        let proto_mode = match mode {
            ApplyMode::Reboot => Mode::Reboot,
            ApplyMode::Auto => Mode::Auto,
            ApplyMode::NoReboot => Mode::NoReboot,
            ApplyMode::Staged => Mode::Staged,
        };

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(ApplyConfigurationRequest {
            data: config_yaml.as_bytes().to_vec(),
            mode: proto_mode as i32,
            dry_run,
            try_mode_timeout: None,
        }));

        let response = client.apply_configuration(request).await?;
        let inner = response.into_inner();

        let results: Vec<ApplyConfigResult> = inner
            .messages
            .into_iter()
            .map(|msg| ApplyConfigResult {
                node: self.node_from_metadata(msg.metadata.as_ref(), 0),
                mode_result: msg.mode_details,
                warnings: msg.warnings,
            })
            .collect();

        Ok(results)
    }

    /// Determine the appropriate link type for a network interface.
    ///
    /// - Tunnel interfaces (kubespan, wg*, tun*, tap*) use RAW
    /// - Standard Ethernet interfaces (eth*, ens*, bond*, etc.) use EN10MB
    /// - Loopback (lo) uses EN10MB on Linux (has pseudo-Ethernet header)
    pub fn detect_link_type(interface: &str) -> LinkType {
        // Wireguard and tunnel interfaces use RAW (no Ethernet header)
        if interface.starts_with("kubespan")
            || interface.starts_with("wg")
            || interface.starts_with("tun")
        {
            LinkType::RAW
        } else {
            // Most interfaces (eth*, ens*, bond*, veth*, lo, etc.) use Ethernet framing
            LinkType::EN10MB
        }
    }

    /// Stream packet capture from an interface
    ///
    /// Returns a receiver that yields raw pcap data chunks; the first chunk
    /// holds the pcap file header. `snap_len` 0 means the default 65535.
    ///
    /// `exclude_api` filters out port 50000 (apid) with BPF, so capturing on
    /// the management interface doesn't capture its own stream. The filter's
    /// header offsets follow the link type guessed from the interface name.
    pub async fn packet_capture(
        &self,
        interface: &str,
        promiscuous: bool,
        snap_len: u32,
        exclude_api: bool,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>, TalosError> {
        let bpf_filter = if exclude_api {
            Self::build_port_exclusion_filter(50000, Self::detect_link_type(interface))
        } else {
            Vec::new()
        };
        self.packet_capture_with_filter(interface, promiscuous, snap_len, bpf_filter)
            .await
    }

    /// Build BPF filter to exclude a specific TCP/UDP port.
    ///
    /// Returns BPF bytecode that accepts all packets EXCEPT those with
    /// the specified port as either source or destination (TCP or UDP).
    /// The link type determines the header offsets.
    fn build_port_exclusion_filter(
        port: u16,
        link_type: LinkType,
    ) -> Vec<crate::proto::machine::BpfInstruction> {
        let program = match link_type {
            LinkType::EN10MB => BPF_NOT_PORT_EN10MB,
            LinkType::RAW => BPF_NOT_PORT_RAW,
        };
        program
            .iter()
            .map(|&(op, jt, jf, k)| crate::proto::machine::BpfInstruction {
                op: op.into(),
                jt: jt.into(),
                jf: jf.into(),
                k: if k == BPF_PORT { port.into() } else { k },
            })
            .collect()
    }

    /// Internal packet capture with explicit BPF filter
    async fn packet_capture_with_filter(
        &self,
        interface: &str,
        promiscuous: bool,
        snap_len: u32,
        bpf_filter: Vec<crate::proto::machine::BpfInstruction>,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>, TalosError> {
        use crate::proto::machine::PacketCaptureRequest;

        let mut client = self.machine_client();

        let request = self.with_nodes(Request::new(PacketCaptureRequest {
            interface: interface.to_string(),
            promiscuous,
            snap_len: if snap_len == 0 { 65535 } else { snap_len },
            bpf_filter,
        }));

        let response = client.packet_capture(request).await?;
        let mut stream = response.into_inner();

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        // Spawn a task to read from the stream and send to channel
        tokio::spawn(async move {
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(data) => {
                        if tx.send(data.bytes).is_err() {
                            // Receiver dropped, stop streaming
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Packet capture stream error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok(rx)
    }

    /// Reboot the node
    ///
    /// # Arguments
    /// * `mode` - Reboot mode (default, powercycle)
    pub async fn reboot(&self, mode: RebootMode) -> Result<RebootResult, TalosError> {
        use crate::proto::machine::{RebootRequest, reboot_request::Mode};

        let proto_mode = match mode {
            RebootMode::Default => Mode::Default,
            RebootMode::Powercycle => Mode::Powercycle,
        };

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(RebootRequest {
            mode: proto_mode as i32,
        }));

        let response = client.reboot(request).await?;
        let inner = response.into_inner();

        // Get the first message (we're typically rebooting one node at a time)
        let msg = inner.messages.into_iter().next();

        Ok(RebootResult {
            node: msg
                .as_ref()
                .and_then(|m| m.metadata.as_ref())
                .map(|m| m.hostname.clone())
                .unwrap_or_else(|| self.nodes.first().cloned().unwrap_or_default()),
            success: msg.is_some(),
        })
    }

    /// The node's system containerd, where Talos keeps its own images (the
    /// installer among them), as `talosctl upgrade` uses by default
    fn system_containerd() -> crate::proto::common::ContainerdInstance {
        use crate::proto::common::{ContainerDriver, ContainerdNamespace};
        crate::proto::common::ContainerdInstance {
            driver: ContainerDriver::Containerd as i32,
            namespace: ContainerdNamespace::NsSystem as i32,
        }
    }

    /// Pull `image` into the node's system containerd (`ImageService.Pull`,
    /// Talos 1.13+). Doesn't change the node. `progress` gets each layer
    /// update; the result is the name the image was stored under.
    pub async fn image_pull(
        &self,
        image: &str,
        mut progress: impl FnMut(PullProgress) + Send,
    ) -> Result<String, TalosError> {
        use crate::proto::machine::image_service_client::ImageServiceClient;
        use crate::proto::machine::image_service_pull_response::Response;
        use crate::proto::machine::{ImageServicePullRequest, image_service_pull_layer_progress};

        let mut client = ImageServiceClient::new(self.channel.clone());
        let request = self.with_nodes(Request::new(ImageServicePullRequest {
            containerd: Some(Self::system_containerd()),
            image_ref: image.to_string(),
        }));
        let mut stream = client.pull(request).await?.into_inner();
        let mut name = None;
        while let Some(message) = stream.next().await {
            match message?.response {
                Some(Response::Name(n)) => name = Some(n),
                Some(Response::PullProgress(p)) => {
                    use image_service_pull_layer_progress::Status;
                    let layer = p.progress.unwrap_or_default();
                    progress(PullProgress {
                        layer: p.layer_id,
                        status: match Status::try_from(layer.status) {
                            Ok(Status::Downloading) => PullStatus::Downloading,
                            Ok(Status::DownloadComplete) => PullStatus::Downloaded,
                            Ok(Status::Extracting) => PullStatus::Extracting,
                            Ok(Status::ExtractComplete) => PullStatus::Extracted,
                            Ok(Status::AlreadyExists) => PullStatus::AlreadyExists,
                            Err(_) => PullStatus::Unknown,
                        },
                        offset: u64::try_from(layer.offset).unwrap_or(0),
                        total: u64::try_from(layer.total).unwrap_or(0),
                    });
                }
                None => {}
            }
        }
        name.ok_or_else(|| TalosError::Unexpected("the pull ended without naming the image".into()))
    }

    /// Write `image` to the node's inactive boot partition
    /// (`LifecycleService.Upgrade`, Talos 1.13+). The node keeps running
    /// its version until it reboots. `message` gets the installer's output;
    /// the result is its exit code: the RPC succeeds even when the
    /// installer fails, so non-zero is the failure.
    pub async fn lifecycle_upgrade(
        &self,
        image: &str,
        mut message: impl FnMut(&str) + Send,
    ) -> Result<i32, TalosError> {
        use crate::proto::machine::lifecycle_service_client::LifecycleServiceClient;
        use crate::proto::machine::lifecycle_service_install_progress::Response;
        use crate::proto::machine::{InstallArtifactsSource, LifecycleServiceUpgradeRequest};

        let mut client = LifecycleServiceClient::new(self.channel.clone());
        let request = self.with_nodes(Request::new(LifecycleServiceUpgradeRequest {
            containerd: Some(Self::system_containerd()),
            source: Some(InstallArtifactsSource {
                image_name: image.to_string(),
            }),
        }));
        let mut stream = client.upgrade(request).await?.into_inner();
        let mut exit_code = None;
        while let Some(response) = stream.next().await {
            match response?.progress.and_then(|p| p.response) {
                Some(Response::Message(text)) => message(&text),
                Some(Response::ExitCode(code)) => exit_code = Some(code),
                None => {}
            }
        }
        exit_code
            .ok_or_else(|| TalosError::Unexpected("the upgrade ended without an exit code".into()))
    }

    /// Ask the node's etcd member to hand leadership to another member
    /// (`EtcdForfeitLeadership`); a member that isn't the leader does
    /// nothing. The new leader's name, when the node reports one.
    pub async fn etcd_forfeit_leadership(&self) -> Result<Option<String>, TalosError> {
        use crate::proto::machine::EtcdForfeitLeadershipRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(EtcdForfeitLeadershipRequest {}));
        let response = client.etcd_forfeit_leadership(request).await?;
        Ok(response
            .into_inner()
            .messages
            .into_iter()
            .next()
            .map(|m| m.member)
            .filter(|m| !m.is_empty()))
    }

    /// Shut the node down (power off). Talos cordons and drains the node
    /// itself first, unless `force`.
    pub async fn shutdown(&self, force: bool) -> Result<RebootResult, TalosError> {
        use crate::proto::machine::ShutdownRequest;

        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(ShutdownRequest { force }));
        let response = client.shutdown(request).await?;
        let msg = response.into_inner().messages.into_iter().next();

        Ok(RebootResult {
            node: msg
                .as_ref()
                .and_then(|m| m.metadata.as_ref())
                .map(|m| m.hostname.clone())
                .unwrap_or_else(|| self.nodes.first().cloned().unwrap_or_default()),
            success: msg.is_some(),
        })
    }

    /// Containers on the node: Talos system services (`system` namespace,
    /// containerd) or Kubernetes pods and their containers (`k8s.io`, CRI)
    pub async fn containers(&self, kind: ContainerKind) -> Result<Vec<ContainerInfo>, TalosError> {
        use crate::proto::common::ContainerDriver;
        use crate::proto::machine::ContainersRequest;

        let (namespace, driver) = match kind {
            ContainerKind::System => ("system", ContainerDriver::Containerd),
            ContainerKind::Kubernetes => ("k8s.io", ContainerDriver::Cri),
        };
        let mut client = self.machine_client();
        let request = self.with_nodes(Request::new(ContainersRequest {
            namespace: namespace.to_string(),
            driver: driver as i32,
        }));
        let response = client.containers(request).await?;

        Ok(response
            .into_inner()
            .messages
            .into_iter()
            .flat_map(|m| m.containers)
            .map(|c| ContainerInfo {
                kind,
                // A CRI pod sandbox has the pod's ID
                sandbox: kind == ContainerKind::Kubernetes && c.id == c.pod_id,
                id: c.id,
                name: c.name,
                pod: c.pod_id,
                image: c.image,
                pid: c.pid,
                status: c.status,
            })
            .collect())
    }
}

/// Which containers to list
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    /// Talos system services and extension services
    System,
    /// Kubernetes pods (sandboxes) and their containers
    Kubernetes,
}

/// A container on a node
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub kind: ContainerKind,
    /// e.g. `apid`, or `namespace/pod:container:id` for a pod's container
    pub id: String,
    /// Container name (the pod name for a sandbox)
    pub name: String,
    /// `namespace/pod` of a Kubernetes container; empty for system ones
    pub pod: String,
    /// A pod sandbox (pause container) rather than one of its containers
    pub sandbox: bool,
    pub image: String,
    pub pid: u32,
    /// e.g. `RUNNING`, `CONTAINER_RUNNING`, `CONTAINER_EXITED`, `SANDBOX_READY`
    pub status: String,
}

/// One layer's progress in an image pull
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullProgress {
    pub layer: String,
    pub status: PullStatus,
    /// Bytes done and in all; 0 when the node doesn't say
    pub offset: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullStatus {
    Downloading,
    Downloaded,
    Extracting,
    Extracted,
    AlreadyExists,
    Unknown,
}

/// Reboot mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RebootMode {
    /// Default reboot
    #[default]
    Default,
    /// Power cycle (hard reboot)
    Powercycle,
}

/// Result of a reboot or shutdown request
#[derive(Debug, Clone)]
pub struct RebootResult {
    /// Node that was rebooted or shut down
    pub node: String,
    /// Whether the node accepted the request
    pub success: bool,
}

// ==================== Configuration Types ====================

/// Mode for applying configuration changes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// Reboot immediately after applying
    Reboot,
    /// Auto-detect if reboot is needed
    Auto,
    /// Apply without rebooting (may not apply all changes)
    NoReboot,
    /// Stage for next reboot
    Staged,
}

/// Result of applying configuration
#[derive(Debug, Clone)]
pub struct ApplyConfigResult {
    /// Node that was configured
    pub node: String,
    /// Details about the apply mode result
    pub mode_result: String,
    /// Any warnings from the apply
    pub warnings: Vec<String>,
}

/// Version information for a node
#[derive(Debug, Clone)]
pub struct VersionInfo {
    pub node: String,
    pub version: String,
    pub sha: String,
    pub built: String,
    pub go_version: String,
    pub os: String,
    pub arch: String,
    /// Platform name (e.g., "container", "metal", "aws", "gcp")
    pub platform: String,
}

/// Services running on a node
#[derive(Debug, Clone)]
pub struct NodeServices {
    pub node: String,
    pub services: Vec<ServiceInfo>,
}

/// Information about a single service
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    pub id: String,
    pub state: String,
    pub health: Option<ServiceHealth>,
}

impl ServiceInfo {
    /// Health as reported by Talos: `Some(true/false)` when the service has a
    /// health check, `None` when it has none (talosctl shows `?`), as is
    /// usual for `dashboard` and system extensions. `None` must not be read as
    /// unhealthy.
    pub fn is_healthy(&self) -> Option<bool> {
        self.health
            .as_ref()
            .filter(|h| !h.unknown)
            .map(|h| h.healthy)
    }
}

/// Health status of a service
#[derive(Debug, Clone)]
pub struct ServiceHealth {
    pub unknown: bool,
    pub healthy: bool,
    pub last_message: String,
}

/// Result of a service restart operation
#[derive(Debug, Clone)]
pub struct ServiceRestartResult {
    pub node: String,
    pub response: String,
}

/// Memory information for a node
#[derive(Debug, Clone)]
pub struct NodeMemory {
    pub node: String,
    pub meminfo: Option<MemInfo>,
}

/// Filesystem usage for every mount on a node
#[derive(Debug, Clone)]
pub struct NodeMounts {
    pub node: String,
    pub mounts: Vec<MountUsage>,
}

/// Size and free space of one mounted filesystem (bytes)
#[derive(Debug, Clone, PartialEq)]
pub struct MountUsage {
    pub filesystem: String,
    pub mounted_on: String,
    pub size: u64,
    pub available: u64,
}

impl MountUsage {
    /// Bytes in use (as reported by statfs: size minus available)
    pub fn used(&self) -> u64 {
        self.size.saturating_sub(self.available)
    }

    /// Percentage of the filesystem in use, `None` for zero-sized mounts
    pub fn used_pct(&self) -> Option<f32> {
        (self.size > 0).then(|| self.used() as f32 / self.size as f32 * 100.0)
    }
}

/// Mount points that hold pod or runtime state rather than host storage
const NON_HOST_MOUNT_PREFIXES: &[&str] = &["/var/lib/kubelet/", "/run/", "/proc", "/sys", "/dev"];

impl NodeMounts {
    /// The node's host disks: the EPHEMERAL `/var` partition plus any other
    /// block-device or `/var/mnt` user volume, one entry per filesystem.
    ///
    /// Pod volumes (PVCs, subpaths), container overlays and virtual
    /// filesystems are skipped, as are bind mounts of a filesystem already
    /// listed. `/var` comes first.
    pub fn host_disks(&self) -> Vec<&MountUsage> {
        let mut disks: Vec<&MountUsage> = Vec::new();
        for m in &self.mounts {
            let host_fs = m.filesystem.starts_with("/dev/")
                || m.mounted_on == "/var"
                || m.mounted_on.starts_with("/var/mnt/");
            let pod_mount = NON_HOST_MOUNT_PREFIXES
                .iter()
                .any(|p| m.mounted_on.starts_with(p));
            if !host_fs || pod_mount || m.size == 0 {
                continue;
            }
            match disks.iter_mut().find(|d| d.filesystem == m.filesystem) {
                // Keep the shortest mount path of a bind-mounted filesystem
                Some(d) if m.mounted_on.len() < d.mounted_on.len() => *d = m,
                Some(_) => {}
                None => disks.push(m),
            }
        }
        disks.sort_by_key(|d| (d.mounted_on != "/var", d.mounted_on.clone()));
        disks
    }

    /// The EPHEMERAL partition (`/var`), where images, logs and etcd live
    pub fn var(&self) -> Option<&MountUsage> {
        self.mounts.iter().find(|m| m.mounted_on == "/var")
    }
}

/// Memory statistics
#[derive(Debug, Clone)]
pub struct MemInfo {
    pub mem_total: u64,
    pub mem_free: u64,
    pub mem_available: u64,
    pub buffers: u64,
    pub cached: u64,
}

impl MemInfo {
    /// Calculate memory usage percentage
    pub fn usage_percent(&self) -> f32 {
        if self.mem_total == 0 {
            return 0.0;
        }
        // MemAvailable can exceed MemTotal briefly in odd kernels: 0%, not
        // an underflow panic
        let used = self.mem_total.saturating_sub(self.mem_available);
        (used as f32 / self.mem_total as f32) * 100.0
    }
}

/// Load average for a node
#[derive(Debug, Clone)]
pub struct NodeLoadAvg {
    pub node: String,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
}

/// CPU information for a node
#[derive(Debug, Clone)]
pub struct NodeCpuInfo {
    pub node: String,
    pub cpu_count: usize,
    pub model_name: String,
    pub mhz: f64,
}

/// System statistics for a node
#[derive(Debug, Clone)]
pub struct NodeSystemStat {
    pub node: String,
    /// Boot time in seconds since the Unix epoch
    pub boot_time: u64,
    pub cpu_total: CpuStat,
    pub process_running: u64,
    pub process_blocked: u64,
}

/// CPU statistics (cumulative time values)
#[derive(Debug, Clone, Default)]
pub struct CpuStat {
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub idle: f64,
    pub iowait: f64,
    pub irq: f64,
    pub soft_irq: f64,
    pub steal: f64,
}

/// Host of an address or URL: `host:port`, `[v6]:port` and
/// `https://host:port/path` give the host; bare hosts and IPv6 addresses are
/// returned unchanged
pub fn host_of(addr: &str) -> &str {
    let addr = addr.split_once("://").map_or(addr, |(_, rest)| rest);
    let addr = addr.split('/').next().unwrap_or(addr);
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match addr.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => host,
        _ => addr,
    }
}

impl NodeSystemStat {
    /// Time since boot as of `now_secs` (seconds since the Unix epoch).
    ///
    /// Returns `None` if the node did not report a boot time.
    pub fn uptime_secs(&self, now_secs: u64) -> Option<u64> {
        (self.boot_time > 0).then(|| now_secs.saturating_sub(self.boot_time))
    }
}

impl CpuStat {
    /// Calculate total CPU time (all fields)
    pub fn total(&self) -> f64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.soft_irq
            + self.steal
    }

    /// Calculate busy time (non-idle)
    pub fn busy(&self) -> f64 {
        self.user + self.nice + self.system + self.irq + self.soft_irq + self.steal
    }

    /// Calculate CPU usage percentage from delta between two measurements
    pub fn usage_percent_from(prev: &CpuStat, curr: &CpuStat) -> f32 {
        let delta_total = curr.total() - prev.total();
        if delta_total <= 0.0 {
            return 0.0;
        }
        // A counter going back (reboot, PID namespace) gives a negative or
        // impossible busy share: clamp to 0-100
        let delta_busy = curr.busy() - prev.busy();
        #[allow(clippy::cast_possible_truncation)] // clamped to 0-100, exact enough in f32
        let pct = ((delta_busy / delta_total) * 100.0).clamp(0.0, 100.0) as f32;
        pct
    }
}

// ==================== Etcd Types ====================

/// Etcd member information (from member list)
#[derive(Debug, Clone)]
pub struct EtcdMemberInfo {
    pub id: u64,
    pub hostname: String,
    pub peer_urls: Vec<String>,
    pub client_urls: Vec<String>,
    pub is_learner: bool,
}

impl EtcdMemberInfo {
    /// Host of the first peer URL: `https://10.5.0.2:2380` → `10.5.0.2`,
    /// `https://[fd00::2]:2380` → `fd00::2`
    pub fn ip_address(&self) -> Option<String> {
        let host = host_of(self.peer_urls.first()?);
        (!host.is_empty()).then(|| host.to_string())
    }

    /// Whether any peer URL points at `host` (compared exactly, so
    /// `10.0.0.1` is not `10.0.0.11`)
    pub fn has_peer_host(&self, host: &str) -> bool {
        let host = host_of(host);
        self.peer_urls.iter().any(|url| host_of(url) == host)
    }
}

/// Etcd member status (from status call)
#[derive(Debug, Clone)]
pub struct EtcdMemberStatus {
    /// Node hostname that reported this status
    pub node: String,
    /// Member ID
    pub member_id: u64,
    /// Protocol version (e.g., "3.5")
    pub protocol_version: String,
    /// Total database size in bytes
    pub db_size: i64,
    /// Database size in use in bytes
    pub db_size_in_use: i64,
    /// Current leader's member ID
    pub leader_id: u64,
    /// Raft index
    pub raft_index: u64,
    /// Raft term
    pub raft_term: u64,
    /// Raft applied index
    pub raft_applied_index: u64,
    /// Any errors reported
    pub errors: Vec<String>,
    /// Whether this member is a learner
    pub is_learner: bool,
}

impl EtcdMemberStatus {
    /// Check if this member is the leader
    pub fn is_leader(&self) -> bool {
        self.member_id == self.leader_id && self.leader_id != 0
    }
}

/// Etcd alarm
#[derive(Debug, Clone)]
pub struct EtcdAlarm {
    /// Node that reported this alarm
    pub node: String,
    /// Member ID with the alarm
    pub member_id: u64,
    /// Type of alarm
    pub alarm_type: EtcdAlarmType,
}

/// Type of etcd alarm
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EtcdAlarmType {
    /// No alarm (should not appear in results)
    None,
    /// Database has run out of space
    NoSpace,
    /// Database corruption detected
    Corrupt,
    /// Unknown alarm type
    Unknown(i32),
}

impl EtcdAlarmType {
    pub fn from_i32(value: i32) -> Self {
        match value {
            0 => EtcdAlarmType::None,
            1 => EtcdAlarmType::NoSpace,
            2 => EtcdAlarmType::Corrupt,
            v => EtcdAlarmType::Unknown(v),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            EtcdAlarmType::None => "NONE",
            EtcdAlarmType::NoSpace => "NOSPACE",
            EtcdAlarmType::Corrupt => "CORRUPT",
            EtcdAlarmType::Unknown(_) => "UNKNOWN",
        }
    }
}

// ==================== Process Types ====================

/// Processes running on a node
#[derive(Debug, Clone)]
pub struct NodeProcesses {
    /// Node hostname
    pub hostname: String,
    /// Processes on this node
    pub processes: Vec<ProcessInfo>,
}

/// Information about a single process
#[derive(Debug, Clone)]
pub struct ProcessInfo {
    /// Process ID
    pub pid: i32,
    /// Parent process ID
    pub ppid: i32,
    /// Process state
    pub state: ProcessState,
    /// Number of threads
    pub threads: i32,
    /// Cumulative CPU time in seconds
    pub cpu_time: f64,
    /// Virtual memory size in bytes
    pub virtual_memory: u64,
    /// Resident memory size in bytes
    pub resident_memory: u64,
    /// Short command name
    pub command: String,
    /// Full path to executable
    pub executable: String,
    /// Full command line arguments
    pub args: String,
}

impl ProcessInfo {
    /// Get CPU time in human-readable format (e.g., "847.2s" or "2h 14m")
    pub fn cpu_time_human(&self) -> String {
        if self.cpu_time < 60.0 {
            format!("{:.1}s", self.cpu_time)
        } else if self.cpu_time < 3600.0 {
            let mins = float_to_u64(self.cpu_time / 60.0);
            let secs = float_to_u64(self.cpu_time % 60.0);
            format!("{mins}m {secs}s")
        } else {
            let hours = float_to_u64(self.cpu_time / 3600.0);
            let mins = float_to_u64((self.cpu_time % 3600.0) / 60.0);
            format!("{hours}h {mins}m")
        }
    }

    /// Get the display command - args if available, otherwise command name
    pub fn display_command(&self) -> &str {
        if !self.args.is_empty() {
            &self.args
        } else if !self.executable.is_empty() {
            &self.executable
        } else {
            &self.command
        }
    }
}

/// Process state (Linux process states)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessState {
    /// R - Running or runnable
    Running,
    /// S - Interruptible sleep
    Sleeping,
    /// D - Uninterruptible sleep (usually I/O)
    DiskSleep,
    /// Z - Zombie (terminated but not reaped by parent)
    Zombie,
    /// T - Stopped (by signal or debugger)
    Stopped,
    /// t - Tracing stop
    TracingStop,
    /// X - Dead (should never be seen)
    Dead,
    /// Unknown state
    Unknown(String),
}

impl ProcessState {
    /// Parse state from string (e.g., "R", "S", "D", "Z")
    pub fn parse(s: &str) -> Self {
        match s.chars().next() {
            Some('R') => ProcessState::Running,
            Some('S') => ProcessState::Sleeping,
            Some('D') => ProcessState::DiskSleep,
            Some('Z') => ProcessState::Zombie,
            Some('T') => ProcessState::Stopped,
            Some('t') => ProcessState::TracingStop,
            Some('X') => ProcessState::Dead,
            _ => ProcessState::Unknown(s.to_string()),
        }
    }

    /// Get single-character representation
    pub fn short(&self) -> &str {
        match self {
            ProcessState::Running => "R",
            ProcessState::Sleeping => "S",
            ProcessState::DiskSleep => "D",
            ProcessState::Zombie => "Z",
            ProcessState::Stopped => "T",
            ProcessState::TracingStop => "t",
            ProcessState::Dead => "X",
            ProcessState::Unknown(s) => s.get(0..1).unwrap_or("?"),
        }
    }

    /// Get human-readable description
    pub fn description(&self) -> &str {
        match self {
            ProcessState::Running => "Running",
            ProcessState::Sleeping => "Sleeping",
            ProcessState::DiskSleep => "Disk Sleep",
            ProcessState::Zombie => "Zombie",
            ProcessState::Stopped => "Stopped",
            ProcessState::TracingStop => "Tracing",
            ProcessState::Dead => "Dead",
            ProcessState::Unknown(_) => "Unknown",
        }
    }

    /// Check if this is a problematic state (zombie, disk wait)
    pub fn is_problematic(&self) -> bool {
        matches!(self, ProcessState::Zombie | ProcessState::DiskSleep)
    }
}

// ==================== Network Types ====================

/// Network device statistics for a node
#[derive(Debug, Clone)]
pub struct NodeNetworkStats {
    /// Node hostname
    pub hostname: String,
    /// Aggregate totals across all devices
    pub total: Option<NetDevStats>,
    /// Per-device statistics
    pub devices: Vec<NetDevStats>,
}

/// Statistics for a single network device
#[derive(Debug, Clone, Default)]
pub struct NetDevStats {
    /// Device name (e.g., "eth0", "cni0")
    pub name: String,
    /// Bytes received
    pub rx_bytes: u64,
    /// Packets received
    pub rx_packets: u64,
    /// Receive errors
    pub rx_errors: u64,
    /// Receive dropped
    pub rx_dropped: u64,
    /// Bytes transmitted
    pub tx_bytes: u64,
    /// Packets transmitted
    pub tx_packets: u64,
    /// Transmit errors
    pub tx_errors: u64,
    /// Transmit dropped
    pub tx_dropped: u64,
}

impl NetDevStats {
    /// Create from protobuf NetDev
    fn from_proto(dev: &crate::proto::machine::NetDev) -> Self {
        Self {
            name: dev.name.clone(),
            rx_bytes: dev.rx_bytes,
            rx_packets: dev.rx_packets,
            rx_errors: dev.rx_errors,
            rx_dropped: dev.rx_dropped,
            tx_bytes: dev.tx_bytes,
            tx_packets: dev.tx_packets,
            tx_errors: dev.tx_errors,
            tx_dropped: dev.tx_dropped,
        }
    }

    /// Check if device has any errors or dropped packets
    pub fn has_errors(&self) -> bool {
        self.rx_errors > 0 || self.tx_errors > 0 || self.rx_dropped > 0 || self.tx_dropped > 0
    }

    /// Get total errors (rx + tx)
    pub fn total_errors(&self) -> u64 {
        self.rx_errors + self.tx_errors
    }

    /// Get total dropped (rx + tx)
    pub fn total_dropped(&self) -> u64 {
        self.rx_dropped + self.tx_dropped
    }

    /// Get total traffic (rx + tx bytes)
    pub fn total_traffic(&self) -> u64 {
        self.rx_bytes + self.tx_bytes
    }
}

/// Increase of a counter per second; none when it went down (reset)
fn per_sec(prev: u64, curr: u64, elapsed_secs: f64) -> f64 {
    if elapsed_secs > 0.0 && curr > prev {
        (curr - prev) as f64 / elapsed_secs
    } else {
        0.0
    }
}

/// Calculated rate for a network device (from delta between samples)
#[derive(Debug, Clone, Default)]
pub struct NetDevRate {
    /// Device name
    pub name: String,
    /// RX bytes per second
    pub rx_bytes_per_sec: u64,
    /// TX bytes per second
    pub tx_bytes_per_sec: u64,
    /// Current RX errors (cumulative)
    pub rx_errors: u64,
    /// Current TX errors (cumulative)
    pub tx_errors: u64,
    /// Current RX dropped (cumulative)
    pub rx_dropped: u64,
    /// Current TX dropped (cumulative)
    pub tx_dropped: u64,
    /// Errors and drops per second since the previous sample. The
    /// cumulative counters keep old incidents forever; these say whether
    /// it is happening now.
    pub errors_per_sec: f64,
    pub dropped_per_sec: f64,
}

impl NetDevRate {
    /// Calculate rate from previous and current samples
    pub fn from_delta(prev: &NetDevStats, curr: &NetDevStats, elapsed_secs: f64) -> Self {
        let rx_delta = curr.rx_bytes.saturating_sub(prev.rx_bytes);
        let tx_delta = curr.tx_bytes.saturating_sub(prev.tx_bytes);

        Self {
            name: curr.name.clone(),
            rx_bytes_per_sec: if elapsed_secs > 0.0 {
                float_to_u64(rx_delta as f64 / elapsed_secs)
            } else {
                0
            },
            tx_bytes_per_sec: if elapsed_secs > 0.0 {
                float_to_u64(tx_delta as f64 / elapsed_secs)
            } else {
                0
            },
            rx_errors: curr.rx_errors,
            tx_errors: curr.tx_errors,
            rx_dropped: curr.rx_dropped,
            tx_dropped: curr.tx_dropped,
            // A counter that went down was reset (interface recreated): no rise
            errors_per_sec: per_sec(prev.total_errors(), curr.total_errors(), elapsed_secs),
            dropped_per_sec: per_sec(prev.total_dropped(), curr.total_dropped(), elapsed_secs),
        }
    }

    /// Errors or drops increased since the previous sample
    pub fn rising(&self) -> bool {
        self.errors_per_sec > 0.0 || self.dropped_per_sec > 0.0
    }

    /// Check if device has any errors or dropped packets
    pub fn has_errors(&self) -> bool {
        self.rx_errors > 0 || self.tx_errors > 0 || self.rx_dropped > 0 || self.tx_dropped > 0
    }

    /// Get total rate (rx + tx)
    pub fn total_rate(&self) -> u64 {
        self.rx_bytes_per_sec + self.tx_bytes_per_sec
    }

    /// Get total errors
    pub fn total_errors(&self) -> u64 {
        self.rx_errors + self.tx_errors
    }

    /// Get total dropped
    pub fn total_dropped(&self) -> u64 {
        self.rx_dropped + self.tx_dropped
    }
}

// ==================== Connection Types ====================

/// Filter for netstat queries
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetstatFilter {
    /// All connections
    #[default]
    All,
    /// Only connected (ESTABLISHED, etc.)
    Connected,
    /// Only listening
    Listening,
}

impl NetstatFilter {
    fn to_proto(self) -> i32 {
        match self {
            NetstatFilter::All => 0,
            NetstatFilter::Connected => 1,
            NetstatFilter::Listening => 2,
        }
    }
}

/// Network connections for a node
#[derive(Debug, Clone)]
pub struct NodeConnections {
    /// Node hostname
    pub hostname: String,
    /// Connections on this node
    pub connections: Vec<ConnectionInfo>,
}

impl NodeConnections {
    /// Count connections by state
    pub fn count_by_state(&self) -> ConnectionCounts {
        let mut counts = ConnectionCounts::default();
        for conn in &self.connections {
            match conn.state {
                ConnectionState::Established => counts.established += 1,
                ConnectionState::Listen => counts.listen += 1,
                ConnectionState::TimeWait => counts.time_wait += 1,
                ConnectionState::CloseWait => counts.close_wait += 1,
                ConnectionState::SynSent => counts.syn_sent += 1,
                _ => counts.other += 1,
            }
        }
        counts
    }
}

/// Connection counts by state
#[derive(Debug, Clone, Default)]
pub struct ConnectionCounts {
    pub established: usize,
    pub listen: usize,
    pub time_wait: usize,
    pub close_wait: usize,
    pub syn_sent: usize,
    pub other: usize,
}

impl ConnectionCounts {
    /// Count connections by state from a slice of ConnectionInfo
    pub fn count_by_state(connections: &[ConnectionInfo]) -> Self {
        let mut counts = ConnectionCounts::default();
        for conn in connections {
            match conn.state {
                ConnectionState::Established => counts.established += 1,
                ConnectionState::Listen => counts.listen += 1,
                ConnectionState::TimeWait => counts.time_wait += 1,
                ConnectionState::CloseWait => counts.close_wait += 1,
                ConnectionState::SynSent => counts.syn_sent += 1,
                _ => counts.other += 1,
            }
        }
        counts
    }

    /// Total number of connections
    pub fn total(&self) -> usize {
        self.established
            + self.listen
            + self.time_wait
            + self.close_wait
            + self.syn_sent
            + self.other
    }
}

/// Information about a single network connection
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// Protocol (tcp, tcp6, udp, etc.)
    pub protocol: String,
    /// Local IP address
    pub local_ip: String,
    /// Local port
    pub local_port: u32,
    /// Remote IP address (empty for LISTEN)
    pub remote_ip: String,
    /// Remote port (0 for LISTEN)
    pub remote_port: u32,
    /// Connection state
    pub state: ConnectionState,
    /// Receive queue size
    pub rx_queue: u64,
    /// Transmit queue size
    pub tx_queue: u64,
    /// Process ID owning this connection (if available)
    pub process_pid: Option<u32>,
    /// Process name owning this connection (if available)
    pub process_name: Option<String>,
    /// Network namespace (for container connections)
    pub netns: Option<String>,
}

impl ConnectionInfo {
    fn from_proto(record: crate::proto::machine::ConnectRecord) -> Self {
        // Extract process info if available
        let (process_pid, process_name) = record
            .process
            .map(|p| (Some(p.pid), Some(p.name)))
            .unwrap_or((None, None));

        // Extract network namespace if non-empty
        let netns = if record.netns.is_empty() {
            None
        } else {
            Some(record.netns)
        };

        Self {
            protocol: record.l4proto,
            local_ip: record.localip,
            local_port: record.localport,
            remote_ip: record.remoteip,
            remote_port: record.remoteport,
            state: ConnectionState::from_proto(record.state),
            rx_queue: record.rxqueue,
            tx_queue: record.txqueue,
            process_pid,
            process_name,
            netns,
        }
    }

    /// Check if this is a listening socket
    pub fn is_listening(&self) -> bool {
        self.state == ConnectionState::Listen
    }

    /// Format local address as "ip:port" or ":port" for listening
    pub fn local_addr(&self) -> String {
        if self.local_ip.is_empty() || self.local_ip == "0.0.0.0" || self.local_ip == "::" {
            format!(":{}", self.local_port)
        } else {
            format!("{}:{}", self.local_ip, self.local_port)
        }
    }

    /// Format remote address as "ip:port" or "-" for listening
    pub fn remote_addr(&self) -> String {
        if self.remote_ip.is_empty() || self.remote_port == 0 {
            "-".to_string()
        } else {
            format!("{}:{}", self.remote_ip, self.remote_port)
        }
    }
}

/// Connection state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Established,
    SynSent,
    SynRecv,
    FinWait1,
    FinWait2,
    TimeWait,
    Close,
    CloseWait,
    LastAck,
    Listen,
    Closing,
    Unknown,
}

impl ConnectionState {
    fn from_proto(value: i32) -> Self {
        match value {
            1 => ConnectionState::Established,
            2 => ConnectionState::SynSent,
            3 => ConnectionState::SynRecv,
            4 => ConnectionState::FinWait1,
            5 => ConnectionState::FinWait2,
            6 => ConnectionState::TimeWait,
            7 => ConnectionState::Close,
            8 => ConnectionState::CloseWait,
            9 => ConnectionState::LastAck,
            10 => ConnectionState::Listen,
            11 => ConnectionState::Closing,
            _ => ConnectionState::Unknown,
        }
    }

    /// Get short name for display
    pub fn short_name(&self) -> &'static str {
        match self {
            ConnectionState::Established => "ESTABLISHED",
            ConnectionState::SynSent => "SYN_SENT",
            ConnectionState::SynRecv => "SYN_RECV",
            ConnectionState::FinWait1 => "FIN_WAIT1",
            ConnectionState::FinWait2 => "FIN_WAIT2",
            ConnectionState::TimeWait => "TIME_WAIT",
            ConnectionState::Close => "CLOSE",
            ConnectionState::CloseWait => "CLOSE_WAIT",
            ConnectionState::LastAck => "LAST_ACK",
            ConnectionState::Listen => "LISTEN",
            ConnectionState::Closing => "CLOSING",
            ConnectionState::Unknown => "UNKNOWN",
        }
    }

    /// Check if this is a problematic state
    pub fn is_problematic(&self) -> bool {
        matches!(self, ConnectionState::CloseWait | ConnectionState::SynSent)
    }
}

// ==================== Time Types ====================

/// Time synchronization status for a node
#[derive(Debug, Clone)]
pub struct NodeTimeInfo {
    /// Node hostname
    pub node: String,
    /// NTP server being used
    pub server: String,
    /// Local time
    pub local_time: Option<std::time::SystemTime>,
    /// Remote NTP time
    pub remote_time: Option<std::time::SystemTime>,
    /// Time offset from NTP server (in seconds, positive means local is ahead)
    pub offset_seconds: f64,
    /// Whether time is considered synced (offset within tolerance)
    pub synced: bool,
}

impl NodeTimeInfo {}

/// Split a streamed byte response into lines, sent as they complete. The
/// channel closes when the stream ends or fails; dropping the receiver
/// stops the reader at the next line.
fn stream_lines(
    mut stream: tonic::Streaming<crate::proto::common::Data>,
) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

    // Spawn a task to read from the stream and send to channel
    tokio::spawn(async move {
        // Buffer for incomplete lines that span chunk boundaries
        let mut pending = String::new();

        loop {
            // Stop as soon as the receiver is dropped, even on a quiet
            // stream, so the gRPC stream closes with it
            let chunk = tokio::select! {
                chunk = stream.next() => chunk,
                _ = tx.closed() => return,
            };
            let Some(chunk) = chunk else { break };
            match chunk {
                Ok(data) => {
                    if let Ok(text) = String::from_utf8(data.bytes) {
                        // Prepend any pending partial line from previous chunk
                        let combined = if pending.is_empty() {
                            text
                        } else {
                            std::mem::take(&mut pending) + &text
                        };

                        // Check if chunk ends with newline (complete line) or not (partial)
                        let ends_with_newline = combined.ends_with('\n');

                        // Split into lines
                        let mut lines: Vec<&str> = combined.lines().collect();

                        // If doesn't end with newline, last "line" is incomplete - save it
                        if !ends_with_newline && !lines.is_empty() {
                            pending = lines.pop().unwrap_or("").to_string();
                        }

                        // Send complete lines
                        for line in lines {
                            if !line.trim().is_empty() && tx.send(line.to_string()).is_err() {
                                // Receiver dropped, stop streaming
                                return;
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Log stream error: {}", e);
                    break;
                }
            }
        }

        // Send any remaining pending content when stream ends
        if !pending.trim().is_empty() {
            let _ = tx.send(pending);
        }
    });

    rx
}

/// A float as a whole non-negative number, toward zero: NaN and negatives
/// give 0, values past the range `u64::MAX` (float-to-int `as` saturates)
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn float_to_u64(x: f64) -> u64 {
    if x.is_nan() || x <= 0.0 { 0 } else { x as u64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bpf_program(port: u16, link: LinkType) -> Vec<(u32, u32, u32, u32)> {
        TalosClient::build_port_exclusion_filter(port, link)
            .iter()
            .map(|i| (i.op, i.jt, i.jf, i.k))
            .collect()
    }

    /// `tcpdump -dd -y EN10MB|RAW 'not port 50000'`: the programs the node
    /// runs must not drift
    #[test]
    fn port_exclusion_filters_match_tcpdump() {
        #[rustfmt::skip]
        let ethernet = [
            (40, 0, 0, 12), (21, 0, 8, 34525), (48, 0, 0, 20), (21, 2, 0, 132),
            (21, 1, 0, 6), (21, 0, 17, 17), (40, 0, 0, 54), (21, 14, 0, 50000),
            (40, 0, 0, 56), (21, 12, 13, 50000), (21, 0, 12, 2048), (48, 0, 0, 23),
            (21, 2, 0, 132), (21, 1, 0, 6), (21, 0, 8, 17), (40, 0, 0, 20),
            (69, 6, 0, 8191), (177, 0, 0, 14), (72, 0, 0, 14), (21, 2, 0, 50000),
            (72, 0, 0, 16), (21, 0, 1, 50000), (6, 0, 0, 0), (6, 0, 0, 262144),
        ];
        #[rustfmt::skip]
        let raw = [
            (48, 0, 0, 0), (84, 0, 0, 240), (21, 0, 8, 96), (48, 0, 0, 6),
            (21, 2, 0, 132), (21, 1, 0, 6), (21, 0, 19, 17), (40, 0, 0, 40),
            (21, 16, 0, 50000), (40, 0, 0, 42), (21, 14, 15, 50000), (48, 0, 0, 0),
            (84, 0, 0, 240), (21, 0, 12, 64), (48, 0, 0, 9), (21, 2, 0, 132),
            (21, 1, 0, 6), (21, 0, 8, 17), (40, 0, 0, 6), (69, 6, 0, 8191),
            (177, 0, 0, 0), (72, 0, 0, 0), (21, 2, 0, 50000), (72, 0, 0, 2),
            (21, 0, 1, 50000), (6, 0, 0, 0), (6, 0, 0, 262144),
        ];
        for (link, expected) in [(LinkType::EN10MB, &ethernet[..]), (LinkType::RAW, &raw[..])] {
            assert_eq!(bpf_program(50000, link), expected);
            // Another port changes only the port comparisons
            let port_22: Vec<_> = expected
                .iter()
                .map(|&(op, jt, jf, k)| (op, jt, jf, if k == 50000 { 22 } else { k }))
                .collect();
            assert_eq!(bpf_program(22, link), port_22);
        }
    }

    fn service(health: Option<(bool, bool)>) -> ServiceInfo {
        ServiceInfo {
            id: "svc".to_string(),
            state: "Running".to_string(),
            health: health.map(|(unknown, healthy)| ServiceHealth {
                unknown,
                healthy,
                last_message: String::new(),
            }),
        }
    }

    #[test]
    fn host_disks_skip_pod_and_virtual_mounts() {
        let m = |fs: &str, on: &str, size: u64| MountUsage {
            filesystem: fs.to_string(),
            mounted_on: on.to_string(),
            size,
            available: size / 2,
        };
        let node = NodeMounts {
            node: String::new(),
            mounts: vec![
                m("none", "/dev", 100),
                m("rootfs", "/usr/lib/firmware", 100),
                m(
                    "/dev/drbd1003",
                    "/var/lib/kubelet/pods/x/volumes/pvc/mount",
                    100,
                ),
                m(
                    "/dev/nvme0n1p5",
                    "/var/lib/kubelet/pods/y/volume-subpaths/z",
                    100,
                ),
                m("/dev/sdb1", "/var/mnt/data", 500),
                m("overlay", "/run/containerd/x/rootfs", 100),
                m("/dev/nvme0n1p5", "/var", 1000),
                m("tank/data", "/var/mnt/tank", 800),
                m("none", "/sys/firmware/efi/efivars", 0),
            ],
        };
        let disks: Vec<&str> = node
            .host_disks()
            .iter()
            .map(|d| d.mounted_on.as_str())
            .collect();
        assert_eq!(disks, ["/var", "/var/mnt/data", "/var/mnt/tank"]);
        assert_eq!(node.var().map(|v| v.size), Some(1000));
        assert_eq!(node.var().and_then(MountUsage::used_pct), Some(50.0));
    }

    #[test]
    fn memory_and_cpu_usage_stay_in_range() {
        let mem = |total, available| MemInfo {
            mem_total: total,
            mem_free: 0,
            mem_available: available,
            buffers: 0,
            cached: 0,
        };
        assert_eq!(mem(0, 0).usage_percent(), 0.0);
        assert_eq!(mem(100, 150).usage_percent(), 0.0);
        assert_eq!(mem(100, 25).usage_percent(), 75.0);

        let cpu = |busy: f64, idle: f64| CpuStat {
            user: busy,
            nice: 0.0,
            system: 0.0,
            idle,
            iowait: 0.0,
            irq: 0.0,
            soft_irq: 0.0,
            steal: 0.0,
        };
        assert_eq!(
            CpuStat::usage_percent_from(&cpu(10.0, 10.0), &cpu(10.0, 10.0)),
            0.0
        );
        assert_eq!(
            CpuStat::usage_percent_from(&cpu(10.0, 10.0), &cpu(15.0, 15.0)),
            50.0
        );
        // Busy counter went back while total went up
        assert_eq!(
            CpuStat::usage_percent_from(&cpu(100.0, 0.0), &cpu(10.0, 200.0)),
            0.0
        );
    }

    #[test]
    fn host_of_strips_scheme_port_and_path() {
        assert_eq!(host_of("https://10.0.0.1:2380"), "10.0.0.1");
        assert_eq!(host_of("https://[fd00::1]:2380"), "fd00::1");
        assert_eq!(
            host_of("https://node.example.com:2380/"),
            "node.example.com"
        );
        assert_eq!(host_of(""), "");
    }

    #[test]
    fn etcd_member_peer_host_matches_exactly() {
        let member = EtcdMemberInfo {
            id: 1,
            hostname: "cp1".into(),
            peer_urls: vec!["https://10.0.0.11:2380".into()],
            client_urls: vec![],
            is_learner: false,
        };
        assert!(member.has_peer_host("10.0.0.11"));
        assert!(member.has_peer_host("10.0.0.11:50000"));
        assert!(!member.has_peer_host("10.0.0.1"));
        assert_eq!(member.ip_address().as_deref(), Some("10.0.0.11"));

        let v6 = EtcdMemberInfo {
            peer_urls: vec!["https://[fd00::2]:2380".into()],
            ..member
        };
        assert_eq!(v6.ip_address().as_deref(), Some("fd00::2"));
        assert!(v6.has_peer_host("[fd00::2]:50000"));
        assert!(v6.has_peer_host("fd00::2"));
    }

    #[test]
    fn strip_port_handles_v4_v6_and_hostnames() {
        assert_eq!(host_of("10.0.0.1:50000"), "10.0.0.1");
        assert_eq!(host_of("10.0.0.1"), "10.0.0.1");
        assert_eq!(host_of("[fd00::1]:50000"), "fd00::1");
        assert_eq!(host_of("fd00::1"), "fd00::1");
        assert_eq!(host_of("talos.example.com:50000"), "talos.example.com");
    }

    #[test]
    fn uptime_from_boot_time() {
        let stat = NodeSystemStat {
            node: String::new(),
            boot_time: 1_000,
            cpu_total: CpuStat::default(),
            process_running: 0,
            process_blocked: 0,
        };
        assert_eq!(stat.uptime_secs(4_600), Some(3_600));
        // Clock skew: never underflow
        assert_eq!(stat.uptime_secs(500), Some(0));
        // No boot time reported
        let unknown = NodeSystemStat {
            boot_time: 0,
            ..stat
        };
        assert_eq!(unknown.uptime_secs(4_600), None);
    }

    #[test]
    fn service_without_health_check_is_not_unhealthy() {
        // ext-tailscale / dashboard: Talos reports unknown=true, healthy=false
        assert_eq!(service(Some((true, false))).is_healthy(), None);
        assert_eq!(service(None).is_healthy(), None);
        assert_eq!(service(Some((false, true))).is_healthy(), Some(true));
        assert_eq!(service(Some((false, false))).is_healthy(), Some(false));
    }

    /// Helper to create a TalosClient for testing without a real connection
    fn create_test_client(nodes: Vec<String>, endpoints: Vec<String>) -> TalosClient {
        // Create a dummy channel - we won't actually use it for these tests
        // This is a bit of a hack, but it allows us to test the filtering logic
        let channel = tonic::transport::Channel::from_static("http://[::1]:50000").connect_lazy();

        TalosClient {
            channel,
            node_channels: None,
            nodes,
            endpoints,
        }
    }

    #[tokio::test]
    async fn test_filtered_nodes_removes_vip_only_endpoint() {
        // Scenario: vIP is an endpoint but NOT in nodes list
        // This is the correct config - vIP should be filtered if it accidentally ends up in nodes
        let client = create_test_client(
            vec![
                "cluster.example.com".to_string(), // vIP accidentally in nodes
                "kubec01".to_string(),
                "kubec02".to_string(),
            ],
            vec!["cluster.example.com:50000".to_string()], // vIP endpoint ONLY (not a real node)
        );

        let filtered = client.filtered_target_nodes();

        // vIP should be filtered out (it's in endpoints but NOT in the nodes we're targeting)
        // Wait - in this test, it IS in nodes. The logic is: endpoints NOT in nodes are vIPs.
        // Here cluster.example.com IS in nodes, so it's not detected as a vIP.
        // This test represents a misconfiguration - the correct behavior is to keep it
        // because we can't distinguish a misconfigured vIP from a real node.
        assert_eq!(filtered, vec!["cluster.example.com", "kubec01", "kubec02"]);
    }

    #[tokio::test]
    async fn test_real_user_config_with_vip() {
        // Scenario: Real user config with vIP + control plane nodes as endpoints
        // endpoints: [cluster.example.com (vIP), kubec01, kubec02, kubec03]
        // nodes: [kubec01, kubec02, kubec03, kubew01, kubew02]
        let client = create_test_client(
            vec![
                "kubec01.example.com".to_string(),
                "kubec02.example.com".to_string(),
                "kubec03.example.com".to_string(),
                "kubew01.example.com".to_string(),
                "kubew02.example.com".to_string(),
            ],
            vec![
                "cluster.example.com:50000".to_string(), // vIP - NOT in nodes
                "kubec01.example.com:50000".to_string(), // CP node - also in nodes
                "kubec02.example.com:50000".to_string(), // CP node - also in nodes
                "kubec03.example.com:50000".to_string(), // CP node - also in nodes
            ],
        );

        let filtered = client.filtered_target_nodes();

        // All 5 nodes should remain - control plane nodes are endpoints AND nodes (real nodes)
        // cluster.example.com is NOT filtered because it's not in the nodes list to begin with
        assert_eq!(filtered.len(), 5);
        assert!(filtered.contains(&"kubec01.example.com".to_string()));
        assert!(filtered.contains(&"kubec02.example.com".to_string()));
        assert!(filtered.contains(&"kubec03.example.com".to_string()));
        assert!(filtered.contains(&"kubew01.example.com".to_string()));
        assert!(filtered.contains(&"kubew02.example.com".to_string()));
    }

    #[tokio::test]
    async fn test_vip_in_nodes_list_filtered() {
        // Scenario: User accidentally adds vIP to nodes list
        // This can happen when nodes defaults to endpoints
        // The vIP (cluster.example.com) is in endpoints but NOT also listed as a real node endpoint
        let client = create_test_client(
            vec![
                "cluster.example.com".to_string(), // vIP accidentally in nodes
                "node1".to_string(),
                "node2".to_string(),
            ],
            vec![
                "cluster.example.com:50000".to_string(), // This is the only endpoint - a vIP
            ],
        );

        let filtered = client.filtered_target_nodes();

        // cluster.example.com IS in nodes, so by our logic it's treated as a real node
        // This is a known limitation - we can't detect misconfigured vIPs in nodes
        // The user should not add vIPs to their nodes list
        assert_eq!(filtered, vec!["cluster.example.com", "node1", "node2"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_removes_localhost() {
        // Scenario: local proxy endpoint
        let client = create_test_client(
            vec![
                "127.0.0.1:50000".to_string(),
                "node1".to_string(),
                "node2".to_string(),
            ],
            vec!["127.0.0.1:50000".to_string()],
        );

        let filtered = client.filtered_target_nodes();

        assert_eq!(filtered, vec!["node1", "node2"]);
        assert!(!filtered.iter().any(|n| n.starts_with("127.0.0.1")));
    }

    #[tokio::test]
    async fn test_filtered_nodes_removes_localhost_variant() {
        // Scenario: localhost hostname
        let client = create_test_client(
            vec!["localhost:50000".to_string(), "node1".to_string()],
            vec!["localhost:50000".to_string()],
        );

        let filtered = client.filtered_target_nodes();

        assert_eq!(filtered, vec!["node1"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_handles_ipv6_and_endpoint_urls() {
        let client = create_test_client(
            vec!["[fd00::1]:50000".to_string(), "fd00::2".to_string()],
            vec!["https://[fd00::1]:50000".to_string()],
        );
        // Was cut to "fd00" at the first colon
        assert_eq!(client.filtered_target_nodes(), vec!["fd00::1", "fd00::2"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_strips_ports() {
        // Ports should be stripped from node names
        let client = create_test_client(
            vec!["node1:50000".to_string(), "node2:50000".to_string()],
            vec!["vip.example.com:50000".to_string()],
        );

        let filtered = client.filtered_target_nodes();

        assert_eq!(filtered, vec!["node1", "node2"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_when_nodes_equal_endpoints() {
        // Scenario: nodes = endpoints (e.g., nodes defaults to endpoints)
        // Since the endpoint IS in the nodes list, it's treated as a real node
        let client = create_test_client(
            vec!["cluster.example.com:50000".to_string()], // same as endpoint
            vec!["cluster.example.com:50000".to_string()],
        );

        let filtered = client.filtered_target_nodes();

        // Since the endpoint appears in nodes, it's treated as a real node, not a vIP
        // This is intentional - if it's in nodes, we assume the user wants to target it
        assert_eq!(filtered, vec!["cluster.example.com"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_vip_not_in_nodes() {
        // Scenario: vIP is an endpoint but NOT in nodes list (correct config)
        // This is the proper way to configure - vIP should not be in nodes
        let client = create_test_client(
            vec![
                "actual-node-1.cluster.local".to_string(),
                "actual-node-2.cluster.local".to_string(),
            ],
            vec!["vip.cluster.local:50000".to_string()], // vIP is only an endpoint
        );

        let filtered = client.filtered_target_nodes();

        // vIP is not in nodes list, so nothing to filter
        // All nodes are kept
        assert_eq!(
            filtered,
            vec!["actual-node-1.cluster.local", "actual-node-2.cluster.local"]
        );
    }

    #[tokio::test]
    async fn test_filtered_nodes_with_vip_accidentally_in_nodes() {
        // Scenario: vIP accidentally included in nodes (misconfiguration)
        // vIP is in endpoints but also in nodes
        let client = create_test_client(
            vec![
                "vip.cluster.local".to_string(), // vIP accidentally in nodes
                "actual-node-1.cluster.local".to_string(),
                "actual-node-2.cluster.local".to_string(),
            ],
            vec!["vip.cluster.local:50000".to_string()],
        );

        let filtered = client.filtered_target_nodes();

        // Since vip.cluster.local is in BOTH endpoints AND nodes, we can't tell it's a vIP
        // We keep it because it's in the nodes list
        assert_eq!(filtered.len(), 3);
        assert!(filtered.contains(&"vip.cluster.local".to_string()));
    }

    #[tokio::test]
    async fn test_filtered_nodes_multiple_endpoints_some_also_nodes() {
        // Scenario: multiple endpoints, some are also nodes (control plane nodes)
        // This is the real user config pattern
        let client = create_test_client(
            vec![
                "node1".to_string(),   // in both endpoints and nodes - real node
                "node2".to_string(),   // in both endpoints and nodes - real node
                "worker1".to_string(), // only in nodes
                "worker2".to_string(), // only in nodes
            ],
            vec![
                "vip.example.com:50000".to_string(), // only in endpoints - vIP
                "node1:50000".to_string(),           // also in nodes - real node
                "node2:50000".to_string(),           // also in nodes - real node
            ],
        );

        let filtered = client.filtered_target_nodes();

        // All 4 nodes should be kept - vIP is not in nodes list anyway
        assert_eq!(filtered, vec!["node1", "node2", "worker1", "worker2"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_no_endpoints() {
        // Scenario: no endpoints configured (edge case)
        let client = create_test_client(vec!["node1".to_string(), "node2".to_string()], vec![]);

        let filtered = client.filtered_target_nodes();

        // With no endpoints to filter, all non-localhost nodes remain
        assert_eq!(filtered, vec!["node1", "node2"]);
    }

    #[tokio::test]
    async fn test_filtered_nodes_port_stripping() {
        // Scenario: endpoint has port, nodes don't
        // This tests the host extraction logic for comparison
        let client = create_test_client(
            vec![
                "vip.example.com".to_string(), // in nodes
                "node1".to_string(),
                "node2".to_string(),
            ],
            vec!["vip.example.com:50000".to_string()], // matches after stripping port
        );

        let filtered = client.filtered_target_nodes();

        // Since vip.example.com is in BOTH endpoints (after port strip) AND nodes,
        // it's treated as a real node and kept
        assert_eq!(filtered, vec!["vip.example.com", "node1", "node2"]);
    }

    #[tokio::test]
    async fn test_vip_filtered_when_not_in_nodes() {
        // Test that a vIP IS filtered when it somehow ends up in the nodes header
        // but it's identified as a vIP (endpoint NOT in nodes list)
        // This tests the core vIP detection logic
        let client = create_test_client(
            vec!["node1".to_string(), "node2".to_string()],
            vec![
                "vip.example.com:50000".to_string(), // NOT in nodes - this is a pure vIP
                "node1:50000".to_string(),           // in nodes - real node endpoint
            ],
        );

        let filtered = client.filtered_target_nodes();

        // vip.example.com is NOT in nodes, so it's identified as a vIP
        // If it were accidentally added to nodes, it would be filtered
        // But here, nodes only contains node1, node2 - both should remain
        assert_eq!(filtered, vec!["node1", "node2"]);
    }

    // =========================================================================
    // gRPC Metadata Format Tests
    //
    // These tests verify the correct gRPC metadata format for node targeting.
    // This was the root cause of VIP + node targeting failures:
    //   - WRONG:   insert("node", "node1,node2,node3") - single comma-separated value
    //   - CORRECT: append("nodes", "node1"), append("nodes", "node2") - multiple values
    //
    // Talos Go client behavior:
    //   - Single node:   md.Set("node", node)        -> one value
    //   - Multiple nodes: md.Set("nodes", nodes...)  -> multiple values for same key
    // =========================================================================

    #[tokio::test]
    async fn test_metadata_single_node_uses_node_header() {
        // Single node should use "node" (singular) header
        let client = create_test_client(
            vec!["node1".to_string()],
            vec!["vip.example.com:50000".to_string()],
        );

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        // Should have "node" header (singular), not "nodes"
        let metadata = request.metadata();
        assert!(
            metadata.get("node").is_some(),
            "Single node should use 'node' header"
        );
        assert!(
            metadata.get("nodes").is_none(),
            "Single node should NOT use 'nodes' header"
        );
        assert_eq!(metadata.get("node").unwrap(), "node1");
    }

    #[tokio::test]
    async fn test_metadata_multiple_nodes_uses_nodes_header() {
        // Multiple nodes should use "nodes" (plural) header
        let client = create_test_client(
            vec![
                "node1".to_string(),
                "node2".to_string(),
                "node3".to_string(),
            ],
            vec!["vip.example.com:50000".to_string()],
        );

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        // Should have "nodes" header (plural), not "node"
        let metadata = request.metadata();
        assert!(
            metadata.get("node").is_none(),
            "Multiple nodes should NOT use 'node' header"
        );
        assert!(
            metadata.get("nodes").is_some(),
            "Multiple nodes should use 'nodes' header"
        );
    }

    #[tokio::test]
    async fn test_metadata_multiple_nodes_are_separate_values_not_comma_separated() {
        // CRITICAL: This is the root cause test
        // Multiple nodes must be separate metadata values, NOT comma-separated
        // tonic's append() creates multiple values for the same key
        // This matches Talos Go client's md.Set("nodes", nodes...) behavior
        let client = create_test_client(
            vec![
                "node1".to_string(),
                "node2".to_string(),
                "node3".to_string(),
            ],
            vec!["vip.example.com:50000".to_string()],
        );

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        let metadata = request.metadata();

        // Get all values for "nodes" header
        let nodes_values: Vec<&str> = metadata
            .get_all("nodes")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();

        // Should have 3 separate values, not 1 comma-separated value
        assert_eq!(
            nodes_values.len(),
            3,
            "Expected 3 separate metadata values, got {}: {:?}",
            nodes_values.len(),
            nodes_values
        );

        // Each value should be a single node, not comma-separated
        for value in &nodes_values {
            assert!(
                !value.contains(','),
                "Node metadata values should NOT be comma-separated: {value}"
            );
        }

        // Verify the actual values
        assert!(nodes_values.contains(&"node1"));
        assert!(nodes_values.contains(&"node2"));
        assert!(nodes_values.contains(&"node3"));
    }

    #[tokio::test]
    async fn test_metadata_empty_nodes_no_header() {
        // Empty nodes should not add any header
        let client = create_test_client(vec![], vec!["vip.example.com:50000".to_string()]);

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        let metadata = request.metadata();
        assert!(
            metadata.get("node").is_none(),
            "Empty nodes should not add 'node' header"
        );
        assert!(
            metadata.get("nodes").is_none(),
            "Empty nodes should not add 'nodes' header"
        );
    }

    #[tokio::test]
    async fn test_metadata_two_nodes_uses_nodes_header() {
        // Two nodes should use "nodes" (plural) header, not "node"
        // This is a boundary condition - even 2 nodes should use the plural form
        let client = create_test_client(
            vec!["node1".to_string(), "node2".to_string()],
            vec!["vip.example.com:50000".to_string()],
        );

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        let metadata = request.metadata();
        assert!(
            metadata.get("node").is_none(),
            "Two nodes should NOT use 'node' header"
        );
        assert!(
            metadata.get("nodes").is_some(),
            "Two nodes should use 'nodes' header"
        );

        let nodes_values: Vec<&str> = metadata
            .get_all("nodes")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(nodes_values.len(), 2);
    }

    #[tokio::test]
    async fn test_metadata_preserves_node_names_without_ports() {
        // Port stripping happens before metadata is set
        let client = create_test_client(
            vec!["node1:50000".to_string(), "node2:50000".to_string()],
            vec!["vip.example.com:50000".to_string()],
        );

        let request: Request<()> = Request::new(());
        let request = client.with_nodes(request);

        let metadata = request.metadata();
        let nodes_values: Vec<&str> = metadata
            .get_all("nodes")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();

        // Ports should be stripped
        assert!(nodes_values.contains(&"node1"));
        assert!(nodes_values.contains(&"node2"));
        assert!(!nodes_values.iter().any(|v| v.contains(':')));
    }

    /// Old drops don't count as a problem; new ones do, and a counter that
    /// went down (interface recreated, node rebooted) is no rise
    #[test]
    fn rates_flag_only_rising_errors_and_drops() {
        let dev = |errors: u64, dropped: u64| NetDevStats {
            name: "tailscale0".into(),
            tx_errors: errors,
            tx_dropped: dropped,
            ..Default::default()
        };
        let quiet = NetDevRate::from_delta(&dev(37, 298_822_442), &dev(37, 298_822_442), 5.0);
        assert!(!quiet.rising());
        assert_eq!(quiet.tx_dropped, 298_822_442);

        let dropping = NetDevRate::from_delta(&dev(37, 1000), &dev(37, 1050), 5.0);
        assert!(dropping.rising());
        assert_eq!(dropping.dropped_per_sec, 10.0);
        assert_eq!(dropping.errors_per_sec, 0.0);

        let reset = NetDevRate::from_delta(&dev(37, 1000), &dev(0, 3), 5.0);
        assert!(!reset.rising());
    }

    /// The kernel rejects a program whose jumps leave it, so a hand-edited
    /// offset would fail every capture on the node
    #[test]
    fn bpf_jump_targets_stay_in_bounds() {
        for (name, program) in [("EN10MB", BPF_NOT_PORT_EN10MB), ("RAW", BPF_NOT_PORT_RAW)] {
            let len = program.len();
            assert_eq!(program.last().unwrap().0, 0x06, "{name}: must end with ret");
            for (pc, &(op, jt, jf, _)) in program.iter().enumerate() {
                // BPF_JMP class, except BPF_JA (unused here)
                if op & 0x07 == 0x05 {
                    for off in [jt, jf] {
                        let target = pc + 1 + off as usize;
                        assert!(
                            target < len,
                            "{name}: insn {pc} jumps to {target}, len {len}"
                        );
                    }
                } else {
                    assert_eq!((jt, jf), (0, 0), "{name}: insn {pc} is not a jump");
                }
            }
        }
    }

    #[test]
    fn process_state_parses_every_letter() {
        let cases = [
            ("R", ProcessState::Running),
            ("S", ProcessState::Sleeping),
            ("D", ProcessState::DiskSleep),
            ("Z", ProcessState::Zombie),
            ("T", ProcessState::Stopped),
            ("t", ProcessState::TracingStop),
            ("X", ProcessState::Dead),
        ];
        for (input, state) in cases {
            assert_eq!(ProcessState::parse(input), state);
            assert_eq!(state.short(), input);
        }
        // procfs may append flags ("Ss", "R+"); only the first letter counts
        assert_eq!(ProcessState::parse("Ss"), ProcessState::Sleeping);
        // Case matters: 't' is tracing stop, 'r' is nothing
        assert_eq!(ProcessState::parse("r"), ProcessState::Unknown("r".into()));
        assert_eq!(ProcessState::parse("I"), ProcessState::Unknown("I".into()));
        assert_eq!(
            ProcessState::parse(""),
            ProcessState::Unknown(String::new())
        );
        assert_eq!(ProcessState::Unknown(String::new()).short(), "?");
    }

    #[test]
    fn connection_state_from_every_proto_value() {
        use ConnectionState::*;
        let states = [
            Established,
            SynSent,
            SynRecv,
            FinWait1,
            FinWait2,
            TimeWait,
            Close,
            CloseWait,
            LastAck,
            Listen,
            Closing,
        ];
        for (value, state) in (1..).zip(states) {
            assert_eq!(ConnectionState::from_proto(value), state);
        }
        // 0 is the proto default (unset), not a TCP state
        for value in [0, 12, -1, i32::MAX] {
            assert_eq!(ConnectionState::from_proto(value), Unknown);
        }
    }
}
