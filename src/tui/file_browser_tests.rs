use super::*;

fn substring(haystack: &str, needle: &str) -> i32 {
    i32::from(haystack.contains(needle))
}

fn browser(paths: &[&str]) -> FileBrowser {
    let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
    FileBrowser::new(PathBuf::from("/repo"), "repo".into(), &paths, substring)
}

/// What the tree draws: indent + name, `/` after a directory.
fn drawn(b: &FileBrowser) -> Vec<String> {
    b.rows()
        .iter()
        .map(|r| {
            let slash = if r.is_dir { "/" } else { "" };
            format!("{}{}{}", "  ".repeat(r.depth), b.name(r.node), slash)
        })
        .collect()
}

fn select(b: &mut FileBrowser, path: &str) {
    b.selected = b
        .rows()
        .iter()
        .position(|r| b.path(r.node) == path)
        .expect("row drawn");
}

const REPO: &[&str] = &[
    "src/tui/app.rs",
    "README.md",
    "src/main.rs",
    "Cargo.toml",
    "src/lib.rs",
    "docs/guide.md",
    "build.rs",
];

#[test]
fn top_level_lists_directories_first_then_files_by_name() {
    let b = browser(REPO);
    assert_eq!(
        drawn(&b),
        ["docs/", "src/", "build.rs", "Cargo.toml", "README.md"]
    );
    assert_eq!(b.file_count(), 7);
}

#[test]
fn expanding_a_directory_shows_its_children_sorted_beneath_it() {
    let mut b = browser(REPO);
    select(&mut b, "src");
    b.expand();
    assert_eq!(
        drawn(&b),
        [
            "docs/",
            "src/",
            "  tui/",
            "  lib.rs",
            "  main.rs",
            "build.rs",
            "Cargo.toml",
            "README.md"
        ]
    );
    assert_eq!(b.path(b.rows()[b.selected].node), "src", "cursor stays");
}

#[test]
fn l_on_an_open_directory_steps_into_it() {
    let mut b = browser(REPO);
    select(&mut b, "src");
    b.expand();
    b.expand();
    assert_eq!(b.path(b.rows()[b.selected].node), "src/tui");
}

#[test]
fn h_on_a_file_goes_to_its_directory_and_h_again_closes_it() {
    let mut b = browser(REPO);
    select(&mut b, "src");
    b.expand();
    select(&mut b, "src/main.rs");
    b.collapse();
    assert_eq!(b.path(b.rows()[b.selected].node), "src");
    b.collapse();
    assert_eq!(drawn(&b)[1], "src/");
    assert_eq!(b.rows().len(), 5);
}

#[test]
fn enter_toggles_a_directory() {
    let mut b = browser(REPO);
    select(&mut b, "docs");
    b.toggle();
    assert_eq!(drawn(&b)[1], "  guide.md");
    b.toggle();
    assert_eq!(b.rows().len(), 5);
}

#[test]
fn closing_a_directory_keeps_the_cursor_on_a_drawn_row() {
    let mut b = browser(REPO);
    select(&mut b, "src");
    b.expand();
    b.last();
    select(&mut b, "src");
    b.collapse();
    assert!(b.selected < b.rows().len());
}

#[test]
fn selected_file_is_none_on_a_directory() {
    let mut b = browser(REPO);
    select(&mut b, "src");
    assert!(b.selected_file().is_none());
    select(&mut b, "Cargo.toml");
    assert_eq!(b.selected_file().as_deref(), Some("Cargo.toml"));
}

#[test]
fn movement_is_clamped_to_the_rows() {
    let mut b = browser(REPO);
    b.move_up();
    assert_eq!(b.selected, 0);
    b.move_by(100);
    assert_eq!(b.selected, 4);
    b.list_height.set(3);
    b.page(false);
    assert_eq!(b.selected, 1);
    b.first();
    assert_eq!(b.selected, 0);
}

#[test]
fn a_filter_shows_only_matching_files_under_their_directories() {
    let mut b = browser(REPO);
    b.start_filter();
    for c in "APP".chars() {
        b.push_char(c);
    }
    assert_eq!(drawn(&b), ["src/", "  tui/", "    app.rs"]);
    assert_eq!(b.match_count(), 1);
}

#[test]
fn a_filter_matching_nothing_draws_nothing() {
    let mut b = browser(REPO);
    b.start_filter();
    b.push_char('z');
    assert!(b.rows().is_empty());
    assert!(b.selected_file().is_none());
    b.pop_char();
    assert_eq!(b.rows().len(), 5, "an empty query is the plain tree");
}

#[test]
fn cancelling_the_filter_puts_the_cursor_back() {
    let mut b = browser(REPO);
    select(&mut b, "Cargo.toml");
    b.start_filter();
    b.push_char('m');
    b.cancel_filter();
    assert!(b.filter.is_none());
    assert_eq!(b.selected_file().as_deref(), Some("Cargo.toml"));
}

#[test]
fn clearing_a_filter_reveals_the_chosen_file() {
    let mut b = browser(REPO);
    b.start_filter();
    for c in "app".chars() {
        b.push_char(c);
    }
    b.stop_typing();
    b.last();
    b.clear_filter_keep_selection();
    assert!(b.filter.is_none());
    assert_eq!(b.selected_file().as_deref(), Some("src/tui/app.rs"));
    assert!(drawn(&b).contains(&"    app.rs".to_string()));
}

#[test]
fn h_in_a_filtered_tree_moves_to_the_parent_without_collapsing() {
    let mut b = browser(REPO);
    b.start_filter();
    for c in "app".chars() {
        b.push_char(c);
    }
    b.last();
    b.collapse();
    assert_eq!(b.path(b.rows()[b.selected].node), "src/tui");
    b.collapse();
    assert_eq!(b.rows().len(), 3, "directories stay open while filtering");
}

#[test]
fn duplicate_and_slash_wrapped_paths_appear_once() {
    let b = browser(&["a/b.rs", "a/b.rs", "/c.rs", ""]);
    assert_eq!(drawn(&b), ["a/", "c.rs"]);
}

#[test]
fn an_empty_listing_has_no_rows() {
    let mut b = browser(&[]);
    assert!(b.rows().is_empty());
    b.move_down();
    b.expand();
    b.collapse();
    assert_eq!(b.selected, 0);
}

#[test]
fn a_nul_byte_marks_a_file_binary() {
    let v = view_from_bytes("x.bin", b"abc\0def");
    assert!(v.lines.is_empty());
    assert!(v.note.unwrap().contains("binary"));
}

#[test]
fn tabs_expand_to_the_next_stop_and_control_characters_are_dropped() {
    let v = view_from_bytes("x", b"a\tb\r\n\tc\x1b[0m\n");
    assert_eq!(v.lines, ["a   b", "    c[0m"]);
    assert!(v.note.is_none());
}

#[test]
fn a_file_without_a_final_newline_keeps_its_last_line() {
    let v = view_from_bytes("x", b"one\ntwo");
    assert_eq!(v.lines, ["one", "two"]);
    assert!(view_from_bytes("x", b"").lines.is_empty());
}

#[test]
fn long_files_are_cut_with_a_note() {
    let text = "x\n".repeat(MAX_VIEW_LINES + 5);
    let v = view_from_bytes("x", text.as_bytes());
    assert_eq!(v.lines.len(), MAX_VIEW_LINES);
    assert!(v.note.is_some());
}

#[test]
fn invalid_utf8_is_shown_lossily() {
    let v = view_from_bytes("x", b"ok \xff\n");
    assert_eq!(v.lines, ["ok \u{fffd}"]);
}

#[test]
fn viewer_scrolling_is_clamped_to_the_last_screen() {
    let mut v = view_from_bytes("x", "l\n".repeat(30).as_bytes());
    v.scroll_by(-5, 10);
    assert_eq!(v.scroll, 0);
    v.scroll_by(100, 10);
    assert_eq!(v.scroll, 20);
    v.top();
    assert_eq!(v.scroll, 0);
    v.bottom(10);
    assert_eq!(v.scroll, 20);
    v.bottom(50);
    assert_eq!(v.scroll, 0, "a file that fits does not scroll");
}
