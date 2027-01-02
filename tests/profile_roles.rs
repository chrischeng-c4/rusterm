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
        [
            AgentRole::Console,
            AgentRole::Worker,
            AgentRole::Reviewer,
            AgentRole::Planner,
        ]
    );
    assert_eq!(AgentRole::parse("console"), Some(AgentRole::Console));
    assert_eq!(AgentRole::parse("worker"), Some(AgentRole::Worker));
    assert_eq!(AgentRole::parse("reviewer"), Some(AgentRole::Reviewer));
    assert_eq!(AgentRole::parse("planner"), Some(AgentRole::Planner));
    assert_eq!(AgentRole::parse("admin"), None);

    // #543 changed console's built-in default effort from high to low on purpose.
    let console = AgentRole::Console.default_spec();
    assert_eq!(console.agent, "claude");
    assert_eq!(console.model.as_deref(), Some("opus"));
    assert_eq!(console.effort.as_deref(), Some("low"));
    assert_eq!(AgentRole::Console.read_only_flag(), None);

    let worker = AgentRole::Worker.default_spec();
    assert_eq!(worker.agent, "agy");
    assert_eq!(worker.model.as_deref(), Some("gemini-helium"));
    assert_eq!(worker.effort.as_deref(), Some("high"));
    assert_eq!(AgentRole::Worker.read_only_flag(), None);

    let reviewer = AgentRole::Reviewer.default_spec();
    assert_eq!(reviewer.agent, "codex");
    assert_eq!(reviewer.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(reviewer.effort.as_deref(), Some("persistent"));
    assert_eq!(AgentRole::Reviewer.read_only_flag(), Some(true));

    let planner = AgentRole::Planner.default_spec();
    assert_eq!(planner.agent, "claude");
    assert_eq!(planner.model.as_deref(), Some("opus"));
    assert_eq!(planner.effort.as_deref(), Some("high"));
    assert_eq!(AgentRole::Planner.read_only_flag(), Some(false));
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

    // Older Rusterm ignores unknown fields when reading, but drops `roles` on its next save.
    let old: OldProfile = serde_json::from_value(encoded.clone()).expect("old shape reads");
    assert_eq!(old.id, "default");
    assert_eq!(old.name, "Default");
    let old_saved_back = serde_json::to_value(&old).unwrap();
    assert!(
        old_saved_back.get("roles").is_none(),
        "older versions drop unknown fields on save: {old_saved_back}"
    );

    // Round-trip through new Profile preserves `roles` and sibling fields verbatim.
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
        "architect": {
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
        warnings.iter().any(|w| w.contains("architect")),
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
    assert_eq!(described["reviewer"]["read_only"], true);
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

    // Default reviewer (codex) now supports read-only via per-session MCP (#515, A10).
    let rev = resolve_role(&roles, AgentRole::Reviewer, &RoleFlags::default()).unwrap();
    assert_eq!(rev.source, RoleSource::Default);
    assert_eq!(rev.agent, "codex");
    assert_eq!(rev.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(rev.effort.as_deref(), Some("persistent"));
    assert_eq!(rev.read_only, Some(true));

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
    let _ = parse_ok(
        &[
            "profile", "roles", "set", "planner", "--agent", "claude", "--model", "opus",
            "--effort", "high", "--json",
        ],
        None,
    );
    let _ = parse_ok(&["profile", "roles", "reset", "planner", "--json"], None);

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

    let Command::NewWork { request, .. } =
        parse_ok(&["wt", "new", "plan", "--role", "planner"], None)
    else {
        panic!("expected NewWork");
    };
    assert_eq!(request.role.as_deref(), Some("planner"));
    assert_eq!(request.agent, None);

    let Command::OpenAgentTab { request, .. } =
        parse_ok(&["tab", "open", "--cwd", "/tmp", "--role", "planner"], None)
    else {
        panic!("expected OpenAgentTab");
    };
    assert_eq!(request.role.as_deref(), Some("planner"));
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
            json!(["console", "worker", "reviewer", "planner"]),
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

    let args: Map<String, Value> =
        serde_json::from_value(json!({"name": "plan", "role": "planner"})).unwrap();
    let req = new_work::request_from_tool(&args).unwrap();
    assert_eq!(req.role.as_deref(), Some("planner"));

    let args: Map<String, Value> =
        serde_json::from_value(json!({"cwd": "/tmp", "role": "planner"})).unwrap();
    let req = new_work::tab_open_from_tool(&args).unwrap();
    assert_eq!(req.role.as_deref(), Some("planner"));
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
        wt_help.contains("--role console|worker|reviewer|planner"),
        "{wt_help}"
    );

    let tab_help = help_text(HelpTopic::Tab);
    assert!(
        tab_help.contains("--role console|worker|reviewer|planner"),
        "{tab_help}"
    );

    let main_help = help_text(HelpTopic::Main);
    assert!(main_help.contains("profile roles"), "{main_help}");

    let agent_help = help_text(HelpTopic::Agent);
    for verdict in ["ready", "needs detail", "needs design", "blocked"] {
        assert!(
            agent_help.contains(verdict),
            "missing {verdict:?} in agent guide"
        );
    }
    for field in ["goal", "files", "limits", "what done means"] {
        assert!(
            agent_help.contains(field),
            "missing {field:?} in planner guide"
        );
    }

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

#[test]
fn review_point_3_lookup_program_rejects_missing_or_non_exec_claude_program() {
    let dir = Dir::new();
    let path_bin = dir.join("bin/claude");
    script(&path_bin, "exit 0");
    let path = OsString::from(dir.join("bin"));

    // Non-existent RUSTERM_CLAUDE must return None (must not claim launchable or fall back).
    let missing = dir.join("own/missing-claude");
    assert_eq!(
        agent_catalog::lookup_program("claude", Some(&path), Some("oauth"), Some(&missing)),
        None
    );

    // Non-executable RUSTERM_CLAUDE must also return None.
    let non_exec = dir.join("own/non-exec-claude");
    fs::create_dir_all(non_exec.parent().unwrap()).unwrap();
    fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        agent_catalog::lookup_program("claude", Some(&path), Some("api_key"), Some(&non_exec)),
        None
    );
}

#[test]
fn review_point_4_misspelled_and_unknown_fields_warn_and_refuse_missing_agent() {
    let raw = json!({
        "worker": { "agnt": "codex" },
        "console": { "agent": "claude", "model": "sonnet", "auth_slot": "future" }
    });
    let parsed: RoleDefaults = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), raw);

    let warnings = parsed.warnings();
    assert!(
        warnings.iter().any(|w| w.contains("agnt")),
        "misspelled field must warn: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("auth_slot")),
        "unrecognized field must warn: {warnings:?}"
    );

    // Missing `agent` with misspelled `agnt` must stop instead of falling back to `agy`.
    let err = resolve_role(&parsed, AgentRole::Worker, &RoleFlags::default())
        .expect_err("misspelled agnt must not silently launch agy");
    assert!(err.contains("agent"), "{err}");
    assert!(
        parsed.describe()["worker"]["invalid"].as_bool() == Some(true),
        "{}",
        parsed.describe()
    );
    assert!(
        parsed.describe()["console"]["warning"]
            .as_str()
            .is_some_and(|w| w.contains("auth_slot")),
        "{}",
        parsed.describe()
    );
}

#[test]
fn review_point_5_invalid_field_with_same_agent_reports_error_instead_of_dropping_model() {
    let raw = json!({
        "worker": {
            "agent": "agy",
            "model": "gemini-4-neon",
            "effort": 7
        }
    });
    let parsed: RoleDefaults = serde_json::from_value(raw).unwrap();
    let err = resolve_role(
        &parsed,
        AgentRole::Worker,
        &RoleFlags {
            agent: Some("agy".into()),
            ..Default::default()
        },
    )
    .expect_err("same --agent must report invalid effort instead of dropping model");
    assert!(err.contains("effort"), "{err}");

    // Same check via `profile.current` describe JSON.
    let reply = json!({ "roles": parsed.describe() });
    let err = resolve_from_profile_json(
        AgentRole::Worker,
        &reply,
        &RoleFlags {
            agent: Some("agy".into()),
            ..Default::default()
        },
    )
    .expect_err("same --agent via profile.current must report error");
    assert!(err.contains("effort"), "{err}");

    // Switching to a *different* --agent still drops the broken entry and recovers cleanly.
    let recovered = resolve_role(
        &parsed,
        AgentRole::Worker,
        &RoleFlags {
            agent: Some("claude".into()),
            ..Default::default()
        },
    )
    .expect("different --agent drops prior broken model/effort");
    assert_eq!(recovered.agent, "claude");
    assert_eq!(recovered.model, None);
    assert_eq!(recovered.effort, None);
}

#[test]
fn review_point_6_null_and_string_roles_warn_preserve_and_reset_recovers() {
    // Explicit `"roles": null` warns, is NOT empty, preserves null on serialize, and refuses launch.
    let null_val: RoleDefaults = serde_json::from_value(Value::Null).unwrap();
    assert!(!null_val.is_empty(), "explicit null must be preserved");
    assert!(null_val.is_malformed());
    assert!(!null_val.warnings().is_empty());
    assert_eq!(serde_json::to_value(&null_val).unwrap(), Value::Null);
    assert!(resolve_role(&null_val, AgentRole::Console, &RoleFlags::default()).is_err());

    // `profile.current` with `"roles_raw": null` also refuses launch.
    let reply = json!({
        "roles": null_val.describe(),
        "roles_raw": null
    });
    assert!(resolve_from_profile_json(AgentRole::Console, &reply, &RoleFlags::default()).is_err());

    // `reset` recovers both `null` and string malformed values so `set` works again.
    let mut bad_str: RoleDefaults = serde_json::from_value(json!("oops")).unwrap();
    assert!(bad_str.is_malformed());
    bad_str.reset(AgentRole::Worker);
    assert!(!bad_str.is_malformed());
    assert!(bad_str.is_empty());
    bad_str
        .set(AgentRole::Worker, "claude", Some("sonnet"), Some("high"))
        .expect("set must work after reset");

    let mut bad_null: RoleDefaults = serde_json::from_value(Value::Null).unwrap();
    bad_null.reset(AgentRole::Console);
    assert!(!bad_null.is_malformed());
    assert!(bad_null.is_empty());
    bad_null
        .set(AgentRole::Console, "claude", Some("opus"), Some("high"))
        .expect("set must work after resetting null");
}

#[test]
fn round2_point_1_lookup_program_resolves_bare_claude_name_on_path() {
    let dir = Dir::new();
    let named = dir.join("bin/my-claude");
    script(&named, "exit 0");
    let path = OsString::from(dir.join("bin"));

    // Bare name without '/' is looked up on PATH.
    assert_eq!(
        agent_catalog::lookup_program(
            "claude",
            Some(&path),
            Some("oauth"),
            Some(Path::new("my-claude")),
        ),
        Some(named)
    );
    // Bare name absent from PATH returns None.
    assert_eq!(
        agent_catalog::lookup_program(
            "claude",
            Some(&path),
            Some("oauth"),
            Some(Path::new("no-such-claude")),
        ),
        None
    );
}

#[test]
fn round2_point_5_model_syntax_checked_without_agent() {
    assert!(agent_catalog::check_model_syntax("-x").is_err());
    assert!(agent_catalog::check_model_syntax("").is_err());
    assert!(agent_catalog::check_model_syntax("opus").is_ok());
    assert!(agent_catalog::check_model_syntax("gpt-6.3-astra").is_ok());
}

#[test]
fn round3_point_5_effort_syntax_any_rejects_non_lowercase() {
    for bad in ["123", "", "-x", "HIGH", "high1", "a b"] {
        assert!(
            agent_catalog::check_effort_syntax_any(bad).is_err(),
            "expected error for {bad:?}"
        );
    }
    for good in ["low", "medium", "high", "xhigh", "max", "persistent"] {
        assert!(
            agent_catalog::check_effort_syntax_any(good).is_ok(),
            "expected ok for {good:?}"
        );
    }
}

#[test]
fn round3_point_3_open_in_folder_rejects_missing_role_and_agent() {
    let dir = Dir::new();
    let req = new_work::TabOpenRequest {
        cwd: dir.0.to_str().unwrap().into(),
        role: None,
        agent: None,
        ..new_work::TabOpenRequest::default()
    };
    let env = new_work::Env {
        socket: dir.join("unused.sock"),
        cwd: dir.0.clone(),
        exe: PathBuf::from("/bin/true"),
        temp: dir.0.clone(),
        git_env: Vec::new(),
        fetch_limit: Duration::from_secs(1),
        launch_limit: Duration::from_secs(1),
        settle: Duration::from_secs(1),
        catalog: dir.env(1_798_675_200),
    };
    let err = new_work::open_in_folder(&req, &env)
        .expect_err("open_in_folder without role or agent must fail");
    assert_eq!(err, "'agent' or 'role' is required.");
}

#[test]
fn planner_precedence_read_only_and_three_role_file_keeps_console_effort() {
    // A saved profile with only three roles loads without warnings, keeps
    // console's saved effort (`high`), and resolves planner to its built-in
    // default (`claude`, `opus`, `high`, `read_only: false`).
    let three_roles = json!({
        "console": { "agent": "claude", "model": "opus", "effort": "high" },
        "worker": { "agent": "agy", "model": "gemini-helium", "effort": "high" },
        "reviewer": { "agent": "codex", "model": "gpt-6.3-astra", "effort": "persistent" }
    });
    let defaults: RoleDefaults = serde_json::from_value(three_roles.clone()).unwrap();
    assert!(defaults.warnings().is_empty(), "{:?}", defaults.warnings());
    assert_eq!(serde_json::to_value(&defaults).unwrap(), three_roles);

    let console = resolve_role(&defaults, AgentRole::Console, &RoleFlags::default()).unwrap();
    assert_eq!(console.source, RoleSource::Profile);
    assert_eq!(console.effort.as_deref(), Some("high"));

    let planner = resolve_role(&defaults, AgentRole::Planner, &RoleFlags::default()).unwrap();
    assert_eq!(planner.source, RoleSource::Default);
    assert_eq!(planner.agent, "claude");
    assert_eq!(planner.model.as_deref(), Some("opus"));
    assert_eq!(planner.effort.as_deref(), Some("high"));
    assert_eq!(planner.read_only, Some(false));

    // Described planner entry reports read_only: false.
    let described = defaults.describe();
    assert_eq!(described["planner"]["agent"], "claude");
    assert_eq!(described["planner"]["model"], "opus");
    assert_eq!(described["planner"]["effort"], "high");
    assert_eq!(described["planner"]["source"], "default");
    assert_eq!(described["planner"]["read_only"], false);

    // Flags and profile override planner in the same order as other roles;
    // changing --agent drops prior model and effort.
    let mut custom = defaults;
    custom
        .set(AgentRole::Planner, "claude", Some("sonnet"), Some("medium"))
        .unwrap();
    let p = resolve_role(&custom, AgentRole::Planner, &RoleFlags::default()).unwrap();
    assert_eq!(p.source, RoleSource::Profile);
    assert_eq!(p.model.as_deref(), Some("sonnet"));
    assert_eq!(p.effort.as_deref(), Some("medium"));
    assert_eq!(p.read_only, Some(false));

    let switched = resolve_role(
        &custom,
        AgentRole::Planner,
        &RoleFlags {
            agent: Some("codex".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(switched.agent, "codex");
    assert_eq!(switched.model, None);
    assert_eq!(switched.effort, None);
    assert_eq!(switched.read_only, Some(false));
}

#[test]
fn every_role_appears_in_help_errors_and_mcp_schemas() {
    let dir = Dir::new();
    let env = new_work::Env {
        socket: dir.join("unused.sock"),
        cwd: dir.0.clone(),
        exe: PathBuf::from("/bin/true"),
        temp: dir.0.clone(),
        git_env: Vec::new(),
        fetch_limit: Duration::from_secs(1),
        launch_limit: Duration::from_secs(1),
        settle: Duration::from_secs(1),
        catalog: dir.env(1_798_675_200),
    };

    let help_texts = [
        ("Main", help_text(HelpTopic::Main)),
        ("Worktree", help_text(HelpTopic::Worktree)),
        ("Tab", help_text(HelpTopic::Tab)),
    ];
    let error_texts = [
        (
            "profile roles set unknown",
            parse_err(
                &["profile", "roles", "set", "bogus-role", "--agent", "claude"],
                None,
            ),
        ),
        (
            "profile roles reset unknown",
            parse_err(&["profile", "roles", "reset", "bogus-role"], None),
        ),
        (
            "profile roles set usage",
            parse_err(&["profile", "roles", "set"], None),
        ),
        (
            "profile roles reset usage",
            parse_err(&["profile", "roles", "reset"], None),
        ),
        (
            "tab open usage",
            parse_err(&["tab", "open", "--bogus-flag"], None),
        ),
        ("wt new missing name", parse_err(&["wt", "new"], None)),
        (
            "wt new unknown role",
            new_work::run(
                &new_work::Request {
                    name: "role-check".into(),
                    role: Some("bogus-role".into()),
                    ..Default::default()
                },
                &env,
            )
            .expect_err("unknown role must fail"),
        ),
        (
            "tab open unknown role",
            new_work::open_in_folder(
                &new_work::TabOpenRequest {
                    cwd: dir.0.to_str().unwrap().into(),
                    role: Some("bogus-role".into()),
                    ..Default::default()
                },
                &env,
            )
            .expect_err("unknown role must fail"),
        ),
    ];

    let tools = rusterm::mcp::tool_definitions();
    let list = tools.as_array().unwrap();
    let current_profile_desc = list
        .iter()
        .find(|t| t["name"] == "rusterm_current_profile")
        .unwrap()["description"]
        .as_str()
        .unwrap();

    for role in AgentRole::ALL {
        let name = role.as_str();
        for (label, text) in &help_texts {
            assert!(
                text.contains(name),
                "role {name:?} missing from help {label}:\n{text}"
            );
        }
        for (label, text) in &error_texts {
            assert!(
                text.contains(name),
                "role {name:?} missing from error {label}: {text}"
            );
        }
        assert!(
            current_profile_desc.contains(name),
            "role {name:?} missing from rusterm_current_profile description: {current_profile_desc}"
        );
        for tool_name in [new_work::TOOL, "rusterm_open_tab"] {
            let tool = list.iter().find(|t| t["name"] == tool_name).unwrap();
            let values: Vec<&str> = tool["inputSchema"]["properties"]["role"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert!(
                values.contains(&name),
                "role {name:?} missing from {tool_name} role enum: {values:?}"
            );
            if role.read_only_flag() == Some(false) || role == AgentRole::Reviewer {
                let desc = tool["inputSchema"]["properties"]["role"]["description"]
                    .as_str()
                    .unwrap();
                assert!(
                    desc.contains(name),
                    "writable read_only:false role {name:?} missing from {tool_name} role description: {desc}"
                );
                if role == AgentRole::Reviewer {
                    assert!(
                        desc.contains("read-only") && desc.contains("writable: true"),
                        "reviewer must describe read-only support and writable opt-in in {tool_name}: {desc}"
                    );
                }
            }
        }
    }
}

#[test]
fn planner_output_and_mcp_text_do_not_say_until_515() {
    assert_eq!(AgentRole::Planner.read_only_flag(), Some(false));
    assert_eq!(AgentRole::Reviewer.read_only_flag(), Some(true));

    let started = new_work::Started {
        repository: PathBuf::from("/repo"),
        worktree: PathBuf::from("/repo-wt/plan"),
        branch: "plan".into(),
        base: "origin/main".into(),
        base_commit: "abcdef1234567".into(),
        workspace: "ws".into(),
        session_id: 1,
        session_name: "ws:plan".into(),
        agent: "claude".into(),
        role: Some(AgentRole::Planner),
        read_only: Some(false),
        waits: false,
        warnings: Vec::new(),
    };
    let started_text = started.text();
    assert!(started_text.contains("read_only: false"), "{started_text}");
    assert!(
        !started_text.contains("until #515"),
        "planner Started::text must not say until #515: {started_text}"
    );
    assert_eq!(started.json()["read_only"], false);

    let opened = new_work::OpenedAgentTab {
        tab: json!({"session_id": 1}),
        agent: "claude".into(),
        role: Some(AgentRole::Planner),
        read_only: Some(false),
        cwd: PathBuf::from("/repo"),
        session_id: 1,
        workspace: "ws".into(),
        session_name: "ws:plan".into(),
        waits: false,
        warnings: Vec::new(),
    };
    let opened_text = opened.text();
    assert!(opened_text.contains("read_only: false"), "{opened_text}");
    assert!(
        !opened_text.contains("until #515"),
        "planner OpenedAgentTab::text must not say until #515: {opened_text}"
    );
    assert_eq!(opened.json()["read_only"], false);

    // Read-only reviewer reports read_only: true; writable opt-in reports read_only: false.
    let mut rev_started = started;
    rev_started.role = Some(AgentRole::Reviewer);
    rev_started.read_only = Some(true);
    assert!(
        rev_started.text().contains("read_only: true"),
        "{}",
        rev_started.text()
    );
    rev_started.read_only = Some(false);
    assert!(
        rev_started.text().contains("read_only: false"),
        "{}",
        rev_started.text()
    );
    let mut rev_opened = opened;
    rev_opened.role = Some(AgentRole::Reviewer);
    rev_opened.read_only = Some(true);
    assert!(
        rev_opened.text().contains("read_only: true"),
        "{}",
        rev_opened.text()
    );
    rev_opened.read_only = Some(false);
    assert!(
        rev_opened.text().contains("read_only: false"),
        "{}",
        rev_opened.text()
    );

    // MCP role descriptions describe reviewer read-only support and writable opt-in,
    // and never tie planner to #515.
    let tools = rusterm::mcp::tool_definitions();
    let list = tools.as_array().unwrap();
    for tool_name in [new_work::TOOL, "rusterm_open_tab"] {
        let tool = list.iter().find(|t| t["name"] == tool_name).unwrap();
        let desc = tool["inputSchema"]["properties"]["role"]["description"]
            .as_str()
            .unwrap();
        assert!(desc.contains("reviewer"), "{tool_name}: {desc}");
        assert!(desc.contains("planner"), "{tool_name}: {desc}");
        assert!(desc.contains("read_only: false"), "{tool_name}: {desc}");
        assert!(desc.contains("read-only"), "{tool_name}: {desc}");
        assert!(desc.contains("writable: true"), "{tool_name}: {desc}");
        for clause in desc.split([',', ';', '.']) {
            if clause.contains("planner") {
                assert!(
                    !clause.contains("515"),
                    "{tool_name} must not tie planner to #515: {clause:?} (full: {desc})"
                );
            }
        }
    }
}
