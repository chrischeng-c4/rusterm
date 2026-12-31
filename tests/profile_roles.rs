//! Tests for Profile role defaults and `--role` launch (#519, part of #517).
//! Uses no Unix sockets, no real home directory, and no real agent binaries.

#[path = "support/home.rs"]
mod home;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusterm::agent_catalog::{self, AgentCatalog, AgentKind, CatalogSource, Env, ModelEntry};
use rusterm::cli::{help_text, parse_command, Command, HelpTopic};
use rusterm::new_work;
use rusterm::profiles::Profile;
use rusterm::roles::{
    persistent_warning, resolve_from_profile_json, resolve_role, AgentRole, RoleDefaults,
    RoleFlags, RoleSource,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/rt-roles-{}-{n}", std::process::id()));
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

fn argv(items: &[&str]) -> Vec<String> {
    let mut out = vec!["rusterm".to_owned()];
    out.extend(items.iter().map(|s| (*s).to_owned()));
    out
}

fn parse_ok(items: &[&str], ws: Option<&str>) -> Command {
    parse_command(&argv(items), ws)
        .expect("expected CLI command")
        .unwrap_or_else(|e| panic!("expected Ok for {items:?}, got Err({e})"))
}

fn parse_err(items: &[&str], ws: Option<&str>) -> String {
    parse_command(&argv(items), ws)
        .expect("expected CLI command")
        .expect_err(&format!("expected Err for {items:?}"))
}

#[test]
fn builtin_defaults_match_epic_517() {
    assert_eq!(
        AgentRole::ALL,
        [AgentRole::Console, AgentRole::Worker, AgentRole::Reviewer]
    );
    assert_eq!(AgentRole::parse("console"), Some(AgentRole::Console));
    assert_eq!(AgentRole::parse("worker"), Some(AgentRole::Worker));
    assert_eq!(AgentRole::parse("reviewer"), Some(AgentRole::Reviewer));
    assert_eq!(AgentRole::parse("admin"), None);

    let console = AgentRole::Console.default_spec();
    assert_eq!(console.agent, "claude");
    assert_eq!(console.model.as_deref(), Some("opus"));
    assert_eq!(console.effort.as_deref(), Some("high"));

    let worker = AgentRole::Worker.default_spec();
    assert_eq!(worker.agent, "agy");
    assert_eq!(worker.model.as_deref(), Some("gemini-helium"));
    assert_eq!(worker.effort.as_deref(), Some("high"));

    let reviewer = AgentRole::Reviewer.default_spec();
    assert_eq!(reviewer.agent, "codex");
    assert_eq!(reviewer.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(reviewer.effort.as_deref(), Some("persistent"));
}

#[test]
fn empty_roles_omitted_on_save_and_old_profile_loads() {
    let old_json = json!({
        "id": "default",
        "name": "Default",
        "features": {},
        "compact": false,
        "source": "native",
        "configured": true
    });
    let profile: Profile = serde_json::from_value(old_json).expect("old profile loads");
    assert!(profile.roles.is_empty());
    assert!(profile.roles.warnings().is_empty());

    let serialized = serde_json::to_value(&profile).expect("serialize");
    assert!(serialized.get("roles").is_none(), "{serialized}");
}

#[test]
fn old_rusterm_shape_reads_new_roles_and_future_auth_fields_without_error() {
    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    #[serde(default)]
    struct OldProfile {
        id: String,
        name: String,
        compact: bool,
        configured: bool,
    }
    impl Default for OldProfile {
        fn default() -> Self {
            Self {
                id: "default".into(),
                name: "Default".into(),
                compact: false,
                configured: true,
            }
        }
    }

    let mut profile = Profile::default();
    profile
        .roles
        .set(
            AgentRole::Worker,
            "codex",
            Some("gpt-6.3-astra"),
            Some("high"),
        )
        .unwrap();
    let mut encoded = serde_json::to_value(&profile).unwrap();
    assert!(encoded.get("roles").is_some(), "{encoded}");
    // Room left beside `roles` for future #427 (agy) and #536 (codex) sign-ins.
    encoded["agy_auth"] = json!({"source": "oauth"});
    encoded["codex_auth"] = json!({"home": "profile-codex"});

    let old: OldProfile = serde_json::from_value(encoded.clone()).expect("old shape reads");
    assert_eq!(old.id, "default");
    assert_eq!(old.name, "Default");

    // Round-trip through new Profile preserves `roles` verbatim.
    let round_tripped: Profile = serde_json::from_value(encoded.clone()).unwrap();
    let again = serde_json::to_value(&round_tripped).unwrap();
    assert_eq!(again["roles"], encoded["roles"]);
}

#[test]
fn malformed_and_unknown_roles_warn_preserve_raw_values_and_never_substitute() {
    // Non-object `roles` value.
    let non_obj = json!("not-an-object");
    let parsed: RoleDefaults = serde_json::from_value(non_obj.clone()).expect("does not fail");
    assert!(!parsed.is_empty());
    assert!(!parsed.warnings().is_empty());
    assert_eq!(serde_json::to_value(&parsed).unwrap(), non_obj);
    let err = resolve_role(&parsed, AgentRole::Console, &RoleFlags::default())
        .expect_err("malformed roles must not silently swap agent");
    assert!(err.contains("object"), "{err}");

    // Object with unknown future role, extra field inside known role, non-object
    // entry, and unknown agent name.
    let raw = json!({
        "console": {
            "agent": "bogus-agent",
            "model": "mystery",
            "effort": "extreme",
            "auth_slot": "future"
        },
        "worker": 42,
        "planner": {
            "agent": "claude",
            "model": "sonnet"
        }
    });
    let parsed: RoleDefaults = serde_json::from_value(raw.clone()).expect("does not fail");
    assert_eq!(serde_json::to_value(&parsed).unwrap(), raw);
    let warnings = parsed.warnings();
    assert!(
        warnings.iter().any(|w| w.contains("bogus-agent")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("worker")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("planner")),
        "{warnings:?}"
    );

    // Unknown agent is preserved raw (NOT swapped to claude!).
    let resolved = resolve_role(&parsed, AgentRole::Console, &RoleFlags::default()).unwrap();
    assert_eq!(resolved.source, RoleSource::Profile);
    assert_eq!(resolved.agent, "bogus-agent");
    assert_eq!(resolved.model.as_deref(), Some("mystery"));
    assert_eq!(resolved.effort.as_deref(), Some("extreme"));

    // Non-object entry refuses launch instead of silently substituting agy.
    let err = resolve_role(&parsed, AgentRole::Worker, &RoleFlags::default())
        .expect_err("non-object entry must refuse");
    assert!(err.contains("worker"), "{err}");

    // Missing `agent` with `model` present refuses instead of mixing with default agent.
    let missing_agent: RoleDefaults =
        serde_json::from_value(json!({"worker": {"model": "sonnet"}})).unwrap();
    let err = resolve_role(&missing_agent, AgentRole::Worker, &RoleFlags::default())
        .expect_err("missing agent with model must refuse");
    assert!(err.contains("agent"), "{err}");

    // Describe keeps unknown agent and warning without swapping.
    let described = parsed.describe();
    assert_eq!(described["console"]["agent"], "bogus-agent");
    assert_eq!(described["console"]["source"], "profile");
    assert!(described["console"]["warning"].is_string());
    assert_eq!(described["reviewer"]["source"], "default");
    assert_eq!(described["reviewer"]["read_only"], false);
}

#[test]
fn precedence_and_agent_override_drop_prior_model_and_effort() {
    let mut roles = RoleDefaults::default();
    roles
        .set(
            AgentRole::Worker,
            "agy",
            Some("gemini-4-neon"),
            Some("medium"),
        )
        .unwrap();

    // No flags -> profile override wins over built-in default.
    let r = resolve_role(&roles, AgentRole::Worker, &RoleFlags::default()).unwrap();
    assert_eq!(r.source, RoleSource::Profile);
    assert_eq!(r.agent, "agy");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(r.effort.as_deref(), Some("medium"));
    assert_eq!(r.read_only, None);

    // Override model only -> keeps profile agent and effort.
    let r = resolve_role(
        &roles,
        AgentRole::Worker,
        &RoleFlags {
            model: Some("gemini-helium".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.agent, "agy");
    assert_eq!(r.model.as_deref(), Some("gemini-helium"));
    assert_eq!(r.effort.as_deref(), Some("medium"));

    // Changing --agent drops prior model and effort.
    let r = resolve_role(
        &roles,
        AgentRole::Worker,
        &RoleFlags {
            agent: Some("claude".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.agent, "claude");
    assert_eq!(r.model, None);
    assert_eq!(r.effort, None);

    // Changing --agent with explicit --effort keeps only the flag effort.
    let r = resolve_role(
        &roles,
        AgentRole::Worker,
        &RoleFlags {
            agent: Some("codex".into()),
            effort: Some("low".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.agent, "codex");
    assert_eq!(r.model, None);
    assert_eq!(r.effort.as_deref(), Some("low"));

    // Passing the SAME --agent preserves the role's model and effort.
    let r = resolve_role(
        &roles,
        AgentRole::Worker,
        &RoleFlags {
            agent: Some("agy".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.agent, "agy");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(r.effort.as_deref(), Some("medium"));

    // Reviewer always reports read_only: Some(false) until #515.
    let rev = resolve_role(&roles, AgentRole::Reviewer, &RoleFlags::default()).unwrap();
    assert_eq!(rev.source, RoleSource::Default);
    assert_eq!(rev.agent, "codex");
    assert_eq!(rev.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(rev.effort.as_deref(), Some("persistent"));
    assert_eq!(rev.read_only, Some(false));

    // Partial profile entry (`agent` only) does not mix in another agent's defaults.
    roles.set(AgentRole::Console, "codex", None, None).unwrap();
    let partial = resolve_role(&roles, AgentRole::Console, &RoleFlags::default()).unwrap();
    assert_eq!(partial.agent, "codex");
    assert_eq!(partial.model, None);
    assert_eq!(partial.effort, None);

    // Resetting returns to built-in default and omits `roles` when empty.
    roles.reset(AgentRole::Worker);
    roles.reset(AgentRole::Console);
    assert!(roles.is_empty());

    // Resolving from `profile.current` JSON handles both missing `roles` (older
    // window) and invalid saved entries without swapping agents.
    let older_reply = json!({"profile_id": "default", "name": "Default"});
    let r =
        resolve_from_profile_json(AgentRole::Console, &older_reply, &RoleFlags::default()).unwrap();
    assert_eq!(r.source, RoleSource::Default);
    assert_eq!(r.agent, "claude");

    let bad_reply = json!({
        "roles": {
            "console": {
                "agent": "bogus",
                "model": "x",
                "effort": "y",
                "source": "profile"
            }
        }
    });
    let r =
        resolve_from_profile_json(AgentRole::Console, &bad_reply, &RoleFlags::default()).unwrap();
    assert_eq!(r.agent, "bogus");
    // Overriding --agent recovers cleanly even from a bogus saved entry.
    let r = resolve_from_profile_json(
        AgentRole::Console,
        &bad_reply,
        &RoleFlags {
            agent: Some("claude".into()),
            model: Some("sonnet".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.agent, "claude");
    assert_eq!(r.model.as_deref(), Some("sonnet"));
    assert_eq!(r.effort, None);
}

#[test]
fn persistent_uses_agent_catalog_with_no_special_case_and_emits_queue_warning() {
    let fresh = AgentCatalog {
        agent: AgentKind::Codex,
        source: CatalogSource::Live,
        fetched_at: Some(1_798_675_200),
        fetched_date: Some("2026-12-31".into()),
        stale: false,
        warnings: Vec::new(),
        program_path: Some("/bin/codex".into()),
        models: vec![
            ModelEntry {
                id: "gpt-6.3-astra".into(),
                display_name: "GPT-6.3 Astra".into(),
                efforts: vec!["low".into(), "medium".into(), "persistent".into()],
                default_effort: Some("medium".into()),
                hidden: false,
                efforts_known: true,
            },
            ModelEntry {
                id: "gpt-5".into(),
                display_name: "GPT-5".into(),
                efforts: vec!["low".into(), "high".into()],
                default_effort: Some("low".into()),
                hidden: false,
                efforts_known: true,
            },
        ],
    };

    assert!(
        agent_catalog::validate_against(&fresh, Some("gpt-6.3-astra"), Some("persistent")).is_ok()
    );
    let err = agent_catalog::validate_against(&fresh, Some("gpt-5"), Some("persistent"))
        .expect_err("fresh catalog without persistent must refuse");
    assert!(err.contains("persistent") && err.contains("codex"), "{err}");

    let warn = persistent_warning("codex", Some("persistent")).expect("warning for persistent");
    assert!(
        warn.contains("persistent") && warn.contains("queue"),
        "{warn}"
    );
    assert!(persistent_warning("codex", Some("high")).is_none());
    assert!(persistent_warning("claude", Some("persistent")).is_none());
}

#[test]
fn cli_parses_profile_roles_and_role_flag_on_wt_new_and_tab_open() {
    // profile roles read / set / reset
    let _ = parse_ok(&["profile", "roles"], None);
    let _ = parse_ok(&["profile", "roles", "--json"], None);
    let _ = parse_ok(&["profile", "roles", "--profile", "Work", "--json"], None);
    let _ = parse_ok(
        &[
            "profile",
            "roles",
            "set",
            "worker",
            "--agent",
            "codex",
            "--model",
            "gpt-5",
            "--effort",
            "medium",
            "--profile",
            "Work",
            "--json",
        ],
        None,
    );
    let _ = parse_ok(
        &[
            "profile",
            "roles",
            "set",
            "console",
            "--agent=claude",
            "--model=sonnet",
        ],
        None,
    );
    let _ = parse_ok(&["profile", "roles", "reset", "reviewer", "--json"], None);

    assert!(parse_err(&["profile", "roles", "set"], None).contains("Usage"));
    assert!(parse_err(
        &["profile", "roles", "set", "admin", "--agent", "claude"],
        None
    )
    .contains("role"));
    assert!(parse_err(&["profile", "roles", "set", "worker"], None).contains("--agent"));
    assert!(parse_err(&["profile", "roles", "reset"], None).contains("Usage"));
    assert!(parse_err(&["profile", "roles", "bogus"], None).contains("Usage"));

    // wt new --role
    let Command::NewWork { request, .. } =
        parse_ok(&["wt", "new", "fix", "--role", "worker"], None)
    else {
        panic!("expected NewWork");
    };
    assert_eq!(request.role.as_deref(), Some("worker"));
    assert_eq!(request.agent, None);

    let Command::NewWork { request, .. } = parse_ok(
        &["wt", "new", "fix", "--role=reviewer", "--agent", "claude"],
        None,
    ) else {
        panic!("expected NewWork");
    };
    assert_eq!(request.role.as_deref(), Some("reviewer"));
    assert_eq!(request.agent.as_deref(), Some("claude"));

    // tab open --cwd --role (without --agent)
    let Command::OpenAgentTab { request, .. } =
        parse_ok(&["tab", "open", "--cwd", "/tmp", "--role", "console"], None)
    else {
        panic!("expected OpenAgentTab");
    };
    assert_eq!(request.role.as_deref(), Some("console"));
    assert_eq!(request.agent, None);

    // Restrictions mirror --agent.
    assert!(parse_err(&["tab", "open", "--role", "worker"], None).contains("--cwd"));
    for flag in [
        &["--cmd", "ls"][..],
        &["--reuse"][..],
        &["--worktree", "wt"][..],
        &["--branch", "b"][..],
        &["--base", "main"][..],
    ] {
        let mut args = vec!["tab", "open", "--cwd", "/tmp", "--role", "worker"];
        args.extend_from_slice(flag);
        assert!(
            parse_err(&args, None).contains("cannot be combined"),
            "{args:?}"
        );
    }
    assert!(
        parse_err(&["tab", "open", "--cwd", "/tmp", "--model", "opus"], None)
            .contains("--agent or --role")
    );
}

#[test]
fn mcp_schemas_and_parsers_support_role_without_mutation_tool() {
    let tools = rusterm::mcp::tool_definitions();
    let list = tools.as_array().unwrap();

    for tool_name in [new_work::TOOL, "rusterm_open_tab"] {
        let tool = list
            .iter()
            .find(|t| t["name"] == tool_name)
            .unwrap_or_else(|| panic!("missing {tool_name}"));
        let role_schema = &tool["inputSchema"]["properties"]["role"];
        assert_eq!(role_schema["type"], "string", "{tool_name}");
        assert_eq!(
            role_schema["enum"],
            json!(["console", "worker", "reviewer"]),
            "{tool_name}"
        );
    }

    // No MCP tool mutates profile role defaults.
    for tool in list {
        let name = tool["name"].as_str().unwrap_or("");
        assert!(
            !(name.contains("role")
                && (name.contains("set") || name.contains("update") || name.contains("reset"))),
            "unexpected role mutation MCP tool: {name}"
        );
    }

    // request_from_tool
    let args: Map<String, Value> =
        serde_json::from_value(json!({"name": "fix", "role": "worker"})).unwrap();
    let req = new_work::request_from_tool(&args).unwrap();
    assert_eq!(req.role.as_deref(), Some("worker"));
    let bad: Map<String, Value> =
        serde_json::from_value(json!({"name": "fix", "role": 7})).unwrap();
    assert!(new_work::request_from_tool(&bad).is_err());

    // tab_open_from_tool with `role` and NO `agent`
    let args: Map<String, Value> =
        serde_json::from_value(json!({"cwd": "/tmp", "role": "console"})).unwrap();
    let req = new_work::tab_open_from_tool(&args).unwrap();
    assert_eq!(req.role.as_deref(), Some("console"));
    assert_eq!(req.agent, None);

    // tab_open_from_tool with `role` missing `cwd` or combined with `cmd`
    let missing_cwd: Map<String, Value> =
        serde_json::from_value(json!({"role": "console"})).unwrap();
    assert!(new_work::tab_open_from_tool(&missing_cwd).is_err());
    let with_cmd: Map<String, Value> =
        serde_json::from_value(json!({"cwd": "/tmp", "role": "console", "cmd": "ls"})).unwrap();
    assert!(new_work::tab_open_from_tool(&with_cmd).is_err());
}

#[test]
fn docs_help_skill_and_brief_stay_synced_and_do_not_teach_autonomous_edits() {
    let brief = include_str!("../docs/agent-context.md");
    assert!(brief.len() <= 1500, "{} bytes", brief.len());
    assert!(brief.contains("--role"), "{brief}");

    let wt_help = help_text(HelpTopic::Worktree);
    assert!(
        wt_help.contains("--role console|worker|reviewer"),
        "{wt_help}"
    );

    let tab_help = help_text(HelpTopic::Tab);
    assert!(
        tab_help.contains("--role console|worker|reviewer"),
        "{tab_help}"
    );

    let main_help = help_text(HelpTopic::Main);
    assert!(main_help.contains("profile roles"), "{main_help}");

    let skill = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/new-wt/SKILL.md"),
    )
    .unwrap();
    assert!(skill.contains("--role"), "{skill}");
    assert!(
        skill.contains("Do not change profile role defaults"),
        "{skill}"
    );
}

#[test]
fn agent_catalog_check_syntax_matches_validate_and_cli_availability_uses_lookup() {
    let dir = Dir::new();
    let env = dir.env(1_798_675_200);
    assert!(agent_catalog::check_syntax("claude", Some("opus"), Some("high")).is_ok());
    assert!(
        agent_catalog::check_syntax("codex", Some("gpt-6.3-astra"), Some("persistent")).is_ok()
    );
    assert!(agent_catalog::check_syntax("unknown", None, None).is_err());
    assert!(agent_catalog::check_syntax("codex", Some("gpt-5"), Some("123")).is_err());

    // Missing executable detected via lookup_program before launching anything.
    assert!(agent_catalog::lookup_program("codex", env.path.as_deref(), None, None).is_none());
    let bin = dir.join("bin/codex");
    script(&bin, "exit 0");
    assert!(agent_catalog::lookup_program("codex", env.path.as_deref(), None, None).is_some());
}
