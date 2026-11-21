//! Recovery-hint dispatch — routes to the sqlite store or legacy tee per `[retriever] mode`.

use crate::core::config::Config;
pub(crate) use crate::core::retriever::MIN_FAILURE_BYTES as MIN_TEE_SIZE;
use crate::core::retriever::{self, MIN_FAILURE_BYTES, RecoveryMode, RetrieverConfig, Stored};

fn active() -> Option<(RecoveryMode, RetrieverConfig)> {
    if retriever::recovery_disabled_by_env() {
        return None;
    }
    match Config::load().ok().map(|c| (c.retriever.mode, c.retriever)) {
        Some((RecoveryMode::Disabled, _)) | None => None,
        some => some,
    }
}

fn store_hint(
    cfg: &RetrieverConfig,
    content: &str,
    slug: &str,
    exit_code: Option<i32>,
) -> Option<String> {
    match retriever::store(cfg, content.as_bytes(), slug, exit_code, 1) {
        Stored::Saved(s) => Some(format!("[full output: rtk recall {}]", s.hash)),
        Stored::Unavailable | Stored::Empty => None,
    }
}

/// Takes the resolved mode and config so tests never reach `Config::load()`,
/// mirroring `hooks::rewrite_cmd::evaluate_with_verdict` (#3146).
fn tee_and_hint_with(
    mode: RecoveryMode,
    cfg: &RetrieverConfig,
    raw: &str,
    command_slug: &str,
    exit_code: i32,
) -> Option<String> {
    match mode {
        RecoveryMode::Disabled => None,
        // Legacy tee semantics, unchanged: `failures` writes on failure only,
        // `always` also archives successful runs whose output the filter shrank.
        RecoveryMode::Tee => {
            if exit_code == 0 && !cfg.tee_on_success {
                return None;
            }
            super::tee_file::tee_and_hint(cfg, raw, command_slug).inspect(|_| {
                if exit_code != 0 {
                    retriever::record_tee_elision(cfg, command_slug);
                }
            })
        }
        RecoveryMode::Sqlite => {
            if exit_code == 0 {
                return None;
            }
            store_hint(cfg, raw, command_slug, Some(exit_code))
        }
    }
}

pub fn tee_and_hint(raw: &str, command_slug: &str, exit_code: i32) -> Option<String> {
    if raw.len() < MIN_FAILURE_BYTES {
        return None;
    }
    let (mode, cfg) = active()?;
    tee_and_hint_with(mode, &cfg, raw, command_slug, exit_code)
}

/// rtk-java-filters fork (WP-2C, decision D7): what an opted-in command prints when the
/// output it shortened was not stored -- the store could not be written, or the user turned
/// recovery off -- so the agent knows there is nothing to recall.
pub const RECALL_UNAVAILABLE: &str = "[full output not saved: recall store unavailable]";

/// rtk-java-filters fork (WP-2C): store `raw` for a run whose output a filter shortened,
/// whatever its exit code, and return the line pointing at it (decisions D5–D7):
/// `[full output: rtk recall <hash> (N lines)]`, or `[full output: <path> (N lines)]` in tee
/// mode, or [`RECALL_UNAVAILABLE`] when nothing was stored.
///
/// Unlike [`tee_and_hint`] there is no size floor: the caller weighs the hint against the
/// raw output itself. `None` only when `raw` is empty, i.e. there is nothing to store.
///
/// Recovery turned off by the user (`mode = "disabled"`, `RTK_RECALL=0`, `RTK_TEE=0`) still
/// gets [`RECALL_UNAVAILABLE`]. This departs from upstream's "a disabled store never costs
/// tokens" on purpose: an opted-in command has shortened its output, and the agent must not
/// mistake the summary for the whole of it (proposal §5.6) -- the one line is the price.
pub fn always_recall_hint(raw: &str, command_slug: &str, exit_code: i32) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if retriever::recovery_disabled_by_env() {
        return Some(RECALL_UNAVAILABLE.to_string());
    }
    match Config::load() {
        Ok(config) => always_recall_hint_with(
            config.retriever.mode,
            &config.retriever,
            raw,
            command_slug,
            exit_code,
        ),
        // Without a readable config there is no telling where the store is.
        Err(_) => Some(RECALL_UNAVAILABLE.to_string()),
    }
}

fn always_recall_hint_with(
    mode: RecoveryMode,
    cfg: &RetrieverConfig,
    raw: &str,
    command_slug: &str,
    exit_code: i32,
) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let hint = match mode {
        RecoveryMode::Disabled => RECALL_UNAVAILABLE.to_string(),
        RecoveryMode::Sqlite => {
            match retriever::store(cfg, raw.as_bytes(), command_slug, Some(exit_code), 1) {
                // Nothing was shown from the stored copy, so every stored line is recallable.
                Stored::Saved(s) => format!(
                    "[full output: rtk recall {} ({})]",
                    s.hash,
                    line_count(s.hidden_lines)
                ),
                Stored::Unavailable | Stored::Empty => RECALL_UNAVAILABLE.to_string(),
            }
        }
        RecoveryMode::Tee => match super::tee_file::tee_and_hint(cfg, raw, command_slug) {
            Some(hint) => {
                // Counted for `rtk gain --recalls` on success too: here it is an elision,
                // not the legacy archive of a successful run.
                retriever::record_tee_elision(cfg, command_slug);
                // The file holds at most `tee_max_file_size` bytes of `raw`.
                let kept = &raw.as_bytes()[..raw.len().min(cfg.tee_max_file_size)];
                with_line_count(&hint, count_lines(kept))
            }
            None => RECALL_UNAVAILABLE.to_string(),
        },
    };
    Some(hint)
}

/// `[full output: <path>]` → `[full output: <path> (N lines)]`.
fn with_line_count(hint: &str, lines: usize) -> String {
    match hint.strip_suffix(']') {
        Some(open) => format!("{} ({})]", open, line_count(lines)),
        None => hint.to_string(),
    }
}

fn line_count(n: usize) -> String {
    format!("{} {}", n, if n == 1 { "line" } else { "lines" })
}

/// Lines as `rtk recall` counts them: a final line without a terminator still counts.
fn count_lines(bytes: &[u8]) -> usize {
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    match bytes.last() {
        Some(b'\n') | None => newlines,
        Some(_) => newlines + 1,
    }
}

pub fn force_tee_hint(content: &str, command_slug: &str) -> Option<String> {
    if content.is_empty() {
        return None;
    }
    let (mode, cfg) = active()?;
    match mode {
        RecoveryMode::Disabled => None,
        RecoveryMode::Tee => super::tee_file::force_tee_hint(&cfg, content, command_slug)
            .inspect(|_| retriever::record_tee_elision(&cfg, command_slug)),
        RecoveryMode::Sqlite => store_hint(&cfg, content, command_slug, None),
    }
}

pub fn force_tee_tail_hint(
    content: &str,
    command_slug: &str,
    line_offset: usize,
) -> Option<String> {
    if content.is_empty() {
        return None;
    }
    let (mode, cfg) = active()?;
    match mode {
        RecoveryMode::Disabled => None,
        RecoveryMode::Tee => {
            super::tee_file::force_tee_tail_hint(&cfg, content, command_slug, line_offset)
                .inspect(|_| retriever::record_tee_elision(&cfg, command_slug))
        }
        RecoveryMode::Sqlite => {
            match retriever::store(&cfg, content.as_bytes(), command_slug, None, line_offset) {
                Stored::Saved(s) if s.hidden_lines > 0 => Some(format!(
                    "[+{} hidden: rtk recall {}]",
                    s.hidden_lines, s.hash
                )),
                Stored::Saved(_) | Stored::Unavailable | Stored::Empty => None,
            }
        }
    }
}

#[cfg(feature = "engine")]
/// Posthook recall store subdirectory (own rotation budget: posthook writes
/// must never evict Bash-failure recovery logs).
pub const POSTHOOK_SUBDIR: &str = "posthook";
#[cfg(feature = "engine")]
/// Rotation budget for the posthook recall store.
const POSTHOOK_MAX_FILES: usize = 20;

#[cfg(feature = "engine")]
/// Write raw tool output to `<tee dir>/posthook/` before filtering and return
/// the recall hint. Millisecond + pid filenames: epoch-second naming silently
/// overwrites same-second writes (guaranteed at posthook rates), and the pid
/// disambiguates concurrent hook processes (parallel subagents).
///
/// Takes `config` from the caller — the posthook path loads Config exactly
/// once per invocation. Honors the recovery kill switches like every other
/// tee write; per-file cap + truncation marker reused unchanged.
pub fn posthook_tee_hint(config: &Config, raw: &str, command_slug: &str) -> Option<String> {
    if raw.is_empty() || retriever::recovery_disabled_by_env() {
        return None;
    }
    match config.retriever.mode {
        RecoveryMode::Disabled => return None,
        RecoveryMode::Sqlite => return posthook_store_hint(&config.retriever, raw, command_slug),
        RecoveryMode::Tee => {}
    }

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let dir = super::tee_file::get_tee_dir(&config.retriever)?.join(POSTHOOK_SUBDIR);
    let slug = super::tee_file::sanitize_slug(command_slug);
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let filename = format!("{}_{}-{}_{}.log", epoch_ms, std::process::id(), seq, slug);
    let path = super::tee_file::write_named_tee_file(
        raw,
        &filename,
        &dir,
        config.retriever.tee_max_file_size,
        POSTHOOK_MAX_FILES,
    )?;
    Some(super::tee_file::format_hint(&path))
}

#[cfg(feature = "engine")]
pub const POSTHOOK_RECALL_PREFIX: &str = "posthook:";

#[cfg(feature = "engine")]
fn posthook_store_hint(cfg: &RetrieverConfig, raw: &str, command_slug: &str) -> Option<String> {
    let command = format!("{POSTHOOK_RECALL_PREFIX}{command_slug}");
    let hint = store_hint(cfg, raw, &command, None)?;
    retriever::trim_family(cfg, POSTHOOK_RECALL_PREFIX, POSTHOOK_MAX_FILES);
    Some(hint)
}

#[cfg(feature = "engine")]
/// Resolved posthook recall directory (for the recall-recovery gate: a
/// command reading these files must not be post-filtered again).
pub fn posthook_recall_dir(config: &Config) -> Option<std::path::PathBuf> {
    super::tee_file::get_tee_dir(&config.retriever).map(|d| d.join(POSTHOOK_SUBDIR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::user_env;

    #[cfg(feature = "engine")]
    #[test]
    fn test_posthook_named_writes_rotate_at_budget() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join(POSTHOOK_SUBDIR);
        let raw = "x".repeat(600);
        for i in 0..25 {
            let filename = format!("{i}_9999-{i}_read_data_json.log");
            let path = crate::core::tee_file::write_named_tee_file(
                &raw,
                &filename,
                &dir,
                1_048_576,
                POSTHOOK_MAX_FILES,
            )
            .expect("write succeeds");
            assert!(path.exists());
        }
        let count = std::fs::read_dir(&dir)
            .expect("posthook dir exists")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .count();
        assert_eq!(count, 20, "rotation budget is 20 files");
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_posthook_tee_hint_shape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.retriever.tee_directory = Some(tmp.path().to_path_buf());
        config.retriever.mode = RecoveryMode::Tee;
        let hint = posthook_tee_hint(&config, &"x".repeat(600), "read_data_json")
            .expect("tee mode writes a file");
        assert!(hint.starts_with("[full output: "));
        assert!(tmp.path().join(POSTHOOK_SUBDIR).exists());
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_posthook_sqlite_mode_points_at_recall_and_writes_no_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.retriever.mode = RecoveryMode::Sqlite;
        config.retriever.tee_directory = Some(tmp.path().join("tee"));
        config.retriever.database_path = Some(tmp.path().join("recall.db"));
        let hint = posthook_tee_hint(&config, &"x".repeat(600), "bash_cargo")
            .expect("sqlite mode stores the output");
        assert!(hint.starts_with("[full output: rtk recall "), "{hint}");
        assert!(
            !tmp.path().join("tee").exists(),
            "sqlite mode must not write tee files"
        );
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_posthook_sqlite_entries_keep_their_own_budget() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.retriever.mode = RecoveryMode::Sqlite;
        config.retriever.database_path = Some(tmp.path().join("recall.db"));
        let failure = retriever::store(
            &config.retriever,
            b"failure log body",
            "cargo test",
            Some(1),
            1,
        );
        assert!(matches!(failure, Stored::Saved(_)));
        for i in 0..30 {
            posthook_tee_hint(&config, &format!("{i}{}", "x".repeat(600)), "bash_ls")
                .expect("stored");
        }
        let conn = rusqlite::Connection::open(tmp.path().join("recall.db")).expect("db");
        let posthook: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recall WHERE command LIKE 'posthook:%'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        let others: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recall WHERE command NOT LIKE 'posthook:%'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(posthook, POSTHOOK_MAX_FILES as i64);
        assert_eq!(
            others, 1,
            "posthook writes must never evict a failure recovery"
        );
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_posthook_tee_disabled_mode() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.retriever.tee_directory = Some(tmp.path().to_path_buf());
        config.retriever.mode = RecoveryMode::Disabled;

        assert!(posthook_tee_hint(&config, &"x".repeat(600), "slug").is_none());
        assert!(!tmp.path().join(POSTHOOK_SUBDIR).exists());
    }

    #[test]
    fn test_disabled_env_emits_nothing() {
        let big = "x".repeat(1000);
        let (hint, forced, tail) = user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            (
                tee_and_hint(&big, "cmd", 1),
                force_tee_hint(&big, "cmd"),
                force_tee_tail_hint(&big, "cmd", 5),
            )
        });
        assert!(hint.is_none(), "disabled must never emit tokens");
        assert!(forced.is_none());
        assert!(tail.is_none());
    }

    #[test]
    fn test_sqlite_never_stores_a_successful_run() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            database_path: Some(dir.path().join("s.db")),
            tee_on_success: true,
            ..RetrieverConfig::default()
        };
        let big = "x".repeat(1000);
        assert!(
            tee_and_hint_with(RecoveryMode::Sqlite, &cfg, &big, "cmd", 0).is_none(),
            "the sqlite store only records failures and truncations"
        );
        assert!(!dir.path().join("s.db").exists());
    }

    #[test]
    fn test_tee_mode_honors_legacy_always() {
        let dir = tempfile::tempdir().unwrap();
        let base = RetrieverConfig {
            tee_directory: Some(dir.path().to_path_buf()),
            database_path: Some(dir.path().join("s.db")),
            ..RetrieverConfig::default()
        };
        let big = "x".repeat(1000);
        assert!(
            tee_and_hint_with(RecoveryMode::Tee, &base, &big, "cmd", 0).is_none(),
            "failures-only is the legacy default"
        );
        let always = RetrieverConfig {
            tee_on_success: true,
            ..base
        };
        assert!(
            tee_and_hint_with(RecoveryMode::Tee, &always, &big, "cmd", 0).is_some(),
            "legacy always still archives successful runs"
        );
    }

    #[test]
    fn test_tee_and_hint_skips_success() {
        let big = "x".repeat(1000);
        let cfg = RetrieverConfig::default();
        assert!(tee_and_hint_with(RecoveryMode::Sqlite, &cfg, &big, "cmd", 0).is_none());
    }

    #[test]
    fn test_tee_and_hint_skips_tiny_failure() {
        assert!(tee_and_hint("tiny", "cmd", 1).is_none());
    }

    #[test]
    fn test_force_tee_hint_skips_empty() {
        assert!(force_tee_hint("", "cmd").is_none());
    }

    #[test]
    fn test_force_tee_tail_hint_skips_empty() {
        assert!(force_tee_tail_hint("", "cmd", 5).is_none());
    }

    // ── rtk-java-filters fork (WP-2C): always_recall ─────────────────────────

    /// Short on purpose: an opted-in command is stored below `MIN_FAILURE_BYTES` too.
    const JAVA_RAW: &str = "[INFO] Scanning for projects...\n[INFO] BUILD SUCCESS\nlast line";

    fn sqlite_cfg(dir: &std::path::Path) -> RetrieverConfig {
        RetrieverConfig {
            database_path: Some(dir.join("recall.db")),
            ..RetrieverConfig::default()
        }
    }

    fn stored_count(db: &std::path::Path) -> i64 {
        rusqlite::Connection::open(db)
            .expect("db")
            .query_row("SELECT COUNT(*) FROM recall", [], |r| r.get(0))
            .expect("count")
    }

    #[test]
    fn test_always_recall_stores_a_successful_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sqlite_cfg(dir.path());
        let hint = always_recall_hint_with(RecoveryMode::Sqlite, &cfg, JAVA_RAW, "mvn_test", 0)
            .expect("a shortened successful run is stored");
        assert!(
            hint.starts_with("[full output: rtk recall ") && hint.ends_with(" (3 lines)]"),
            "{hint}"
        );
        let hash = &hint["[full output: rtk recall ".len()..hint.len() - " (3 lines)]".len()];
        assert_eq!(hash.len(), 16, "{hint}");
        assert_eq!(stored_count(&dir.path().join("recall.db")), 1);
    }

    #[test]
    fn test_always_recall_stores_a_failed_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sqlite_cfg(dir.path());
        let raw = "[ERROR] BUILD FAILURE\n".repeat(40);
        let hint = always_recall_hint_with(RecoveryMode::Sqlite, &cfg, &raw, "mvn_test", 1)
            .expect("stored");
        assert!(
            hint.starts_with("[full output: rtk recall ") && hint.ends_with(" (40 lines)]"),
            "{hint}"
        );
    }

    /// Decision D7: a store that cannot be written is said out loud, never left silent.
    #[test]
    fn test_always_recall_reports_an_unavailable_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A regular file where the database's directory should be: nothing can open it.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "x").expect("write blocker");
        let cfg = RetrieverConfig {
            database_path: Some(blocker.join("recall.db")),
            ..RetrieverConfig::default()
        };
        assert_eq!(
            always_recall_hint_with(RecoveryMode::Sqlite, &cfg, JAVA_RAW, "mvn_test", 0).as_deref(),
            Some(RECALL_UNAVAILABLE)
        );
        let tee_cfg = RetrieverConfig {
            tee_directory: Some(blocker.join("tee")),
            ..RetrieverConfig::default()
        };
        assert_eq!(
            always_recall_hint_with(RecoveryMode::Tee, &tee_cfg, JAVA_RAW, "mvn_test", 0)
                .as_deref(),
            Some(RECALL_UNAVAILABLE)
        );
    }

    #[test]
    fn test_always_recall_tee_mode_points_at_the_file_with_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().to_path_buf()),
            database_path: Some(dir.path().join("s.db")),
            ..RetrieverConfig::default()
        };
        let hint = always_recall_hint_with(RecoveryMode::Tee, &cfg, JAVA_RAW, "gradlew_test", 0)
            .expect("tee mode writes a successful run too");
        assert!(
            hint.starts_with("[full output: ") && hint.ends_with(" (3 lines)]"),
            "{hint}"
        );
        assert!(!hint.contains("rtk recall"), "{hint}");
        let written = std::fs::read_dir(dir.path())
            .expect("tee dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .count();
        assert_eq!(written, 1);
    }

    /// Recovery turned off by the user: nothing is stored, but the shortened output still
    /// says so (D7), unlike upstream's silent disabled mode.
    #[test]
    fn test_always_recall_disabled_still_says_nothing_was_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sqlite_cfg(dir.path());
        assert_eq!(
            always_recall_hint_with(RecoveryMode::Disabled, &cfg, JAVA_RAW, "mvn_test", 0)
                .as_deref(),
            Some(RECALL_UNAVAILABLE)
        );
        for var in ["RTK_RECALL", "RTK_TEE"] {
            let by_env = user_env::with_vars(&[(var, Some("0"))], || {
                always_recall_hint(JAVA_RAW, "mvn_test", 0)
            });
            assert_eq!(by_env.as_deref(), Some(RECALL_UNAVAILABLE), "{var}=0");
        }
        assert!(!dir.path().join("recall.db").exists());
    }

    #[test]
    fn test_always_recall_skips_empty_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sqlite_cfg(dir.path());
        assert!(always_recall_hint_with(RecoveryMode::Sqlite, &cfg, "", "mvn_test", 0).is_none());
    }

    #[test]
    fn test_line_count_wording() {
        assert_eq!(
            with_line_count("[full output: ~/t/1_x.log]", 1),
            "[full output: ~/t/1_x.log (1 line)]"
        );
        assert_eq!(count_lines(b""), 0);
        assert_eq!(count_lines(b"a\n"), 1);
        assert_eq!(count_lines(b"a\nb"), 2);
        assert_eq!(count_lines(b"a\r\nb\r\n"), 2);
    }
}
