//! The PR description generator's pure half: which context reaches the agent,
//! how it is bounded, and what the body falls back to when the agent fails.
//!
//! Headless agents (`claude --print` and friends) cannot run git themselves, so
//! everything they may cite is put into the prompt: the task's title and
//! description, the branch's commits, the phase artifacts (`research.md`,
//! `plan.md`, `execute.md`, `review.md` or the plugin's equivalents) and the
//! diff against the merge-base. The prompt travels as one argv element, which
//! Linux caps at 128 KiB (`MAX_ARG_STRLEN`), hence [`PROMPT_BUDGET`].
//!
//! The only IO here is [`read_artifacts`]; everything else is a pure function
//! of a [`PrContext`].

use std::path::Path;

use crate::config::WorkflowPlugin;

/// Upper bound on the prompt's size in bytes. Well under the 128 KiB a single
/// argv element may carry on Linux, so the agent's own flags and any shell
/// quoting still fit.
pub const PROMPT_BUDGET: usize = 96 * 1024;

/// Upper bound on one artifact's share of the prompt, in bytes.
pub const ARTIFACT_CAP: usize = 12 * 1024;

/// Appended where text was cut.
const TRUNCATED: &str = "\n…(truncated)";

/// The artifacts the bundled `agtx` plugins write, in phase order.
const DEFAULT_ARTIFACTS: [&str; 4] = [
    ".agtx/research.md",
    ".agtx/plan.md",
    ".agtx/execute.md",
    ".agtx/review.md",
];

/// Sections lifted verbatim from the artifacts into [`fallback_body`], in the
/// order they are written.
const FALLBACK_SECTIONS: [&str; 4] = ["Decisions", "Testing", "Performance", "Review"];

/// Everything the generator knows about a task's change.
#[derive(Debug, Clone, Default)]
pub struct PrContext {
    pub title: String,
    pub description: Option<String>,
    /// The branch the PR targets.
    pub base: String,
    /// `- subject` / body entries for `base..HEAD`.
    pub commits: String,
    pub diff_stat: String,
    pub diff: String,
    /// `(path relative to the worktree, content)`, in phase order.
    pub artifacts: Vec<(String, String)>,
}

/// The artifact files worth reading: the bundled defaults, then the plugin's
/// own `[artifacts]` paths, without duplicates. Wildcard paths are skipped (a
/// glob names no single file to read).
pub fn artifact_paths(plugin: Option<&WorkflowPlugin>) -> Vec<String> {
    let mut paths: Vec<String> = DEFAULT_ARTIFACTS.iter().map(|p| p.to_string()).collect();
    if let Some(plugin) = plugin {
        let a = &plugin.artifacts;
        let declared = a
            .preresearch
            .iter()
            .map(String::as_str)
            .chain(a.research.as_deref())
            .chain(a.planning.as_deref())
            .chain(a.running.as_deref())
            .chain(a.review.as_deref());
        for p in declared {
            let p = p.trim();
            if p.is_empty() || p.contains('*') {
                continue;
            }
            if !paths.iter().any(|known| known == p) {
                paths.push(p.to_string());
            }
        }
    }
    paths
}

/// Read each artifact under `worktree`, skipping missing and blank files and
/// capping each at [`ARTIFACT_CAP`].
pub fn read_artifacts(worktree: &Path, paths: &[String]) -> Vec<(String, String)> {
    paths
        .iter()
        .filter_map(|rel| {
            let content = std::fs::read_to_string(worktree.join(rel)).ok()?;
            let content = content.trim();
            if content.is_empty() {
                return None;
            }
            Some((rel.clone(), truncate(content, ARTIFACT_CAP)))
        })
        .collect()
}

/// `s` cut to at most `max` bytes on a char boundary, with [`TRUNCATED`]
/// appended when anything was cut. `max == 0` yields an empty string.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &s[..end], TRUNCATED)
}

/// The agent's prompt, at most [`PROMPT_BUDGET`] bytes. When the context is too
/// large the diff is cut first, then the artifacts (largest first), then the
/// commit list; a description or title that alone exceeds the budget is cut
/// last, with the whole prompt.
pub fn build_prompt(ctx: &PrContext) -> String {
    let mut c = ctx.clone();
    let mut prompt = render_prompt(&c);
    if prompt.len() <= PROMPT_BUDGET {
        return prompt;
    }

    // Each cut removes the excess plus room for its marker.
    let shrink = |s: &str, excess: usize| truncate(s, s.len().saturating_sub(excess + TRUNCATED.len()));

    // Rendering trims whitespace, so one cut can land a few bytes short:
    // repeat until the prompt fits or the diff is gone.
    while prompt.len() > PROMPT_BUDGET && !c.diff.is_empty() {
        c.diff = shrink(&c.diff, prompt.len() - PROMPT_BUDGET);
        prompt = render_prompt(&c);
    }

    while prompt.len() > PROMPT_BUDGET {
        let Some(largest) = c
            .artifacts
            .iter_mut()
            .filter(|(_, content)| !content.is_empty())
            .max_by_key(|(_, content)| content.len())
        else {
            break;
        };
        largest.1 = shrink(&largest.1, prompt.len() - PROMPT_BUDGET);
        prompt = render_prompt(&c);
    }

    while prompt.len() > PROMPT_BUDGET && !c.commits.is_empty() {
        c.commits = shrink(&c.commits, prompt.len() - PROMPT_BUDGET);
        prompt = render_prompt(&c);
    }

    if prompt.len() > PROMPT_BUDGET {
        prompt = truncate(&prompt, PROMPT_BUDGET - TRUNCATED.len());
    }
    prompt
}

fn render_prompt(c: &PrContext) -> String {
    let mut p = String::new();
    p.push_str(
        "Write the description of a GitHub pull request for the change below.\n\
         \n\
         Output GitHub-flavoured Markdown with these sections, in this order. \
         Omit any section the context gives no facts for.\n\
         \n\
         ## Summary\n\
         What changed and why, in 2-4 sentences.\n\
         \n\
         ## Changes\n\
         Bullets grouped by area. Name files, modules or functions where it helps a reviewer.\n\
         \n\
         ## Key decisions & challenges\n\
         Choices made and the reasons; problems hit and how they were solved.\n\
         \n\
         ## Testing\n\
         Tests added (unit, integration, E2E) and the commands run, with their results.\n\
         \n\
         ## Performance\n\
         Only when performance was involved: the measured numbers, quoted exactly, and how they were measured.\n\
         \n\
         ## Notes / follow-ups\n\
         Known limitations, risks, out-of-scope work.\n\
         \n\
         Rules:\n\
         - Use only facts from the context. Never invent test results, numbers or benchmarks.\n\
         - Output only the description: no preamble, no closing remark, no code fence around the whole output.\n\
         - Do not list every changed file; a file list is appended separately.\n\
         \n",
    );

    p.push_str("# Context\n\n");
    p.push_str(&format!("## Task title\n{}\n\n", c.title.trim()));
    if let Some(desc) = c.description.as_deref().map(str::trim) {
        if !desc.is_empty() {
            p.push_str(&format!("## Task description\n{desc}\n\n"));
        }
    }
    p.push_str(&format!("## Base branch\n{}\n\n", c.base));
    if !c.commits.trim().is_empty() {
        p.push_str(&format!("## Commits\n{}\n\n", c.commits.trim()));
    }
    for (path, content) in &c.artifacts {
        if !content.is_empty() {
            p.push_str(&format!("## Artifact: {path}\n{content}\n\n"));
        }
    }
    if !c.diff_stat.trim().is_empty() {
        p.push_str(&format!("## Diff stat\n{}\n\n", c.diff_stat.trim_end()));
    }
    if !c.diff.trim().is_empty() {
        p.push_str(&format!("## Diff\n{}\n", c.diff.trim_end()));
    }
    p
}

/// The agent's output with a leading "Here is …:" line and a fence around the
/// whole text removed. Best effort: agents differ in what they wrap it in.
pub fn clean_generated(raw: &str) -> String {
    let mut text = raw.trim();

    if let Some((first, rest)) = text.split_once('\n') {
        let lower = first.trim().to_lowercase();
        let preamble = first.trim_end().ends_with(':')
            && ["here", "sure", "below", "certainly"]
                .iter()
                .any(|w| lower.starts_with(w));
        if preamble {
            text = rest.trim();
        }
    }

    if text.starts_with("```") && text.ends_with("```") && text.len() > 6 {
        if let Some((_, inner)) = text.split_once('\n') {
            text = inner.trim_end().trim_end_matches("```").trim();
        }
    }
    text.to_string()
}

/// A body built without the agent: the description as the summary, the
/// decision / testing / performance / review sections of the artifacts
/// verbatim, and the commit list.
pub fn fallback_body(ctx: &PrContext) -> String {
    let mut out = String::new();
    let summary = ctx
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| ctx.title.trim());
    out.push_str(&format!("## Summary\n{summary}\n"));

    for heading in FALLBACK_SECTIONS {
        let bodies: Vec<String> = ctx
            .artifacts
            .iter()
            .filter_map(|(_, content)| section(content, heading))
            .collect();
        if !bodies.is_empty() {
            out.push_str(&format!("\n## {heading}\n{}\n", bodies.join("\n\n")));
        }
    }

    if !ctx.commits.trim().is_empty() {
        out.push_str(&format!("\n## Commits\n{}\n", ctx.commits.trim()));
    }
    out
}

/// The body of the `## {heading}` section of a Markdown document, up to the
/// next heading of level 1 or 2. `None` when absent or empty.
fn section(doc: &str, heading: &str) -> Option<String> {
    let mut lines = doc.lines();
    lines.find(|l| {
        l.strip_prefix("## ")
            .is_some_and(|h| h.trim().eq_ignore_ascii_case(heading))
    })?;
    let body: Vec<&str> = lines
        .take_while(|l| !(l.starts_with("## ") || l.starts_with("# ")))
        .collect();
    let body = body.join("\n");
    let body = body.trim();
    (!body.is_empty()).then(|| body.to_string())
}

/// The PR body: the description, then the diff stat folded into a
/// `<details>` block so it is available without dominating the page.
pub fn assemble_body(description: &str, diff_stat: &str) -> String {
    let mut body = description.trim_end().to_string();
    let stat = diff_stat.trim_end();
    if !stat.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str("<details>\n<summary>Files changed</summary>\n\n```\n");
        body.push_str(stat);
        body.push_str("\n```\n\n</details>\n");
    }
    body
}

#[cfg(test)]
#[path = "pr_description_tests.rs"]
mod tests;
