//! Agent model and reasoning-effort catalog (#516, part of #517).
//!
//! Queries `agy models` and `codex debug models`, keeps a small built-in list
//! for `claude` (which has no list command), caches the last successful result
//! on disk with mode `0600` for offline use, and validates `(agent, model,
//! effort)` selections without silently substituting values.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
pub const CACHE_FILE: &str = "agent-catalog.json";
const CACHE_VERSION: u32 = 1;
const CLAUDE_BUILTIN_MODELS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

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
pub struct CachedCatalog {
    pub fetched_at: u64,
    pub models: Vec<ModelEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CatalogFile {
    version: u32,
    #[serde(default)]
    agents: BTreeMap<String, CachedCatalog>,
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
            out.push_str(&format!("  warning: {w}\n"));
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
                if model.display_name == model.id {
                    out.push_str(&format!("  {}: {efforts}{default}\n", model.id));
                } else {
                    out.push_str(&format!(
                        "  {} ({}): {efforts}{default}\n",
                        model.id, model.display_name
                    ));
                }
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct Env {
    pub path: Option<OsString>,
    pub cache_path: Option<PathBuf>,
    pub auth_source: Option<String>,
    pub claude_program: Option<PathBuf>,
    pub timeout: Duration,
    pub ttl: Duration,
    pub now: u64,
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Env {
    pub fn current() -> Self {
        let cache_path = crate::restart_window::data_dir().map(|dir| dir.join(CACHE_FILE));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            path: std::env::var_os("PATH"),
            cache_path,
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

/// Resolves an agent executable using the existing rules: `claude` with a
/// non-native auth source uses `claude_program` when set, otherwise `PATH`.
pub fn lookup_program(
    agent_name: &str,
    path: Option<&OsStr>,
    auth_source: Option<&str>,
    claude_program: Option<&Path>,
) -> Option<PathBuf> {
    let own = auth_source.is_some_and(|source| source != "native");
    if agent_name == "claude" && own {
        if let Some(program) = claude_program.filter(|p| !p.as_os_str().is_empty()) {
            return Some(program.to_path_buf());
        }
    }
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(agent_name))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.chars().count() <= MAX_NAME_LEN
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_effort_token(effort: &str) -> bool {
    !effort.is_empty()
        && !effort.starts_with('-')
        && effort.chars().count() <= MAX_NAME_LEN
        && effort
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn sanitize_display(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_DISPLAY_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.chars().take(MAX_DISPLAY_LEN).collect()
    } else {
        trimmed.to_owned()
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

/// Parses tab-separated output from `agy models`.
pub fn parse_agy_models(output: &str) -> Result<Vec<ModelEntry>, String> {
    let mut models: Vec<ModelEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let (raw_id, raw_display) = match line.split_once('\t') {
            Some((id, rest)) => {
                let display = rest.split('\t').next().unwrap_or("");
                (id.trim(), display.trim())
            }
            None if !line.trim().chars().any(char::is_whitespace) => (line.trim(), ""),
            None => continue,
        };
        if is_agy_header(raw_id, raw_display) {
            continue;
        }
        if !valid_model_id(raw_id) {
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
/// wrongly typed fields without panicking.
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
                (list, true)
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
        models,
    }
}

fn cache_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn read_cache_entry(cache_path: Option<&Path>, agent: AgentKind) -> Option<CachedCatalog> {
    let path = cache_path?;
    let bytes = fs::read(path).ok()?;
    let file: CatalogFile = serde_json::from_slice(&bytes).ok()?;
    if file.version != CACHE_VERSION {
        return None;
    }
    let entry = file.agents.get(agent.as_str())?;
    let models: Vec<ModelEntry> = entry
        .models
        .iter()
        .filter(|m| valid_model_id(&m.id))
        .take(MAX_MODELS)
        .cloned()
        .collect();
    if models.is_empty() {
        return None;
    }
    Some(CachedCatalog {
        fetched_at: entry.fetched_at,
        models,
    })
}

fn write_cache_entry(cache_path: Option<&Path>, agent: AgentKind, entry: CachedCatalog) {
    let Some(path) = cache_path else {
        return;
    };
    let _guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut file = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CatalogFile>(&bytes).ok())
        .filter(|f| f.version == CACHE_VERSION)
        .unwrap_or(CatalogFile {
            version: CACHE_VERSION,
            agents: BTreeMap::new(),
        });
    file.agents.insert(agent.as_str().to_owned(), entry);
    let Ok(bytes) = serde_json::to_vec_pretty(&file) else {
        return;
    };
    let _ = write_atomic_0600(path, &bytes);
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
        .unwrap_or(CACHE_FILE);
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
    Vec<(OsString, OsString)>,
);

enum FlightState {
    Running,
    Finished(Result<Vec<ModelEntry>, String>),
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
    fn complete(mut self, result: Result<Vec<ModelEntry>, String>) {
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

fn query_live_dedup(agent: AgentKind, env: &Env) -> Result<Vec<ModelEntry>, String> {
    let key: FlightKey = (
        agent.as_str().to_owned(),
        env.cache_path.clone(),
        env.path.clone(),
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
        let result = query_live(agent, env);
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

fn query_live(agent: AgentKind, env: &Env) -> Result<Vec<ModelEntry>, String> {
    let args: &[&str] = match agent {
        AgentKind::Claude => return Ok(claude_builtin_catalog().models),
        AgentKind::Agy => &["models"],
        AgentKind::Codex => &["debug", "models"],
    };
    let program = lookup_program(
        agent.as_str(),
        env.path.as_deref(),
        env.auth_source.as_deref(),
        env.claude_program.as_deref(),
    )
    .ok_or_else(|| format!("{} is not installed (not found in PATH).", agent.as_str()))?;

    let (stdout, stderr, status) = run_with_limits(&program, args, env)?;
    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr).trim().to_owned();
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
    match agent {
        AgentKind::Claude => unreachable!(),
        AgentKind::Agy => parse_agy_models(&text),
        AgentKind::Codex => parse_codex_models(&text),
    }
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
        .stderr(Stdio::piped());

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
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let overflow = Arc::new(AtomicBool::new(false));
    let overflow_out = Arc::clone(&overflow);
    let out_handle =
        thread::spawn(move || read_capped(stdout, MAX_OUTPUT_BYTES, Some(overflow_out)));
    let err_handle = thread::spawn(move || read_capped(stderr, MAX_STDERR_BYTES, None));

    let deadline = Instant::now() + env.timeout;
    let status = loop {
        if overflow.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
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
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(format!(
                        "{} timed out after {}s.",
                        program.display(),
                        env.timeout.as_secs().max(1)
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("wait failed for {}: {err}", program.display()));
            }
        }
    };

    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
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
) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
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
    buf
}

/// Loads the catalog for `agent`, using the fresh cache unless `refresh` is
/// `true`, and falling back to any cached entry with its date warning on error.
pub fn load(agent: AgentKind, env: &Env, refresh: bool) -> AgentCatalog {
    if agent == AgentKind::Claude {
        return claude_builtin_catalog();
    }

    let cached = read_cache_entry(env.cache_path.as_deref(), agent);
    if !refresh {
        if let Some(entry) = &cached {
            let age = env.now.saturating_sub(entry.fetched_at);
            if age < env.ttl.as_secs() {
                return AgentCatalog {
                    agent,
                    source: CatalogSource::Cache,
                    fetched_at: Some(entry.fetched_at),
                    fetched_date: Some(format_utc_date(entry.fetched_at)),
                    stale: false,
                    warnings: Vec::new(),
                    models: entry.models.clone(),
                };
            }
        }
    }

    match query_live_dedup(agent, env) {
        Ok(models) => {
            let entry = CachedCatalog {
                fetched_at: env.now,
                models: models.clone(),
            };
            write_cache_entry(env.cache_path.as_deref(), agent, entry);
            AgentCatalog {
                agent,
                source: CatalogSource::Live,
                fetched_at: Some(env.now),
                fetched_date: Some(format_utc_date(env.now)),
                stale: false,
                warnings: Vec::new(),
                models,
            }
        }
        Err(why) => {
            if let Some(entry) = cached {
                let date = format_utc_date(entry.fetched_at);
                let stale = env.now.saturating_sub(entry.fetched_at) >= env.ttl.as_secs();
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
                    models: Vec::new(),
                }
            }
        }
    }
}

/// Validates `(agent, model, effort)` against the agent's catalog (loaded from
/// cache or queried live).
pub fn validate(
    agent_name: &str,
    model: Option<&str>,
    effort: Option<&str>,
    env: &Env,
) -> Result<Validation, String> {
    let agent = AgentKind::parse(agent_name).ok_or_else(|| {
        format!(
            "unknown agent {agent_name:?}. Supported: {}.",
            AgentKind::ALL.map(AgentKind::as_str).join(", ")
        )
    })?;
    if let Some(m) = model {
        if !valid_model_id(m) {
            return Err(format!("{m:?} is not a valid model."));
        }
    }
    if let Some(e) = effort {
        if !valid_effort_token(e) {
            return Err(format!("{e:?} is not a valid effort."));
        }
    }
    if agent == AgentKind::Codex && effort == Some("persistent") && model.is_none() {
        return Err(
            "effort \"persistent\" requires --model to confirm the codex model supports it.".into(),
        );
    }
    if model.is_none() && effort.is_none() {
        return Ok(Validation {
            agent,
            model_verified: true,
            effort_verified: true,
            warnings: Vec::new(),
        });
    }
    let catalog = load(agent, env, false);
    validate_against(&catalog, model, effort)
}

/// Pure validation of `(model, effort)` against an already loaded catalog.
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
    if let Some(e) = effort {
        if !valid_effort_token(e) {
            return Err(format!("{e:?} is not a valid effort."));
        }
    }

    let mut warnings = catalog.warnings.clone();
    if agent == AgentKind::Codex && effort == Some("persistent") {
        let Some(m) = model else {
            return Err(
                "effort \"persistent\" requires --model to confirm the codex model supports it."
                    .into(),
            );
        };
        let Some(entry) = catalog.find_model(m) else {
            let reason = if catalog.source == CatalogSource::Unavailable {
                " (codex catalog is unavailable)"
            } else {
                " (model not found in codex catalog)"
            };
            return Err(format!(
                "effort \"persistent\" is only allowed when the codex catalog reports model {m:?} supports it{reason}."
            ));
        };
        if !entry.efforts_known || !entry.efforts.iter().any(|e| e == "persistent") {
            let supported = if !entry.efforts_known {
                "unknown".to_owned()
            } else if entry.efforts.is_empty() {
                "none".to_owned()
            } else {
                entry.efforts.join(", ")
            };
            return Err(format!(
                "effort \"persistent\" is not supported for codex model {m:?} (supported: {supported})."
            ));
        }
    }

    let Some(m) = model else {
        if let Some(e) = effort {
            if crate::effort::level(e).is_none() {
                let levels = crate::effort::LEVELS.join(", ");
                return Err(format!("{e:?} is not an effort. Give one of: {levels}."));
            }
        }
        return Ok(Validation {
            agent,
            model_verified: true,
            effort_verified: effort.is_some(),
            warnings,
        });
    };

    match catalog.find_model(m) {
        Some(entry) => {
            if let Some(e) = effort {
                if entry.efforts_known {
                    if !entry.efforts.iter().any(|supported| supported == e) {
                        let supported = if entry.efforts.is_empty() {
                            "none".to_owned()
                        } else {
                            entry.efforts.join(", ")
                        };
                        return Err(format!(
                            "effort {e:?} is not supported for {} model {m:?} (supported: {supported}).",
                            agent.as_str()
                        ));
                    }
                    return Ok(Validation {
                        agent,
                        model_verified: true,
                        effort_verified: true,
                        warnings,
                    });
                }
                // Known model whose supported efforts are not specified by the source.
                if matches!(agent, AgentKind::Claude | AgentKind::Agy)
                    && crate::effort::level(e).is_none()
                {
                    let levels = crate::effort::LEVELS.join(", ");
                    return Err(format!("{e:?} is not an effort. Give one of: {levels}."));
                }
                warnings.push(format!(
                    "effort {e:?} for {} model {m:?} could not be verified from the catalog (unverified).",
                    agent.as_str()
                ));
                return Ok(Validation {
                    agent,
                    model_verified: true,
                    effort_verified: false,
                    warnings,
                });
            }
            Ok(Validation {
                agent,
                model_verified: true,
                effort_verified: true,
                warnings,
            })
        }
        None => {
            warnings.push(format!(
                "model {m:?} is not in the {} catalog (unverified).",
                agent.as_str()
            ));
            if let Some(e) = effort {
                if matches!(agent, AgentKind::Claude | AgentKind::Agy)
                    && crate::effort::level(e).is_none()
                {
                    let levels = crate::effort::LEVELS.join(", ");
                    return Err(format!("{e:?} is not an effort. Give one of: {levels}."));
                }
                warnings.push(format!(
                    "effort {e:?} for {} model {m:?} is unverified.",
                    agent.as_str()
                ));
                return Ok(Validation {
                    agent,
                    model_verified: false,
                    effort_verified: false,
                    warnings,
                });
            }
            Ok(Validation {
                agent,
                model_verified: false,
                effort_verified: true,
                warnings,
            })
        }
    }
}
