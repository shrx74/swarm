//! Live map tab: orchestrator -> worker agents -> tasks/subtasks with dependency arrows and lock tags.

use std::collections::{BTreeMap, HashMap, HashSet};

use swarm_core::TaskId;
use swarm_engine::{AgentRow, EventRow, TaskRow};

use crate::truncate_chars;

/// Outer padding around the canvas content.
pub const CANVAS_PADDING: f32 = 20.0;
/// Width of each column in the worker/task grid.
pub const COL_WIDTH: f32 = 188.0;
/// Horizontal gap between columns.
pub const COL_GAP: f32 = 28.0;
/// Width of an agent node box.
pub const AGENT_WIDTH: f32 = 180.0;
/// Height of an agent node box.
pub const AGENT_HEIGHT: f32 = 48.0;
/// Vertical gap between the orchestrator row and the worker row.
pub const TIER_GAP: f32 = 38.0;
/// Vertical gap between stacked task nodes.
pub const TASK_GAP: f32 = 14.0;
/// Base height of a task node without lock tags.
pub const TASK_HEIGHT: f32 = 48.0;
/// Height of a running task node that carries lock tags.
pub const TASK_HEIGHT_WITH_TAGS: f32 = 68.0;
/// Height of the Unassigned column header pill.
pub const UNASSIGNED_HEADER_HEIGHT: f32 = 28.0;
/// Maximum number of lock tags shown directly on a running node before `+N`.
pub const MAX_VISIBLE_LOCK_TAGS: usize = 3;
/// Maximum characters for one shortened lock tag.
pub const LOCK_TAG_MAX_CHARS: usize = 18;

/// Plain 2D point in canvas coordinates (independent of egui for unit testing).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Horizontal coordinate from canvas left.
    pub x: f32,
    /// Vertical coordinate from canvas top.
    pub y: f32,
}

/// Plain axis-aligned rectangle in canvas coordinates (independent of egui for unit testing).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl Rect {
    /// Right edge (`x + w`).
    pub fn right(self) -> f32 {
        self.x + self.w
    }

    /// Bottom edge (`y + h`).
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    /// Midpoint of the top edge.
    pub fn top_center(self) -> Point {
        Point {
            x: self.x + self.w * 0.5,
            y: self.y,
        }
    }

    /// Midpoint of the bottom edge.
    pub fn bottom_center(self) -> Point {
        Point {
            x: self.x + self.w * 0.5,
            y: self.bottom(),
        }
    }

    /// Midpoint of the left edge.
    pub fn left_center(self) -> Point {
        Point {
            x: self.x,
            y: self.y + self.h * 0.5,
        }
    }

    /// Midpoint of the right edge.
    pub fn right_center(self) -> Point {
        Point {
            x: self.right(),
            y: self.y + self.h * 0.5,
        }
    }

    /// Whether `(px, py)` lies inside this rectangle (inclusive).
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }
}

/// Display state of an agent node on the live map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentNodeState {
    /// Logged in (or unchecked) and free for work.
    Idle,
    /// Currently running at least one task.
    Busy,
    /// Provider usage limit active.
    RateLimited,
    /// Recent error or failed login probe.
    Error,
    /// Login check reported logged out.
    LoggedOut,
}

/// Display state of a task node on the live map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskNodeState {
    /// Waiting in the inbox or for dependencies/locks.
    Queued,
    /// Actively running on an agent (or planned parent with subtasks in flight).
    Running,
    /// Worker finished; checks, review, or merge queue in progress.
    Reviewing,
    /// Merged into the target branch.
    Merged,
    /// Failed or discarded.
    Failed,
    /// Held for human review or retry.
    Held,
}

/// Positioned agent box in the live map layout.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentNode {
    /// Agent id.
    pub id: String,
    /// Display name.
    pub display_name: String,
    /// Provider name (`claude`, `codex`, …).
    pub provider: String,
    /// Whether this agent is the orchestrator.
    pub is_orchestrator: bool,
    /// Active running task count.
    pub running: u32,
    /// Per-account concurrency cap.
    pub concurrency_cap: u8,
    /// Derived agent state for colouring.
    pub state: AgentNodeState,
    /// Canvas rectangle.
    pub rect: Rect,
}

/// Header pill for the unassigned tasks column.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnHeader {
    /// Header text.
    pub label: String,
    /// Canvas rectangle.
    pub rect: Rect,
}

/// Positioned task/subtask box in the live map layout.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskNode {
    /// Task id.
    pub id: TaskId,
    /// Short label (subtask title when planned, otherwise task prompt).
    pub title: String,
    /// Full one-line prompt.
    pub prompt: String,
    /// Parsed task state.
    pub state: TaskNodeState,
    /// Assigned agent id, if any.
    pub agent_id: Option<String>,
    /// Parent task id for planned subtasks.
    pub parent_id: Option<TaskId>,
    /// Hold or failure reason, if any.
    pub reason: Option<String>,
    /// Sibling task ids this subtask depends on.
    pub depends_on: Vec<TaskId>,
    /// Full owned path globs.
    pub owns: Vec<String>,
    /// Full exclusive resources.
    pub resources: Vec<String>,
    /// Shortened lock tags rendered on running nodes.
    pub lock_tags: Vec<String>,
    /// Canvas rectangle.
    pub rect: Rect,
}

/// Straight structural edge (orchestrator -> worker, or agent -> task column).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectorEdge {
    /// Start point.
    pub from: Point,
    /// End point.
    pub to: Point,
}

/// Directed `depends_on` arrow from prerequisite subtask (`from`) to dependent subtask (`to`).
#[derive(Debug, Clone, PartialEq)]
pub struct DependencyEdge {
    /// Prerequisite task id.
    pub from: TaskId,
    /// Dependent task id.
    pub to: TaskId,
    /// Polyline waypoints from `from` to `to` (at least 2 points).
    pub waypoints: Vec<Point>,
}

/// Complete pure layout of the live map canvas.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LiveMapLayout {
    /// Total canvas width in logical pixels.
    pub width: f32,
    /// Total canvas height in logical pixels.
    pub height: f32,
    /// Orchestrator node at the top row, when an orchestrator is configured.
    pub orchestrator: Option<AgentNode>,
    /// Worker agent nodes in the row below the orchestrator.
    pub workers: Vec<AgentNode>,
    /// Header for the unassigned column, when unassigned tasks exist.
    pub unassigned_header: Option<ColumnHeader>,
    /// All task and subtask nodes positioned under their agent (or unassigned column).
    pub tasks: Vec<TaskNode>,
    /// Structural hierarchy connectors.
    pub hierarchy_edges: Vec<ConnectorEdge>,
    /// Subtask dependency arrows (`from` -> `to`).
    pub dependency_edges: Vec<DependencyEdge>,
}

/// Interaction result when the user clicks a node on the live map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveMapAction {
    /// Select a task (opens detail/diff and switches live output to its agent if assigned).
    SelectTask {
        /// Clicked task id.
        task: TaskId,
        /// Agent assigned to this task, if any.
        agent_id: Option<String>,
    },
    /// Switch the live output panel to the clicked agent.
    SelectAgent(String),
}

/// Derive an agent's display state from its snapshot row, cached login status, and recent events.
pub fn derive_agent_state(
    agent: &AgentRow,
    login_status: Option<&str>,
    events: &[EventRow],
) -> AgentNodeState {
    if agent.rate_limited_until_ms.is_some() {
        return AgentNodeState::RateLimited;
    }
    if agent.running > 0 {
        return AgentNodeState::Busy;
    }
    if let Some(status) = login_status {
        if status == "logged out" {
            return AgentNodeState::LoggedOut;
        }
        if status.starts_with("error") || status.starts_with("unknown") {
            return AgentNodeState::Error;
        }
    }
    if let Some(latest) = events
        .iter()
        .find(|e| e.agent_id.as_deref() == Some(agent.id.as_str()))
        && latest.kind == "error"
    {
        return AgentNodeState::Error;
    }
    AgentNodeState::Idle
}

/// Parse a task state string into [`TaskNodeState`].
pub fn parse_task_state(state: &str) -> TaskNodeState {
    match state {
        "queued" => TaskNodeState::Queued,
        "running" => TaskNodeState::Running,
        "reviewing" => TaskNodeState::Reviewing,
        "merged" => TaskNodeState::Merged,
        "failed" => TaskNodeState::Failed,
        "held" => TaskNodeState::Held,
        _ => TaskNodeState::Queued,
    }
}

/// Human-readable short label for an agent state.
pub fn agent_state_label(state: AgentNodeState) -> &'static str {
    match state {
        AgentNodeState::Idle => "Idle",
        AgentNodeState::Busy => "Busy",
        AgentNodeState::RateLimited => "RateLimited",
        AgentNodeState::Error => "Error",
        AgentNodeState::LoggedOut => "LoggedOut",
    }
}

/// Human-readable short label for a task state.
pub fn task_state_label(state: TaskNodeState) -> &'static str {
    match state {
        TaskNodeState::Queued => "queued",
        TaskNodeState::Running => "running",
        TaskNodeState::Reviewing => "reviewing",
        TaskNodeState::Merged => "merged",
        TaskNodeState::Failed => "failed",
        TaskNodeState::Held => "held",
    }
}

/// Shorten a repo-relative path or glob so it fits cleanly inside a lock tag pill.
pub fn shorten_glob(glob: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if glob.chars().count() <= max_chars {
        return glob.to_owned();
    }
    let segments: Vec<&str> = glob.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2
        && let Some(tail) = segments.get(segments.len().saturating_sub(2)..)
    {
        let compact = format!("…/{}", tail.join("/"));
        if compact.chars().count() <= max_chars {
            return compact;
        }
        if let Some(last) = tail.last() {
            let last_only = format!("…/{last}");
            if last_only.chars().count() <= max_chars {
                return last_only;
            }
            return truncate_chars(&last_only, max_chars);
        }
    }
    truncate_chars(glob, max_chars)
}

/// Build shortened lock tags for a running task from its `owns` globs and `resources`.
pub fn format_lock_tags(owns: &[String], resources: &[String]) -> Vec<String> {
    let mut all = Vec::with_capacity(owns.len().saturating_add(resources.len()));
    for res in resources {
        if !res.trim().is_empty() {
            all.push(truncate_chars(&format!("res:{res}"), LOCK_TAG_MAX_CHARS));
        }
    }
    for glob in owns {
        if !glob.trim().is_empty() {
            all.push(shorten_glob(glob, LOCK_TAG_MAX_CHARS));
        }
    }
    if all.len() > MAX_VISIBLE_LOCK_TAGS {
        let overflow = all.len().saturating_sub(MAX_VISIBLE_LOCK_TAGS);
        all.truncate(MAX_VISIBLE_LOCK_TAGS);
        all.push(format!("+{overflow}"));
    }
    all
}

fn task_state_sort_rank(state: TaskNodeState) -> u8 {
    match state {
        TaskNodeState::Running => 0,
        TaskNodeState::Reviewing => 1,
        TaskNodeState::Held => 2,
        TaskNodeState::Queued => 3,
        TaskNodeState::Failed => 4,
        TaskNodeState::Merged => 5,
    }
}

enum ColumnKind<'a> {
    OrchestratorTasks(&'a AgentRow),
    Worker(&'a AgentRow),
    Unassigned,
}

/// Compute pure canvas positions for the orchestrator, workers, tasks, and edges.
pub fn compute_layout(
    agents: &[AgentRow],
    tasks: &[TaskRow],
    events: &[EventRow],
    login_status: &HashMap<String, String>,
) -> LiveMapLayout {
    let orchestrator_row = agents.iter().find(|a| a.is_orchestrator);
    let worker_rows: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| orchestrator_row.is_none_or(|o| o.id.as_str() != a.id.as_str()))
        .collect();

    let known_agents: HashSet<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    let mut tasks_by_agent: BTreeMap<&str, Vec<&TaskRow>> = BTreeMap::new();
    let mut unassigned_tasks: Vec<&TaskRow> = Vec::new();
    for task in tasks {
        if let Some(agent_id) = task.agent_id.as_deref()
            && known_agents.contains(agent_id)
        {
            tasks_by_agent.entry(agent_id).or_default().push(task);
        } else {
            unassigned_tasks.push(task);
        }
    }

    for bucket in tasks_by_agent.values_mut() {
        bucket.sort_by_key(|t| (task_state_sort_rank(parse_task_state(&t.state)), t.id.0));
    }
    unassigned_tasks.sort_by_key(|t| (task_state_sort_rank(parse_task_state(&t.state)), t.id.0));

    let orch_has_tasks = orchestrator_row.is_some_and(|o| {
        tasks_by_agent
            .get(o.id.as_str())
            .is_some_and(|bucket| !bucket.is_empty())
    });

    let mut columns: Vec<ColumnKind<'_>> = Vec::new();
    if let Some(orch) = orchestrator_row
        && orch_has_tasks
    {
        columns.push(ColumnKind::OrchestratorTasks(orch));
    }
    for worker in &worker_rows {
        columns.push(ColumnKind::Worker(worker));
    }
    if !unassigned_tasks.is_empty() {
        columns.push(ColumnKind::Unassigned);
    }

    if orchestrator_row.is_none() && columns.is_empty() {
        return LiveMapLayout::default();
    }

    let col_count = columns.len();
    let grid_width = if col_count == 0 {
        AGENT_WIDTH
    } else {
        col_count as f32 * COL_WIDTH + col_count.saturating_sub(1) as f32 * COL_GAP
    };
    let total_width = (CANVAS_PADDING * 2.0 + grid_width).max(CANVAS_PADDING * 2.0 + AGENT_WIDTH);

    let orchestrator = orchestrator_row.map(|orch| {
        let rect = Rect {
            x: (total_width - AGENT_WIDTH) * 0.5,
            y: CANVAS_PADDING,
            w: AGENT_WIDTH,
            h: AGENT_HEIGHT,
        };
        AgentNode {
            id: orch.id.clone(),
            display_name: orch.display_name.clone(),
            provider: orch.provider.clone(),
            is_orchestrator: true,
            running: orch.running,
            concurrency_cap: orch.concurrency_cap,
            state: derive_agent_state(orch, login_status.get(&orch.id).map(String::as_str), events),
            rect,
        }
    });

    let worker_row_y = if orchestrator.is_some() {
        CANVAS_PADDING + AGENT_HEIGHT + TIER_GAP
    } else {
        CANVAS_PADDING
    };

    let has_worker_row_headers = !worker_rows.is_empty() || !unassigned_tasks.is_empty();
    let tasks_start_y = if has_worker_row_headers {
        worker_row_y + AGENT_HEIGHT + TASK_GAP + 8.0
    } else {
        worker_row_y
    };

    let mut workers = Vec::with_capacity(worker_rows.len());
    let mut unassigned_header = None;
    let mut placed_tasks = Vec::with_capacity(tasks.len());
    let mut hierarchy_edges = Vec::new();
    let mut rect_by_task: HashMap<TaskId, Rect> = HashMap::with_capacity(tasks.len());
    let mut grid_pos_by_task: HashMap<TaskId, (usize, usize)> = HashMap::with_capacity(tasks.len());

    let grid_start_x = (total_width - grid_width) * 0.5;
    let mut max_bottom = orchestrator
        .as_ref()
        .map_or(CANVAS_PADDING, |o| o.rect.bottom());

    for (col_idx, col) in columns.iter().enumerate() {
        let col_x = grid_start_x + col_idx as f32 * (COL_WIDTH + COL_GAP);
        let (col_tasks, anchor_bottom) = match col {
            ColumnKind::OrchestratorTasks(orch) => {
                let bucket: &[&TaskRow] = tasks_by_agent
                    .get(orch.id.as_str())
                    .map_or(&[], Vec::as_slice);
                let anchor = orchestrator.as_ref().map(|o| o.rect.bottom_center());
                (bucket, anchor)
            }
            ColumnKind::Worker(agent) => {
                let rect = Rect {
                    x: col_x + (COL_WIDTH - AGENT_WIDTH) * 0.5,
                    y: worker_row_y,
                    w: AGENT_WIDTH,
                    h: AGENT_HEIGHT,
                };
                if let Some(orch) = orchestrator.as_ref() {
                    hierarchy_edges.push(ConnectorEdge {
                        from: orch.rect.bottom_center(),
                        to: rect.top_center(),
                    });
                }
                max_bottom = max_bottom.max(rect.bottom());
                workers.push(AgentNode {
                    id: agent.id.clone(),
                    display_name: agent.display_name.clone(),
                    provider: agent.provider.clone(),
                    is_orchestrator: false,
                    running: agent.running,
                    concurrency_cap: agent.concurrency_cap,
                    state: derive_agent_state(
                        agent,
                        login_status.get(&agent.id).map(String::as_str),
                        events,
                    ),
                    rect,
                });
                let bucket: &[&TaskRow] = tasks_by_agent
                    .get(agent.id.as_str())
                    .map_or(&[], Vec::as_slice);
                (bucket, Some(rect.bottom_center()))
            }
            ColumnKind::Unassigned => {
                let rect = Rect {
                    x: col_x,
                    y: worker_row_y + (AGENT_HEIGHT - UNASSIGNED_HEADER_HEIGHT) * 0.5,
                    w: COL_WIDTH,
                    h: UNASSIGNED_HEADER_HEIGHT,
                };
                max_bottom = max_bottom.max(rect.bottom());
                unassigned_header = Some(ColumnHeader {
                    label: format!("Unassigned ({})", unassigned_tasks.len()),
                    rect,
                });
                (unassigned_tasks.as_slice(), Some(rect.bottom_center()))
            }
        };

        let mut cur_y = tasks_start_y;
        let mut prev_bottom: Option<Point> = anchor_bottom;
        for (row_idx, task) in col_tasks.iter().enumerate() {
            let state = parse_task_state(&task.state);
            let lock_tags = if state == TaskNodeState::Running {
                format_lock_tags(&task.owns, &task.resources)
            } else {
                Vec::new()
            };
            let h = if lock_tags.is_empty() {
                TASK_HEIGHT
            } else {
                TASK_HEIGHT_WITH_TAGS
            };
            let rect = Rect {
                x: col_x,
                y: cur_y,
                w: COL_WIDTH,
                h,
            };
            if let Some(from) = prev_bottom {
                hierarchy_edges.push(ConnectorEdge {
                    from,
                    to: rect.top_center(),
                });
            }
            prev_bottom = Some(rect.bottom_center());
            cur_y += h + TASK_GAP;
            max_bottom = max_bottom.max(rect.bottom());

            let title = task
                .subtask_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&task.prompt)
                .to_owned();

            rect_by_task.insert(task.id, rect);
            grid_pos_by_task.insert(task.id, (col_idx, row_idx));
            placed_tasks.push(TaskNode {
                id: task.id,
                title,
                prompt: task.prompt.clone(),
                state,
                agent_id: task.agent_id.clone(),
                parent_id: task.parent_id,
                reason: task.reason.clone(),
                depends_on: task.depends_on.clone(),
                owns: task.owns.clone(),
                resources: task.resources.clone(),
                lock_tags,
                rect,
            });
        }
    }

    let mut dependency_edges = Vec::new();
    for task_node in &placed_tasks {
        let to_rect = task_node.rect;
        let to_grid = grid_pos_by_task.get(&task_node.id).copied();
        for &dep_id in &task_node.depends_on {
            let Some(&from_rect) = rect_by_task.get(&dep_id) else {
                continue;
            };
            let from_grid = grid_pos_by_task.get(&dep_id).copied();
            let waypoints = route_dependency(from_rect, to_rect, from_grid, to_grid);
            dependency_edges.push(DependencyEdge {
                from: dep_id,
                to: task_node.id,
                waypoints,
            });
        }
    }

    LiveMapLayout {
        width: total_width,
        height: max_bottom + CANVAS_PADDING,
        orchestrator,
        workers,
        unassigned_header,
        tasks: placed_tasks,
        hierarchy_edges,
        dependency_edges,
    }
}

fn route_dependency(
    from_rect: Rect,
    to_rect: Rect,
    from_grid: Option<(usize, usize)>,
    to_grid: Option<(usize, usize)>,
) -> Vec<Point> {
    if let (Some((fc, fr)), Some((tc, tr))) = (from_grid, to_grid)
        && fc == tc
    {
        if tr == fr.saturating_add(1) {
            return vec![from_rect.bottom_center(), to_rect.top_center()];
        }
        let detour_x = from_rect.right() + 10.0;
        let start = from_rect.right_center();
        let end = to_rect.right_center();
        return vec![
            start,
            Point {
                x: detour_x,
                y: start.y,
            },
            Point {
                x: detour_x,
                y: end.y,
            },
            end,
        ];
    }
    if from_rect.x < to_rect.x {
        vec![from_rect.right_center(), to_rect.left_center()]
    } else {
        vec![from_rect.left_center(), to_rect.right_center()]
    }
}

/// Colour for an agent state node and legend swatch.
pub fn agent_state_color(state: AgentNodeState) -> egui::Color32 {
    match state {
        AgentNodeState::Idle => egui::Color32::from_rgb(55, 135, 110),
        AgentNodeState::Busy => egui::Color32::from_rgb(50, 120, 200),
        AgentNodeState::RateLimited => egui::Color32::from_rgb(200, 110, 50),
        AgentNodeState::Error => egui::Color32::from_rgb(195, 65, 65),
        AgentNodeState::LoggedOut => egui::Color32::from_rgb(75, 75, 82),
    }
}

/// Colour for a task state node and legend swatch.
pub fn task_state_color(state: TaskNodeState) -> egui::Color32 {
    match state {
        TaskNodeState::Queued => egui::Color32::from_rgb(75, 85, 100),
        TaskNodeState::Running => egui::Color32::from_rgb(50, 120, 200),
        TaskNodeState::Reviewing => egui::Color32::from_rgb(135, 90, 190),
        TaskNodeState::Merged => egui::Color32::from_rgb(55, 145, 85),
        TaskNodeState::Failed => egui::Color32::from_rgb(195, 65, 65),
        TaskNodeState::Held => egui::Color32::from_rgb(195, 130, 45),
    }
}

/// Draw the Live Map tab. Returns a [`LiveMapAction`] when a task or agent node is clicked.
pub fn show_live_map_panel(
    ui: &mut egui::Ui,
    agents: &[AgentRow],
    tasks: &[TaskRow],
    events: &[EventRow],
    login_status: &HashMap<String, String>,
    selected_task: Option<TaskId>,
) -> Option<LiveMapAction> {
    ui.heading("Live Map");
    show_legend(ui);
    ui.separator();

    let layout = compute_layout(agents, tasks, events, login_status);
    if layout.orchestrator.is_none() && layout.workers.is_empty() && layout.tasks.is_empty() {
        ui.weak("No agents or tasks yet. Add an agent or submit a task to see the map.");
        return None;
    }

    let mut action = None;
    egui::ScrollArea::both()
        .id_salt("live-map-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let canvas_w = layout.width.max(ui.available_width());
            let canvas_h = layout.height.max(ui.available_height());
            let (canvas, response) =
                ui.allocate_exact_size(egui::vec2(canvas_w, canvas_h), egui::Sense::click());
            let painter = ui.painter_at(canvas);
            painter.rect_filled(canvas, 4.0, egui::Color32::from_rgb(24, 24, 28));

            let origin = canvas.min;

            // 1. Structural hierarchy edges (orchestrator -> workers -> task stacks).
            let hierarchy_stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(90, 95, 108));
            for edge in &layout.hierarchy_edges {
                painter.line_segment(
                    [to_pos2(edge.from, origin), to_pos2(edge.to, origin)],
                    hierarchy_stroke,
                );
            }

            // 2. Unassigned column header.
            if let Some(header) = &layout.unassigned_header {
                let r = to_egui_rect(header.rect, origin);
                painter.rect_filled(r, 4.0, egui::Color32::from_rgb(46, 48, 56));
                painter.text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    &header.label,
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_rgb(205, 205, 215),
                );
            }

            let hover_local = response.hover_pos().map(|p| Point {
                x: p.x - origin.x,
                y: p.y - origin.y,
            });

            // 3. Agent nodes (orchestrator + workers).
            for agent_node in layout.orchestrator.iter().chain(layout.workers.iter()) {
                let hovered = hover_local.is_some_and(|p| agent_node.rect.contains(p.x, p.y));
                paint_agent_node(&painter, origin, agent_node, hovered);
                if hovered {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    let status_note = login_status
                        .get(&agent_node.id)
                        .map_or("not checked", String::as_str);
                    let role = if agent_node.is_orchestrator {
                        "orchestrator"
                    } else {
                        "worker"
                    };
                    response.clone().on_hover_text(format!(
                        "{} ({})\n{} · {} · load {}/{}\nlogin: {}\nClick to open live output",
                        agent_node.display_name,
                        agent_node.id,
                        role,
                        agent_node.provider,
                        agent_node.running,
                        agent_node.concurrency_cap,
                        status_note,
                    ));
                    if response.clicked() {
                        action = Some(LiveMapAction::SelectAgent(agent_node.id.clone()));
                    }
                }
            }

            // 4. Task / subtask nodes.
            for task_node in &layout.tasks {
                let is_selected = selected_task == Some(task_node.id);
                let hovered = hover_local.is_some_and(|p| task_node.rect.contains(p.x, p.y));
                paint_task_node(&painter, origin, task_node, is_selected, hovered);
                if hovered {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    response
                        .clone()
                        .on_hover_text(format_task_tooltip(task_node));
                    if response.clicked() {
                        action = Some(LiveMapAction::SelectTask {
                            task: task_node.id,
                            agent_id: task_node.agent_id.clone(),
                        });
                    }
                }
            }

            // 5. Dependency arrows on top so they remain clearly visible across columns.
            let dep_stroke = egui::Stroke::new(1.8, egui::Color32::from_rgb(130, 205, 245));
            for dep in &layout.dependency_edges {
                paint_arrow(&painter, origin, &dep.waypoints, dep_stroke);
            }
        });

    action
}

fn show_legend(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.weak("Agents:");
        for state in [
            AgentNodeState::Idle,
            AgentNodeState::Busy,
            AgentNodeState::RateLimited,
            AgentNodeState::Error,
            AgentNodeState::LoggedOut,
        ] {
            paint_legend_item(ui, agent_state_color(state), agent_state_label(state));
        }
    });
    ui.horizontal(|ui| {
        ui.weak("Tasks:");
        for state in [
            TaskNodeState::Queued,
            TaskNodeState::Running,
            TaskNodeState::Reviewing,
            TaskNodeState::Held,
            TaskNodeState::Failed,
            TaskNodeState::Merged,
        ] {
            paint_legend_item(ui, task_state_color(state), task_state_label(state));
        }
        ui.weak("· cyan arrow = depends_on · click a node for output / diff");
    });
}

fn paint_legend_item(ui: &mut egui::Ui, color: egui::Color32, label: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 2.0, color);
    ui.label(label);
}

fn paint_agent_node(painter: &egui::Painter, origin: egui::Pos2, node: &AgentNode, hovered: bool) {
    let rect = to_egui_rect(node.rect, origin);
    let fill = agent_state_color(node.state);
    let border_color = if hovered {
        egui::Color32::from_rgb(245, 245, 255)
    } else if node.is_orchestrator {
        egui::Color32::from_rgb(240, 200, 90)
    } else {
        egui::Color32::from_rgb(40, 42, 48)
    };
    let border_w = if hovered || node.is_orchestrator {
        2.0
    } else {
        1.0
    };
    painter.rect_filled(rect.expand(border_w), 6.0, border_color);
    painter.rect_filled(rect, 5.0, fill);

    let star = if node.is_orchestrator { " ★" } else { "" };
    let title = format!("{}{star}", truncate_chars(&node.display_name, 18));
    let subtitle = format!(
        "{} · {} · {}/{}",
        node.provider,
        agent_state_label(node.state),
        node.running,
        node.concurrency_cap,
    );

    painter.text(
        egui::pos2(rect.left() + 8.0, rect.top() + 7.0),
        egui::Align2::LEFT_TOP,
        title,
        egui::FontId::proportional(13.0),
        egui::Color32::from_rgb(245, 245, 250),
    );
    painter.text(
        egui::pos2(rect.left() + 8.0, rect.top() + 26.0),
        egui::Align2::LEFT_TOP,
        truncate_chars(&subtitle, 24),
        egui::FontId::proportional(11.0),
        egui::Color32::from_rgb(225, 228, 235),
    );
}

fn paint_task_node(
    painter: &egui::Painter,
    origin: egui::Pos2,
    node: &TaskNode,
    selected: bool,
    hovered: bool,
) {
    let rect = to_egui_rect(node.rect, origin);
    let fill = task_state_color(node.state);
    let border_color = if selected {
        egui::Color32::from_rgb(255, 235, 110)
    } else if hovered {
        egui::Color32::from_rgb(240, 240, 250)
    } else {
        egui::Color32::from_rgb(38, 40, 46)
    };
    let border_w = if selected || hovered { 2.0 } else { 1.0 };
    painter.rect_filled(rect.expand(border_w), 5.0, border_color);
    painter.rect_filled(rect, 4.0, fill);

    let header = format!("{} [{}]", node.id, task_state_label(node.state));
    painter.text(
        egui::pos2(rect.left() + 8.0, rect.top() + 6.0),
        egui::Align2::LEFT_TOP,
        header,
        egui::FontId::proportional(12.0),
        egui::Color32::from_rgb(245, 245, 250),
    );
    painter.text(
        egui::pos2(rect.left() + 8.0, rect.top() + 24.0),
        egui::Align2::LEFT_TOP,
        truncate_chars(&node.title, 23),
        egui::FontId::proportional(11.0),
        egui::Color32::from_rgb(230, 234, 240),
    );

    if !node.lock_tags.is_empty() {
        let mut tag_x = rect.left() + 6.0;
        let tag_y = rect.top() + 44.0;
        let max_x = rect.right() - 6.0;
        for tag in &node.lock_tags {
            let approx_w = (tag.chars().count() as f32 * 6.0 + 10.0).min(max_x - tag_x);
            if approx_w < 18.0 {
                break;
            }
            let pill =
                egui::Rect::from_min_size(egui::pos2(tag_x, tag_y), egui::vec2(approx_w, 16.0));
            painter.rect_filled(pill, 3.0, egui::Color32::from_rgb(26, 32, 42));
            painter.text(
                egui::pos2(pill.left() + 4.0, pill.center().y),
                egui::Align2::LEFT_CENTER,
                tag,
                egui::FontId::monospace(9.5),
                egui::Color32::from_rgb(215, 230, 245),
            );
            tag_x += approx_w + 4.0;
        }
    }
}

fn paint_arrow(
    painter: &egui::Painter,
    origin: egui::Pos2,
    waypoints: &[Point],
    stroke: egui::Stroke,
) {
    for pair in waypoints.windows(2) {
        if let [a, b] = pair {
            painter.line_segment([to_pos2(*a, origin), to_pos2(*b, origin)], stroke);
        }
    }
    if let Some(last_pair) = waypoints.windows(2).last()
        && let [a, b] = last_pair
    {
        let p1 = to_pos2(*a, origin);
        let p2 = to_pos2(*b, origin);
        let dir = p2 - p1;
        let len = dir.length();
        if len > 1.0 {
            let u = dir / len;
            let perp = egui::vec2(-u.y, u.x);
            let head_len = 7.0;
            let head_w = 4.0;
            let wing1 = p2 - u * head_len + perp * head_w;
            let wing2 = p2 - u * head_len - perp * head_w;
            painter.line_segment([p2, wing1], stroke);
            painter.line_segment([p2, wing2], stroke);
        }
    }
}

fn format_task_tooltip(node: &TaskNode) -> String {
    let mut lines = vec![
        format!("{} [{}]", node.id, task_state_label(node.state)),
        node.title.clone(),
    ];
    if let Some(agent) = &node.agent_id {
        lines.push(format!("agent: {agent}"));
    }
    if let Some(parent) = node.parent_id {
        lines.push(format!("parent: {parent}"));
    }
    if !node.depends_on.is_empty() {
        let deps: Vec<String> = node.depends_on.iter().map(ToString::to_string).collect();
        lines.push(format!("depends_on: {}", deps.join(", ")));
    }
    if !node.owns.is_empty() {
        lines.push(format!("owns: {}", node.owns.join(", ")));
    }
    if !node.resources.is_empty() {
        lines.push(format!("resources: {}", node.resources.join(", ")));
    }
    if let Some(reason) = &node.reason {
        lines.push(format!("reason: {reason}"));
    }
    lines.push("Click to select for diff / output".into());
    lines.join("\n")
}

fn to_pos2(p: Point, origin: egui::Pos2) -> egui::Pos2 {
    egui::pos2(origin.x + p.x, origin.y + p.y)
}

fn to_egui_rect(r: Rect, origin: egui::Pos2) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(origin.x + r.x, origin.y + r.y),
        egui::vec2(r.w, r.h),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    fn agent(id: &str, orchestrator: bool, running: u32) -> AgentRow {
        AgentRow {
            id: id.into(),
            display_name: id.into(),
            provider: "claude".into(),
            is_orchestrator: orchestrator,
            running,
            concurrency_cap: 2,
            usage_runs: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cost_usd_micros: 0,
            rate_limited_until_ms: None,
        }
    }

    fn task(id: u64, state: &str, agent_id: Option<&str>) -> TaskRow {
        TaskRow {
            id: TaskId(id),
            prompt: format!("prompt {id}"),
            state: state.into(),
            reason: None,
            agent_id: agent_id.map(str::to_owned),
            branch: None,
            has_worktree: false,
            parent_id: None,
            subtask_title: None,
            depends_on: Vec::new(),
            owns: Vec::new(),
            resources: Vec::new(),
        }
    }

    #[test]
    fn empty_input_produces_empty_layout() {
        let layout = compute_layout(&[], &[], &[], &HashMap::new());
        assert!(layout.orchestrator.is_none());
        assert!(layout.workers.is_empty());
        assert!(layout.tasks.is_empty());
        assert_eq!(layout.width, 0.0);
        assert_eq!(layout.height, 0.0);
    }

    #[test]
    fn orchestrator_is_above_workers_and_tasks_are_below_their_agent() {
        let agents = vec![
            agent("orch", true, 0),
            agent("w1", false, 1),
            agent("w2", false, 0),
        ];
        let tasks = vec![task(1, "running", Some("w1")), task(2, "queued", None)];

        let layout = compute_layout(&agents, &tasks, &[], &HashMap::new());
        let orch = layout.orchestrator.as_ref().unwrap();
        assert_eq!(orch.id, "orch");
        assert_eq!(layout.workers.len(), 2);
        assert!(layout.unassigned_header.is_some());

        // Orchestrator sits above every worker.
        for w in &layout.workers {
            assert!(orch.rect.bottom() < w.rect.y, "orch below worker {}", w.id);
        }

        // Workers do not overlap horizontally.
        assert!(layout.workers[0].rect.right() < layout.workers[1].rect.x);

        // Task 1 is aligned under worker w1; task 2 is in the Unassigned column.
        let t1 = layout.tasks.iter().find(|t| t.id == TaskId(1)).unwrap();
        let t2 = layout.tasks.iter().find(|t| t.id == TaskId(2)).unwrap();
        assert!(t1.rect.y > layout.workers[0].rect.bottom());
        assert!((t1.rect.top_center().x - layout.workers[0].rect.bottom_center().x).abs() < 1.0);

        let unassigned = layout.unassigned_header.as_ref().unwrap();
        assert!(t2.rect.y > unassigned.rect.bottom());
        assert!((t2.rect.x - unassigned.rect.x).abs() < 1.0);
    }

    #[test]
    fn dependency_arrows_connect_subtasks_across_and_within_columns() {
        let agents = vec![agent("orch", true, 0), agent("w1", false, 1)];
        let mut t1 = task(1, "merged", Some("w1"));
        t1.subtask_title = Some("Types".into());
        let mut t2 = task(2, "running", Some("w1"));
        t2.subtask_title = Some("Server".into());
        t2.depends_on = vec![TaskId(1)];
        let mut t3 = task(3, "queued", None);
        t3.subtask_title = Some("Client".into());
        t3.depends_on = vec![TaskId(1), TaskId(2)];

        let layout = compute_layout(&agents, &[t1, t2, t3], &[], &HashMap::new());
        assert_eq!(layout.dependency_edges.len(), 3);
        assert!(
            layout
                .dependency_edges
                .iter()
                .any(|e| e.from == TaskId(1) && e.to == TaskId(2) && e.waypoints.len() >= 2)
        );
        assert!(
            layout
                .dependency_edges
                .iter()
                .any(|e| e.from == TaskId(2) && e.to == TaskId(3) && e.waypoints.len() == 2)
        );
    }

    #[test]
    fn running_nodes_carry_shortened_lock_tags_and_taller_height() {
        let agents = vec![agent("w1", false, 1)];
        let mut running = task(1, "running", Some("w1"));
        running.owns = vec!["src/server/Shop/**".into(), "src/shared/Types.luau".into()];
        running.resources = vec!["studio".into()];

        let mut queued = task(2, "queued", None);
        queued.owns = vec!["src/client/Hud.luau".into()];

        let layout = compute_layout(&agents, &[running, queued], &[], &HashMap::new());
        let r = layout.tasks.iter().find(|t| t.id == TaskId(1)).unwrap();
        let q = layout.tasks.iter().find(|t| t.id == TaskId(2)).unwrap();

        assert_eq!(r.lock_tags.len(), 3);
        assert_eq!(r.lock_tags[0], "res:studio");
        assert_eq!(r.rect.h, TASK_HEIGHT_WITH_TAGS);

        // Non-running nodes do not show active lock tags.
        assert!(q.lock_tags.is_empty());
        assert_eq!(q.rect.h, TASK_HEIGHT);
    }

    #[test]
    fn shorten_glob_and_overflow_lock_tags() {
        assert_eq!(shorten_glob("src/a.luau", 18), "src/a.luau");
        assert_eq!(shorten_glob("src/server/features/Shop/**", 18), "…/Shop/**");
        let tags = format_lock_tags(
            &[
                "a.luau".into(),
                "b.luau".into(),
                "c.luau".into(),
                "d.luau".into(),
            ],
            &["studio".into()],
        );
        assert_eq!(tags.len(), MAX_VISIBLE_LOCK_TAGS + 1);
        assert_eq!(tags.last().map(String::as_str), Some("+2"));
    }

    #[test]
    fn derive_agent_state_covers_all_five_states() {
        let idle = agent("a", false, 0);
        assert_eq!(
            derive_agent_state(&idle, Some("logged in"), &[]),
            AgentNodeState::Idle
        );
        assert_eq!(
            derive_agent_state(&idle, Some("logged out"), &[]),
            AgentNodeState::LoggedOut
        );
        assert_eq!(
            derive_agent_state(&idle, Some("unknown: cli missing"), &[]),
            AgentNodeState::Error
        );

        let busy = agent("b", false, 1);
        assert_eq!(
            derive_agent_state(&busy, Some("logged in"), &[]),
            AgentNodeState::Busy
        );

        let mut limited = agent("c", false, 0);
        limited.rate_limited_until_ms = Some(99_999);
        assert_eq!(
            derive_agent_state(&limited, Some("logged in"), &[]),
            AgentNodeState::RateLimited
        );

        let err_event = EventRow {
            id: 5,
            at_ms: 100,
            kind: "error".into(),
            task_id: None,
            agent_id: Some("a".into()),
            message: "cli failed".into(),
        };
        assert_eq!(
            derive_agent_state(&idle, Some("logged in"), &[err_event]),
            AgentNodeState::Error
        );
    }

    #[test]
    fn state_colors_are_distinct() {
        let task_states = [
            TaskNodeState::Queued,
            TaskNodeState::Running,
            TaskNodeState::Reviewing,
            TaskNodeState::Merged,
            TaskNodeState::Failed,
            TaskNodeState::Held,
        ];
        for (i, a) in task_states.iter().enumerate() {
            for b in &task_states[i + 1..] {
                assert_ne!(task_state_color(*a), task_state_color(*b));
            }
        }
        assert_ne!(
            agent_state_color(AgentNodeState::Idle),
            agent_state_color(AgentNodeState::Busy)
        );
        assert_ne!(
            agent_state_color(AgentNodeState::RateLimited),
            agent_state_color(AgentNodeState::Error)
        );
        assert_ne!(
            agent_state_color(AgentNodeState::Idle),
            agent_state_color(AgentNodeState::LoggedOut)
        );
    }
}
