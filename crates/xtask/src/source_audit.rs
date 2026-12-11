//! Source-wide audit: layering, orphaned sources, un-centralized environment
//! variables and a few removed-API guardrails. `docs/architecture.md`
//! points here as the authority.
//!
//! File length is reported, never failed: a long file of small cohesive
//! items is fine, and a cap forced splits by size rather than ownership.
//! What fails is the unit genuinely too big to review, a function (clippy
//! `too_many_lines`, threshold in `clippy.toml`), and a source file no
//! crate compiles ([`orphans`]).

mod orphans;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::StepResult;
use crate::scan::{Hit, files_under, grep_files, read_text};

/// Files at or above this many raw lines are listed for ownership review.
const LARGE_FILE_LINES: usize = 800;

/// Rust responsibility classes reported by the audit, in print order.
const RUST_CLASSES: [&str; 7] = [
    "build-script",
    "production",
    "tooling",
    "dedicated-test",
    "harness",
    "benchmark",
    "integration-test",
];

/// `(class, patterns)` in match order; `*` matches any run of characters,
/// including `/`, as in a shell `case` pattern.
const CLASSIFICATION: &[(&str, &[&str])] = &[
    ("build-script", &["build.rs"]),
    (
        "harness",
        &[
            "crates/test_harness/src/main.rs",
            "crates/test_harness/src/test_harness/*.rs",
            "test/harness/*.rs",
        ],
    ),
    ("tooling", &["crates/xtask/*.rs"]),
    ("benchmark", &["benches/*.rs", "crates/*/benches/*.rs"]),
    ("integration-test", &["tests/*.rs"]),
    (
        "dedicated-test",
        &[
            "src/*/tests/*.rs",
            "src/*/tests.rs",
            "crates/*/tests/*.rs",
            "crates/*_tests/*.rs",
            "crates/*/tests.rs",
            "crates/*_tests.rs",
        ],
    ),
    ("production", &["src/*.rs", "crates/restream-*/*.rs"]),
    ("frontend-test", &["test/*"]),
    ("frontend-production", &["web/ts/*"]),
];

/// Files allowed to read `std::env::var` directly. Matched against the whole
/// `path:line:text` hit, as the original `grep -v` chain did.
const ENV_VAR_OWNERS: &[&str] = &[
    "src/config/mod.rs",
    "crates/restream-engine/src/config/env.rs",
    "src/main.rs",
    "src/lib.rs",
    "crates/restream-engine/src/ffmpeg_binary.rs",
    "crates/restream-domain/src/planner/",
    "crates/test_harness",
    "crates/restream-mcp/src/main.rs",
    "tests/",
    "benches/",
    "crates/restream-engine/src/test_fixtures",
];

const API_STAGE_STARTS: &[&str] = &[
    "Command::new",
    "ensure_ffmpeg",
    "ffmpeg_bin_path",
    "get_or_create_transcoder",
    "get_or_create_h264_transcoder",
    "spawn_ffmpeg",
    "external_transcoder",
];

const PRODUCTION_ROOTS: &[&str] = &[
    "src",
    "crates/restream-agent",
    "crates/restream-agent-contract",
    "crates/restream-core",
    "crates/restream-domain",
    "crates/restream-engine",
    "crates/restream-health",
    "crates/restream-http",
    "crates/restream-mcp",
    "crates/restream-sync",
    "crates/restream-mpegts",
    "crates/restream-rtmp",
    "crates/restream-moq",
    "crates/restream-srt",
];

pub(crate) fn run() -> StepResult {
    println!("=== Restream Source Audit ===");
    let mut failed = false;
    let production_files = files_under(PRODUCTION_ROOTS)?;
    let media_files: Vec<_> = production_files
        .iter()
        .filter(|path| path.starts_with("crates"))
        .cloned()
        .collect();

    failed |= report(
        "forbidden imports in production crates",
        "Media and production modules must not import api types",
        "No forbidden imports found.",
        grep_files(&media_files, |line| line.contains("use crate::api")),
    );

    failed |= audit_sources()?;

    let env_hits = grep_files(&production_files, |line| line.contains("std::env::var"))
        .into_iter()
        .filter(|hit| {
            let row = hit.to_string();
            !ENV_VAR_OWNERS.iter().any(|owner| row.contains(owner))
        })
        .collect();
    failed |= report(
        "inline std::env::var usage outside src/config/mod.rs",
        "Found raw std::env::var usage outside approved config/test harness owners",
        "No raw std::env::var usage found outside configuration module.",
        env_hits,
    );

    failed |= report(
        "API stage-start guardrails",
        "API route/view modules must not manually start FFmpeg/transcoder stages",
        "API modules do not start FFmpeg/transcoder stages.",
        grep_files(&files_under(&["src/api"])?, starts_a_stage),
    );

    // A module-level allow silences the lint for a whole file, which is how
    // stale annotations and test-only re-implementations stayed hidden. An
    // item-level allow names one item and stays reviewable.
    failed |= report(
        "module-level dead-code suppression",
        "module-level #![allow(dead_code)] hides unused and duplicated code; annotate the specific item instead",
        "No module-level dead-code suppression in src/ or production crates.",
        grep_files(&production_files, |line| {
            line.starts_with("#![allow(dead_code)]")
        }),
    );

    failed |= report(
        "harness status-schema guardrails",
        "Harness reads a non-schema output status field named state",
        "Harness does not read the removed output status state field.",
        grep_files(
            &files_under(&[
                "crates/test_harness/src/main.rs",
                "crates/test_harness/src/test_harness",
            ])?,
            |line| line.contains("[\"state\"]"),
        ),
    );

    println!();
    if failed {
        Err("=== AUDIT FAILED ===".into())
    } else {
        println!("=== AUDIT PASSED ===");
        Ok(())
    }
}

fn starts_a_stage(line: &str) -> bool {
    API_STAGE_STARTS.iter().any(|needle| line.contains(needle))
        || line
            .find("run_")
            .is_some_and(|at| line[at..].contains("ffmpeg"))
}

/// Prints the section verdict; returns true when it failed.
fn report(section: &str, failure: &str, success: &str, hits: Vec<Hit>) -> bool {
    println!();
    println!("Checking {section}...");
    if hits.is_empty() {
        println!("OK: {success}");
        return false;
    }
    eprintln!("FAIL: {failure}:");
    for hit in hits {
        eprintln!("{hit}");
    }
    true
}

fn audit_sources() -> Result<bool, String> {
    println!();
    println!("Checking orphaned Rust sources...");
    let orphans = orphans::orphans()?;
    let failed = !orphans.is_empty();
    if failed {
        eprintln!(
            "FAIL: Rust files no crate root reaches through `mod`, `#[path]` or `include!` (never compiled):"
        );
        for orphan in &orphans {
            eprintln!("  {}", orphan.display());
        }
    } else {
        println!("OK: Every Rust source is reachable from a crate root.");
    }

    println!();
    println!("Reporting source sizes...");
    let mut files: Vec<PathBuf> = Vec::new();
    if Path::new("build.rs").is_file() {
        files.push("build.rs".into());
    }
    let roots: Vec<&str> = ["src", "crates", "web/ts", "test", "tests", "benches"]
        .into_iter()
        .filter(|root| Path::new(root).is_dir())
        .collect();
    files.extend(files_under(&roots)?.into_iter().filter(|path| {
        let name = path.to_string_lossy();
        !name.contains(".local/artifacts")
            && !name.starts_with("test/fixtures/")
            && matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("rs" | "ts" | "mjs" | "js")
            )
    }));

    let mut counts = [0usize; RUST_CLASSES.len()];
    let mut production_lines: BTreeMap<String, usize> = BTreeMap::new();
    let mut large = Vec::new();
    for path in files {
        let name = path.to_string_lossy().into_owned();
        let class = classify(&name);
        let text = read_text(&path)?;
        let lines = raw_line_count(&text);
        if lines >= LARGE_FILE_LINES {
            large.push((lines, class, name.clone()));
        }
        if path.extension().is_some_and(|ext| ext == "rs") {
            if let Some(slot) = RUST_CLASSES.iter().position(|known| *known == class) {
                counts[slot] += 1;
            }
            if class == "production" {
                *production_lines.entry(crate_of(&name)).or_default() += code_lines(&text);
            }
        }
    }

    println!("Audited Rust files by responsibility:");
    for (class, count) in RUST_CLASSES.iter().zip(counts) {
        println!("  {:<16} {count}", format!("{class}:"));
    }
    println!("Production Rust code lines (non-blank, non-comment) by crate:");
    for (krate, lines) in &production_lines {
        println!("  {krate:<24} {lines}");
    }
    println!(
        "  {:<24} {}",
        "total",
        production_lines.values().sum::<usize>()
    );
    if !large.is_empty() {
        large.sort_unstable_by(|a, b| b.cmp(a));
        println!(
            "Files of {LARGE_FILE_LINES}+ raw lines ({}), an ownership review trigger, not a limit:",
            large.len()
        );
        for (lines, class, name) in &large {
            println!("  {lines:>5} [{class}] {name}");
        }
        println!("  Before growing one, apply the layering-audit skill's file-growth policy.");
    }
    Ok(failed)
}

/// The crate a production path belongs to: `crates/<name>/...`, else the
/// root `restream` package.
fn crate_of(path: &str) -> String {
    path.strip_prefix("crates/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("restream")
        .to_string()
}

/// Lines that are neither blank nor only a `//` comment.
fn code_lines(text: &str) -> usize {
    text.lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .count()
}

fn classify(path: &str) -> &'static str {
    CLASSIFICATION
        .iter()
        .find(|(_, patterns)| patterns.iter().any(|pattern| glob(pattern, path)))
        .map_or("other", |(class, _)| class)
}

/// Lines as `awk 'END { print NR }'` counts them: a final line without a
/// trailing newline still counts.
fn raw_line_count(text: &str) -> usize {
    text.lines().count()
}

/// Shell `case` matching for patterns whose only wildcard is `*`.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let tail: Vec<&str> = parts.collect();
    let Some((last, middle)) = tail.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_matches_shell_case_order() {
        for (path, class) in [
            ("build.rs", "build-script"),
            ("benches/api_health.rs", "benchmark"),
            ("crates/restream-engine/benches/ring_buffer.rs", "benchmark"),
            ("tests/api/health.rs", "integration-test"),
            ("crates/test_harness/src/main.rs", "harness"),
            (
                "crates/test_harness/src/test_harness/modes/fault.rs",
                "harness",
            ),
            (
                "crates/restream-engine/src/engine/tests.rs",
                "dedicated-test",
            ),
            (
                "crates/restream-engine/src/engine/tests/egress_fabric.rs",
                "dedicated-test",
            ),
            ("src/api/tests.rs", "dedicated-test"),
            ("crates/restream-engine/src/engine.rs", "production"),
            ("test/frontend/x.test.mjs", "frontend-test"),
            ("web/ts/core/api.ts", "frontend-production"),
            ("crates/xtask/src/main.rs", "tooling"),
            ("crates/restream-core/src/lib.rs", "production"),
            ("crates/restream-sync/src/byte_queue.rs", "production"),
        ] {
            assert_eq!(classify(path), class, "{path}");
        }
    }

    #[test]
    fn glob_star_spans_directories_and_anchors_both_ends() {
        assert!(glob("src/*.rs", "src/a/b/c.rs"));
        assert!(!glob("src/*.rs", "src/a.rs.bak"));
        assert!(!glob("src/*_tests.rs", "src/x_tests/y.rs"));
        assert!(glob("src/*_tests/*.rs", "src/x_tests/y.rs"));
        // The suffix must not overlap the prefix.
        assert!(!glob("src/*/tests.rs", "src/tests.rs"));
    }

    #[test]
    fn raw_line_count_counts_unterminated_last_line() {
        assert_eq!(raw_line_count(""), 0);
        assert_eq!(raw_line_count("a\nb\n"), 2);
        assert_eq!(raw_line_count("a\nb"), 2);
    }

    #[test]
    fn stage_start_detection_needs_ffmpeg_after_run_prefix() {
        assert!(starts_a_stage("    run_remux_ffmpeg(&args)"));
        assert!(!starts_a_stage("    ffmpeg_version(); run_report()"));
        assert!(starts_a_stage("let c = Command::new(bin);"));
    }
}
