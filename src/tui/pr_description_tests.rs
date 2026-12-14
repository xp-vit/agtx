use super::*;

fn ctx() -> PrContext {
    PrContext {
        title: "Add login".to_string(),
        description: Some("Users need to sign in with a password.".to_string()),
        base: "develop".to_string(),
        commits: "- Add session store\n".to_string(),
        diff_stat: " src/auth.rs | 10 ++++\n 1 file changed".to_string(),
        diff: "diff --git a/src/auth.rs b/src/auth.rs\n+fn login() {}\n".to_string(),
        artifacts: vec![(
            ".agtx/execute.md".to_string(),
            "## Changes\n- auth\n\n## Testing\n- added `login_rejects_bad_password` (unit)\n- cargo test: 412 passed\n".to_string(),
        )],
    }
}

#[test]
fn prompt_carries_description_artifacts_base_and_diff() {
    let p = build_prompt(&ctx());
    assert!(p.contains("Users need to sign in with a password."));
    assert!(p.contains("## Artifact: .agtx/execute.md"));
    assert!(p.contains("cargo test: 412 passed"));
    assert!(p.contains("## Base branch\ndevelop"));
    assert!(p.contains("- Add session store"));
    assert!(p.contains("+fn login() {}"));
    assert!(p.contains("Never invent test results"));
}

#[test]
fn prompt_omits_blank_description() {
    let mut c = ctx();
    c.description = Some("   ".to_string());
    assert!(!build_prompt(&c).contains("## Task description"));
}

#[test]
fn prompt_respects_budget_trimming_the_diff_first() {
    let mut c = ctx();
    c.diff = "+x\n".repeat(200_000);
    let p = build_prompt(&c);
    assert!(p.len() <= PROMPT_BUDGET, "{} > {}", p.len(), PROMPT_BUDGET);
    // The artifact and commits survive intact; only the diff was cut.
    assert!(p.contains("cargo test: 412 passed"));
    assert!(p.contains("- Add session store"));
    assert!(p.contains("…(truncated)"));
}

#[test]
fn prompt_trims_largest_artifact_after_the_diff() {
    let mut c = ctx();
    c.diff = "+x\n".repeat(10);
    c.artifacts = vec![
        ("small.md".to_string(), "small artifact".to_string()),
        ("big.md".to_string(), "y".repeat(80 * 1024)),
        ("big2.md".to_string(), "z".repeat(60 * 1024)),
    ];
    let p = build_prompt(&c);
    assert!(p.len() <= PROMPT_BUDGET);
    assert!(p.contains("small artifact"));
}

#[test]
fn prompt_respects_budget_even_with_a_huge_description() {
    let mut c = ctx();
    c.description = Some("é".repeat(100 * 1024));
    let p = build_prompt(&c);
    assert!(p.len() <= PROMPT_BUDGET);
}

#[test]
fn truncate_cuts_on_a_char_boundary() {
    let s = "ééé"; // 2 bytes each
    let t = truncate(s, 3);
    assert!(t.starts_with('é'));
    assert!(t.ends_with("…(truncated)"));
    assert_eq!(truncate(s, 100), s);
    assert_eq!(truncate(s, 0), "");
}

#[test]
fn read_artifacts_caps_and_skips_missing_and_blank() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agtx")).unwrap();
    std::fs::write(dir.path().join(".agtx/plan.md"), "ж".repeat(ARTIFACT_CAP)).unwrap();
    std::fs::write(dir.path().join(".agtx/review.md"), "  \n").unwrap();
    let got = read_artifacts(dir.path(), &artifact_paths(None));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, ".agtx/plan.md");
    assert!(got[0].1.len() <= ARTIFACT_CAP + "\n…(truncated)".len());
    assert!(got[0].1.ends_with("…(truncated)"));
}

#[test]
fn clean_generated_strips_preamble_and_fence() {
    assert_eq!(
        clean_generated("Here is the PR description:\n```markdown\n## Summary\nX\n```\n"),
        "## Summary\nX"
    );
    assert_eq!(clean_generated("## Summary\nX"), "## Summary\nX");
    assert_eq!(clean_generated("```\n## Summary\nX\n```"), "## Summary\nX");
    // A line ending in a colon that is not a preamble stays.
    assert_eq!(
        clean_generated("Changes:\n- a"),
        "Changes:\n- a"
    );
}

#[test]
fn fallback_lifts_sections_from_execute() {
    let mut c = ctx();
    c.artifacts.push((
        ".agtx/review.md".to_string(),
        "# Review\n## Review\nLooks right.\n## Testing\n- added e2e `login_flow`\n".to_string(),
    ));
    let body = fallback_body(&c);
    assert!(body.starts_with("## Summary\nUsers need to sign in"));
    assert!(body.contains("## Testing\n- added `login_rejects_bad_password` (unit)"));
    assert!(body.contains("- added e2e `login_flow`"));
    assert!(body.contains("## Review\nLooks right."));
    assert!(body.contains("## Commits\n- Add session store"));
    assert!(!body.contains("## Changes"));
}

#[test]
fn fallback_uses_title_without_description() {
    let mut c = ctx();
    c.description = None;
    c.artifacts.clear();
    c.commits.clear();
    assert_eq!(fallback_body(&c), "## Summary\nAdd login\n");
}

#[test]
fn assemble_folds_the_stat() {
    let body = assemble_body("## Summary\nX\n", " a.rs | 1 +\n");
    assert_eq!(
        body,
        "## Summary\nX\n\n<details>\n<summary>Files changed</summary>\n\n```\n a.rs | 1 +\n```\n\n</details>\n"
    );
    assert_eq!(assemble_body("X", ""), "X");
}

#[test]
fn artifact_paths_dedups_and_skips_wildcards() {
    let plugin: WorkflowPlugin = toml::from_str(
        r#"
name = "p"
[artifacts]
preresearch = [".planning/PROJECT.md"]
research = ".agtx/research.md"
planning = "specs/*/plan.md"
running = ".planning/SUMMARY.md"
"#,
    )
    .unwrap();
    let paths = artifact_paths(Some(&plugin));
    assert_eq!(
        paths,
        vec![
            ".agtx/research.md",
            ".agtx/plan.md",
            ".agtx/execute.md",
            ".agtx/review.md",
            ".planning/PROJECT.md",
            ".planning/SUMMARY.md",
        ]
    );
}
