//! Tests for `agent_catalog` (#516). Uses stand-in scripts and temp dirs only:
//! no Unix sockets, no real home directory, and no real agent binaries.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rusterm::agent_catalog::{
    self, format_utc_date, lookup_program, parse_agy_models, parse_codex_models, validate,
    validate_against, AgentCatalog, AgentKind, CatalogSource, Env,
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
            cache_path: Some(self.join("cache/agent-catalog.json")),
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
fn agy_parser_sanitizes_control_chars_and_rejects_bad_rows() {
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
    let models = parse_agy_models(&raw).expect("valid rows survive");
    assert_eq!(models.len(), 2, "{models:?}");
    let good = models.iter().find(|m| m.id == "good").unwrap();
    assert!(!good.display_name.contains('\x07'));
    assert!(!good.display_name.contains('\x1b'));
    assert!(good.display_name.chars().count() <= 160);
    assert_eq!(good.efforts, vec!["high"]);
    let bare = models.iter().find(|m| m.id == "bare").unwrap();
    assert_eq!(bare.efforts, vec!["low"]);

    assert!(parse_agy_models("").is_err());
    assert!(parse_agy_models("Available models:\n-bad\tBad\n").is_err());
}

#[test]
fn parses_codex_debug_models_tolerating_extra_missing_and_wrong_types() {
    let models = parse_codex_models(SAMPLE_CODEX).expect("valid codex JSON");
    assert_eq!(models.len(), 3, "{models:?}");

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
fn live_query_writes_0600_cache_strips_tab_vars_and_reuses_fresh_cache() {
    let dir = Dir::new();
    let seen_env = dir.join("seen-env");
    let count = dir.join("count");
    let body = format!(
        "echo x >> '{count}'\n\
         /usr/bin/env > '{seen_env}'\n\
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
    // Parent process might have RUSTERM_* variables set; make sure test checks stripping.
    let cat = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(cat.source, CatalogSource::Live);
    assert!(!cat.stale);
    assert_eq!(cat.fetched_at, Some(T_BASE));
    assert_eq!(cat.fetched_date.as_deref(), Some("2026-12-31"));
    assert_eq!(cat.visible_models().len(), 2, "hidden model omitted");
    assert!(cat.find_model("gpt-5-hidden").is_some());

    let mode = fs::metadata(env.cache_path.as_ref().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "cache must have 0600 permissions");

    let env_dump = fs::read_to_string(&seen_env).unwrap();
    for line in env_dump.lines() {
        assert!(
            !line.starts_with("RUSTERM_"),
            "query process must not inherit tab env: {line}"
        );
    }

    // Second call within TTL uses cache without spawning again.
    env.now = T_BASE + 60;
    let cached = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(cached.source, CatalogSource::Cache);
    assert!(!cached.stale);
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);

    // Explicit refresh re-queries even within TTL.
    let refreshed = agent_catalog::load(AgentKind::Codex, &env, true);
    assert_eq!(refreshed.source, CatalogSource::Live);
    assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 2);
}

#[test]
fn timeout_error_and_oversize_fall_back_to_stale_cache_with_date_warning() {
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

    // 1. Timeout falls back to cache with date warning.
    script(&codex, "exec /bin/sleep 10");
    let timed_out = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(timed_out.source, CatalogSource::Cache);
    assert!(timed_out.stale);
    assert!(
        timed_out.warnings.iter().any(|w| w.contains("2026-12-31")),
        "{:?}",
        timed_out.warnings
    );

    // 2. Non-zero exit falls back to cache.
    script(&codex, "echo offline >&2; exit 1");
    let failed = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(failed.source, CatalogSource::Cache);
    assert!(failed.stale);
    assert!(
        failed.warnings.iter().any(|w| w.contains("2026-12-31")),
        "{:?}",
        failed.warnings
    );

    // 3. Oversized stdout (> 1 MiB) is rejected and falls back to cache.
    script(
        &codex,
        "/usr/bin/head -c 1200000 /dev/zero | /usr/bin/tr '\\0' 'x'",
    );
    env.timeout = Duration::from_secs(5);
    let huge = agent_catalog::load(AgentKind::Codex, &env, false);
    assert_eq!(huge.source, CatalogSource::Cache);
    assert!(huge.stale);
    assert!(
        huge.warnings.iter().any(|w| w.contains("2026-12-31")),
        "{:?}",
        huge.warnings
    );
}

#[test]
fn corrupt_cache_is_ignored_and_missing_binary_warns() {
    let dir = Dir::new();
    let env = dir.env(T_BASE);
    let cache = env.cache_path.as_ref().unwrap();
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(cache, "{not valid json!!!").unwrap();

    let missing = agent_catalog::load(AgentKind::Agy, &env, false);
    assert_eq!(missing.source, CatalogSource::Unavailable);
    assert!(!missing.warnings.is_empty());
    assert!(missing.models.is_empty());

    // Live query recovers and overwrites corrupt cache.
    script(&dir.join("bin/agy"), &format!("printf '%s' '{SAMPLE_AGY}'"));
    let live = agent_catalog::load(AgentKind::Agy, &env, false);
    assert_eq!(live.source, CatalogSource::Live);
    assert_eq!(live.models.len(), 4);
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
fn validation_rules_reject_bad_pairs_mark_unverified_and_gate_persistent() {
    let codex_models = parse_codex_models(SAMPLE_CODEX).unwrap();
    let codex_cat = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Cache,
        fetched_at: Some(T_BASE),
        fetched_date: Some("2026-12-31".into()),
        stale: true,
        warnings: vec!["using stale cache from 2026-12-31".into()],
        models: codex_models,
    };

    // Valid known model + supported effort (including persistent!) passes with stale warning only.
    let ok = validate_against(&codex_cat, Some("gpt-6.3-astra"), Some("persistent")).unwrap();
    assert!(ok.model_verified);
    assert!(ok.effort_verified);
    assert!(ok.warnings.iter().any(|w| w.contains("2026-12-31")));

    // Hidden model IS recognized: valid effort passes, unsupported effort fails listing supported.
    let hid_ok = validate_against(&codex_cat, Some("gpt-5-hidden"), Some("high")).unwrap();
    assert!(hid_ok.model_verified);
    assert!(hid_ok.effort_verified);
    let hid_err =
        validate_against(&codex_cat, Some("gpt-5-hidden"), Some("medium")).expect_err("refused");
    assert!(
        hid_err.contains("low") && hid_err.contains("high"),
        "{hid_err}"
    );

    // `persistent` without `--model` or on unlisted model is rejected.
    let no_model = validate_against(&codex_cat, None, Some("persistent")).expect_err("refused");
    assert!(no_model.contains("persistent"), "{no_model}");
    let custom_p = validate_against(&codex_cat, Some("custom-x"), Some("persistent"))
        .expect_err("persistent requires catalog confirmation");
    assert!(custom_p.contains("persistent"), "{custom_p}");

    // Unlisted custom model with standard effort is allowed and marked unverified.
    let custom = validate_against(&codex_cat, Some("custom-x"), Some("medium")).unwrap();
    assert!(!custom.model_verified);
    assert!(!custom.effort_verified);
    assert!(
        custom.warnings.iter().any(|w| w.contains("unverified")),
        "{:?}",
        custom.warnings
    );

    // Invalid model / effort syntax rejected.
    for bad in ["", "-model", "a\nb", "a\x00b"] {
        assert!(validate_against(&codex_cat, Some(bad), None).is_err());
    }
    for bad in ["", "-low", "low high", "low\r"] {
        assert!(validate_against(&codex_cat, None, Some(bad)).is_err());
    }

    // `codex` without catalog still rejects `persistent` even with model name.
    let empty_cat = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Unavailable,
        fetched_at: None,
        fetched_date: None,
        stale: false,
        warnings: vec!["codex catalog unavailable".into()],
        models: Vec::new(),
    };
    let err = validate_against(&empty_cat, Some("gpt-6.3-astra"), Some("persistent"))
        .expect_err("cannot confirm persistent offline without cache");
    assert!(err.contains("persistent"), "{err}");

    // Unknown agent rejected via validate().
    let dir = Dir::new();
    let err = validate("mystery", None, None, &dir.env(T_BASE)).expect_err("unknown agent");
    assert!(err.contains("claude") && err.contains("agy") && err.contains("codex"));

    // Unsplit agy model allows standard 5 efforts as unverified, rejects `none`/`persistent`.
    let agy_cat = AgentCatalog {
        agent: AgentKind::Agy,
        source: CatalogSource::Live,
        fetched_at: Some(T_BASE),
        fetched_date: Some("2026-12-31".into()),
        stale: false,
        warnings: Vec::new(),
        models: parse_agy_models(SAMPLE_AGY).unwrap(),
    };
    let unsplit = validate_against(&agy_cat, Some("claude-opus-4-6-thinking"), Some("high"))
        .expect("unsplit keeps unknown effort flexible");
    assert!(unsplit.model_verified);
    assert!(!unsplit.effort_verified);
    assert!(validate_against(&agy_cat, Some("claude-opus-4-6-thinking"), Some("none")).is_err());
    assert!(validate_against(&agy_cat, Some("gemini-helium"), Some("max")).is_err());
    // Raw unsplit name is NOT silently converted; treated as unlisted/unverified.
    let raw = validate_against(&agy_cat, Some("gemini-helium-high"), None).unwrap();
    assert!(!raw.model_verified);
    assert!(raw.warnings.iter().any(|w| w.contains("unverified")));

    // Claude built-in rejects persistent on opus.
    let claude = agent_catalog::load(AgentKind::Claude, &dir.env(T_BASE), false);
    let err = validate_against(&claude, Some("opus"), Some("persistent")).expect_err("refused");
    assert!(err.contains("low") && err.contains("max"), "{err}");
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
