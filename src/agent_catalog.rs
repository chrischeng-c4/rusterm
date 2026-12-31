//! Agent model and reasoning-effort catalog (#516, part of #517).
//!
//! Queries `agy models` and `codex debug models`, keeps a small built-in list
//! for `claude` (which has no list command), caches the last successful result
//! per agent on disk with mode `0600` for offline use, and validates
//! `(agent, model, effort)` selections without silently substituting values.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::names::{var, VAR_PREFIX};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const MAX_STDERR_BYTES: usize = 16 * 1024;
pub const MAX_NAME_LEN: usize = 128;
pub const MAX_DISPLAY_LEN: usize = 160;
pub const MAX_MODELS: usize = 512;
pub const MAX_EFFORTS: usize = 32;
const CACHE_VERSION: u32 = 1;
const CLAUDE_BUILTIN_MODELS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];
const READER_JOIN_GRACE: Duration = Duration::from_secs(1);
const READER_KILL_GRACE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Agy,
    Codex,
}

impl AgentKind {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Agy, Self::Codex];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Agy),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Codex => "codex",
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// `true` when the source explicitly reported supported efforts for this model.
    #[serde(default = "default_true")]
    pub efforts_known: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogSource {
    Builtin,
    Live,
    Cache,
    Unavailable,
}

impl CatalogSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Live => "live",
            Self::Cache => "cache",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CachedFile {
    version: u32,
    fetched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    program_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    program_mtime_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_home: Option<String>,
    models: Vec<ModelEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentCatalog {
    pub agent: AgentKind,
    pub source: CatalogSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_date: Option<String>,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_path: Option<String>,
    pub models: Vec<ModelEntry>,
}

impl AgentCatalog {
    /// Models that should be shown in default listings (excludes `visibility: "hide"`).
    pub fn visible_models(&self) -> Vec<&ModelEntry> {
        self.models.iter().filter(|m| !m.hidden).collect()
    }

    /// Finds a model by exact id, including hidden models.
    pub fn find_model(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn json(&self) -> Value {
        let visible: Vec<&ModelEntry> = self.visible_models();
        json!({
            "agent": self.agent.as_str(),
            "source": self.source.as_str(),
            "fetched_at": self.fetched_at,
            "fetched_date": self.fetched_date,
            "stale": self.stale,
            "program_path": self.program_path,
            "warnings": self.warnings,
            "models": visible,
        })
    }

    pub fn text(&self) -> String {
        let mut header = format!("{} ({}", self.agent.as_str(), self.source.as_str());
        if let Some(date) = &self.fetched_date {
            header.push_str(&format!(", {date}"));
        }
        if self.stale {
            header.push_str(", stale");
        }
        header.push(')');
        let mut out = format!("{header}\n");
        for w in &self.warnings {
            out.push_str(&format!(
                "  warning: {}\n",
                clean_text(w, MAX_DISPLAY_LEN * 2)
            ));
        }
        let visible = self.visible_models();
        if visible.is_empty() {
            out.push_str("  (no models listed)\n");
        } else {
            for model in visible {
                let efforts = if !model.efforts_known {
                    "unknown efforts".to_owned()
                } else if model.efforts.is_empty() {
                    "no efforts".to_owned()
                } else {
                    model.efforts.join(", ")
                };
                let default = model
                    .default_effort
                    .as_deref()
                    .map(|d| format!(" [default: {d}]"))
                    .unwrap_or_default();
                let display = sanitize_display(&model.display_name, &model.id);
                if display == model.id {
                    out.push_str(&format!("  {}: {efforts}{default}\n", model.id));
                } else {
                    out.push_str(&format!("  {} ({display}): {efforts}{default}\n", model.id));
                }
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct Env {
    pub path: Option<OsString>,
    /// Folder containing one cache file per agent (`agent-catalog-<agent>.json`).
    pub cache_dir: Option<PathBuf>,
    pub auth_source: Option<String>,
    pub claude_program: Option<PathBuf>,
    pub timeout: Duration,
    pub ttl: Duration,
    pub now: u64,
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Env {
    pub fn current() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            path: std::env::var_os("PATH"),
            cache_dir: crate::restart_window::data_dir(),
            auth_source: std::env::var(var!("AUTH_SOURCE")).ok(),
            claude_program: std::env::var_os(var!("CLAUDE"))
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            timeout: DEFAULT_TIMEOUT,
            ttl: DEFAULT_TTL,
            now,
            extra_env: Vec::new(),
        }
    }
}

/// Returns the per-agent cache file path inside `cache_dir`.
pub fn cache_file_path(cache_dir: &Path, agent: AgentKind) -> PathBuf {
    cache_dir.join(format!("agent-catalog-{}.json", agent.as_str()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validation {
    pub agent: AgentKind,
    pub model_verified: bool,
    pub effort_verified: bool,
    pub warnings: Vec<String>,
}

/// Formats a Unix timestamp in seconds as a UTC date string (`YYYY-MM-DD`).
pub fn format_utc_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Resolves an agent executable using the existing rules: `claude` with a
/// non-native auth source uses `claude_program` when set (checking it directly
/// when it contains `/`, or searching `PATH` for a bare name, without falling
/// back to a different `claude`), otherwise searches `PATH` for `agent_name`.
pub fn lookup_program(
    agent_name: &str,
    path: Option<&OsStr>,
    auth_source: Option<&str>,
    claude_program: Option<&Path>,
) -> Option<PathBuf> {
    let own = auth_source.is_some_and(|source| source != "native");
    if agent_name == "claude" && own {
        if let Some(program) = claude_program.filter(|p| !p.as_os_str().is_empty()) {
            if program.as_os_str().as_bytes().contains(&b'/') {
                return is_executable(program).then(|| program.to_path_buf());
            }
            let path = path?;
            return std::env::split_paths(path)
                .map(|dir| dir.join(program))
                .find(|candidate| is_executable(candidate));
        }
    }
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(agent_name))
        .find(|candidate| is_executable(candidate))
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.chars().count() <= MAX_NAME_LEN
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_effort_token(effort: &str) -> bool {
    !effort.is_empty()
        && effort.len() <= MAX_NAME_LEN
        && effort.bytes().all(|b| b.is_ascii_lowercase())
}

fn clean_text(raw: &str, max_len: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_display(raw: &str, fallback: &str) -> String {
    let cleaned = clean_text(raw, MAX_DISPLAY_LEN);
    if cleaned.is_empty() {
        clean_text(fallback, MAX_DISPLAY_LEN)
    } else {
        cleaned
    }
}

fn strip_effort_suffix(display: &str, effort: &str) -> String {
    let trimmed = display.trim();
    if let Some(open) = trimmed.rfind(" (") {
        if let Some(inner) = trimmed[open + 2..].strip_suffix(')') {
            if inner.eq_ignore_ascii_case(effort) {
                return trimmed[..open].trim().to_owned();
            }
        }
    }
    trimmed.to_owned()
}

fn sort_known_efforts(efforts: &mut [String]) {
    let rank = |e: &str| {
        crate::effort::LEVELS
            .iter()
            .position(|known| *known == e)
            .unwrap_or(crate::effort::LEVELS.len())
    };
    efforts.sort_by_key(|e| rank(e));
}

/// Splits an `agy` model name on its final `-` when the suffix is one of the
/// known effort levels (`crate::effort::LEVELS`). Otherwise keeps it as-is.
pub fn split_agy_model(raw: &str) -> (&str, Option<&'static str>) {
    if let Some((base, suffix)) = raw.rsplit_once('-') {
        if !base.is_empty() {
            if let Some(level) = crate::effort::level(suffix) {
                return (base, Some(level));
            }
        }
    }
    (raw, None)
}

/// Parses tab-separated output from `agy models`. Lines without a tab are skipped.
pub fn parse_agy_models(output: &str) -> Result<Vec<ModelEntry>, String> {
    let mut models: Vec<ModelEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        let Some((id, rest)) = line.split_once('\t') else {
            continue;
        };
        let raw_id = id.trim();
        let raw_display = rest.split('\t').next().unwrap_or("").trim();
        if is_agy_header(raw_id, raw_display) || !valid_model_id(raw_id) {
            continue;
        }
        let (base, effort) = split_agy_model(raw_id);
        if !valid_model_id(base) {
            continue;
        }
        let cleaned_display = if let Some(eff) = effort {
            let stripped = strip_effort_suffix(raw_display, eff);
            sanitize_display(&stripped, base)
        } else {
            sanitize_display(raw_display, base)
        };

        if let Some(&pos) = index.get(base) {
            let entry = &mut models[pos];
            if let Some(eff) = effort {
                entry.efforts_known = true;
                if entry.efforts.len() < MAX_EFFORTS && !entry.efforts.iter().any(|e| e == eff) {
                    entry.efforts.push(eff.to_owned());
                    sort_known_efforts(&mut entry.efforts);
                }
            }
            if entry.display_name == entry.id && cleaned_display != base {
                entry.display_name = cleaned_display;
            }
        } else if models.len() < MAX_MODELS {
            let (efforts, efforts_known) = match effort {
                Some(eff) => (vec![eff.to_owned()], true),
                None => (Vec::new(), false),
            };
            let pos = models.len();
            index.insert(base.to_owned(), pos);
            models.push(ModelEntry {
                id: base.to_owned(),
                display_name: cleaned_display,
                efforts,
                default_effort: None,
                hidden: false,
                efforts_known,
            });
        }
    }

    if models.is_empty() {
        return Err("agy models returned no valid models.".into());
    }
    Ok(models)
}

fn is_agy_header(id: &str, display: &str) -> bool {
    let lower_id = id.to_ascii_lowercase();
    let lower_display = display.to_ascii_lowercase();
    matches!(lower_id.as_str(), "model" | "id" | "name")
        && (lower_display.contains("display") || lower_display.contains("name"))
}

/// Parses JSON output from `codex debug models`. Tolerates missing, extra, and
/// wrongly typed fields without panicking. Wrong-typed or all-invalid effort
/// lists are marked unknown (`efforts_known: false`).
pub fn parse_codex_models(output: &str) -> Result<Vec<ModelEntry>, String> {
    let root: Value = serde_json::from_str(output)
        .map_err(|err| format!("codex debug models returned invalid JSON: {err}"))?;
    let Some(items) = root.get("models").and_then(Value::as_array) else {
        return Err("codex debug models JSON missing 'models' array.".into());
    };

    let mut models: Vec<ModelEntry> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();

    for item in items {
        if models.len() >= MAX_MODELS {
            break;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(slug) = obj.get("slug").and_then(Value::as_str) else {
            continue;
        };
        if !valid_model_id(slug) || seen.contains_key(slug) {
            continue;
        }
        let display_name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(|raw| sanitize_display(raw, slug))
            .unwrap_or_else(|| slug.to_owned());
        let hidden = obj
            .get("visibility")
            .and_then(Value::as_str)
            .is_some_and(|v| v == "hide");

        let (efforts, efforts_known) = match obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
        {
            Some(levels) => {
                let mut list = Vec::new();
                for level in levels {
                    if list.len() >= MAX_EFFORTS {
                        break;
                    }
                    let Some(effort) = level
                        .as_object()
                        .and_then(|o| o.get("effort"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    if valid_effort_token(effort) && !list.iter().any(|e| e == effort) {
                        list.push(effort.to_owned());
                    }
                }
                if !levels.is_empty() && list.is_empty() {
                    (Vec::new(), false)
                } else {
                    (list, true)
                }
            }
            None => (Vec::new(), false),
        };

        let default_effort = obj
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .filter(|e| valid_effort_token(e))
            .map(str::to_owned);

        seen.insert(slug.to_owned(), ());
        models.push(ModelEntry {
            id: slug.to_owned(),
            display_name,
            efforts,
            default_effort,
            hidden,
            efforts_known,
        });
    }

    if models.is_empty() {
        return Err("codex debug models returned no valid models.".into());
    }
    Ok(models)
}

fn claude_builtin_catalog() -> AgentCatalog {
    let efforts: Vec<String> = crate::effort::LEVELS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let models = CLAUDE_BUILTIN_MODELS
        .into_iter()
        .map(|alias| ModelEntry {
            id: alias.to_owned(),
            display_name: alias.to_owned(),
            efforts: efforts.clone(),
            default_effort: None,
            hidden: false,
            efforts_known: true,
        })
        .collect();
    AgentCatalog {
        agent: AgentKind::Claude,
        source: CatalogSource::Builtin,
        fetched_at: None,
        fetched_date: None,
        stale: false,
        warnings: Vec::new(),
        program_path: None,
        models,
    }
}

fn codex_home_for(env: &Env) -> Option<String> {
    env.extra_env
        .iter()
        .rev()
        .find(|(k, _)| k == "CODEX_HOME")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var_os("CODEX_HOME"))
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned())
}

fn program_meta(agent: AgentKind, env: &Env) -> (Option<PathBuf>, Option<String>, Option<u64>) {
    let path = lookup_program(
        agent.as_str(),
        env.path.as_deref(),
        env.auth_source.as_deref(),
        env.claude_program.as_deref(),
    );
    let mtime_ns = path.as_deref().and_then(|p| {
        fs::metadata(p)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
    });
    let path_str = path.as_deref().map(|p| p.to_string_lossy().into_owned());
    (path, path_str, mtime_ns)
}

fn read_cache_file(cache_dir: Option<&Path>, agent: AgentKind) -> Option<CachedFile> {
    let path = cache_file_path(cache_dir?, agent);
    let bytes = fs::read(path).ok()?;
    let mut file: CachedFile = serde_json::from_slice(&bytes).ok()?;
    if file.version != CACHE_VERSION {
        return None;
    }
    file.models = file
        .models
        .into_iter()
        .filter(|m| valid_model_id(&m.id))
        .take(MAX_MODELS)
        .map(|mut m| {
            m.display_name = sanitize_display(&m.display_name, &m.id);
            m.efforts.retain(|e| valid_effort_token(e));
            m.efforts.truncate(MAX_EFFORTS);
            m.default_effort = m.default_effort.filter(|e| valid_effort_token(e));
            m
        })
        .collect();
    if file.models.is_empty() {
        return None;
    }
    Some(file)
}

fn write_cache_file(cache_dir: Option<&Path>, agent: AgentKind, entry: &CachedFile) {
    let Some(dir) = cache_dir else {
        return;
    };
    let path = cache_file_path(dir, agent);
    let Ok(bytes) = serde_json::to_vec_pretty(entry) else {
        return;
    };
    let _ = write_atomic_0600(&path, &bytes);
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or(Path::new("."));
    if !parent.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("agent-catalog.json");
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return write_res;
    }
    let _ = File::open(parent).and_then(|dir| dir.sync_all());
    Ok(())
}

type FlightKey = (
    String,
    Option<PathBuf>,
    Option<OsString>,
    Option<String>,
    Vec<(OsString, OsString)>,
);

enum FlightState {
    Running,
    Finished(Result<(Vec<ModelEntry>, Option<String>), String>),
}

struct Flight {
    state: Mutex<FlightState>,
    done: Condvar,
}

fn flights() -> &'static Mutex<HashMap<FlightKey, Arc<Flight>>> {
    static FLIGHTS: OnceLock<Mutex<HashMap<FlightKey, Arc<Flight>>>> = OnceLock::new();
    FLIGHTS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FlightGuard {
    key: FlightKey,
    flight: Arc<Flight>,
    finished: bool,
}

impl FlightGuard {
    fn complete(mut self, result: Result<(Vec<ModelEntry>, Option<String>), String>) {
        self.finished = true;
        {
            let mut map = flights().lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
        let mut state = self.flight.state.lock().unwrap_or_else(|e| e.into_inner());
        *state = FlightState::Finished(result);
        self.flight.done.notify_all();
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut map = flights().lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&self.key);
            }
            let mut state = self.flight.state.lock().unwrap_or_else(|e| e.into_inner());
            *state = FlightState::Finished(Err("catalog query aborted.".into()));
            self.flight.done.notify_all();
        }
    }
}

fn query_live_dedup(
    agent: AgentKind,
    env: &Env,
    program: Option<&Path>,
    codex_home: Option<&str>,
) -> Result<(Vec<ModelEntry>, Option<String>), String> {
    let key: FlightKey = (
        agent.as_str().to_owned(),
        env.cache_dir.clone(),
        env.path.clone(),
        codex_home.map(str::to_owned),
        env.extra_env.clone(),
    );
    let (flight, leader) = {
        let mut map = flights().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&key) {
            (Arc::clone(existing), false)
        } else {
            let fresh = Arc::new(Flight {
                state: Mutex::new(FlightState::Running),
                done: Condvar::new(),
            });
            map.insert(key.clone(), Arc::clone(&fresh));
            (fresh, true)
        }
    };

    if leader {
        let guard = FlightGuard {
            key,
            flight,
            finished: false,
        };
        let result = query_live(agent, env, program);
        guard.complete(result.clone());
        result
    } else {
        let mut state = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*state {
                FlightState::Running => {
                    state = flight.done.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                FlightState::Finished(result) => return result.clone(),
            }
        }
    }
}

fn query_live(
    agent: AgentKind,
    env: &Env,
    program: Option<&Path>,
) -> Result<(Vec<ModelEntry>, Option<String>), String> {
    let args: &[&str] = match agent {
        AgentKind::Claude => return Ok((claude_builtin_catalog().models, None)),
        AgentKind::Agy => &["models"],
        AgentKind::Codex => &["debug", "models"],
    };
    let Some(program) = program else {
        return Err(format!(
            "{} is not installed (not found in PATH).",
            agent.as_str()
        ));
    };
    let program_str = program.to_string_lossy().into_owned();

    let (stdout, stderr, status) = run_with_limits(program, args, env)?;
    if !status.success() {
        let raw_detail = String::from_utf8_lossy(&stderr);
        let detail = clean_text(&raw_detail, 240);
        if detail.is_empty() {
            return Err(format!(
                "{} {} exited with {status}.",
                agent.as_str(),
                args.join(" ")
            ));
        }
        return Err(format!(
            "{} {} failed: {detail}",
            agent.as_str(),
            args.join(" ")
        ));
    }

    let text = String::from_utf8_lossy(&stdout);
    let models = match agent {
        AgentKind::Claude => unreachable!(),
        AgentKind::Agy => parse_agy_models(&text)?,
        AgentKind::Codex => parse_codex_models(&text)?,
    };
    Ok((models, Some(program_str)))
}

fn kill_pgid(pgid: libc::pid_t) {
    if pgid > 0 {
        // SAFETY: negative pid targets the child's dedicated process group created via `process_group(0)`.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn kill_process_group(child: &mut Child) {
    kill_pgid(child.id() as libc::pid_t);
    let _ = child.kill();
    let _ = child.wait();
}

fn run_with_limits(
    program: &Path,
    args: &[&str],
    env: &Env,
) -> Result<(Vec<u8>, Vec<u8>, std::process::ExitStatus), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    // Strip all Rusterm tab/session variables so catalog queries never inherit them.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with(VAR_PREFIX) {
            cmd.env_remove(key);
        }
    }
    match &env.path {
        Some(path) => {
            cmd.env("PATH", path);
        }
        None => {
            cmd.env_remove("PATH");
        }
    }
    for (k, v) in &env.extra_env {
        if !k.to_string_lossy().starts_with(VAR_PREFIX) {
            cmd.env(k, v);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("cannot start {}: {err}", program.display()))?;
    let pgid = child.id() as libc::pid_t;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let overflow = Arc::new(AtomicBool::new(false));
    let overflow_out = Arc::clone(&overflow);
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let out_buf_w = Arc::clone(&out_buf);
    let err_buf_w = Arc::clone(&err_buf);
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        read_capped(stdout, MAX_OUTPUT_BYTES, Some(overflow_out), out_buf_w);
        let _ = out_tx.send(());
    });
    thread::spawn(move || {
        read_capped(stderr, MAX_STDERR_BYTES, None, err_buf_w);
        let _ = err_tx.send(());
    });

    let deadline = Instant::now() + env.timeout;
    let status = loop {
        if overflow.load(Ordering::Relaxed) {
            kill_process_group(&mut child);
            return Err(format!(
                "{} output exceeded {} bytes.",
                program.display(),
                MAX_OUTPUT_BYTES
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    return Err(format!(
                        "{} timed out after {}ms.",
                        program.display(),
                        env.timeout.as_millis().max(1)
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                kill_process_group(&mut child);
                return Err(format!("wait failed for {}: {err}", program.display()));
            }
        }
    };

    // Wait up to READER_JOIN_GRACE for pipes to reach EOF; if a background child
    // still holds a pipe open after the leader exited, kill the process group and
    // keep whatever bytes were already read.
    let reader_deadline = Instant::now() + READER_JOIN_GRACE;
    let out_done = out_rx
        .recv_timeout(reader_deadline.saturating_duration_since(Instant::now()))
        .is_ok();
    let err_done = err_rx
        .recv_timeout(reader_deadline.saturating_duration_since(Instant::now()))
        .is_ok();
    if !out_done || !err_done {
        kill_pgid(pgid);
        let kill_deadline = Instant::now() + READER_KILL_GRACE;
        let out_finished = out_done
            || out_rx
                .recv_timeout(kill_deadline.saturating_duration_since(Instant::now()))
                .is_ok();
        let _ = err_done
            || err_rx
                .recv_timeout(kill_deadline.saturating_duration_since(Instant::now()))
                .is_ok();
        if !out_finished && out_buf.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return Err(format!(
                "{} output reader timed out after process exited.",
                program.display()
            ));
        }
    }

    let out_bytes = out_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let err_bytes = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if overflow.load(Ordering::Relaxed) {
        return Err(format!(
            "{} output exceeded {} bytes.",
            program.display(),
            MAX_OUTPUT_BYTES
        ));
    }
    Ok((out_bytes, err_bytes, status))
}

fn read_capped(
    mut reader: impl Read,
    limit: usize,
    overflow_flag: Option<Arc<AtomicBool>>,
    out: Arc<Mutex<Vec<u8>>>,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = out.lock().unwrap_or_else(|e| e.into_inner());
                let remaining = limit.saturating_sub(buf.len());
                if n > remaining {
                    buf.extend_from_slice(&chunk[..remaining]);
                    if let Some(flag) = &overflow_flag {
                        flag.store(true, Ordering::Relaxed);
                        break;
                    }
                    // For stderr without an overflow flag, keep draining so the child doesn't block.
                } else {
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn cache_is_stale(
    entry: &CachedFile,
    agent: AgentKind,
    env: &Env,
    current_path: Option<&str>,
    current_mtime_ns: Option<u64>,
    current_codex_home: Option<&str>,
) -> bool {
    // Future timestamps are always treated as stale.
    if entry.fetched_at > env.now {
        return true;
    }
    if env.now - entry.fetched_at >= env.ttl.as_secs() {
        return true;
    }
    if current_path.is_some() && entry.program_path.as_deref() != current_path {
        return true;
    }
    if current_mtime_ns.is_some() && entry.program_mtime_ns != current_mtime_ns {
        return true;
    }
    if agent == AgentKind::Codex && entry.codex_home.as_deref() != current_codex_home {
        return true;
    }
    false
}

/// Loads the catalog for `agent`, using the fresh cache unless `refresh` is
/// `true`, and falling back to any cached entry with its date warning on error.
pub fn load(agent: AgentKind, env: &Env, refresh: bool) -> AgentCatalog {
    if agent == AgentKind::Claude {
        return claude_builtin_catalog();
    }

    let (program, program_path, program_mtime_ns) = program_meta(agent, env);
    let codex_home = (agent == AgentKind::Codex)
        .then(|| codex_home_for(env))
        .flatten();
    let cached = read_cache_file(env.cache_dir.as_deref(), agent);

    if !refresh {
        if let Some(entry) = &cached {
            if !cache_is_stale(
                entry,
                agent,
                env,
                program_path.as_deref(),
                program_mtime_ns,
                codex_home.as_deref(),
            ) {
                return AgentCatalog {
                    agent,
                    source: CatalogSource::Cache,
                    fetched_at: Some(entry.fetched_at),
                    fetched_date: Some(format_utc_date(entry.fetched_at)),
                    stale: false,
                    warnings: Vec::new(),
                    program_path: entry.program_path.clone(),
                    models: entry.models.clone(),
                };
            }
        }
    }

    match query_live_dedup(agent, env, program.as_deref(), codex_home.as_deref()) {
        Ok((models, resolved_program)) => {
            let entry = CachedFile {
                version: CACHE_VERSION,
                fetched_at: env.now,
                program_path: resolved_program.clone(),
                program_mtime_ns,
                codex_home,
                models: models.clone(),
            };
            write_cache_file(env.cache_dir.as_deref(), agent, &entry);
            AgentCatalog {
                agent,
                source: CatalogSource::Live,
                fetched_at: Some(env.now),
                fetched_date: Some(format_utc_date(env.now)),
                stale: false,
                warnings: Vec::new(),
                program_path: resolved_program,
                models,
            }
        }
        Err(why) => {
            if let Some(entry) = cached {
                let date = format_utc_date(entry.fetched_at);
                let stale = cache_is_stale(
                    &entry,
                    agent,
                    env,
                    program_path.as_deref(),
                    program_mtime_ns,
                    codex_home.as_deref(),
                );
                AgentCatalog {
                    agent,
                    source: CatalogSource::Cache,
                    fetched_at: Some(entry.fetched_at),
                    fetched_date: Some(date.clone()),
                    stale,
                    warnings: vec![format!(
                        "could not refresh {} models ({why}); using cached list from {date}.",
                        agent.as_str()
                    )],
                    program_path: entry.program_path,
                    models: entry.models,
                }
            } else {
                AgentCatalog {
                    agent,
                    source: CatalogSource::Unavailable,
                    fetched_at: None,
                    fetched_date: None,
                    stale: false,
                    warnings: vec![format!(
                        "{} model list unavailable ({why}).",
                        agent.as_str()
                    )],
                    program_path,
                    models: Vec::new(),
                }
            }
        }
    }
}

fn check_effort_syntax(agent: AgentKind, effort: &str) -> Result<(), String> {
    match agent {
        AgentKind::Claude | AgentKind::Agy => {
            if crate::effort::level(effort).is_none() {
                let levels = crate::effort::LEVELS.join(", ");
                return Err(format!(
                    "{effort:?} is not an effort. Give one of: {levels}."
                ));
            }
            Ok(())
        }
        AgentKind::Codex => {
            if !valid_effort_token(effort) {
                return Err(format!(
                    "{effort:?} is not a valid effort for codex (use lowercase ASCII letters only)."
                ));
            }
            Ok(())
        }
    }
}

/// Checks effort syntax that must hold for every supported agent (lowercase
/// ASCII letters only) before the concrete agent is resolved from a Profile.
pub fn check_effort_syntax_any(effort: &str) -> Result<(), String> {
    if !valid_effort_token(effort) {
        return Err(format!(
            "{effort:?} is not a valid effort (use lowercase ASCII letters only)."
        ));
    }
    Ok(())
}

/// Checks model name syntax without needing an agent name or catalog query.
pub fn check_model_syntax(model: &str) -> Result<(), String> {
    if !valid_model_id(model) {
        return Err(format!("{model:?} is not a valid model."));
    }
    Ok(())
}

/// Checks `(agent, model, effort)` syntax without loading catalogs or running
/// any subprocess. Used both before catalog lookup and on synchronous RPC paths.
pub fn check_syntax(
    agent_name: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<AgentKind, String> {
    let agent = AgentKind::parse(agent_name).ok_or_else(|| {
        format!(
            "unknown agent {agent_name:?}. Supported: {}.",
            AgentKind::ALL.map(AgentKind::as_str).join(", ")
        )
    })?;
    if let Some(m) = model {
        check_model_syntax(m)?;
    }
    if let Some(e) = effort {
        check_effort_syntax(agent, e)?;
    }
    Ok(agent)
}

/// Validates `(agent, model, effort)`. Without `effort`, only checks the model
/// name syntax and never invokes any agent binary.
pub fn validate(
    agent_name: &str,
    model: Option<&str>,
    effort: Option<&str>,
    env: &Env,
) -> Result<Validation, String> {
    let agent = check_syntax(agent_name, model, effort)?;
    let Some(e) = effort else {
        return Ok(Validation {
            agent,
            model_verified: false,
            effort_verified: true,
            warnings: Vec::new(),
        });
    };
    let catalog = load(agent, env, false);
    validate_against(&catalog, model, Some(e))
}

/// Pure validation of `(model, effort)` against an already loaded catalog.
///
/// One rule applies to all agents and efforts:
/// - Refuse an effort only when a fresh catalog knows the model and its
///   supported efforts do not include the requested effort.
/// - Stale lists, unavailable lists, unlisted models, unknown model efforts, or
///   an effort without a model are allowed with a `"not verified"` warning.
pub fn validate_against(
    catalog: &AgentCatalog,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Validation, String> {
    let agent = catalog.agent;
    if let Some(m) = model {
        if !valid_model_id(m) {
            return Err(format!("{m:?} is not a valid model."));
        }
    }
    let Some(e) = effort else {
        let model_verified = model.is_some_and(|m| catalog.find_model(m).is_some());
        return Ok(Validation {
            agent,
            model_verified,
            effort_verified: true,
            warnings: Vec::new(),
        });
    };
    check_effort_syntax(agent, e)?;

    let mut warnings = catalog.warnings.clone();
    let Some(m) = model else {
        warnings.push(format!(
            "effort {e:?} for {} without --model is not verified.",
            agent.as_str()
        ));
        return Ok(Validation {
            agent,
            model_verified: false,
            effort_verified: false,
            warnings,
        });
    };

    let fresh = !catalog.stale && catalog.source != CatalogSource::Unavailable;
    let asked = catalog.program_path.as_deref().unwrap_or(agent.as_str());

    match catalog.find_model(m) {
        Some(entry) if entry.efforts_known => {
            if entry.efforts.iter().any(|supported| supported == e) {
                return Ok(Validation {
                    agent,
                    model_verified: true,
                    effort_verified: true,
                    warnings,
                });
            }
            if fresh {
                let supported = if entry.efforts.is_empty() {
                    "none".to_owned()
                } else {
                    entry.efforts.join(", ")
                };
                return Err(format!(
                    "effort {e:?} is not supported for {} model {m:?} ({asked}) (supported: {supported}).",
                    agent.as_str()
                ));
            }
            warnings.push(format!(
                "effort {e:?} for {} model {m:?} is not verified (cached list is stale).",
                agent.as_str()
            ));
            Ok(Validation {
                agent,
                model_verified: true,
                effort_verified: false,
                warnings,
            })
        }
        Some(_) => {
            warnings.push(format!(
                "effort {e:?} for {} model {m:?} is not verified (supported efforts unknown).",
                agent.as_str()
            ));
            Ok(Validation {
                agent,
                model_verified: true,
                effort_verified: false,
                warnings,
            })
        }
        None => {
            warnings.push(format!(
                "model {m:?} and effort {e:?} for {} are not verified.",
                agent.as_str()
            ));
            Ok(Validation {
                agent,
                model_verified: false,
                effort_verified: false,
                warnings,
            })
        }
    }
}
