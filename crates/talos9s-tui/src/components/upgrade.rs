//! Upgrade view: can the cluster roll to its target now, and if not, why?
//!
//! The same plan as `talos9s upgrade plan` (`crate::upgrade::gather`):
//! reads everything, changes nothing. Refreshed with `r` only: a plan reads
//! every node and fetches a kubeconfig, too much to repeat on a timer.

use color_eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, MouseEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap},
};
use talos9s_core::upgrade::config::UpgradeConfig;
use talos9s_core::upgrade::plan::{Check, NodeStep, Plan, PlanOptions, Role, Verdict};
use talos9s_core::{AsyncState, HasHealth};

use crate::action::Action;
use crate::components::Component;
use crate::ui_ext::{HealthIndicatorExt, KEY};
use crate::upgrade::report::{self, ConfigSource};

/// What one plan loaded
#[derive(Debug, Clone)]
pub struct UpgradeData {
    pub plan: Plan,
    pub source: ConfigSource,
}

#[derive(Clone, Default)]
pub struct UpgradeComponent {
    state: AsyncState<UpgradeData>,
    /// talosconfig context of the cluster
    context: Option<String>,
    /// talosconfig path given with `--config`
    config_path: Option<String>,
    /// The selected check, by index into `plan.checks`
    selected: usize,
    table_state: TableState,
    rows: crate::ui_ext::RowHits,
}

impl UpgradeComponent {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_context(&mut self, context: Option<String>) {
        self.context = context;
    }

    pub fn set_config_path(&mut self, config_path: Option<String>) {
        self.config_path = config_path;
    }

    pub fn set_error(&mut self, error: String) {
        self.state.set_error(error);
    }

    /// Plan with the context's default upgrade config, as the headless
    /// command does without options
    pub async fn refresh(&mut self) -> Result<()> {
        let Some(context) = self.context.clone() else {
            self.state
                .set_error("No talosconfig context for this cluster".to_string());
            return Ok(());
        };
        self.state.start_loading();
        let (config, source): (UpgradeConfig, ConfigSource) =
            match report::load_config(&context, None) {
                Ok(loaded) => loaded,
                Err(e) => {
                    self.state.set_error(format!("Upgrade config: {e}"));
                    return Ok(());
                }
            };
        let opts = PlanOptions::default();
        let request = crate::upgrade::gather::Request {
            context: &context,
            talosconfig: self.config_path.as_deref(),
            config: &config,
            config_dir: source.path.as_deref().and_then(std::path::Path::parent),
            opts: &opts,
        };
        match crate::upgrade::gather::plan(&request).await {
            Ok(plan) => self.state.set_data(UpgradeData { plan, source }),
            Err(e) => self.state.set_error(e),
        }
        Ok(())
    }

    fn data(&self) -> Option<&UpgradeData> {
        self.state.data()
    }

    fn checks(&self) -> &[Check] {
        self.data().map_or(&[], |d| d.plan.checks.as_slice())
    }

    fn select(&mut self, i: usize) {
        if i < self.checks().len() {
            self.selected = i;
            self.table_state.select(Some(i));
        }
    }

    /// The headless command for this cluster, to copy
    pub fn command(&self) -> String {
        let context = self.context.as_deref().unwrap_or("<context>");
        let quoted = if context
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
        {
            context.to_string()
        } else {
            format!("'{}'", context.replace('\'', r"'\''"))
        };
        format!("talos9s upgrade plan --context {quoted}")
    }

    fn draw_summary(&self, frame: &mut Frame, area: Rect, data: &UpgradeData) {
        let plan = &data.plan;
        use talos9s_core::upgrade::plan::Outcome;
        // With nothing to roll a failed check blocks nothing yet: the
        // counts and the checks below still show it
        let (text, color) = match plan.outcome {
            _ if plan.nothing_to_roll() => ("UP TO DATE", Color::Gray),
            Outcome::Ready => ("READY", Color::Green),
            Outcome::Failed => ("NOT READY", Color::Red),
            Outcome::Unknown => ("NOT READY", Color::Yellow),
        };
        let c = plan.counts;
        let config = match &data.source.path {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let sha: String = data
                    .source
                    .sha256
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(8)
                    .collect();
                format!("config {name} ({sha})")
            }
            None => "no upgrade config".to_string(),
        };
        let line = Line::from(vec![
            Span::styled(
                text,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  → {}",
                plan.target.as_deref().unwrap_or("no target")
            )),
            Span::styled(
                format!(
                    "  {} failed · {} unknown · {} passed  ",
                    c.fail, c.unknown, c.pass
                ),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(config, Style::default().fg(Color::DarkGray)),
        ]);
        frame.render_widget(
            Paragraph::new(line).block(Block::default().borders(Borders::BOTTOM)),
            area,
        );
    }

    fn draw_nodes(frame: &mut Frame, area: Rect, plan: &Plan) {
        let mut nodes: Vec<_> = plan.nodes.iter().collect();
        nodes.sort_by_key(|n| (n.order.is_none(), n.order, n.name.clone()));
        let rows = nodes.into_iter().map(|n| {
            let step = match n.step {
                NodeStep::Rolls => Span::raw("rolls"),
                NodeStep::Current => Span::styled("current", Style::default().fg(Color::DarkGray)),
                NodeStep::Excluded => {
                    Span::styled("excluded", Style::default().fg(Color::DarkGray))
                }
                NodeStep::Undecided => {
                    Span::styled("undecided", Style::default().fg(Color::Yellow))
                }
            };
            let image = n
                .target_image
                .as_deref()
                .and_then(|t| talos9s_core::upgrade::image::InstallImage::parse(t).ok())
                .map(|i| short_image(&i))
                .unwrap_or_else(|| "-".to_string());
            Row::new(vec![
                Cell::from(
                    n.order
                        .map(|o| o.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                ),
                Cell::from(n.name.clone()),
                Cell::from(match n.role {
                    Role::ControlPlane => "control plane",
                    Role::Worker => "worker",
                }),
                Cell::from(n.running.clone().unwrap_or_else(|| "?".to_string())),
                Cell::from(step),
                Cell::from(if n.drift {
                    format!("{image} (drift)")
                } else {
                    image
                }),
            ])
        });
        let name_w = plan
            .nodes
            .iter()
            .map(|n| n.name.chars().count())
            .max()
            .unwrap_or(4)
            .max(4);
        let widths = [
            Constraint::Length(3),
            Constraint::Length(talos9s_core::convert::to_u16(name_w)),
            Constraint::Length(13),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Min(10),
        ];
        let header = Row::new(["#", "NODE", "ROLE", "RUNNING", "STEP", "TARGET"])
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(Table::new(rows, widths).header(header), area);
    }

    fn draw_checks(&mut self, frame: &mut Frame, area: Rect) {
        let checks: Vec<Check> = self.checks().to_vec();
        let rows = checks.iter().map(|c| {
            let (symbol, color) = c.verdict.health().symbol_and_color();
            let subject = match &c.node {
                Some(node) => format!("{} · {node}", c.title),
                None => c.title.clone(),
            };
            Row::new(vec![
                Cell::from(Span::styled(symbol, Style::default().fg(color))),
                Cell::from(subject),
                Cell::from(talos9s_core::kubernetes::printable(&c.reason)),
            ])
        });
        let subject_w = checks
            .iter()
            .map(|c| c.title.chars().count() + c.node.as_ref().map_or(0, |n| n.chars().count() + 3))
            .max()
            .unwrap_or(10)
            .min(40);
        let widths = [
            Constraint::Length(1),
            Constraint::Length(talos9s_core::convert::to_u16(subject_w)),
            Constraint::Min(10),
        ];
        let table = Table::new(rows, widths)
            .block(Block::default().borders(Borders::TOP).title(" Checks "))
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        self.table_state
            .select((!checks.is_empty()).then_some(self.selected));
        frame.render_stateful_widget(table, area, &mut self.table_state);
        self.rows =
            crate::ui_ext::RowHits::new(area, false, 1, self.table_state.offset(), checks.len());
    }

    fn draw_detail(&self, frame: &mut Frame, area: Rect, plan: &Plan) {
        let mut lines: Vec<Line> = Vec::new();
        if let Some(c) = plan.checks.get(self.selected) {
            let (_, color) = c.verdict.health().symbol_and_color();
            let verdict = match c.verdict {
                Verdict::Pass => "pass",
                Verdict::Fail => "fail",
                Verdict::Unknown => "unknown",
            };
            lines.push(Line::from(vec![
                Span::styled(verdict, Style::default().fg(color)),
                Span::raw(format!(
                    " {}",
                    talos9s_core::kubernetes::printable(&c.reason)
                )),
            ]));
            for d in &c.details {
                lines.push(Line::raw(format!(
                    "  {}",
                    talos9s_core::kubernetes::printable(d)
                )));
            }
        }
        if !plan.deferred.is_empty() {
            let later: Vec<String> = plan
                .deferred
                .iter()
                .map(|d| format!("{} at {}", d.name, d.when.name()))
                .collect();
            lines.push(Line::styled(
                format!("Later, not run by a plan: {}", later.join(", ")),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if !plan.disabled.is_empty() {
            let off: Vec<&str> = plan.disabled.iter().map(|b| b.name()).collect();
            lines.push(Line::styled(
                format!("Turned off by the config: {}", off.join(", ")),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let para = Paragraph::new(lines)
            .block(Block::default().borders(Borders::TOP))
            .wrap(Wrap { trim: false });
        frame.render_widget(para, area);
    }
}

/// `factory.talos.dev/installer/ce4c9805…:v1.14.6`: the schematic cut, the
/// rest kept
fn short_image(image: &talos9s_core::upgrade::image::InstallImage) -> String {
    let repository = match image.schematic() {
        Some(id) => {
            let short: String = id.chars().take(8).collect();
            image.repository.replace(id, &format!("{short}…"))
        }
        None => image.repository.clone(),
    };
    format!("{}/{repository}:{}", image.registry, image.tag)
}

impl Component for UpgradeComponent {
    fn handle_key_event(&mut self, key: KeyEvent) -> Result<Option<Action>> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => Ok(Some(Action::Back)),
            _ if let Some(step) = crate::ui_ext::Move::from_key(&key) => {
                if let Some(i) = crate::ui_ext::moved(self.selected, self.checks().len(), step) {
                    self.select(i);
                }
                Ok(None)
            }
            KeyCode::Char('r') => Ok(Some(Action::Refresh)),
            KeyCode::Char('y') => {
                crate::clipboard::copy_to_clipboard(self.command());
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn update(&mut self, _action: Action) -> Result<Option<Action>> {
        // No auto-refresh: a plan is refreshed with `r`
        Ok(None)
    }

    fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Result<Option<Action>> {
        if let Some(i) = self.rows.clicked(&mouse) {
            self.select(i);
        }
        Ok(None)
    }

    fn key_hints(&self) -> Option<Line<'static>> {
        Some(Line::from(vec![
            Span::styled("<j/k>", KEY),
            Span::raw(" select  "),
            Span::styled("<r>", KEY),
            Span::raw(" plan again  "),
            Span::styled("<y>", KEY),
            Span::raw(" copy command"),
        ]))
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect) -> Result<()> {
        if crate::ui_ext::draw_load_gate(
            frame,
            area,
            self.state.is_loading() && !self.state.has_data(),
            self.state.error().filter(|_| !self.state.has_data()),
            "Planning: reading every node and the cluster…",
        ) {
            return Ok(());
        }
        let Some(data) = self.data().cloned() else {
            let hint =
                Paragraph::new("Press r to plan").style(Style::default().fg(Color::DarkGray));
            frame.render_widget(hint, area);
            return Ok(());
        };
        let nodes_h = talos9s_core::convert::to_u16(data.plan.nodes.len() + 1);
        let selected = data.plan.checks.get(self.selected);
        let detail_h = talos9s_core::convert::to_u16(
            2 + selected.map_or(0, |c| c.details.len()).min(8)
                + usize::from(!data.plan.deferred.is_empty())
                + usize::from(!data.plan.disabled.is_empty()),
        );
        let [summary, nodes, checks, detail] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(nodes_h),
            Constraint::Min(4),
            Constraint::Length(detail_h),
        ])
        .areas(area);
        self.draw_summary(frame, summary, &data);
        Self::draw_nodes(frame, nodes, &data.plan);
        self.draw_checks(frame, checks);
        self.draw_detail(frame, detail, &data.plan);
        Ok(())
    }
}

impl crate::components::BackgroundRefresh for UpgradeComponent {
    fn adopt_refresh(&mut self, refreshed: Self) {
        self.state = refreshed.state;
        let len = self.checks().len();
        self.selected = self.selected.min(len.saturating_sub(1));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn plan() -> Plan {
        use talos9s_core::upgrade::plan::{Counts, Outcome, PlanNode};
        Plan {
            context: "lab".to_string(),
            target: Some("v1.14.6".to_string()),
            nodes: vec![PlanNode {
                name: "lab-w1".to_string(),
                ip: "192.0.2.21".to_string(),
                role: Role::Worker,
                running: Some("v1.13.4".to_string()),
                target_image: Some("ghcr.io/siderolabs/installer:v1.14.6".to_string()),
                drift: false,
                step: NodeStep::Rolls,
                order: Some(1),
            }],
            checks: vec![
                Check {
                    id: "drbd".to_string(),
                    title: "DRBD".to_string(),
                    node: None,
                    verdict: Verdict::Fail,
                    reason: "lab-w1: db/data → lab-w2: SyncTarget".to_string(),
                    details: vec![
                        "lab-w1: db/data → lab-w2: SyncTarget".to_string(),
                        "lab-w2: x".to_string(),
                    ],
                },
                Check {
                    id: "lease".to_string(),
                    title: "Upgrade lease".to_string(),
                    node: None,
                    verdict: Verdict::Pass,
                    reason: "free".to_string(),
                    details: vec![],
                },
            ],
            deferred: vec![],
            disabled: vec![],
            counts: Counts {
                pass: 1,
                fail: 1,
                unknown: 0,
            },
            outcome: Outcome::Failed,
        }
    }

    pub(crate) fn loaded() -> UpgradeComponent {
        let mut c = UpgradeComponent::new();
        c.set_context(Some("lab".to_string()));
        c.state.set_data(UpgradeData {
            plan: plan(),
            source: ConfigSource {
                path: None,
                sha256: None,
            },
        });
        c
    }

    fn screen(c: &mut UpgradeComponent, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| c.draw(f, f.area()).unwrap()).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn draws_the_plan() {
        let mut c = loaded();
        let text = screen(&mut c, 100, 20);
        assert!(text.contains("NOT READY"), "{text}");
        assert!(text.contains("lab-w1"), "{text}");
        assert!(text.contains("DRBD"), "{text}");
        assert!(text.contains("lab-w2: x"), "{text}");
    }

    #[test]
    fn moves_between_checks_and_copies_the_command() {
        let mut c = loaded();
        c.handle_key_event(KeyEvent::from(KeyCode::Char('j')))
            .unwrap();
        assert_eq!(c.selected, 1);
        c.handle_key_event(KeyEvent::from(KeyCode::Char('j')))
            .unwrap();
        assert_eq!(c.selected, 1);
        assert_eq!(c.command(), "talos9s upgrade plan --context lab");
        c.set_context(Some("my lab".to_string()));
        assert_eq!(c.command(), "talos9s upgrade plan --context 'my lab'");
        assert!(matches!(
            c.handle_key_event(KeyEvent::from(KeyCode::Char('r')))
                .unwrap(),
            Some(Action::Refresh)
        ));
    }

    #[test]
    fn shortens_factory_images() {
        let id = "ce4c980550dd2ab1b17bbf2b08801c7eb59418eafe8f279833297925d67c7515";
        let image = talos9s_core::upgrade::image::InstallImage::parse(&format!(
            "factory.talos.dev/installer/{id}:v1.14.6"
        ))
        .unwrap();
        assert_eq!(
            short_image(&image),
            "factory.talos.dev/installer/ce4c9805…:v1.14.6"
        );
    }
}
