//! Usage-source abstraction: the `UsageSource` trait every parser implements
//! and the static registry (AC7: adding a source = one new file in
//! `sources/` + one entry here).
//!
//! `SourceCursors`, `ScanOutcome` and `RecentEvents` are deliberately
//! minimal; T5/T6 concretize their semantics.

pub mod claude_code;
pub mod claude_usage;
pub mod codex;
pub mod codex_usage;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::{RateLimitStatus, SourceHealth, SourceId, UsageEvent};

/// Incremental-scan cursor for one log file (cache schema `cursors` entry).
///
/// `prev_total` / `model` carry Codex per-file parser state (T1 (a) baseline
/// and turn_context attribution) across incremental scans; Claude ignores
/// them (its scan is a cheap full re-parse — 54MB corpus).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CursorEntry {
    pub offset: u64,
    pub size: u64,
    pub mtime_epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Session project (basename of `cwd`, from the session_meta record).
    /// Carried across incremental scans since session_meta is only at the
    /// file head and later scans start past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Subagent role and latest turn_context effort — same carry-over reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Cursor map for one source. Key semantics are per-source: Claude uses the
/// absolute file path, Codex uses the session uuid (plan C1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceCursors(pub BTreeMap<String, CursorEntry>);

/// Result of one incremental scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanOutcome {
    pub events: Vec<UsageEvent>,
    /// True when cursors are untrustworthy (e.g. truncation) and the cache
    /// must be rebuilt from scratch.
    pub needs_rebuild: bool,
    /// Updated cursor state to persist when the source scans incrementally
    /// (Codex). `None` = full-parse source (Claude): its events REPLACE the
    /// source's aggregates instead of adding to them.
    pub cursors: Option<SourceCursors>,
    /// Timestamped plan-limit snapshots read during this scan (Codex logs),
    /// for the quota history.
    pub rate_samples: Vec<(chrono::DateTime<chrono::Utc>, RateLimitStatus)>,
    /// Finished turns with their duration (Codex `task_complete`).
    pub turn_timings: Vec<crate::sources::codex::TurnTiming>,
}

/// Recent events window handed to `rate_limit` (kept by the scheduler, T6).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecentEvents(pub Vec<UsageEvent>);

/// Project label from a session `cwd`: its trailing path segment (e.g.
/// `/Users/me/project/meterly` → `meterly`). Never the full path. `None` for
/// an empty/rootless cwd.
pub fn project_from_cwd(cwd: &str) -> Option<String> {
    let name = cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// PATH for spawning the `codex`/`claude` CLIs from a GUI context.
///
/// A Finder-launched app gets a minimal PATH (`/usr/bin:/bin:...`). When the
/// CLI is an npm-installed launcher script (`#!/usr/bin/env node`), `env`
/// then fails with "node: No such file or directory" — seen in the field.
/// Append the common node install locations (homebrew, nvm, volta, asdf,
/// fnm) so the shebang resolves; existing PATH entries stay first.
pub fn spawn_path() -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".volta/bin"));
        dirs.push(home.join(".asdf/shims"));
        // nvm: versioned dirs — take every <ver>/bin (newest sort not needed;
        // any node on PATH satisfies the shebang).
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            for e in entries.flatten() {
                dirs.push(e.path().join("bin"));
            }
        }
        // fnm (macOS default data dir).
        if let Ok(entries) =
            std::fs::read_dir(home.join("Library/Application Support/fnm/node-versions"))
        {
            for e in entries.flatten() {
                dirs.push(e.path().join("installation/bin"));
            }
        }
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));

    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut all: Vec<PathBuf> = std::env::split_paths(&current).collect();
    for d in dirs {
        if d.is_dir() && !all.contains(&d) {
            all.push(d);
        }
    }
    std::env::join_paths(all).unwrap_or(current)
}

/// Contract every usage source implements (plan: Contract surface).
pub trait UsageSource: Send {
    fn id(&self) -> SourceId;
    fn display_name(&self) -> &str;
    /// New events since the cursors, or `needs_rebuild`.
    fn scan(&mut self, cursors: &SourceCursors) -> ScanOutcome;
    fn health(&self) -> SourceHealth;
    fn rate_limit(&self, recent: &RecentEvents) -> RateLimitStatus;
    /// Past plan-limit snapshots recorded in the source's own logs since
    /// `since`, oldest first (quota-history backfill). Most sources have none.
    fn rate_history_since(
        &self,
        _since: chrono::DateTime<chrono::Utc>,
    ) -> Vec<(chrono::DateTime<chrono::Utc>, RateLimitStatus)> {
        Vec::new()
    }
}

/// Registry entry: source metadata plus the resolved log root — adding a
/// source stays a one-line change here.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub id: SourceId,
    pub display_name: &'static str,
    pub root_path: PathBuf,
    /// Parser constructor (AC7). `None` until the parser task lands.
    pub make_source: Option<fn(PathBuf) -> Box<dyn UsageSource>>,
    /// Subdirectories of `root_path` to file-watch. Empty = watch `root_path`
    /// itself. Codex narrows to the log dirs so the watcher ignores the noisy
    /// rest of `~/.codex` (sqlite WAL churn, binary packages, browser/computer-
    /// use state) — which caused refresh storms and needless access.
    pub watch_subdirs: &'static [&'static str],
}

/// Manual impl: metadata fields only — fn-pointer addresses are not
/// meaningful to compare (and `id` determines the constructor anyway).
impl PartialEq for SourceEntry {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.display_name == other.display_name
            && self.root_path == other.root_path
    }
}

/// All registered sources with their log roots resolved once.
///
/// Root resolution (AC4 manual scenarios / tests): `METERLY_CLAUDE_DIR` /
/// `METERLY_CODEX_DIR` env overrides win; otherwise `~/.claude/projects` /
/// `~/.codex`.
pub fn registry() -> Vec<SourceEntry> {
    vec![
        SourceEntry {
            id: SourceId::ClaudeCode,
            display_name: "Claude Code",
            root_path: resolve_root("METERLY_CLAUDE_DIR", &[".claude", "projects"]),
            make_source: Some(claude_code::make),
            // root_path is already the leaf log dir.
            watch_subdirs: &[],
        },
        SourceEntry {
            id: SourceId::Codex,
            display_name: "Codex",
            root_path: resolve_root("METERLY_CODEX_DIR", &[".codex"]),
            make_source: Some(codex::make),
            // Only the log dirs, not all of ~/.codex.
            watch_subdirs: &["sessions", "archived_sessions"],
        },
        // New sources register here: one `SourceEntry` per parser file (AC7).
    ]
}

/// Env override wins; otherwise `~/<default_segments...>`. An unresolvable
/// home yields a relative fallback path — the scan layer reports it as a
/// per-source `Error` health instead of panicking.
fn resolve_root(env_var: &str, default_segments: &[&str]) -> PathBuf {
    if let Some(dir) = std::env::var_os(env_var) {
        return PathBuf::from(dir);
    }
    let mut root = dirs::home_dir().unwrap_or_default();
    for segment in default_segments {
        root.push(segment);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn project_from_cwd_takes_trailing_segment() {
        assert_eq!(project_from_cwd("/Users/me/project/meterly").as_deref(), Some("meterly"));
        assert_eq!(project_from_cwd("/Users/me/project/meterly/").as_deref(), Some("meterly"));
        assert_eq!(project_from_cwd("C:\\src\\bizcall").as_deref(), Some("bizcall"));
        assert_eq!(project_from_cwd("meterly").as_deref(), Some("meterly"));
        assert_eq!(project_from_cwd(""), None);
        assert_eq!(project_from_cwd("/"), None);
    }

    /// Compile-time proof the trait is object safe (scheduler holds
    /// `Box<dyn UsageSource>`).
    fn _assert_object_safe(_: &mut dyn UsageSource) {}

    /// Minimal mock proving the trait is implementable as specified (AC7).
    struct MockSource;

    impl UsageSource for MockSource {
        fn id(&self) -> SourceId {
            SourceId::Codex
        }
        fn display_name(&self) -> &str {
            "Mock"
        }
        fn scan(&mut self, _cursors: &SourceCursors) -> ScanOutcome {
            ScanOutcome {
                events: vec![UsageEvent {
                    source: SourceId::Codex,
                    session_id: "0195aaaa-0000-0000-0000-000000000001".into(),
                    dedup_key: None,
                    timestamp: Utc.with_ymd_and_hms(2026, 7, 13, 0, 0, 0).unwrap(),
                    model: Some("gpt-5.5".into()),
                    project: None,
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    tags: Default::default(),
                }],
                needs_rebuild: false,
                cursors: None,
                rate_samples: Vec::new(),
                turn_timings: Vec::new(),
            }
        }
        fn health(&self) -> SourceHealth {
            SourceHealth::Ok
        }
        fn rate_limit(&self, _recent: &RecentEvents) -> RateLimitStatus {
            RateLimitStatus::Unavailable
        }
    }

    #[test]
    fn usage_source_trait_is_implementable_and_boxable() {
        let mut boxed: Box<dyn UsageSource> = Box::new(MockSource);
        assert_eq!(boxed.id(), SourceId::Codex);
        assert_eq!(boxed.display_name(), "Mock");
        let outcome = boxed.scan(&SourceCursors::default());
        assert_eq!(outcome.events.len(), 1);
        assert!(!outcome.needs_rebuild);
        assert_eq!(boxed.health(), SourceHealth::Ok);
        assert_eq!(
            boxed.rate_limit(&RecentEvents::default()),
            RateLimitStatus::Unavailable
        );
    }

    /// Env override and default resolution live in one test: cargo runs
    /// tests in parallel threads and process env is shared, so the set /
    /// remove sequence must not be split across tests.
    #[test]
    fn registry_resolves_roots_with_env_override_and_defaults() {
        // Override.
        std::env::set_var("METERLY_CLAUDE_DIR", "/tmp/meterly-test/claude");
        std::env::set_var("METERLY_CODEX_DIR", "/tmp/meterly-test/codex");
        let entries = registry();
        assert_eq!(entries.len(), 2);
        let claude = entries
            .iter()
            .find(|e| e.id == SourceId::ClaudeCode)
            .expect("claude entry");
        let codex = entries
            .iter()
            .find(|e| e.id == SourceId::Codex)
            .expect("codex entry");
        assert_eq!(claude.display_name, "Claude Code");
        assert_eq!(codex.display_name, "Codex");
        assert_eq!(claude.root_path, PathBuf::from("/tmp/meterly-test/claude"));
        assert_eq!(codex.root_path, PathBuf::from("/tmp/meterly-test/codex"));

        // Defaults.
        std::env::remove_var("METERLY_CLAUDE_DIR");
        std::env::remove_var("METERLY_CODEX_DIR");
        let entries = registry();
        assert_eq!(entries.len(), 2);
        let home = dirs::home_dir().expect("home dir");
        let claude = entries
            .iter()
            .find(|e| e.id == SourceId::ClaudeCode)
            .expect("claude entry");
        let codex = entries
            .iter()
            .find(|e| e.id == SourceId::Codex)
            .expect("codex entry");
        assert_eq!(claude.root_path, home.join(".claude").join("projects"));
        assert_eq!(codex.root_path, home.join(".codex"));
    }
}
