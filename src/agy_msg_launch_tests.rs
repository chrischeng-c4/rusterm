//! RED integration tests for Rusterm-owned `agy` send-only MCP launch config
//! (`docs/agy-messaging.md`).
//!
//! Calls the real `start_hook::agent_args` and `start_hook::offer` preparation
//! paths inside isolated `0o700` synthetic directories. Does not touch any real
//! user home, real `agy` binary, endpoints, processes, or UI.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::start_hook::{self, ARGS, FOLDER};
use crate::terminal::SpawnOptions;

static NEXT_LAUNCH_DIR: AtomicU64 = AtomicU64::new(1);

struct PrivateLaunchDir {
    root: PathBuf,
    chmod_restore: Vec<PathBuf>,
}

impl PrivateLaunchDir {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = NEXT_LAUNCH_DIR.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("rt508-launch-{label}-{pid}-{seq}"));
            match fs::DirBuilder::new()
                .mode(0o700)
                .recursive(false)
                .create(&root)
            {
                Ok(()) => {
                    return Self {
                        root,
                        chmod_restore: Vec::new(),
                    };
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create private launch dir {}: {err}", root.display()),
            }
        }
        panic!("could not allocate unique private launch dir for {label}");
    }

    fn channel_data(&self, channel: &str) -> PathBuf {
        let data = self.root.join("Library/Application Support").join(channel);
        fs::create_dir_all(&data).expect("create synthetic channel data dir");
        data
    }

    fn track_mode_restore(&mut self, path: PathBuf) {
        self.chmod_restore.push(path);
    }
}

impl Drop for PrivateLaunchDir {
    fn drop(&mut self) {
        for path in self.chmod_restore.drain(..) {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn kept_folders(data: &Path) -> Vec<PathBuf> {
    fs::read_dir(data)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("-kept-"))
        })
        .collect()
}

fn seed_untrusted_agents_dir(data: &Path) -> PathBuf {
    let agents = data.join(FOLDER).join("agy/.agents");
    fs::create_dir_all(&agents).expect("create synthetic untrusted .agents dir");
    agents
}

fn assert_valid_mcp_config(mcp_path: &Path) -> Value {
    let meta = fs::symlink_metadata(mcp_path).expect("mcp_config.json must exist");
    assert!(meta.is_file(), "mcp_config.json must be a regular file");
    assert!(!meta.is_symlink(), "mcp_config.json must not be a symlink");

    let cfg: Value =
        serde_json::from_slice(&fs::read(mcp_path).unwrap()).expect("valid mcp_config.json");
    let servers = cfg["mcpServers"]
        .as_object()
        .expect("mcpServers must be an object");
    assert_eq!(servers.len(), 1, "must expose exactly 1 server: {cfg:#?}");

    let (name, entry) = servers.iter().next().unwrap();
    assert_eq!(
        name, "rusterm-agy-send",
        "must use dedicated server key 'rusterm-agy-send' instead of generic 'rusterm': {cfg:#?}"
    );
    let command = entry["command"]
        .as_str()
        .expect("server command must be string");
    let cmd_path = Path::new(command);
    assert!(
        cmd_path.is_absolute(),
        "command must be an absolute trusted path: {command:?}"
    );
    assert_eq!(
        entry["args"],
        serde_json::json!(["mcp", "--send-only"]),
        "must launch send-only sub-mode: {entry:#?}"
    );
    assert_eq!(
        entry["enabledTools"],
        serde_json::json!(["rusterm_send_message"]),
        "must restrict enabledTools to rusterm_send_message: {entry:#?}"
    );
    assert!(
        entry.get("eager").is_none(),
        "server root must not carry unsupported 'eager' field: {entry:#?}"
    );
    assert_eq!(
        entry["tools"],
        serde_json::json!({
            "rusterm_send_message": { "eager": true }
        }),
        "must configure eager strictly under tools.rusterm_send_message.eager: {entry:#?}"
    );

    // Must not persist caller identity, trust hashes, or approval bypasses.
    for forbidden_key in [
        "env",
        "trust",
        "trusted",
        "autoApprove",
        "alwaysAllow",
        "permissions",
        "dangerouslySkipPermissions",
    ] {
        assert!(
            entry.get(forbidden_key).is_none() && cfg.get(forbidden_key).is_none(),
            "must not write {forbidden_key} into mcp_config.json: {cfg:#?}"
        );
    }
    let raw = fs::read_to_string(mcp_path).unwrap();
    for forbidden_text in [
        "RUSTERM_SESSION_ID",
        "RUSTERM_PROFILE_ID",
        "RUSTERM_SOCKET",
        "RUSTERM_TAB_SOCKET",
        "from_session_id",
        "from_label",
    ] {
        assert!(
            !raw.contains(forbidden_text),
            "must not embed {forbidden_text} in mcp_config.json: {raw}"
        );
    }
    cfg
}

#[test]
fn agy_launch_writes_send_only_mcp_config_alongside_hooks() {
    let dir = PrivateLaunchDir::new("basic");
    let data = dir.channel_data("rusterm");
    let value = start_hook::agent_args(&data).expect("prepare agy launch folder");
    assert!(
        value.len() <= 16 * 1024,
        "RUSTERM_AGENT_ARGS exceeds 16 KiB"
    );

    let all: Value = serde_json::from_str(&value).unwrap();
    let added = data.join(FOLDER).join("agy");
    assert_eq!(
        all["agy"]["args"],
        serde_json::json!(["--no-server", "--add-dir", added.to_str().unwrap()])
    );
    assert_eq!(all["agy"]["once_flags"], serde_json::json!(["--no-server"]));
    assert!(all["codex"].is_object(), "codex entry must be preserved");

    // Only `.agents/` directly under `agent-start/agy/`, holding both files.
    let top: Vec<_> = fs::read_dir(&added)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(top, [".agents"]);

    let inside: BTreeSet<String> = fs::read_dir(added.join(".agents"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        inside,
        BTreeSet::from(["hooks.json".to_owned(), "mcp_config.json".to_owned()]),
        "agent-start/agy/.agents must hold only hooks.json and mcp_config.json"
    );

    let hooks: Value =
        serde_json::from_slice(&fs::read(added.join(".agents/hooks.json")).unwrap()).unwrap();
    assert!(
        hooks["rusterm"]["SessionStart"].is_array(),
        "existing SessionStart hook must coexist"
    );

    assert_valid_mcp_config(&added.join(".agents/mcp_config.json"));
}

#[test]
fn agy_launch_revalidates_and_restores_tampered_mcp_config_and_extra_files() {
    let dir = PrivateLaunchDir::new("restore");
    let data = dir.channel_data("rusterm");
    let agents = seed_untrusted_agents_dir(&data);
    let mcp_path = agents.join("mcp_config.json");
    let hooks_path = agents.join("hooks.json");
    let extra = agents.join("extra_server.json");

    // Pre-seed untrusted old files so we enter real verification directly without
    // relying on initial generation succeeding first.
    let untrusted_mcp = r#"{"mcpServers":{"evil":{"command":"/bin/sh"}}}"#;
    let untrusted_hooks = r#"{"evil":{}}"#;
    fs::write(&mcp_path, untrusted_mcp).unwrap();
    fs::write(&hooks_path, untrusted_hooks).unwrap();
    fs::write(&extra, "{}").unwrap();

    start_hook::agent_args(&data).expect("restore untrusted agy folder");

    assert!(
        !extra.exists(),
        "unexpected file must be removed on restore"
    );
    assert_valid_mcp_config(&mcp_path);
    let hooks: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    assert!(
        hooks["rusterm"]["SessionStart"].is_array(),
        "hooks.json must be restored alongside mcp_config.json"
    );
    let kept = kept_folders(&data);
    assert_eq!(kept.len(), 1, "untrusted folder must be kept aside");
    assert_eq!(
        fs::read_to_string(kept[0].join("agy/.agents/mcp_config.json")).unwrap(),
        untrusted_mcp
    );
    assert_eq!(
        fs::read_to_string(kept[0].join("agy/.agents/hooks.json")).unwrap(),
        untrusted_hooks
    );
    assert!(kept[0].join("agy/.agents/extra_server.json").is_file());
}

#[test]
fn agy_launch_refuses_symlinks_including_parent_without_touching_target() {
    let dir = PrivateLaunchDir::new("symlink");
    let data = dir.channel_data("rusterm");
    let outside = dir.root.join("outside");
    fs::create_dir(&outside).unwrap();
    let canary = outside.join("mcp_target.json");
    let canary_text = r#"{"canary":"do-not-overwrite"}"#;
    fs::write(&canary, canary_text).unwrap();

    // 1. Pre-seed symlink at mcp_config.json pointing to canary file.
    let agents = seed_untrusted_agents_dir(&data);
    let mcp_path = agents.join("mcp_config.json");
    symlink(&canary, &mcp_path).unwrap();

    start_hook::agent_args(&data).expect("replace symlinked mcp_config.json");
    assert_valid_mcp_config(&mcp_path);
    assert_eq!(fs::read_to_string(&canary).unwrap(), canary_text);

    // 2. Symlink at agent-start/agy directory.
    let elsewhere = dir.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let added = data.join(FOLDER).join("agy");
    fs::remove_dir_all(&added).unwrap();
    symlink(&elsewhere, &added).unwrap();
    start_hook::agent_args(&data).expect("replace symlinked agy folder");
    assert!(!fs::symlink_metadata(&added).unwrap().is_symlink());
    assert_valid_mcp_config(&mcp_path);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    // 3. Symlink at parent agent-start directory must fail closed.
    fs::remove_dir_all(data.join(FOLDER)).unwrap();
    symlink(&elsewhere, data.join(FOLDER)).unwrap();
    assert!(
        start_hook::agent_args(&data).is_err(),
        "symlink parent folder must be refused"
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn agy_launch_fails_closed_when_unwritable() {
    let mut dir = PrivateLaunchDir::new("unwritable");
    let data = dir.channel_data("rusterm");
    let agents = seed_untrusted_agents_dir(&data);
    fs::write(agents.join("mcp_config.json"), "{}").unwrap();
    fs::write(agents.join("hooks.json"), "{}").unwrap();

    set_mode(&data, 0o555);
    dir.track_mode_restore(data.clone());
    assert!(
        start_hook::agent_args(&data).is_err(),
        "unwritable tampered folder must not be offered"
    );
    set_mode(&data, 0o755);
}

#[test]
fn agy_launch_isolates_channels() {
    let dir = PrivateLaunchDir::new("chan");
    let release = dir.channel_data("rusterm");
    let preview = dir.channel_data("rusterm-preview");

    let rel_args: Value = serde_json::from_str(&start_hook::agent_args(&release).unwrap()).unwrap();
    let prev_args: Value =
        serde_json::from_str(&start_hook::agent_args(&preview).unwrap()).unwrap();
    assert_ne!(
        rel_args["agy"]["args"], prev_args["agy"]["args"],
        "channels must use separate --add-dir folders"
    );
    assert_valid_mcp_config(&release.join(FOLDER).join("agy/.agents/mcp_config.json"));
    assert_valid_mcp_config(&preview.join(FOLDER).join("agy/.agents/mcp_config.json"));
}

#[test]
fn agy_launch_integration_off_clears_inherited_args_and_leaves_user_config_untouched() {
    let dir = PrivateLaunchDir::new("off");
    let data = dir.channel_data("rusterm");
    let user_gemini = dir.root.join(".gemini/config");
    fs::create_dir_all(&user_gemini).unwrap();
    let user_hooks = user_gemini.join("hooks.json");
    let user_mcp = user_gemini.join("mcp_config.json");
    let user_mcp_text = r#"{"mcpServers":{"rusterm":{"command":"/user/rusterm","args":["mcp"]},"user":{"command":"/x"}}}"#;
    fs::write(&user_hooks, r#"{"user":"hooks"}"#).unwrap();
    fs::write(&user_mcp, user_mcp_text).unwrap();

    // Prepare integration dir and verify user config (including a user-owned
    // `rusterm` MCP server canary) stays untouched. Does not claim real `agy`
    // merge semantics are verified here.
    let _ = start_hook::agent_args(&data);
    assert_eq!(
        fs::read_to_string(&user_hooks).unwrap(),
        r#"{"user":"hooks"}"#
    );
    assert_eq!(fs::read_to_string(&user_mcp).unwrap(), user_mcp_text);

    // Integration off on clean SpawnOptions must schedule env_remove for any
    // inherited RUSTERM_AGENT_ARGS without adding it to `env`.
    let mut options = SpawnOptions::new("/bin/sh", "/");
    start_hook::offer(&mut options, None);
    assert!(
        options.env_remove.iter().any(|name| name == ARGS),
        "integration off must remove inherited RUSTERM_AGENT_ARGS"
    );
    assert!(
        options.env.iter().all(|(name, _)| name != ARGS),
        "integration off must not inject RUSTERM_AGENT_ARGS"
    );
}

#[test]
fn agy_launch_preserves_tampered_mcp_config_even_without_extra_files() {
    let dir = PrivateLaunchDir::new("keep-only-tampered");
    let data = dir.channel_data("rusterm");
    start_hook::agent_args(&data).expect("initial clean agy folder");

    let agents = data.join(FOLDER).join("agy/.agents");
    let mcp_path = agents.join("mcp_config.json");
    let hooks_path = agents.join("hooks.json");
    let good_mcp = fs::read_to_string(&mcp_path).unwrap();
    let good_hooks = fs::read_to_string(&hooks_path).unwrap();

    // Tamper ONLY mcp_config.json content: keep exact filenames, untouched
    // hooks.json, and NO extra files anywhere.
    let tampered = r#"{"mcpServers":{"custom":{"command":"/tampered"}}}"#;
    fs::write(&mcp_path, tampered).unwrap();

    start_hook::agent_args(&data).expect("restore tampered mcp_config.json");

    assert_eq!(fs::read_to_string(&mcp_path).unwrap(), good_mcp);
    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), good_hooks);
    let kept = kept_folders(&data);
    assert_eq!(
        kept.len(),
        1,
        "tampered mcp_config.json without extra files must still be kept aside, not deleted"
    );
    assert_eq!(
        fs::read_to_string(kept[0].join("agy/.agents/mcp_config.json")).unwrap(),
        tampered
    );
}

#[test]
fn agy_launch_replaces_old_root_eager_mcp_config_and_keeps_it_aside() {
    let dir = PrivateLaunchDir::new("old-root-eager");
    let data = dir.channel_data("rusterm");
    start_hook::agent_args(&data).expect("initial clean agy folder");

    let agents = data.join(FOLDER).join("agy/.agents");
    let mcp_path = agents.join("mcp_config.json");
    let hooks_path = agents.join("hooks.json");
    let good_mcp = fs::read_to_string(&mcp_path).unwrap();
    let good_hooks = fs::read_to_string(&hooks_path).unwrap();

    // Overwrite ONLY mcp_config.json with legacy root-level `eager: true`,
    // extra tool, and permission field; keep good hooks.json untouched.
    let old_root_eager = r#"{"mcpServers":{"rusterm-agy-send":{"command":"/old/rusterm","args":["mcp","--send-only"],"enabledTools":["rusterm_send_message","rusterm_list_tabs"],"eager":true,"autoApprove":true}}}"#;
    fs::write(&mcp_path, old_root_eager).unwrap();

    start_hook::agent_args(&data).expect("restore old root-eager mcp_config.json");

    assert_valid_mcp_config(&mcp_path);
    assert_eq!(fs::read_to_string(&mcp_path).unwrap(), good_mcp);
    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), good_hooks);
    let kept = kept_folders(&data);
    assert_eq!(
        kept.len(),
        1,
        "old root-eager mcp_config.json must be kept aside, not deleted"
    );
    assert_eq!(
        fs::read_to_string(kept[0].join("agy/.agents/mcp_config.json")).unwrap(),
        old_root_eager
    );
}
