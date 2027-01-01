use std::collections::HashSet;

use crate::db::{Task, TaskStatus};

/// One horizontal band of the board. An epic with children gets a lane of its
/// own, headed by the epic; every other visible task is in the default lane,
/// which comes last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    /// The epic heading this lane; `None` for the default lane.
    pub epic_id: Option<String>,
}

/// A direction to move a card within its cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Up,
    Down,
}

/// Why a card cannot move within its cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShiftBlocked {
    /// No card selected, or the cursor is on a lane header.
    NoCard,
    /// Already first / last in the cell.
    Edge,
    /// The neighbour has a different priority; reorder never crosses levels.
    /// Carries the neighbour's priority.
    PriorityBoundary(crate::db::TaskPriority),
}

/// Where a task is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneSlot {
    /// A card in this lane (`None` = the default lane).
    Card(Option<String>),
    /// The epic heading a lane: drawn as the lane header, not as a card.
    Header,
    /// Not drawn: a child of a closed epic.
    Hidden,
}

/// State for the kanban board view.
///
/// Lanes are derived from `tasks` on every read rather than stored, so code
/// that assigns `tasks` directly cannot leave them stale. With no epic lanes
/// the board is one default lane and behaves as a plain five-column board.
#[derive(Debug)]
pub struct BoardState {
    pub tasks: Vec<Task>,
    pub selected_column: usize,
    pub selected_row: usize,
    /// The selected lane, by its epic (`None` = the default lane). An identity
    /// rather than an index, so a lane appearing or closing above the cursor
    /// does not move it.
    pub selected_lane: Option<String>,
    /// The cursor is on the selected lane's header (the epic itself).
    pub header_focused: bool,
    /// Epic lanes collapsed to their header.
    pub collapsed: HashSet<String>,
}

impl BoardState {
    pub fn new() -> Self {
        Self {
            tasks: vec![],
            selected_column: 0,
            selected_row: 0,
            selected_lane: None,
            header_focused: false,
            collapsed: HashSet::new(),
        }
    }

    /// Replaces the tasks and keeps the cursor valid: a lane that has gone
    /// (its epic closed or lost its children) falls back to the default lane,
    /// or to the first epic when the default lane has no cards.
    pub fn set_tasks(&mut self, tasks: Vec<Task>) {
        self.tasks = tasks;
        let lanes = self.lanes();
        if !lanes.iter().any(|l| l.epic_id == self.selected_lane) {
            self.selected_lane = None;
            self.header_focused = false;
        }
        if self.selected_lane.is_none() {
            self.header_focused = false;
        }
        self.collapsed
            .retain(|id| lanes.iter().any(|l| l.epic_id.as_deref() == Some(id.as_str())));
        if self.selected_lane.is_none() && self.default_lane_is_empty() {
            self.focus_first_lane();
        }
        self.clamp_row();
    }

    /// Epics that head a lane: not Done, with at least one child.
    fn lane_epic_ids(&self) -> Vec<&str> {
        let parents: HashSet<&str> = self
            .tasks
            .iter()
            .filter_map(|t| t.parent_id.as_deref())
            .collect();
        self.tasks
            .iter()
            .filter(|t| {
                t.is_epic() && t.status != TaskStatus::Done && parents.contains(t.id.as_str())
            })
            .map(|t| t.id.as_str())
            .collect()
    }

    /// Every lane, epic lanes first (in board order — priority, then manual
    /// position), the default lane last.
    pub fn lanes(&self) -> Vec<Lane> {
        let mut lanes: Vec<Lane> = self
            .lane_epic_ids()
            .into_iter()
            .map(|id| Lane {
                epic_id: Some(id.to_string()),
            })
            .collect();
        lanes.push(Lane { epic_id: None });
        lanes
    }

    /// Whether the board has any epic lane. Without one it is a plain board.
    pub fn has_epic_lanes(&self) -> bool {
        !self.lane_epic_ids().is_empty()
    }

    /// Whether the default lane has no card in any column. Next to epic lanes it
    /// is then drawn but is not a cursor stop: there is nothing in it to select.
    fn default_lane_is_empty(&self) -> bool {
        (0..TaskStatus::columns().len()).all(|c| self.tasks_in_cell(None, c).is_empty())
    }

    /// Puts the cursor on the first epic lane's header. Does nothing on a board
    /// without epic lanes.
    pub fn focus_first_lane(&mut self) {
        let Some(id) = self.lane_epic_ids().first().map(|id| id.to_string()) else {
            return;
        };
        self.selected_lane = Some(id);
        self.header_focused = true;
        self.selected_row = 0;
    }

    /// Where `task` is drawn.
    pub fn slot_of(&self, task: &Task) -> LaneSlot {
        let lane_epics = self.lane_epic_ids();
        Self::slot_in(task, &lane_epics, &self.tasks)
    }

    fn slot_in(task: &Task, lane_epics: &[&str], tasks: &[Task]) -> LaneSlot {
        if lane_epics.contains(&task.id.as_str()) {
            return LaneSlot::Header;
        }
        if let Some(parent) = task.parent_id.as_deref() {
            if lane_epics.contains(&parent) {
                return LaneSlot::Card(Some(parent.to_string()));
            }
            let parent_done = tasks
                .iter()
                .any(|t| t.id == parent && t.is_epic() && t.status == TaskStatus::Done);
            if parent_done {
                return LaneSlot::Hidden;
            }
        }
        LaneSlot::Card(None)
    }

    /// Tasks drawn in one lane's column.
    pub fn tasks_in_cell(&self, lane: Option<&str>, column: usize) -> Vec<&Task> {
        let Some(status) = TaskStatus::columns().get(column).copied() else {
            return vec![];
        };
        let lane_epics = self.lane_epic_ids();
        self.tasks
            .iter()
            .filter(|t| t.status == status)
            .filter(|t| {
                Self::slot_in(t, &lane_epics, &self.tasks) == LaneSlot::Card(lane.map(String::from))
            })
            .collect()
    }

    /// Every task drawn in a column, across all lanes.
    pub fn visible_in_column(&self, column: usize) -> Vec<&Task> {
        let Some(status) = TaskStatus::columns().get(column).copied() else {
            return vec![];
        };
        let lane_epics = self.lane_epic_ids();
        self.tasks
            .iter()
            .filter(|t| t.status == status)
            .filter(|t| matches!(Self::slot_in(t, &lane_epics, &self.tasks), LaneSlot::Card(_)))
            .collect()
    }

    /// Tasks of the selected lane in a column. With no epic lanes this is every
    /// task in the column.
    pub fn tasks_in_column(&self, column: usize) -> Vec<&Task> {
        self.tasks_in_cell(self.selected_lane.as_deref(), column)
    }

    /// The epic heading the selected lane, if it is an epic lane.
    pub fn selected_epic(&self) -> Option<&Task> {
        let id = self.selected_lane.as_deref()?;
        self.tasks.iter().find(|t| t.id == id)
    }

    /// Get the currently selected task (immutable): the epic itself when the
    /// cursor is on its lane header.
    pub fn selected_task(&self) -> Option<&Task> {
        if self.header_focused {
            return self.selected_epic();
        }
        let column_tasks = self.tasks_in_column(self.selected_column);
        column_tasks.get(self.selected_row).copied()
    }

    /// The selected card and the card next to it in the same cell, for a
    /// reorder. Reordering stays within one priority level: the board sorts by
    /// priority first, so swapping positions across levels would change
    /// nothing visible.
    pub fn neighbour_in_cell(&self, dir: Shift) -> Result<(&Task, &Task), ShiftBlocked> {
        if self.header_focused {
            return Err(ShiftBlocked::NoCard);
        }
        let cell = self.tasks_in_column(self.selected_column);
        let Some(&task) = cell.get(self.selected_row) else {
            return Err(ShiftBlocked::NoCard);
        };
        let other = match dir {
            Shift::Up => self.selected_row.checked_sub(1).and_then(|i| cell.get(i)),
            Shift::Down => cell.get(self.selected_row + 1),
        };
        let Some(&other) = other else {
            return Err(ShiftBlocked::Edge);
        };
        if other.priority != task.priority {
            return Err(ShiftBlocked::PriorityBoundary(other.priority));
        }
        Ok((task, other))
    }

    /// Get the currently selected task (mutable)
    pub fn selected_task_mut(&mut self) -> Option<&mut Task> {
        let id = self.selected_task()?.id.clone();
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    /// Moves the cursor to `task_id`: its card, or its lane header when it heads
    /// one. Expands a collapsed lane so the card can be seen. Returns false when
    /// the task is not on the board or not drawn.
    pub fn select_task_by_id(&mut self, task_id: &str) -> bool {
        let Some(task) = self.tasks.iter().find(|t| t.id == task_id) else {
            return false;
        };
        match self.slot_of(task) {
            LaneSlot::Hidden => false,
            LaneSlot::Header => {
                self.selected_lane = Some(task.id.clone());
                self.header_focused = true;
                true
            }
            LaneSlot::Card(lane) => {
                let Some(column) = TaskStatus::columns().iter().position(|s| *s == task.status)
                else {
                    return false;
                };
                let row = self
                    .tasks_in_cell(lane.as_deref(), column)
                    .iter()
                    .position(|t| t.id == task_id)
                    .unwrap_or(0);
                if let Some(ref id) = lane {
                    self.collapsed.remove(id);
                }
                self.selected_lane = lane;
                self.header_focused = false;
                self.selected_column = column;
                self.selected_row = row;
                true
            }
        }
    }

    /// Focus the first task in the highest-priority nonempty column.
    pub fn focus_active_task(&mut self) {
        for status in [
            TaskStatus::Running,
            TaskStatus::Planning,
            TaskStatus::Review,
            TaskStatus::Backlog,
            TaskStatus::Done,
        ] {
            let Some(column) = TaskStatus::columns().iter().position(|s| *s == status) else {
                continue;
            };
            // First lane, in drawing order, with a card in that column.
            let first = self.lanes().into_iter().find_map(|lane| {
                self.tasks_in_cell(lane.epic_id.as_deref(), column)
                    .first()
                    .map(|t| t.id.clone())
            });
            if let Some(id) = first {
                self.select_task_by_id(&id);
                return;
            }
        }
    }

    /// Collapses or expands the selected epic lane. Collapsing puts the cursor
    /// on its header, the only part left drawn.
    pub fn toggle_collapse(&mut self) -> bool {
        let Some(id) = self.selected_lane.clone() else {
            return false;
        };
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id);
            self.header_focused = true;
        }
        true
    }

    /// Move selection left
    pub fn move_left(&mut self) {
        if self.selected_column > 0 {
            self.selected_column -= 1;
            self.clamp_row();
        }
    }

    /// Move selection right
    pub fn move_right(&mut self) {
        if self.selected_column < TaskStatus::columns().len() - 1 {
            self.selected_column += 1;
            self.clamp_row();
        }
    }

    fn lane_index(&self, lanes: &[Lane]) -> usize {
        lanes
            .iter()
            .position(|l| l.epic_id == self.selected_lane)
            .unwrap_or(lanes.len().saturating_sub(1))
    }

    fn lane_is_open(&self, lane: &Lane) -> bool {
        lane.epic_id
            .as_ref()
            .is_none_or(|id| !self.collapsed.contains(id))
    }

    /// Move selection up: within the cell, then onto the lane's header, then
    /// into the lane above.
    pub fn move_up(&mut self) {
        if !self.header_focused && self.selected_row > 0 {
            self.selected_row -= 1;
            return;
        }
        if !self.header_focused && self.selected_lane.is_some() {
            self.header_focused = true;
            return;
        }
        let lanes = self.lanes();
        let idx = self.lane_index(&lanes);
        if idx == 0 {
            return;
        }
        let above = &lanes[idx - 1];
        let count = self
            .tasks_in_cell(above.epic_id.as_deref(), self.selected_column)
            .len();
        self.selected_lane = above.epic_id.clone();
        if self.lane_is_open(above) && count > 0 {
            self.header_focused = false;
            self.selected_row = count - 1;
        } else {
            self.header_focused = above.epic_id.is_some();
            self.selected_row = 0;
        }
    }

    /// Move selection down: off the header into the cell, within it, then into
    /// the lane below. An empty default lane is not entered.
    pub fn move_down(&mut self) {
        let lanes = self.lanes();
        let idx = self.lane_index(&lanes);
        let current = &lanes[idx];
        let count = self.tasks_in_column(self.selected_column).len();
        if self.header_focused && self.lane_is_open(current) && count > 0 {
            self.header_focused = false;
            self.selected_row = 0;
            return;
        }
        if !self.header_focused && self.selected_row < count.saturating_sub(1) {
            self.selected_row += 1;
            return;
        }
        let Some(below) = lanes.get(idx + 1) else {
            return;
        };
        if below.epic_id.is_none() && self.default_lane_is_empty() {
            // From an empty cell nothing is selected, and staying put would make
            // this key do nothing with no visible cursor: take the lane's header.
            if count == 0 {
                self.header_focused = true;
            }
            return;
        }
        self.selected_lane = below.epic_id.clone();
        self.header_focused = below.epic_id.is_some();
        self.selected_row = 0;
    }

    fn cursor(&self) -> (Option<String>, bool, usize) {
        (
            self.selected_lane.clone(),
            self.header_focused,
            self.selected_row,
        )
    }

    /// Move down by up to `n` stops — the same stops as the arrows, so
    /// collapsed lanes and empty cells behave identically. Stops early at the
    /// last stop.
    pub fn page_down(&mut self, n: usize) {
        for _ in 0..n.max(1) {
            let before = self.cursor();
            self.move_down();
            if self.cursor() == before {
                break;
            }
        }
    }

    /// Move up by up to `n` stops (same stops as the arrows).
    pub fn page_up(&mut self, n: usize) {
        for _ in 0..n.max(1) {
            let before = self.cursor();
            self.move_up();
            if self.cursor() == before {
                break;
            }
        }
    }

    /// Upper bound on the stops in one column: every stop is a card or a lane
    /// header.
    fn stop_bound(&self) -> usize {
        self.tasks.len() + self.lanes().len() + 1
    }

    /// Jump to the first stop of the column (same stops as the arrows).
    pub fn move_first(&mut self) {
        self.page_up(self.stop_bound());
    }

    /// Jump to the last stop of the column (same stops as the arrows).
    pub fn move_last(&mut self) {
        self.page_down(self.stop_bound());
    }

    /// Ensure selected_row is valid for current column
    fn clamp_row(&mut self) {
        let column_count = self.tasks_in_column(self.selected_column).len();
        if column_count == 0 {
            self.selected_row = 0;
        } else if self.selected_row >= column_count {
            self.selected_row = column_count - 1;
        }
    }
}

impl Default for BoardState {
    fn default() -> Self {
        Self::new()
    }
}
