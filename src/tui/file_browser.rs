//! The `b` overlay's model: a repository's files as a tree, a fuzzy filter
//! over it, and a read-only viewer for one file.
//!
//! Pure — no ratatui, no filesystem, no git. The caller hands in the paths
//! (`GitOperations::list_files`, so `.gitignore` is honoured), the scorer
//! (`fuzzy_score`, so `/` matches like the wizard's `#`), and the bytes of a
//! file to view. Everything here is unit-tested in isolation.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Larger files are not read at all: the viewer shows a note instead.
pub const MAX_VIEW_BYTES: u64 = 2 * 1024 * 1024;
/// Lines past this are dropped, with a note.
pub const MAX_VIEW_LINES: usize = 20_000;
/// How far into a file a NUL byte marks it binary.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const TAB_WIDTH: usize = 4;

/// Scores `haystack` against `needle`, both lowercased; 0 means no match.
pub type Scorer = fn(&str, &str) -> i32;

#[derive(Debug, Clone)]
struct Node {
    name: String,
    /// Path relative to the root, `/`-separated.
    path: String,
    is_dir: bool,
    parent: Option<usize>,
    children: Vec<usize>,
    depth: usize,
}

/// One drawable line of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub node: usize,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
}

/// The filter: what is typed, whether keys still go into it, and where the
/// cursor was before it opened (`Esc` while typing goes back there).
#[derive(Debug, Clone)]
pub struct Filter {
    pub query: String,
    pub typing: bool,
    restore: Option<usize>,
}

/// One file's contents, ready to draw.
#[derive(Debug, Clone)]
pub struct FileView {
    pub path: String,
    pub lines: Vec<String>,
    pub scroll: usize,
    /// Why some or all of the file is not shown (binary, too large, unreadable).
    pub note: Option<String>,
}

impl FileView {
    /// A view with nothing to show but the reason.
    pub fn note_only(path: &str, note: impl Into<String>) -> Self {
        Self {
            path: path.to_string(),
            lines: Vec::new(),
            scroll: 0,
            note: Some(note.into()),
        }
    }

    pub fn max_scroll(&self, height: usize) -> usize {
        self.lines.len().saturating_sub(height)
    }

    pub fn scroll_by(&mut self, delta: i32, height: usize) {
        let max = self.max_scroll(height);
        let next = if delta < 0 {
            self.scroll.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            self.scroll.saturating_add(delta as usize)
        };
        self.scroll = next.min(max);
    }

    pub fn top(&mut self) {
        self.scroll = 0;
    }

    pub fn bottom(&mut self, height: usize) {
        self.scroll = self.max_scroll(height);
    }
}

/// Builds a view from a file's bytes: binary files are refused, tabs become
/// spaces and other control characters (`\r` among them) are dropped, so the
/// renderer never sees a character that breaks its layout.
pub fn view_from_bytes(path: &str, bytes: &[u8]) -> FileView {
    let sniff = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    if sniff.contains(&0) {
        return FileView::note_only(path, "binary file — not shown");
    }
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = Vec::new();
    let mut truncated = false;
    for raw in text.split('\n') {
        if lines.len() == MAX_VIEW_LINES {
            truncated = true;
            break;
        }
        lines.push(sanitize_line(raw));
    }
    // A final newline ends the last line; it does not start an empty one.
    // An empty file has no lines at all.
    if !truncated && (text.ends_with('\n') || text.is_empty()) {
        lines.pop();
    }
    FileView {
        path: path.to_string(),
        lines,
        scroll: 0,
        note: truncated.then(|| format!("showing the first {MAX_VIEW_LINES} lines")),
    }
}

fn sanitize_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut col = 0;
    for c in raw.chars() {
        if c == '\t' {
            let n = TAB_WIDTH - col % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else if !c.is_control() {
            out.push(c);
            col += 1;
        }
    }
    out
}

/// The whole overlay: the tree, the cursor, the filter, and an open file.
#[derive(Debug)]
pub struct FileBrowser {
    /// The directory the paths are relative to.
    pub root: PathBuf,
    /// What the title calls it: the repo's path in a workspace, else its name.
    pub label: String,
    nodes: Vec<Node>,
    top: Vec<usize>,
    expanded: HashSet<usize>,
    rows: Vec<Row>,
    /// Index into [`FileBrowser::rows`].
    pub selected: usize,
    pub filter: Option<Filter>,
    pub viewer: Option<FileView>,
    scorer: Scorer,
    /// Rows the tree had room for in the last frame (the renderer writes it).
    pub list_height: Cell<usize>,
    /// First row drawn in the last frame — kept so the list scrolls only when
    /// the cursor would leave it.
    pub list_offset: Cell<usize>,
    /// Lines the viewer had room for in the last frame.
    pub view_height: Cell<usize>,
}

impl FileBrowser {
    pub fn new(root: PathBuf, label: String, paths: &[String], scorer: Scorer) -> Self {
        let (nodes, top) = build_tree(paths);
        let mut browser = Self {
            root,
            label,
            nodes,
            top,
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
            filter: None,
            viewer: None,
            scorer,
            list_height: Cell::new(20),
            list_offset: Cell::new(0),
            view_height: Cell::new(20),
        };
        browser.refresh(None);
        browser
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn name(&self, node: usize) -> &str {
        &self.nodes[node].name
    }

    pub fn path(&self, node: usize) -> &str {
        &self.nodes[node].path
    }

    /// Files under the root (directories not counted).
    pub fn file_count(&self) -> usize {
        self.nodes.iter().filter(|n| !n.is_dir).count()
    }

    /// Files the filter currently matches.
    pub fn match_count(&self) -> usize {
        self.rows.iter().filter(|r| !r.is_dir).count()
    }

    fn selected_node(&self) -> Option<usize> {
        self.rows.get(self.selected).map(|r| r.node)
    }

    /// The selected row's path, when it is a file.
    pub fn selected_file(&self) -> Option<String> {
        let row = self.rows.get(self.selected)?;
        (!row.is_dir).then(|| self.nodes[row.node].path.clone())
    }

    pub fn selected_is_dir(&self) -> bool {
        self.rows.get(self.selected).is_some_and(|r| r.is_dir)
    }

    /// Rebuild the rows, keeping the cursor on `keep` when it is still drawn.
    fn refresh(&mut self, keep: Option<usize>) {
        self.rows = match self.filter.as_ref().map(|f| f.query.as_str()) {
            Some(q) if !q.is_empty() => self.filtered_rows(q),
            _ => self.tree_rows(),
        };
        self.selected = keep
            .and_then(|n| self.rows.iter().position(|r| r.node == n))
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
    }

    fn tree_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut stack: Vec<usize> = self.top.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            let expanded = node.is_dir && self.expanded.contains(&id);
            rows.push(Row {
                node: id,
                depth: node.depth,
                is_dir: node.is_dir,
                expanded,
            });
            if expanded {
                stack.extend(node.children.iter().rev());
            }
        }
        rows
    }

    /// Matching files, each under its ancestor directories, in tree order.
    fn filtered_rows(&self, query: &str) -> Vec<Row> {
        let query = query.to_lowercase();
        let mut keep: HashSet<usize> = HashSet::new();
        for (id, node) in self.nodes.iter().enumerate() {
            if node.is_dir || (self.scorer)(&node.path.to_lowercase(), &query) <= 0 {
                continue;
            }
            let mut cur = Some(id);
            while let Some(c) = cur {
                if !keep.insert(c) {
                    break;
                }
                cur = self.nodes[c].parent;
            }
        }
        let mut rows = Vec::new();
        let mut stack: Vec<usize> = self.top.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            if !keep.contains(&id) {
                continue;
            }
            let node = &self.nodes[id];
            rows.push(Row {
                node: id,
                depth: node.depth,
                is_dir: node.is_dir,
                expanded: node.is_dir,
            });
            stack.extend(node.children.iter().rev());
        }
        rows
    }

    fn filtering(&self) -> bool {
        self.filter.as_ref().is_some_and(|f| !f.query.is_empty())
    }

    pub fn move_down(&mut self) {
        self.move_by(1);
    }

    pub fn move_up(&mut self) {
        self.move_by(-1);
    }

    pub fn move_by(&mut self, delta: isize) {
        let last = self.rows.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    pub fn page(&mut self, down: bool) {
        let n = self.list_height.get().max(1) as isize;
        self.move_by(if down { n } else { -n });
    }

    pub fn first(&mut self) {
        self.selected = 0;
    }

    pub fn last(&mut self) {
        self.selected = self.rows.len().saturating_sub(1);
    }

    /// `l`: open a collapsed directory, or step into an open one.
    pub fn expand(&mut self) {
        let Some(row) = self.rows.get(self.selected).copied() else {
            return;
        };
        if !row.is_dir {
            return;
        }
        if row.expanded {
            if !self.nodes[row.node].children.is_empty() {
                self.move_down();
            }
        } else if !self.filtering() {
            self.expanded.insert(row.node);
            self.refresh(Some(row.node));
        }
    }

    /// `h`: close an open directory, else go to the parent directory.
    pub fn collapse(&mut self) {
        let Some(row) = self.rows.get(self.selected).copied() else {
            return;
        };
        if row.is_dir && row.expanded && !self.filtering() {
            self.expanded.remove(&row.node);
            self.refresh(Some(row.node));
        } else if let Some(parent) = self.nodes[row.node].parent {
            if let Some(i) = self.rows.iter().position(|r| r.node == parent) {
                self.selected = i;
            }
        }
    }

    /// `Enter` on a directory.
    pub fn toggle(&mut self) {
        match self.rows.get(self.selected) {
            Some(r) if r.is_dir && r.expanded => self.collapse(),
            Some(r) if r.is_dir => self.expand(),
            _ => {}
        }
    }

    /// `/`: open the filter (or go back to typing into an open one).
    pub fn start_filter(&mut self) {
        match self.filter.as_mut() {
            Some(f) => f.typing = true,
            None => {
                self.filter = Some(Filter {
                    query: String::new(),
                    typing: true,
                    restore: self.selected_node(),
                })
            }
        }
    }

    pub fn push_char(&mut self, c: char) {
        if let Some(f) = self.filter.as_mut() {
            f.query.push(c);
            self.selected = 0;
            self.refresh(None);
        }
    }

    pub fn pop_char(&mut self) {
        if let Some(f) = self.filter.as_mut() {
            f.query.pop();
            self.selected = 0;
            self.refresh(None);
        }
    }

    /// Keys go back to the tree; the filtered view stays.
    pub fn stop_typing(&mut self) {
        if let Some(f) = self.filter.as_mut() {
            f.typing = false;
        }
    }

    /// `Esc` while typing: drop the filter, cursor back where it was.
    pub fn cancel_filter(&mut self) {
        let restore = self.filter.take().and_then(|f| f.restore);
        self.refresh(restore);
    }

    /// `Esc` on a filtered tree: drop the filter, keep the cursor on the
    /// chosen row by opening the directories above it.
    pub fn clear_filter_keep_selection(&mut self) {
        let keep = self.selected_node();
        self.filter = None;
        if let Some(n) = keep {
            let mut cur = self.nodes[n].parent;
            while let Some(p) = cur {
                self.expanded.insert(p);
                cur = self.nodes[p].parent;
            }
        }
        self.refresh(keep);
    }
}

/// Nodes for every file and directory, and the root's children; each level is
/// sorted directories first, then by name (case-insensitive).
fn build_tree(paths: &[String]) -> (Vec<Node>, Vec<usize>) {
    let mut nodes: Vec<Node> = Vec::new();
    let mut top: Vec<usize> = Vec::new();
    let mut dirs: HashMap<String, usize> = HashMap::new();
    let mut files: HashSet<&str> = HashSet::new();

    for path in paths {
        let path = path.trim_matches('/');
        if path.is_empty() || !files.insert(path) {
            continue;
        }
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let mut parent: Option<usize> = None;
        let mut prefix = String::new();
        for (i, part) in parts.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let is_dir = i + 1 < parts.len();
            let existing = if is_dir { dirs.get(&prefix).copied() } else { None };
            let id = match existing {
                Some(id) => id,
                None => {
                    let id = nodes.len();
                    nodes.push(Node {
                        name: part.to_string(),
                        path: prefix.clone(),
                        is_dir,
                        parent,
                        children: Vec::new(),
                        depth: i,
                    });
                    match parent {
                        Some(p) => nodes[p].children.push(id),
                        None => top.push(id),
                    }
                    if is_dir {
                        dirs.insert(prefix.clone(), id);
                    }
                    id
                }
            };
            parent = Some(id);
        }
    }

    let order = |nodes: &[Node], ids: &mut Vec<usize>| {
        ids.sort_by(|&a, &b| {
            let (a, b) = (&nodes[a], &nodes[b]);
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        })
    };
    order(&nodes, &mut top);
    for id in 0..nodes.len() {
        let mut children = std::mem::take(&mut nodes[id].children);
        order(&nodes, &mut children);
        nodes[id].children = children;
    }
    (nodes, top)
}

#[cfg(test)]
#[path = "file_browser_tests.rs"]
mod tests;
