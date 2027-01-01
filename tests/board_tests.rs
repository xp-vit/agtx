use agtx::db::{Task, TaskStatus};
use agtx::tui::board::BoardState;

fn create_test_task(title: &str, status: TaskStatus) -> Task {
    let mut task = Task::new(title, "claude", "test-project");
    task.status = status;
    task
}

// === BoardState Tests ===

#[test]
fn test_board_state_new() {
    let board = BoardState::new();

    assert!(board.tasks.is_empty());
    assert_eq!(board.selected_column, 0);
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_board_state_default() {
    let board = BoardState::default();

    assert!(board.tasks.is_empty());
    assert_eq!(board.selected_column, 0);
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_tasks_in_column_empty() {
    let board = BoardState::new();

    for i in 0..5 {
        assert!(board.tasks_in_column(i).is_empty());
    }
}

#[test]
fn test_tasks_in_column_with_tasks() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
        create_test_task("Task 3", TaskStatus::Running),
        create_test_task("Task 4", TaskStatus::Done),
    ];

    assert_eq!(board.tasks_in_column(0).len(), 2); // Backlog
    assert_eq!(board.tasks_in_column(1).len(), 0); // Planning
    assert_eq!(board.tasks_in_column(2).len(), 1); // Running
    assert_eq!(board.tasks_in_column(3).len(), 0); // Review
    assert_eq!(board.tasks_in_column(4).len(), 1); // Done
}

#[test]
fn test_tasks_in_column_invalid_column() {
    let board = BoardState::new();

    assert!(board.tasks_in_column(99).is_empty());
}

#[test]
fn test_selected_task_empty_board() {
    let board = BoardState::new();

    assert!(board.selected_task().is_none());
}

#[test]
fn test_selected_task_with_tasks() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
    ];
    board.selected_column = 0;
    board.selected_row = 1;

    let task = board.selected_task().unwrap();
    assert_eq!(task.title, "Task 2");
}

#[test]
fn test_move_left() {
    let mut board = BoardState::new();
    board.selected_column = 2;

    board.move_left();
    assert_eq!(board.selected_column, 1);

    board.move_left();
    assert_eq!(board.selected_column, 0);

    // Should not go below 0
    board.move_left();
    assert_eq!(board.selected_column, 0);
}

#[test]
fn test_move_right() {
    let mut board = BoardState::new();
    board.selected_column = 0;

    board.move_right();
    assert_eq!(board.selected_column, 1);

    board.move_right();
    assert_eq!(board.selected_column, 2);

    board.move_right();
    assert_eq!(board.selected_column, 3);

    board.move_right();
    assert_eq!(board.selected_column, 4);

    // Should not go beyond last column
    board.move_right();
    assert_eq!(board.selected_column, 4);
}

#[test]
fn test_move_up() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
        create_test_task("Task 3", TaskStatus::Backlog),
    ];
    board.selected_row = 2;

    board.move_up();
    assert_eq!(board.selected_row, 1);

    board.move_up();
    assert_eq!(board.selected_row, 0);

    // Should not go below 0
    board.move_up();
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_move_down() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
        create_test_task("Task 3", TaskStatus::Backlog),
    ];
    board.selected_row = 0;

    board.move_down();
    assert_eq!(board.selected_row, 1);

    board.move_down();
    assert_eq!(board.selected_row, 2);

    // Should not go beyond last task
    board.move_down();
    assert_eq!(board.selected_row, 2);
}

#[test]
fn test_move_down_empty_column() {
    let mut board = BoardState::new();
    board.selected_row = 0;

    // Moving down in empty column should stay at 0
    board.move_down();
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_move_left_clamps_row() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
        create_test_task("Task 3", TaskStatus::Backlog),
        create_test_task("Task 4", TaskStatus::Planning), // Only 1 task in Planning
    ];
    board.selected_column = 0; // Backlog with 3 tasks
    board.selected_row = 2; // Last task in Backlog

    board.move_right(); // Move to Planning with 1 task

    // Row should be clamped to 0 (only task in Planning)
    assert_eq!(board.selected_column, 1);
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_move_to_empty_column_clamps_row() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
        // Planning column is empty
    ];
    board.selected_column = 0;
    board.selected_row = 1;

    board.move_right(); // Move to empty Planning column

    assert_eq!(board.selected_column, 1);
    assert_eq!(board.selected_row, 0);
}

#[test]
fn test_selected_task_mut() {
    let mut board = BoardState::new();
    board.tasks = vec![
        create_test_task("Task 1", TaskStatus::Backlog),
        create_test_task("Task 2", TaskStatus::Backlog),
    ];
    board.selected_column = 0;
    board.selected_row = 0;

    if let Some(task) = board.selected_task_mut() {
        task.title = "Modified Task".to_string();
    }

    assert_eq!(board.tasks[0].title, "Modified Task");
}

// === Epic lanes ===

fn epic(title: &str) -> Task {
    let mut t = Task::new(title, "claude", "p");
    t.kind = agtx::db::TaskKind::Epic;
    t
}

fn child(title: &str, epic: &Task, status: TaskStatus) -> Task {
    let mut t = create_test_task(title, status);
    t.parent_id = Some(epic.id.clone());
    t
}

fn board_with(tasks: Vec<Task>) -> BoardState {
    let mut board = BoardState::new();
    board.set_tasks(tasks);
    board
}

#[test]
fn a_board_with_no_epics_is_one_default_lane() {
    let board = board_with(vec![
        create_test_task("a", TaskStatus::Backlog),
        create_test_task("b", TaskStatus::Backlog),
    ]);
    assert!(!board.has_epic_lanes());
    assert_eq!(board.lanes().len(), 1);
    assert_eq!(board.tasks_in_column(0).len(), 2);
}

#[test]
fn an_epic_with_children_heads_a_lane_and_is_not_a_card() {
    let e = epic("E");
    let c = child("c", &e, TaskStatus::Backlog);
    let loose = create_test_task("loose", TaskStatus::Backlog);
    let board = board_with(vec![e.clone(), c.clone(), loose.clone()]);

    let lanes: Vec<Option<String>> = board.lanes().into_iter().map(|l| l.epic_id).collect();
    assert_eq!(lanes, vec![Some(e.id.clone()), None], "default lane last");
    assert_eq!(board.slot_of(&e), agtx::tui::board::LaneSlot::Header);
    let epic_cell: Vec<&str> = board
        .tasks_in_cell(Some(&e.id), 0)
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(epic_cell, vec!["c"]);
    let default_cell: Vec<&str> = board
        .tasks_in_cell(None, 0)
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(default_cell, vec!["loose"]);
}

#[test]
fn an_unsplit_epic_stays_a_card_in_the_default_lane() {
    let e = epic("E");
    let board = board_with(vec![e.clone()]);
    assert!(!board.has_epic_lanes());
    assert_eq!(board.tasks_in_column(0).len(), 1);
    assert_eq!(board.selected_task().map(|t| t.id.clone()), Some(e.id));
}

#[test]
fn a_closed_epic_hides_its_children() {
    let mut e = epic("E");
    e.status = TaskStatus::Done;
    let c = child("c", &e, TaskStatus::Done);
    let board = board_with(vec![e.clone(), c.clone()]);
    assert!(!board.has_epic_lanes());
    assert_eq!(board.slot_of(&c), agtx::tui::board::LaneSlot::Hidden);
    let done: Vec<&str> = board
        .visible_in_column(4)
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(done, vec!["E"], "the closed epic is a card; its children are not");
}

#[test]
fn navigation_walks_through_lane_headers() {
    let e = epic("E");
    let c1 = child("c1", &e, TaskStatus::Backlog);
    let c2 = child("c2", &e, TaskStatus::Backlog);
    let loose = create_test_task("loose", TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), c1, c2, loose]);
    board.select_task_by_id(&e.id);
    assert!(board.header_focused);
    assert_eq!(board.selected_task().unwrap().title, "E");

    board.move_down();
    assert_eq!(board.selected_task().unwrap().title, "c1");
    board.move_down();
    assert_eq!(board.selected_task().unwrap().title, "c2");
    board.move_down();
    assert_eq!(board.selected_lane, None);
    assert_eq!(board.selected_task().unwrap().title, "loose");
    board.move_down();
    assert_eq!(board.selected_task().unwrap().title, "loose", "bottom stays put");

    board.move_up();
    assert_eq!(board.selected_task().unwrap().title, "c2");
    board.move_up();
    board.move_up();
    assert!(board.header_focused);
    board.move_up();
    assert!(board.header_focused, "top stays put");
}

#[test]
fn a_collapsed_lane_is_only_its_header() {
    let e = epic("E");
    let c = child("c", &e, TaskStatus::Backlog);
    let loose = create_test_task("loose", TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), c, loose]);
    board.select_task_by_id(&e.id);
    board.toggle_collapse();
    assert!(board.collapsed.contains(&e.id));

    board.move_down();
    assert_eq!(board.selected_task().unwrap().title, "loose", "skips the hidden cards");
    board.move_up();
    assert!(board.header_focused);

    board.toggle_collapse();
    assert!(!board.collapsed.contains(&e.id));
}

#[test]
fn horizontal_moves_keep_the_lane() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let b = child("b", &e, TaskStatus::Running);
    let loose = create_test_task("loose", TaskStatus::Running);
    let mut board = board_with(vec![e.clone(), a.clone(), b, loose]);
    board.select_task_by_id(&a.id);
    board.move_right();
    board.move_right();
    assert_eq!(board.selected_lane.as_deref(), Some(e.id.as_str()));
    assert_eq!(board.selected_task().unwrap().title, "b");
}

#[test]
fn the_lane_survives_a_reload_and_falls_back_when_it_closes() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), a.clone()]);
    board.select_task_by_id(&a.id);

    board.set_tasks(vec![e.clone(), a.clone()]);
    assert_eq!(board.selected_lane.as_deref(), Some(e.id.as_str()));

    let mut closed = e.clone();
    closed.status = TaskStatus::Done;
    board.set_tasks(vec![closed]);
    assert_eq!(board.selected_lane, None);
    assert!(!board.header_focused);
}

#[test]
fn focus_active_task_finds_a_card_inside_an_epic_lane() {
    let e = epic("E");
    let running = child("r", &e, TaskStatus::Running);
    let mut board = board_with(vec![e.clone(), running.clone()]);
    board.focus_active_task();
    assert_eq!(board.selected_task().unwrap().id, running.id);
}

// === Opening position and the empty default lane ===

fn selected_title(b: &BoardState) -> Option<&str> {
    b.selected_task().map(|t| t.title.as_str())
}

#[test]
fn an_all_epic_board_starts_on_the_first_epic() {
    let e1 = epic("E1");
    let e2 = epic("E2");
    let a = child("a", &e1, TaskStatus::Backlog);
    let b = child("b", &e2, TaskStatus::Backlog);
    let mut board = board_with(vec![e1, e2, a, b]);

    assert_eq!(selected_title(&board), Some("E1"));
    assert!(board.header_focused);
    board.move_down();
    assert_eq!(selected_title(&board), Some("a"));
}

#[test]
fn down_stops_at_the_last_child_when_the_default_lane_is_empty() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let b = child("b", &e, TaskStatus::Backlog);
    let mut board = board_with(vec![e, a, b]);

    for _ in 0..10 {
        board.move_down();
    }
    assert_eq!(selected_title(&board), Some("b"));
    board.move_first();
    assert_eq!(selected_title(&board), Some("E"));
    board.move_last();
    assert_eq!(selected_title(&board), Some("b"));
    board.move_first();
    board.page_down(10);
    assert_eq!(selected_title(&board), Some("b"));
}

#[test]
fn jump_keys_end_on_a_header_when_the_last_lane_shows_no_card() {
    let e1 = epic("E1");
    let e2 = epic("E2");
    let a = child("a", &e1, TaskStatus::Backlog);
    let b = child("b", &e2, TaskStatus::Backlog);

    let mut board = board_with(vec![e1.clone(), e2.clone(), a, b]);
    board.collapsed.insert(e2.id.clone());
    board.move_last();
    assert_eq!(selected_title(&board), Some("E2"), "collapsed last lane");

    board.collapsed.clear();
    board.move_first();
    board.selected_column = 2;
    board.move_last();
    assert_eq!(selected_title(&board), Some("E2"), "no card in the column");
    board.move_first();
    board.page_down(10);
    assert_eq!(selected_title(&board), Some("E2"));
}

#[test]
fn down_from_an_empty_cell_of_the_last_lane_selects_its_header() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let mut board = board_with(vec![e, a.clone()]);
    board.select_task_by_id(&a.id);
    board.move_right();
    assert_eq!(selected_title(&board), None);

    board.move_down();
    assert_eq!(selected_title(&board), Some("E"));
    let before = cursor(&board);
    board.move_down();
    assert_eq!(cursor(&board), before);
}

#[test]
fn a_closing_epic_hands_the_cursor_to_a_remaining_one() {
    let e1 = epic("E1");
    let e2 = epic("E2");
    let a = child("a", &e1, TaskStatus::Backlog);
    let b = child("b", &e2, TaskStatus::Done);
    let mut board = board_with(vec![e1.clone(), e2.clone(), a.clone(), b.clone()]);
    board.select_task_by_id(&b.id);

    let mut closed = e2;
    closed.status = TaskStatus::Done;
    // A closed epic is itself a card in the default lane; archived, it is gone.
    board.set_tasks(vec![e1.clone(), closed, a.clone(), b]);
    assert_eq!(board.selected_lane, None);
    board.set_tasks(vec![e1, a]);
    assert_eq!(selected_title(&board), Some("E1"));
}

#[test]
fn the_last_loose_task_leaving_moves_the_cursor_to_the_first_epic() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let loose = create_test_task("loose", TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), a.clone(), loose.clone()]);
    board.select_task_by_id(&loose.id);

    board.set_tasks(vec![e.clone(), a.clone(), loose]);
    assert_eq!(selected_title(&board), Some("loose"), "a reload moves nothing");

    board.set_tasks(vec![e, a]);
    assert_eq!(selected_title(&board), Some("E"));
}

#[test]
fn a_default_lane_with_cards_in_another_column_is_still_a_stop() {
    let e = epic("E");
    let a = child("a", &e, TaskStatus::Backlog);
    let loose = create_test_task("loose", TaskStatus::Running);
    let mut board = board_with(vec![e, a.clone(), loose]);
    board.select_task_by_id(&a.id);

    board.move_down();
    assert_eq!(board.selected_lane, None);
    board.move_right();
    board.move_right();
    assert_eq!(selected_title(&board), Some("loose"));
}

#[test]
fn focus_first_lane_does_nothing_without_epics() {
    let a = create_test_task("a", TaskStatus::Backlog);
    let b = create_test_task("b", TaskStatus::Backlog);
    let mut board = board_with(vec![a, b]);
    board.move_down();
    let before = cursor(&board);
    board.focus_first_lane();
    assert_eq!(cursor(&board), before);
}

// === Page / jump keys ===

fn copy_board(b: &BoardState) -> BoardState {
    let mut c = board_with(b.tasks.clone());
    c.collapsed = b.collapsed.clone();
    c.selected_column = b.selected_column;
    c.selected_lane = b.selected_lane.clone();
    c.header_focused = b.header_focused;
    c.selected_row = b.selected_row;
    c
}

fn cursor(b: &BoardState) -> (Option<String>, bool, usize) {
    (b.selected_lane.clone(), b.header_focused, b.selected_row)
}

/// Where repeated `move_down` settles, on a copy of the board.
fn bottom_by_arrows(b: &BoardState) -> (Option<String>, bool, usize) {
    let mut b = copy_board(b);
    for _ in 0..100 {
        b.move_down();
    }
    cursor(&b)
}

fn top_by_arrows(b: &BoardState) -> (Option<String>, bool, usize) {
    let mut b = copy_board(b);
    for _ in 0..100 {
        b.move_up();
    }
    cursor(&b)
}

#[test]
fn page_and_jump_keys_on_a_plain_column() {
    let tasks = (0..6)
        .map(|i| create_test_task(&format!("t{i}"), TaskStatus::Backlog))
        .collect();
    let mut board = board_with(tasks);

    board.move_last();
    assert_eq!(board.selected_row, 5);
    board.move_first();
    assert_eq!(board.selected_row, 0);

    board.page_down(4);
    assert_eq!(board.selected_row, 4);
    board.page_down(4);
    assert_eq!(board.selected_row, 5, "clamps at the last card");
    board.page_up(4);
    assert_eq!(board.selected_row, 1);
    board.page_up(4);
    assert_eq!(board.selected_row, 0);
}

#[test]
fn jump_keys_cross_lanes_like_the_arrows() {
    let e = epic("E");
    let c1 = child("c1", &e, TaskStatus::Backlog);
    let c2 = child("c2", &e, TaskStatus::Backlog);
    let l1 = create_test_task("l1", TaskStatus::Backlog);
    let l2 = create_test_task("l2", TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), c1, c2, l1, l2]);
    assert!(board.has_epic_lanes());

    let bottom = bottom_by_arrows(&board);
    board.move_last();
    assert_eq!(cursor(&board), bottom);
    assert_eq!(board.selected_lane, None);
    assert_eq!(board.selected_task().map(|t| t.title.as_str()), Some("l2"));

    board.move_first();
    assert_eq!(cursor(&board), top_by_arrows(&board));
    assert_eq!(board.selected_lane, Some(e.id.clone()));
    assert!(board.header_focused, "first stop is the epic header");

    // Header → c1 → c2 → l1: three stops.
    board.page_down(3);
    assert_eq!(board.selected_task().map(|t| t.title.as_str()), Some("l1"));
}

#[test]
fn jump_keys_treat_a_collapsed_lane_as_its_header() {
    let e = epic("E");
    let c1 = child("c1", &e, TaskStatus::Backlog);
    let c2 = child("c2", &e, TaskStatus::Backlog);
    let l1 = create_test_task("l1", TaskStatus::Backlog);
    let mut board = board_with(vec![e.clone(), c1, c2, l1]);
    board.collapsed.insert(e.id.clone());

    board.move_last();
    assert_eq!(cursor(&board), bottom_by_arrows(&board));
    board.move_first();
    assert_eq!(cursor(&board), top_by_arrows(&board));
    board.page_down(1);
    assert_eq!(board.selected_task().map(|t| t.title.as_str()), Some("l1"));
}

#[test]
fn page_and_jump_keys_on_an_empty_column_do_nothing() {
    let mut board = BoardState::new();
    board.page_down(5);
    board.page_up(5);
    board.move_last();
    board.move_first();
    assert_eq!(board.selected_row, 0);
    assert!(board.selected_task().is_none());
}

// === Reorder within a cell ===

mod reorder {
    use agtx::db::{Task, TaskPriority, TaskStatus};
    use agtx::tui::board::{BoardState, Shift, ShiftBlocked};

    fn t(title: &str, priority: TaskPriority) -> Task {
        let mut task = Task::new(title, "claude", "p");
        task.priority = priority;
        task
    }

    /// Board order as the DB would return it.
    fn board(tasks: Vec<Task>) -> BoardState {
        let mut b = BoardState::new();
        b.set_tasks(tasks);
        b
    }

    #[test]
    fn neighbour_within_the_same_priority() {
        let mut b = board(vec![
            t("a", TaskPriority::None),
            t("b", TaskPriority::None),
            t("c", TaskPriority::None),
        ]);
        b.selected_row = 1;
        let (me, down) = b.neighbour_in_cell(Shift::Down).unwrap();
        assert_eq!((me.title.as_str(), down.title.as_str()), ("b", "c"));
        let (me, up) = b.neighbour_in_cell(Shift::Up).unwrap();
        assert_eq!((me.title.as_str(), up.title.as_str()), ("b", "a"));
    }

    #[test]
    fn edges_and_priority_boundaries_refuse() {
        let mut b = board(vec![t("hi", TaskPriority::High), t("lo", TaskPriority::None)]);
        b.selected_row = 0;
        assert_eq!(b.neighbour_in_cell(Shift::Up).unwrap_err(), ShiftBlocked::Edge);
        assert_eq!(
            b.neighbour_in_cell(Shift::Down).unwrap_err(),
            ShiftBlocked::PriorityBoundary(TaskPriority::None)
        );
        b.selected_row = 1;
        assert_eq!(
            b.neighbour_in_cell(Shift::Up).unwrap_err(),
            ShiftBlocked::PriorityBoundary(TaskPriority::High)
        );
        assert_eq!(b.neighbour_in_cell(Shift::Down).unwrap_err(), ShiftBlocked::Edge);
    }

    #[test]
    fn never_leaves_the_column() {
        let a = t("a", TaskPriority::None);
        let mut r = t("r", TaskPriority::None);
        r.status = TaskStatus::Running;
        let mut b = board(vec![a, r]);
        b.selected_row = 0;
        assert_eq!(b.neighbour_in_cell(Shift::Down).unwrap_err(), ShiftBlocked::Edge);
    }

    #[test]
    fn never_leaves_the_lane() {
        let mut epic = t("epic", TaskPriority::None);
        epic.kind = agtx::db::TaskKind::Epic;
        let mut child = t("child", TaskPriority::None);
        child.parent_id = Some(epic.id.clone());
        let plain = t("plain", TaskPriority::None);
        let mut b = board(vec![epic.clone(), child, plain]);
        b.selected_lane = Some(epic.id.clone());
        b.selected_row = 0;
        assert_eq!(b.neighbour_in_cell(Shift::Down).unwrap_err(), ShiftBlocked::Edge);
        b.header_focused = true;
        assert_eq!(b.neighbour_in_cell(Shift::Down).unwrap_err(), ShiftBlocked::NoCard);
    }

    #[test]
    fn epic_lanes_follow_board_order() {
        let mut low = t("low epic", TaskPriority::None);
        low.kind = agtx::db::TaskKind::Epic;
        let mut high = t("high epic", TaskPriority::High);
        high.kind = agtx::db::TaskKind::Epic;
        let mut c1 = t("c1", TaskPriority::None);
        c1.parent_id = Some(low.id.clone());
        let mut c2 = t("c2", TaskPriority::None);
        c2.parent_id = Some(high.id.clone());
        // DB order: priority first.
        let b = board(vec![high.clone(), low.clone(), c1, c2]);
        let lanes: Vec<Option<String>> = b.lanes().into_iter().map(|l| l.epic_id).collect();
        assert_eq!(lanes, vec![Some(high.id), Some(low.id), None]);
    }
}
