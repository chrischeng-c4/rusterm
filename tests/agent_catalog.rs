//! Tests for `agent_catalog` (#516). Uses stand-in scripts and temp dirs only:
//! no Unix sockets, no real home directory, and no real agent binaries.

#[path = "support/home.rs"]
mod home;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rusterm::agent_catalog::{
    self, cache_file_path, format_utc_date, lookup_program, parse_agy_models, parse_codex_models,
    validate, validate_against, AgentCatalog, AgentKind, CatalogSource, Env,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/rt-cat-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("test dir");
        Self(fs::canonicalize(&path).expect("real path"))
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn env(&self, now: u64) -> Env {
        Env {
            path: Some(OsString::from(self.join("bin"))),
            cache_dir: Some(self.join("cache")),
            auth_source: None,
            claude_program: None,
            timeout: Duration::from_secs(5),
            ttl: Duration::from_secs(24 * 60 * 60),
            now,
            extra_env: Vec::new(),
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const SAMPLE_AGY: &str = "\
gemini-helium-medium\tGemini Helium (Medium)
gemini-helium-high\tGemini Helium (High)
gemini-helium-low\tGemini Helium (Low)
gemini-helium-high\tGemini Helium (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
claude-opus-4-6-thinking\tClaude Opus 4.6 (Thinking)
weird-none\tWeird (None)
";

const SAMPLE_CODEX: &str = r#"{
  "extra_top": 123,
  "models": [
    {
      "slug": "gpt-6.3-astra",
      "display_name": "GPT-6.3 Astra",
      "supported_reasoning_levels": [
        {"effort": "low", "description": "fast"},
        {"effort": "medium", "extra": true},
        {"effort": "high"},
        {"effort": "persistent"}
      ],
      "default_reasoning_level": "medium",
      "visibility": "list"
    },
    {
      "slug": "gpt-5-hidden",
      "display_name": "Hidden Model",
      "supported_reasoning_levels": [
        {"effort": "low"},
        {"effort": "high"}
      ],
      "default_reasoning_level": "low",
      "visibility": "hide"
    },
    {
      "slug": "gpt-no-efforts-field",
      "display_name": 42,
      "supported_reasoning_levels": "wrong-type",
      "default_reasoning_level": 999
    },
    {
      "slug": "gpt-bad-effort-items",
      "display_name": "Bad Items",
      "supported_reasoning_levels": [
        {"effort": 123},
        "oops"
      ]
    },
    {
      "slug": 12345,
      "display_name": "Bad Slug Type"
    },
    {
      "slug": "-flag-like",
      "display_name": "Flag"
    },
    "not-an-object"
  ]
}"#;

// 2026-12-31T00:00:00Z
const T_BASE: u64 = 1_798_675_200;
const DAY: u64 = 24 * 60 * 60;

#[test]
fn formats_utc_dates_accurately() {
    assert_eq!(format_utc_date(0), "1970-01-01");
    assert_eq!(format_utc_date(951_782_400), "2000-02-29");
    assert_eq!(format_utc_date(T_BASE), "2026-12-31");
}

#[test]
fn parses_agy_models_splitting_known_efforts_and_keeping_unsplit() {
    let models = parse_agy_models(SAMPLE_AGY).expect("valid agy output");
    assert_eq!(models.len(), 4, "{models:?}");

    let helium = models.iter().find(|m| m.id == "gemini-helium").unwrap();
    assert_eq!(helium.display_name, "Gemini Helium");
    assert!(helium.efforts_known);
    assert_eq!(helium.efforts, vec!["low", "medium", "high"]);

    let neon = models.iter().find(|m| m.id == "gemini-4-neon").unwrap();
    assert_eq!(neon.display_name, "Gemini 4 Neon");
    assert!(neon.efforts_known);
    assert_eq!(neon.efforts, vec!["xhigh"]);

    let unsplit = models
        .iter()
        .find(|m| m.id == "claude-opus-4-6-thinking")
        .unwrap();
    assert_eq!(unsplit.display_name, "Claude Opus 4.6 (Thinking)");
    assert!(!unsplit.efforts_known);
    assert!(unsplit.efforts.is_empty());

    let none_suffix = models.iter().find(|m| m.id == "weird-none").unwrap();
    assert!(!none_suffix.efforts_known);
    assert!(none_suffix.efforts.is_empty());
}

#[test]
fn agy_parser_requires_tab_sanitizes_control_chars_and_rejects_bad_rows() {
    let long_id = "a".repeat(200);
    let long_display = "D".repeat(300);
    let raw = format!(
        "\n\
         Model\tDisplay Name\n\
         -evil-high\tEvil\n\
         bad\x1b[31m-high\tAnsi\n\
         {long_id}-high\tTooLong\n\
         good-high\tGood\x07\x1b Name {long_display}\n\
         bare-low\n\
         Available models:\n"
    );
    let models = parse_agy_models(&raw).expect("valid tab-separated rows survive");
    assert_eq!(models.len(), 1, "tabless line must be rejected: {models:?}");
    let good = models.iter().find(|m| m.id == "good").unwrap();
    assert!(!good.display_name.contains('\x07'));
    assert!(!good.display_name.contains('\x1b'));
    assert!(good.display_name.chars().count() <= 160);
    assert_eq!(good.efforts, vec!["high"]);

    assert!(parse_agy_models("").is_err());
    assert!(parse_agy_models("bare-low\n").is_err());
    assert!(parse_agy_models("Available models:\n-bad\tBad\n").is_err());
}

#[test]
fn parses_codex_debug_models_tolerating_extra_missing_and_wrong_types() {
    let models = parse_codex_models(SAMPLE_CODEX).expect("valid codex JSON");
    assert_eq!(models.len(), 4, "{models:?}");

    let astra = models.iter().find(|m| m.id == "gpt-6.3-astra").unwrap();
    assert_eq!(astra.display_name, "GPT-6.3 Astra");
    assert!(astra.efforts_known);
    assert_eq!(astra.efforts, vec!["low", "medium", "high", "persistent"]);
    assert_eq!(astra.default_effort.as_deref(), Some("medium"));
    assert!(!astra.hidden);

    let hidden = models.iter().find(|m| m.id == "gpt-5-hidden").unwrap();
    assert!(hidden.hidden);
    assert_eq!(hidden.efforts, vec!["low", "high"]);

    let weird = models
        .iter()
        .find(|m| m.id == "gpt-no-efforts-field")
        .unwrap();
    assert_eq!(weird.display_name, "gpt-no-efforts-field");
    assert!(!weird.efforts_known);
    assert!(weird.efforts.is_empty());
    assert_eq!(weird.default_effort, None);

    let bad_items = models
        .iter()
        .find(|m| m.id == "gpt-bad-effort-items")
        .unwrap();
    assert!(
        !bad_items.efforts_known,
        "all-invalid effort array means unknown, not none"
    );
    assert!(bad_items.efforts.is_empty());

    assert!(parse_codex_models("not json").is_err());
    assert!(parse_codex_models(r#"{"wrong": []}"#).is_err());
    assert!(parse_codex_models(r#"{"models": []}"#).is_err());
}

#[test]
fn claude_uses_small_builtin_list_without_spawning() {
    let dir = Dir::new();
    let marker = dir.join("claude-ran");
    script(
        &dir.join("bin/claude"),
        &format!("echo ran > '{}' && exit 99", marker.display()),
    );
    let env = dir.env(T_BASE);
    let cat = agent_catalog::load(AgentKind::Claude, &env, false);
    assert_eq!(cat.source, CatalogSource::Builtin);
    assert!(!cat.stale);
    assert!(!marker.exists(), "claude must never be executed");
    let ids: Vec<&str> = cat.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["fable", "opus", "sonnet", "haiku"]);
    for m in &cat.models {
        assert!(m.efforts_known);
        assert_eq!(m.efforts, vec!["low", "medium", "high", "xhigh", "max"]);
    }
}

#[test]
fn live_query_writes_per_agent_0600_cache_strips_tab_vars_and_reuses_fresh_cache() {
    let dir = Dir::new();
    let seen_env = dir.join("seen-env");
    let count = dir.join("count");
    let body = format!(
        "echo x >> '{count}'\n\
         printf 'RUSTERM_SESSION_ID=%s\\nRUSTERM_SOCKET=%s\\n' \"${{RUSTERM_SESSION_ID-unset}}\" \"${{RUSTERM_SOCKET-unset}}\" > '{seen_env}'\n\
         /bin/cat <<'EOF'\n\
{SAMPLE_CODEX}\n\
EOF",
        count = count.display(),
        seen_env = seen_env.display()
    );
    script(&dir.join("bin/codex"), &body);

    let mut env = dir.env(T_BASE);
    env.extra_env
        .push((OsString::from("RUSTERM_SESSION_ID"), OsString::from("42")));
    env.extra_env
        .push((OsString::from("RUSTERM_SOCKET"), OsString::from("/tmp/x")));
    let cat = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(cat.source, CatalogSource::Live);
    assert!(!cat.stale);
    assert_eq!(cat.fetched_at, Some(T_BASE));
    assert_eq!(cat.fetched_date.as_deref(), Some("2026-12-31"));
    assert_eq!(cat.visible_models().len(), 3, "hidden model omitted");
    assert!(cat.find_model("gpt-5-hidden").is_some());

    let codex_cache = cache_file_path(env.cache_dir.as_deref().unwrap(), AgentKind::Codex);
    assert!(
        codex_cache.ends_with("agent-catalog-codex.json"),
        "{}",
        codex_cache.display()
    );
    let mode = fs::metadata(&codex_cache).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "cache must have 0600 permissions");

    // Only checked variables are recorded, never the full environment.
    let env_dump = fs::read_to_string(&seen_env).unwrap();
    assert_eq!(env_dump, "RUSTERM_SESSION_ID=unset\nRUSTERM_SOCKET=unset\n");

    // Second call within TTL uses cache without spawning again.
    env.now = T_BASE + 60;
    let cached = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(cached.source, CatalogSource::Cache);
    assert!(!cached.stale);
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);

    // Separate agent writes a separate file without touching codex's cache.
    script(&dir.join("bin/agy"), &format!("printf '%s' '{SAMPLE_AGY}'"));
    let agy_cat = agent_catalog::load(AgentKind::Agy, &env, false);
    assert_eq!(agy_cat.source, CatalogSource::Live);
    let agy_cache = cache_file_path(env.cache_dir.as_deref().unwrap(), AgentKind::Agy);
    assert!(agy_cache.ends_with("agent-catalog-agy.json"));
    assert!(codex_cache.exists() && agy_cache.exists());

    // Explicit refresh re-queries even within TTL.
    let refreshed = agent_catalog::load(AgentKind::Codex, &env, true);
    assert_eq!(refreshed.source, CatalogSource::Live);
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 2);
}

#[test]
fn cache_invalidates_on_program_path_mtime_codex_home_or_future_time() {
    let dir = Dir::new();
    let count = dir.join("count");
    let body = format!(
        "echo x >> '{count}'\n\
         /bin/cat <<'EOF'\n\
{SAMPLE_CODEX}\n\
EOF",
        count = count.display()
    );
    let codex = dir.join("bin/codex");
    script(&codex, &body);

    let mut env = dir.env(T_BASE);
    env.extra_env.push((
        OsString::from("CODEX_HOME"),
        OsString::from(dir.join("codex-home-1")),
    ));
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &env, false).source,
        CatalogSource::Live
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);

    // Same path, mtime, CODEX_HOME, within TTL -> cache hit.
    env.now = T_BASE + 10;
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &env, false).source,
        CatalogSource::Cache
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);

    // Future fetched_at counts as stale -> triggers refresh.
    let mut future_env = env.clone();
    future_env.now = T_BASE - 60;
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &future_env, false).source,
        CatalogSource::Live
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 2);

    // Changing CODEX_HOME marks cache stale -> triggers refresh.
    let mut other_home = env.clone();
    other_home.extra_env = vec![(
        OsString::from("CODEX_HOME"),
        OsString::from(dir.join("codex-home-2")),
    )];
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &other_home, false).source,
        CatalogSource::Live
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 3);

    // Changing program path marks cache stale -> triggers refresh.
    let bin2 = dir.join("bin2");
    script(&bin2.join("codex"), &body);
    let mut other_path = other_home.clone();
    other_path.path = Some(OsString::from(&bin2));
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &other_path, false).source,
        CatalogSource::Live
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 4);

    // Rewriting the program changes its mtime -> triggers refresh.
    thread::sleep(Duration::from_millis(20));
    script(&bin2.join("codex"), &format!("{body}\n# updated"));
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &other_path, false).source,
        CatalogSource::Live
    );
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 5);
}

#[test]
fn timeout_kills_process_group_and_error_and_oversize_check_reasons() {
    let dir = Dir::new();
    let codex = dir.join("bin/codex");
    script(&codex, &format!("/bin/cat <<'EOF'\n{SAMPLE_CODEX}\nEOF"));

    // Seed cache at T_BASE.
    let mut env = dir.env(T_BASE);
    assert_eq!(
        agent_catalog::load(AgentKind::Codex, &env, false).source,
        CatalogSource::Live
    );

    // Advance past TTL.
    env.now = T_BASE + 2 * DAY;
    env.timeout = Duration::from_millis(300);

    // 1. Timeout: stand-in spawns a background sleep holding stdout open.
    // Must end promptly and leave no living child process.
    let child_pid_file = dir.join("sleep.pid");
    script(
        &codex,
        &format!(
            "/bin/sleep 30 &\n\
             echo $! > '{}'\n\
             wait",
            child_pid_file.display()
        ),
    );
    let started = Instant::now();
    let timed_out = agent_catalog::load(AgentKind::Codex, &env, false);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout query took too long: {elapsed:?}"
    );
    assert_eq!(timed_out.source, CatalogSource::Cache);
    assert!(timed_out.stale);
    assert!(
        timed_out
            .warnings
            .iter()
            .any(|w| w.contains("timed out") && w.contains("2026-12-31")),
        "{:?}",
        timed_out.warnings
    );
    if let Ok(pid_str) = fs::read_to_string(&child_pid_file) {
        if let Ok(pid) = pid_str.trim().parse::<libc::pid_t>() {
            thread::sleep(Duration::from_millis(50));
            let alive = unsafe { libc::kill(pid, 0) == 0 };
            assert!(!alive, "grandchild sleep pid {pid} must be killed");
        }
    }

    // 2. Non-zero exit falls back to cache and strips control chars from stderr.
    script(&codex, "printf 'offline\\033[31m\\007\\n' >&2; exit 1");
    let failed = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(failed.source, CatalogSource::Cache);
    assert!(failed.stale);
    let msg = failed.warnings.join("\n");
    assert!(
        msg.contains("offline") && msg.contains("2026-12-31"),
        "{msg}"
    );
    assert!(!msg.contains('\x1b') && !msg.contains('\x07'), "{msg:?}");

    // 3. Oversized stdout (> 1 MiB) is rejected for size reason and falls back to cache.
    script(
        &codex,
        "/usr/bin/head -c 1200000 /dev/zero | /usr/bin/tr '\\0' 'x'",
    );
    env.timeout = Duration::from_secs(5);
    let huge = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(huge.source, CatalogSource::Cache);
    assert!(huge.stale);
    assert!(
        huge.warnings
            .iter()
            .any(|w| w.contains("exceeded") && w.contains("2026-12-31")),
        "{:?}",
        huge.warnings
    );
}

#[test]
fn exiting_program_leaving_child_with_open_pipe_keeps_output_and_kills_child() {
    let dir = Dir::new();
    let child_pid_file = dir.join("bg.pid");
    let codex = dir.join("bin/codex");
    script(
        &codex,
        &format!(
            "/bin/sleep 30 &\n\
             echo $! > '{pid}'\n\
             /bin/cat <<'EOF'\n\
{SAMPLE_CODEX}\n\
EOF\n\
exit 0",
            pid = child_pid_file.display()
        ),
    );
    let env = dir.env(T_BASE);
    let started = Instant::now();
    let cat = agent_catalog::load(AgentKind::Codex, &env, true);
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "exiting program with open child pipe took too long: {elapsed:?}"
    );
    assert_eq!(
        cat.source,
        CatalogSource::Live,
        "valid output must not be lost: {:?}",
        cat.warnings
    );
    assert_eq!(cat.models.len(), 4);

    if let Ok(pid_str) = fs::read_to_string(&child_pid_file) {
        if let Ok(pid) = pid_str.trim().parse::<libc::pid_t>() {
            thread::sleep(Duration::from_millis(50));
            let alive = unsafe { libc::kill(pid, 0) == 0 };
            assert!(!alive, "background sleep pid {pid} must be killed");
        }
    }
}

#[test]
fn corrupt_cache_is_ignored_cached_display_is_cleaned_and_missing_binary_warns() {
    let dir = Dir::new();
    let env = dir.env(T_BASE);
    let agy_cache = cache_file_path(env.cache_dir.as_deref().unwrap(), AgentKind::Agy);
    fs::create_dir_all(agy_cache.parent().unwrap()).unwrap();
    fs::write(&agy_cache, "{not valid json!!!").unwrap();

    let missing = agent_catalog::load(AgentKind::Agy, &env, false);
    assert_eq!(missing.source, CatalogSource::Unavailable);
    assert!(!missing.warnings.is_empty());
    assert!(missing.models.is_empty());

    // Tampered cache with control characters in display_name is sanitized on read.
    script(&dir.join("bin/agy"), &format!("printf '%s' '{SAMPLE_AGY}'"));
    assert_eq!(
        agent_catalog::load(AgentKind::Agy, &env, false).source,
        CatalogSource::Live
    );
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&agy_cache).unwrap()).unwrap();
    json["models"][0]["display_name"] = serde_json::json!("Evil\x1b[31m\x07Name");
    fs::write(&agy_cache, serde_json::to_vec(&json).unwrap()).unwrap();
    let loaded = agent_catalog::load(AgentKind::Agy, &env, false);
    assert_eq!(loaded.source, CatalogSource::Cache);
    assert!(!loaded.models[0].display_name.contains('\x1b'));
    assert!(!loaded.models[0].display_name.contains('\x07'));
}

#[test]
fn concurrent_queries_for_same_agent_run_only_once() {
    let dir = Dir::new();
    let count = dir.join("count");
    script(
        &dir.join("bin/agy"),
        &format!(
            "echo x >> '{}'\n\
             /bin/sleep 0.25\n\
             printf '%s' '{SAMPLE_AGY}'",
            count.display()
        ),
    );
    let env = Arc::new(dir.env(T_BASE));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let env = Arc::clone(&env);
            thread::spawn(move || agent_catalog::load(AgentKind::Agy, &env, true))
        })
        .collect();
    for h in handles {
        let cat = h.join().unwrap();
        assert_eq!(cat.models.len(), 4);
    }
    assert_eq!(
        fs::read_to_string(&count).unwrap().lines().count(),
        1,
        "concurrent identical queries must share one subprocess"
    );
}

#[test]
fn unified_validation_rule_no_persistent_special_case_and_no_query_without_effort() {
    let codex_models = parse_codex_models(SAMPLE_CODEX).unwrap();
    let fresh_codex = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Live,
        fetched_at: Some(T_BASE),
        fetched_date: Some("2026-12-31".into()),
        stale: false,
        warnings: Vec::new(),
        program_path: Some("/opt/bin/codex".into()),
        models: codex_models.clone(),
    };
    let stale_codex = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Cache,
        fetched_at: Some(T_BASE),
        fetched_date: Some("2026-12-31".into()),
        stale: true,
        warnings: vec!["using stale cache from 2026-12-31".into()],
        program_path: Some("/opt/bin/codex".into()),
        models: codex_models,
    };

    // Fresh known model + supported effort passes cleanly.
    let ok = validate_against(&fresh_codex, Some("gpt-6.3-astra"), Some("persistent")).unwrap();
    assert!(ok.model_verified);
    assert!(ok.effort_verified);

    // Fresh known model + unsupported effort is refused and names the program and supported efforts.
    let hid_err =
        validate_against(&fresh_codex, Some("gpt-5-hidden"), Some("medium")).expect_err("refused");
    assert!(
        hid_err.contains("low") && hid_err.contains("high") && hid_err.contains("/opt/bin/codex"),
        "{hid_err}"
    );
    let p_err = validate_against(&fresh_codex, Some("gpt-5-hidden"), Some("persistent"))
        .expect_err("refused on fresh model lacking persistent");
    assert!(
        p_err.contains("persistent") && p_err.contains("/opt/bin/codex"),
        "{p_err}"
    );

    // Stale list allows unsupported effort (including persistent) with "not verified" warning.
    let stale_ok = validate_against(&stale_codex, Some("gpt-5-hidden"), Some("persistent"))
        .expect("stale list must not refuse");
    assert!(!stale_ok.effort_verified);
    assert!(
        stale_ok.warnings.iter().any(|w| w.contains("not verified")),
        "{:?}",
        stale_ok.warnings
    );

    // No model, unlisted model, or unavailable catalog: allowed with "not verified" warning (even for persistent!).
    let no_model = validate_against(&fresh_codex, None, Some("persistent"))
        .expect("no model allows valid lowercase word with warning");
    assert!(!no_model.effort_verified);
    assert!(no_model.warnings.iter().any(|w| w.contains("not verified")));

    let custom = validate_against(&fresh_codex, Some("custom-x"), Some("persistent")).unwrap();
    assert!(!custom.model_verified);
    assert!(!custom.effort_verified);
    assert!(custom.warnings.iter().any(|w| w.contains("not verified")));

    let empty_cat = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Unavailable,
        fetched_at: None,
        fetched_date: None,
        stale: false,
        warnings: vec!["codex catalog unavailable".into()],
        program_path: None,
        models: Vec::new(),
    };
    let offline = validate_against(&empty_cat, Some("gpt-6.3-astra"), Some("persistent"))
        .expect("unavailable list allows with warning");
    assert!(!offline.model_verified);
    assert!(!offline.effort_verified);
    assert!(offline.warnings.iter().any(|w| w.contains("not verified")));

    // Codex effort must be lowercase ASCII letters only (TOML safety).
    for bad in [
        "", "Medium", "123", "low-1", "low_x", "-low", "low high", "low\r", "true=1",
    ] {
        assert!(
            validate_against(&fresh_codex, None, Some(bad)).is_err(),
            "{bad:?} must be refused for codex"
        );
    }

    // Invalid model syntax rejected.
    for bad in ["", "-model", "a\nb", "a\x00b"] {
        assert!(validate_against(&fresh_codex, Some(bad), None).is_err());
    }

    // Without --effort, validate() must NOT invoke the agent binary even when --model is set!
    let dir = Dir::new();
    let marker = dir.join("codex-called");
    script(
        &dir.join("bin/codex"),
        &format!("echo called > '{}' && exit 99", marker.display()),
    );
    let no_eff = validate("codex", Some("gpt-5"), None, &dir.env(T_BASE)).unwrap();
    assert!(!marker.exists(), "must not spawn agent without --effort");
    assert!(!no_eff.model_verified);

    // Unknown agent rejected via validate().
    let err = validate("mystery", None, None, &dir.env(T_BASE)).expect_err("unknown agent");
    assert!(err.contains("claude") && err.contains("agy") && err.contains("codex"));

    // Claude and agy keep the 5 words, and errors name all 5 (including without model).
    let claude = agent_catalog::load(AgentKind::Claude, &dir.env(T_BASE), false);
    for bad in ["", "Medium", "ultracode", "low --x", "persistent"] {
        let err = validate_against(&claude, None, Some(bad)).expect_err(bad);
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert!(err.contains(level), "{bad:?}: {err}");
        }
    }
    let err = validate_against(&claude, Some("opus"), Some("persistent")).expect_err("refused");
    assert!(err.contains("low") && err.contains("max"), "{err}");

    // Unsplit agy model allows standard 5 efforts as not verified, refuses none/persistent naming all 5.
    let agy_cat = AgentCatalog {
        agent: AgentKind::Agy,
        source: CatalogSource::Live,
        fetched_at: Some(T_BASE),
        fetched_date: Some("2026-12-31".into()),
        stale: false,
        warnings: Vec::new(),
        program_path: Some("/opt/bin/agy".into()),
        models: parse_agy_models(SAMPLE_AGY).unwrap(),
    };
    let unsplit = validate_against(&agy_cat, Some("claude-opus-4-6-thinking"), Some("high"))
        .expect("unsplit keeps unknown effort flexible");
    assert!(unsplit.model_verified);
    assert!(!unsplit.effort_verified);
    assert!(unsplit.warnings.iter().any(|w| w.contains("not verified")));
    let err = validate_against(&agy_cat, Some("claude-opus-4-6-thinking"), Some("none"))
        .expect_err("agy refuses none");
    assert!(err.contains("low") && err.contains("max"), "{err}");
    let err = validate_against(&agy_cat, Some("gemini-helium"), Some("max")).expect_err("refused");
    assert!(
        err.contains("/opt/bin/agy") && err.contains("high"),
        "{err}"
    );
    let raw = validate_against(&agy_cat, Some("gemini-helium-high"), None).unwrap();
    assert!(!raw.model_verified);
}

#[test]
fn lookup_program_respects_claude_auth_override_and_path() {
    let dir = Dir::new();
    let custom = dir.join("own/my-claude");
    script(&custom, "exit 0");
    let path_bin = dir.join("bin/claude");
    script(&path_bin, "exit 0");
    let path = OsString::from(dir.join("bin"));

    assert_eq!(
        lookup_program("claude", Some(&path), Some("oauth"), Some(&custom)),
        Some(custom.clone())
    );
    assert_eq!(
        lookup_program("claude", Some(&path), Some("native"), Some(&custom)),
        Some(path_bin.clone())
    );
    assert_eq!(
        lookup_program("codex", Some(&path), Some("oauth"), Some(&custom)),
        None
    );
}

#[test]
fn cli_agent_models_parses_and_prints_claude_builtin_json() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let args: Vec<String> = ["rusterm", "agent", "models", "--agent", "claude", "--json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let code =
        rusterm::cli::run_with_io(&args, Path::new("/nonexistent"), None, &mut out, &mut err);
    assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&err));
    assert!(err.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let agents = json["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agent"], "claude");
    assert_eq!(agents[0]["source"], "builtin");
    assert_eq!(agents[0]["models"].as_array().unwrap().len(), 4);

    let bad: Vec<String> = ["rusterm", "agent", "models", "--agent", "unknown"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = rusterm::cli::run_with_io(&bad, Path::new("/nonexistent"), None, &mut out, &mut err);
    assert_eq!(code, Some(2));
}
