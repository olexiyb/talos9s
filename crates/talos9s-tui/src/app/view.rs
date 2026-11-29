//! The view on the right of the workspace and its one dispatch point

use crate::components::containers::ContainersSettings;
use crate::components::multi_logs::{ALL_LEVELS, LevelFilter};
use crate::components::network::NetworkSettings;
use crate::components::processes;
use crate::components::volumes::VolumesViewState;
use crate::components::workloads;
use crate::components::{
    BackgroundRefresh, Component, ContainersComponent, DiagnosticsComponent, EtcdComponent,
    GroupComponent, KubernetesComponent, LifecycleComponent, MultiLogsComponent,
    NetworkStatsComponent, NodeInfoComponent, OperationsComponent, ProcessesComponent,
    SecurityComponent, StorageComponent, UpgradeComponent, VolumesComponent,
    WorkloadHealthComponent,
};
use tokio::task::JoinHandle;

/// What the right side shows; the views with a component carry it in
/// [`ViewComponent`]
#[derive(Debug, Clone, PartialEq)]
pub(super) enum View {
    Cluster,
    MultiLogs,
    Etcd,
    Processes,
    Containers,
    Network,
    Diagnostics,
    Security,
    Lifecycle,
    Workloads,
    Kubernetes,
    Volumes,
    Storage,
    NodeInfo,
    Operations,
    Upgrade,
    Group,
    /// A menu view with nothing to show for the selection (`App::hint`)
    Hint,
    /// The KubeSpan peer matrix of `App::kubespan_nodes`, drawn by the
    /// cluster component from its own data
    KubeSpanMatrix,
}

/// The component of the view on the right. The dashboard lives outside it:
/// it isn't replaced, cached or refreshed in the background like these.
pub(super) enum ViewComponent {
    MultiLogs(Box<MultiLogsComponent>),
    Etcd(Box<EtcdComponent>),
    Processes(Box<ProcessesComponent>),
    Containers(Box<ContainersComponent>),
    Network(Box<NetworkStatsComponent>),
    Diagnostics(Box<DiagnosticsComponent>),
    Security(Box<SecurityComponent>),
    Lifecycle(Box<LifecycleComponent>),
    Workloads(Box<WorkloadHealthComponent>),
    Kubernetes(Box<KubernetesComponent>),
    Volumes(Box<VolumesComponent>),
    Storage(Box<StorageComponent>),
    NodeInfo(Box<NodeInfoComponent>),
    Operations(Box<OperationsComponent>),
    Upgrade(Box<UpgradeComponent>),
    Group(Box<GroupComponent>),
}

/// `$body` with `$c` bound to the component, whichever view it is
macro_rules! each {
    ($value:expr, $c:ident => $body:expr) => {
        match $value {
            ViewComponent::MultiLogs($c) => $body,
            ViewComponent::Etcd($c) => $body,
            ViewComponent::Processes($c) => $body,
            ViewComponent::Containers($c) => $body,
            ViewComponent::Network($c) => $body,
            ViewComponent::Diagnostics($c) => $body,
            ViewComponent::Security($c) => $body,
            ViewComponent::Lifecycle($c) => $body,
            ViewComponent::Workloads($c) => $body,
            ViewComponent::Kubernetes($c) => $body,
            ViewComponent::Volumes($c) => $body,
            ViewComponent::Storage($c) => $body,
            ViewComponent::NodeInfo($c) => $body,
            ViewComponent::Operations($c) => $body,
            ViewComponent::Upgrade($c) => $body,
            ViewComponent::Group($c) => $body,
        }
    };
}

/// Run `refresh()` on a clone in a spawned task, recording a failure as the
/// clone's error, and hand the clone back as `$variant`. (A macro because
/// each component's `refresh` is an inherent async method.)
macro_rules! spawn_refresh {
    ($component:expr, $variant:path) => {{
        let mut component = $component.clone();
        tokio::spawn(async move {
            if let Err(e) = component.refresh().await {
                component.set_error(e.to_string());
            }
            $variant(component)
        })
    }};
}

/// View settings that outlive the view: the next one of its kind starts
/// with them, and they are saved for the next run
#[derive(Debug, Clone)]
pub(super) struct ViewSettings {
    pub(super) log_levels: LevelFilter,
    /// Logs wrap long lines (`w`): the Logs view and the Workloads and
    /// Containers views' logs
    pub(super) log_wrap: bool,
    pub(super) volumes: Option<VolumesViewState>,
    pub(super) processes_sort: processes::SortBy,
    pub(super) network: NetworkSettings,
    /// Virtual block devices shown in the node and group storage views (`A`)
    pub(super) storage_show_all: bool,
    pub(super) workloads: workloads::WorkloadsSettings,
    pub(super) containers: ContainersSettings,
    /// The operation picked in Operations: moving to another node keeps it
    pub(super) operation: Option<crate::operations::OpKind>,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            log_levels: ALL_LEVELS,
            log_wrap: false,
            volumes: None,
            processes_sort: Default::default(),
            network: Default::default(),
            storage_show_all: false,
            workloads: Default::default(),
            containers: Default::default(),
            operation: None,
        }
    }
}

impl ViewComponent {
    /// Record the settings of this view that carry over
    pub(super) fn carry_over(&self, settings: &mut ViewSettings) {
        match self {
            ViewComponent::MultiLogs(l) => {
                settings.log_levels = l.level_filter();
                settings.log_wrap = l.wrap();
            }
            ViewComponent::Volumes(v) => settings.volumes = Some(v.view_state()),
            ViewComponent::Processes(p) => settings.processes_sort = p.sort_by(),
            ViewComponent::Containers(c) => {
                settings.containers = c.settings();
                settings.log_wrap = c.log_wrap();
            }
            ViewComponent::Network(n) => settings.network = n.settings(),
            ViewComponent::Operations(o) => {
                settings.log_wrap = o.log_wrap();
                settings.operation = Some(o.operation());
            }
            ViewComponent::Storage(s) => settings.storage_show_all = s.show_all(),
            ViewComponent::Workloads(w) => {
                settings.workloads = w.settings();
                settings.log_wrap = w.log_wrap();
            }
            ViewComponent::Kubernetes(k) => settings.log_wrap = k.log_wrap(),
            ViewComponent::Group(g) => {
                if let Some(show_all) = g.storage_show_all() {
                    settings.storage_show_all = show_all;
                }
            }
            _ => {}
        }
    }

    pub(super) fn view(&self) -> View {
        match self {
            ViewComponent::MultiLogs(_) => View::MultiLogs,
            ViewComponent::Etcd(_) => View::Etcd,
            ViewComponent::Processes(_) => View::Processes,
            ViewComponent::Containers(_) => View::Containers,
            ViewComponent::Network(_) => View::Network,
            ViewComponent::Diagnostics(_) => View::Diagnostics,
            ViewComponent::Security(_) => View::Security,
            ViewComponent::Lifecycle(_) => View::Lifecycle,
            ViewComponent::Workloads(_) => View::Workloads,
            ViewComponent::Kubernetes(_) => View::Kubernetes,
            ViewComponent::Volumes(_) => View::Volumes,
            ViewComponent::Storage(_) => View::Storage,
            ViewComponent::NodeInfo(_) => View::NodeInfo,
            ViewComponent::Operations(_) => View::Operations,
            ViewComponent::Upgrade(_) => View::Upgrade,
            ViewComponent::Group(_) => View::Group,
        }
    }

    pub(super) fn component(&self) -> &dyn Component {
        each!(self, c => c.as_ref())
    }

    pub(super) fn component_mut(&mut self) -> &mut dyn Component {
        each!(self, c => c.as_mut())
    }

    pub(super) fn set_error(&mut self, error: String) {
        each!(self, c => c.set_error(error));
    }

    /// Start a refresh on a clone, off the event loop. Logs stream and
    /// network refreshes in the background on its own: they have none.
    pub(super) fn spawn_refresh(&self) -> Option<JoinHandle<ViewComponent>> {
        Some(match self {
            ViewComponent::MultiLogs(_)
            | ViewComponent::Network(_)
            | ViewComponent::Operations(_) => {
                return None;
            }
            ViewComponent::Etcd(c) => spawn_refresh!(c, ViewComponent::Etcd),
            ViewComponent::Upgrade(c) => spawn_refresh!(c, ViewComponent::Upgrade),
            ViewComponent::Processes(c) => spawn_refresh!(c, ViewComponent::Processes),
            ViewComponent::Containers(c) => spawn_refresh!(c, ViewComponent::Containers),
            ViewComponent::Diagnostics(c) => spawn_refresh!(c, ViewComponent::Diagnostics),
            ViewComponent::Security(c) => spawn_refresh!(c, ViewComponent::Security),
            ViewComponent::Lifecycle(c) => spawn_refresh!(c, ViewComponent::Lifecycle),
            ViewComponent::Workloads(c) => spawn_refresh!(c, ViewComponent::Workloads),
            ViewComponent::Kubernetes(c) => spawn_refresh!(c, ViewComponent::Kubernetes),
            ViewComponent::Volumes(c) => spawn_refresh!(c, ViewComponent::Volumes),
            ViewComponent::Storage(c) => spawn_refresh!(c, ViewComponent::Storage),
            ViewComponent::NodeInfo(c) => spawn_refresh!(c, ViewComponent::NodeInfo),
            ViewComponent::Group(c) => spawn_refresh!(c, ViewComponent::Group),
        })
    }

    /// Take what a finished refresh loaded; one of another view (the view
    /// changed while it ran) is dropped
    pub(super) fn adopt_refresh(&mut self, refreshed: ViewComponent) {
        use ViewComponent as V;
        match (self, refreshed) {
            (V::Etcd(c), V::Etcd(r)) => c.adopt_refresh(*r),
            (V::Upgrade(c), V::Upgrade(r)) => c.adopt_refresh(*r),
            (V::Processes(c), V::Processes(r)) => c.adopt_refresh(*r),
            (V::Containers(c), V::Containers(r)) => c.adopt_refresh(*r),
            (V::Diagnostics(c), V::Diagnostics(r)) => c.adopt_refresh(*r),
            (V::Security(c), V::Security(r)) => c.adopt_refresh(*r),
            (V::Lifecycle(c), V::Lifecycle(r)) => c.adopt_refresh(*r),
            (V::Workloads(c), V::Workloads(r)) => c.adopt_refresh(*r),
            (V::Kubernetes(c), V::Kubernetes(r)) => c.adopt_refresh(*r),
            (V::Volumes(c), V::Volumes(r)) => c.adopt_refresh(*r),
            (V::Storage(c), V::Storage(r)) => c.adopt_refresh(*r),
            (V::NodeInfo(c), V::NodeInfo(r)) => c.adopt_refresh(*r),
            (V::Group(c), V::Group(r)) => c.adopt_refresh(*r),
            _ => {}
        }
    }
}
