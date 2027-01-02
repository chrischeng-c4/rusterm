//! A profile owns navigation and defaults. A tab captures its own billing
//! source at creation, including while parked or detached from the daemon.
use super::*;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::ops::{Deref, DerefMut};

pub const DEFAULT: &str = "default";

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthSource {
    #[default]
    Native,
    #[serde(rename = "oauth")]
    OAuth,
    ApiKey,
}
impl AuthSource {
    pub fn native(&self) -> bool {
        *self == Self::Native
    }
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::OAuth => "oauth",
            Self::ApiKey => "api_key",
        }
    }
    /// The word that starts Claude Code in a tab. A profile tab names the
    /// program of its profile: a login shell may put another `claude` first.
    pub(crate) fn claude_command(self) -> &'static str {
        if self.native() {
            "claude"
        } else {
            concat!("\"$", crate::names::var_prefix!(), "CLAUDE\"")
        }
    }
    /// `line`, which starts with `claude`, as this tab types it.
    pub(crate) fn claude_line(self, line: &str) -> String {
        match line.strip_prefix("claude") {
            Some(rest) => format!("{}{rest}", self.claude_command()),
            None => line.to_owned(),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::OAuth => "OAuth",
            Self::ApiKey => "API Key",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    pub profile_id: String,
    pub auth_source: AuthSource,
}
impl Default for Binding {
    fn default() -> Self {
        Self {
            profile_id: DEFAULT.into(),
            auth_source: AuthSource::Native,
        }
    }
}
impl Binding {
    pub fn valid(&self) -> bool {
        if self.profile_id == DEFAULT {
            self.auth_source == AuthSource::Native
        } else {
            self.profile_id.len() == 32
                && self
                    .profile_id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && self.auth_source != AuthSource::Native
        }
    }
    pub fn config(&self, home: &Path) -> PathBuf {
        if self.profile_id == DEFAULT {
            home.join(".claude")
        } else {
            home.join(concat!(".", crate::names::cli!(), "/profiles"))
                .join(&self.profile_id)
                .join("claude")
        }
    }
    pub fn directory(&self) -> Option<PathBuf> {
        self.valid().then_some(())?;
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(self.config(Path::new(&home)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub features: FeatureOverrides,
    pub compact: bool,
    pub source: AuthSource,
    /// A default was explicitly selected or set on first successful setup.
    /// Removing credentials cannot change this preference or billing source.
    pub configured: bool,
    /// Optional per-role agent/model/effort defaults (`workspaces.json` v2, #519).
    #[serde(default, skip_serializing_if = "crate::roles::RoleDefaults::is_empty")]
    pub roles: crate::roles::RoleDefaults,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            id: DEFAULT.into(),
            name: "Default".into(),
            features: Default::default(),
            compact: false,
            source: AuthSource::Native,
            configured: true,
            roles: Default::default(),
        }
    }
}
impl Profile {
    pub fn binding(&self) -> Binding {
        Binding {
            profile_id: self.id.clone(),
            auth_source: self.source,
        }
    }
    pub fn native(&self) -> bool {
        self.id == DEFAULT
    }
    pub fn resolve(&self, global: bool) -> (bool, AutoNudgeSource) {
        if self.features.auto_nudge.is_inherit() {
            (global, AutoNudgeSource::Global)
        } else {
            (
                self.features.auto_nudge.resolve(global),
                AutoNudgeSource::Profile,
            )
        }
    }
}

/// Only this part of Rusterm changes when selecting another profile.
#[derive(Default)]
pub struct ProfileState {
    pub profile: Profile,
    pub workspaces: Vec<Workspace>,
    pub selected: usize,
    pub filter: String,
    // Last check in this GUI only. The launcher checks again before every use.
    pub(crate) oauth_verified: Option<bool>,
    pub(crate) key_verified: Option<bool>,
    pub(crate) claude_signin: Option<crate::agent_signin::CheckOutcome>,
    pub(crate) claude_gen: u64,
    pub(crate) claude_in_flight: Option<u64>,
    pub(crate) claude_cancel: Option<crate::agent_signin::CancelOnDrop>,
    pub(crate) claude_mutating: bool,
    pub(crate) claude_pending_check: bool,
    pub(crate) claude_wait_exit: Option<(u32, u64, u64)>,
    pub(crate) key_gen: u64,
    pub(crate) key_in_flight: Option<u64>,
    pub workspace_sort: SortOrder,
    pub(crate) closed_tabs: Vec<ClosedTab>,
}
impl ProfileState {
    pub(crate) fn owns(&self, id: SessionId) -> bool {
        self.workspaces
            .iter()
            .any(|w| w.sessions.iter().any(|t| t.live == Some(id)))
    }
    pub fn effective(
        &self,
        global: bool,
        ws: usize,
        tab: Option<usize>,
    ) -> (bool, AutoNudgeSource) {
        if let Some(w) = self.workspaces.get(ws) {
            if let Some(t) = tab.and_then(|i| w.sessions.get(i)) {
                if !t.features.auto_nudge.is_inherit() {
                    return (
                        t.features.auto_nudge == FeatureFlag::On,
                        AutoNudgeSource::Tab,
                    );
                }
            }
            if !w.features.auto_nudge.is_inherit() {
                return (
                    w.features.auto_nudge == FeatureFlag::On,
                    AutoNudgeSource::Workspace,
                );
            }
        }
        self.profile.resolve(global)
    }
    pub fn waiting(&self) -> usize {
        self.workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .filter(|t| t.shown_status().needs_attention())
            .count()
    }
}

impl Deref for Rusterm {
    type Target = ProfileState;
    fn deref(&self) -> &Self::Target {
        &self.profiles[self.profile_index]
    }
}
impl DerefMut for Rusterm {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.profiles[self.profile_index]
    }
}
impl Rusterm {
    pub fn profiles(&self) -> &[ProfileState] {
        &self.profiles
    }
    pub(crate) fn owner(&self, id: SessionId) -> Option<usize> {
        self.profiles.iter().position(|p| p.owns(id))
    }
    pub(crate) fn validate_name(
        &self,
        name: &str,
        except: Option<usize>,
    ) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 48 || name.chars().any(char::is_control) {
            return Err("Enter a name of 1–48 characters.".into());
        }
        if self
            .profiles
            .iter()
            .enumerate()
            .any(|(i, p)| Some(i) != except && p.profile.name.to_lowercase() == name.to_lowercase())
        {
            return Err("This profile name is already in use.".into());
        }
        Ok(name.into())
    }
    pub fn add_profile(&mut self, name: &str) -> Result<usize, String> {
        let name = self.validate_name(name, None)?;
        let mut bytes = [0; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|e| e.to_string())?;
        let id = format!("{:032x}", u128::from_ne_bytes(bytes));
        let profile = Profile {
            id,
            name,
            source: AuthSource::OAuth,
            configured: false,
            ..Default::default()
        };
        self.profiles.push(ProfileState {
            profile,
            ..Default::default()
        });
        Ok(self.profiles.len() - 1)
    }
    pub fn select_profile(&mut self, index: usize) {
        if index >= self.profiles.len() || index == self.profile_index {
            return;
        }
        self.profile_index = index;
        self.form = None;
        self.picker = None;
        self.quick_tab_picker = None;
        self.close_confirm = None;
        self.tab_menu = None;
        self.tab_list = false;
        self.workspace_menu = None;
        self.workspace_sort_menu = false;
        self.search_open = false;
        self.search_query.clear();
        self.search_match = (0, 0);
        self.telemetry_open = false;
        self.hive = None;
        self.moves += 1;
    }
    pub fn select_waiting_any(&mut self) {
        // Start just after this tab, traversing the full ring before wrapping.
        let targets: Vec<_> = self
            .profiles
            .iter()
            .enumerate()
            .flat_map(|(p, d)| {
                d.workspaces.iter().enumerate().flat_map(move |(w, ws)| {
                    ws.sessions
                        .iter()
                        .enumerate()
                        .map(move |(t, s)| ((p, w, t), s.shown_status().needs_attention()))
                })
            })
            .collect();
        let here = (
            self.profile_index,
            self.selected,
            self.current().map_or(0, |w| w.selected),
        );
        let start = targets
            .iter()
            .position(|(v, _)| *v == here)
            .map_or(0, |i| i + 1);
        if let Some(&((p, w, t), _)) = targets
            .iter()
            .cycle()
            .skip(start)
            .take(targets.len())
            .find(|(_, needs)| *needs)
        {
            self.select_profile(p);
            self.selected = w;
            self.reveal_waiting_workspace();
            self.select_session(t);
        }
    }
    pub fn copy_workspaces(&mut self, from: usize, indices: &[usize]) -> usize {
        if from == self.profile_index || from >= self.profiles.len() {
            return 0;
        }
        let mut existing: std::collections::HashSet<_> = self
            .workspaces
            .iter()
            .map(|w| w.folder.as_deref().map(canonical_or_self))
            .collect();
        let mut copied = 0;
        for &index in indices {
            let Some(src) = self.profiles[from].workspaces.get(index) else {
                continue;
            };
            if !existing.insert(src.folder.as_deref().map(canonical_or_self)) {
                continue;
            }
            let folder = src
                .folder
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .unwrap_or("~");
            let mut tab = Session::new(folder, None, Program::Shell, Status::Idle);
            tab.path = src.folder.clone();
            tab.auth_source = self.profile.source;
            let taken = crate::unique_names::taken_workspaces(self, self.profile_index, None);
            let name = crate::unique_names::decide_workspace_auto(&taken, &src.name);
            let mut ws = Workspace::new(&name, vec![tab]);
            ws.folder = src.folder.clone();
            ws.pinned = src.pinned;
            ws.tab_sort = src.tab_sort;
            ws.worktree_layout = src.worktree_layout;
            ws.features = src.features;
            self.workspaces.push(ws);
            copied += 1;
        }
        self.normalize_pinned_workspaces();
        self.apply_workspace_sort();
        copied
    }
}
