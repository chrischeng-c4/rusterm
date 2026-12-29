//! Production read-only OS evidence adapter for live `conversation_id` resolution (#507).
//!
//! Resolves the single trusted active `conversation_id` for a verified
//! foreground `(PGID, leader_born_us)` on demand only (zero background scanning
//! when a tab has no loops). Never scans personal directories, unrelated `argv`,
//! environment variables, or transcript bodies.

use std::sync::Arc;

use super::JobIdentity;

/// Minimal read-only process descriptor needed to verify a foreground agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub born_us: u64,
    pub name: String,
    pub is_foreground: bool,
    pub has_no_daemon_flag: bool,
    pub is_shared_server: bool,
}

/// Minimal Claude Code PID metadata read from `sessions/<pid>.json`
/// (never includes transcript or conversation body text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePidMeta {
    pub pid: u32,
    pub started_at_ms: u64,
    pub session_id: String,
    pub is_background: bool,
    pub is_headless: bool,
    pub is_spare: bool,
}

/// Minimal read-only OS evidence query boundary.
///
/// Production code supplies targeted per-PGID/per-PID read-only queries on
/// demand only when a tab actually has a loop; tests supply 100% synthetic data.
pub trait OsEvidenceQuery: Send + Sync {
    /// Lists processes belonging to foreground process group `pgid`.
    fn list_processes(&self, pgid: u32) -> Vec<OsProcessEntry>;

    /// Lists open file paths/names for `pid` (names only; never reads file bodies).
    fn open_file_names(&self, pid: u32) -> Option<Vec<String>>;

    /// Reads minimal Claude `sessions/<pid>.json` metadata for `pid`.
    fn read_claude_pid_meta(&self, pid: u32) -> Option<ClaudePidMeta>;
}

/// Production adapter mapping minimal OS evidence to the single trusted active
/// `conversation_id` for a live foreground `(PGID, leader_born_us)`.
#[derive(Clone)]
pub struct OsConversationAdapter {
    query: Arc<dyn OsEvidenceQuery>,
}

impl OsConversationAdapter {
    pub fn new(query: Arc<dyn OsEvidenceQuery>) -> Self {
        Self { query }
    }

    /// Freshly resolves the single trusted active conversation ID for `live_job`.
    /// Fails closed (`None`) on any ambiguity, mismatch, shared server, missing
    /// metadata, or unsupported agent mode. Never caches across calls.
    pub fn resolve_for_job(&self, live_job: JobIdentity, app_hint: Option<&str>) -> Option<String> {
        let procs = self.query.list_processes(live_job.job_id);
        let mut found: Vec<String> = Vec::new();

        for proc in &procs {
            if proc.pgid != live_job.job_id
                || proc.born_us != live_job.generation
                || !proc.is_foreground
                || proc.is_shared_server
            {
                continue;
            }
            if let Some(id) = self.resolve_process(proc, app_hint) {
                found.push(id);
            }
        }

        found.sort_unstable();
        found.dedup();
        if found.len() == 1 {
            found.pop()
        } else {
            None
        }
    }

    fn resolve_process(&self, proc: &OsProcessEntry, app_hint: Option<&str>) -> Option<String> {
        match app_hint {
            Some("antigravity") => {
                if proc.name != "agy" && proc.name != "antigravity" {
                    return None;
                }
                let files = self.query.open_file_names(proc.pid)?;
                single_lock_id(&files, "presence")
            }
            Some("codex") => {
                if proc.name != "codex" || !proc.has_no_daemon_flag {
                    return None;
                }
                let files = self.query.open_file_names(proc.pid)?;
                single_lock_id(&files, "thread-writer-locks")
            }
            Some("claude-code") => {
                if proc.name != "claude" && proc.name != "node" {
                    return None;
                }
                self.resolve_claude_meta(proc.pid)
            }
            Some(_) => None,
            None => match proc.name.as_str() {
                "agy" | "antigravity" => {
                    let files = self.query.open_file_names(proc.pid)?;
                    single_lock_id(&files, "presence")
                }
                "codex" => {
                    if !proc.has_no_daemon_flag {
                        return None;
                    }
                    let files = self.query.open_file_names(proc.pid)?;
                    single_lock_id(&files, "thread-writer-locks")
                }
                "claude" => self.resolve_claude_meta(proc.pid),
                _ => None,
            },
        }
    }

    fn resolve_claude_meta(&self, pid: u32) -> Option<String> {
        let meta = self.query.read_claude_pid_meta(pid)?;
        if meta.pid != pid || meta.is_background || meta.is_headless || meta.is_spare {
            return None;
        }
        let id = meta.session_id.trim();
        if id.is_empty() {
            return None;
        }
        Some(id.to_owned())
    }
}

fn single_lock_id(paths: &[String], parent_dir_name: &str) -> Option<String> {
    let mut ids: Vec<&str> = paths
        .iter()
        .filter_map(|raw| {
            let path = std::path::Path::new(raw);
            let parent_name = path.parent()?.file_name()?.to_str()?;
            if parent_name != parent_dir_name {
                return None;
            }
            let file_name = path.file_name()?.to_str()?;
            let id = file_name.strip_suffix(".lock")?.trim();
            (!id.is_empty()).then_some(id)
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() == 1 {
        Some(ids[0].to_owned())
    } else {
        None
    }
}

/// Fail-closed fallback query for non-macOS platforms or unconfigured contexts.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopOsEvidenceQuery;

impl OsEvidenceQuery for NoopOsEvidenceQuery {
    fn list_processes(&self, _pgid: u32) -> Vec<OsProcessEntry> {
        Vec::new()
    }

    fn open_file_names(&self, _pid: u32) -> Option<Vec<String>> {
        None
    }

    fn read_claude_pid_meta(&self, _pid: u32) -> Option<ClaudePidMeta> {
        None
    }
}

/// Targeted read-only macOS [`OsEvidenceQuery`] implementation.
///
/// Queries only the verified foreground PGID (`proc_pidinfo`) and open file
/// descriptor paths (names only, zero file-body reads, zero home-directory
/// scans, zero env/argv inspection).
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
pub struct MacOsEvidenceQuery;

#[cfg(target_os = "macos")]
impl OsEvidenceQuery for MacOsEvidenceQuery {
    fn list_processes(&self, pgid: u32) -> Vec<OsProcessEntry> {
        use std::mem::size_of;

        let Ok(pid) = libc::pid_t::try_from(pgid) else {
            return Vec::new();
        };
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: queries only the single foreground PGID leader without scanning all PIDs.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size_of::<libc::proc_bsdinfo>() as libc::c_int,
            )
        };
        if got != size_of::<libc::proc_bsdinfo>() as libc::c_int || info.pbi_status == libc::SZOMB {
            return Vec::new();
        }
        let comm = info
            .pbi_comm
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect::<Vec<u8>>();
        let name = String::from_utf8_lossy(&comm).into_owned();
        vec![OsProcessEntry {
            pid: info.pbi_pid,
            ppid: info.pbi_ppid,
            pgid: info.pbi_pgid,
            born_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            name,
            is_foreground: info.pbi_pgid == pgid,
            // argv is intentionally never inspected; Codex --no-daemon stays fail-closed
            // until a verified launch-time signal is plumbed.
            has_no_daemon_flag: false,
            is_shared_server: false,
        }]
    }

    fn open_file_names(&self, pid: u32) -> Option<Vec<String>> {
        let paths = crate::agy_scan::open_files_for_pid(pid)?;
        Some(
            paths
                .into_iter()
                .filter_map(|p| p.into_os_string().into_string().ok())
                .collect(),
        )
    }

    fn read_claude_pid_meta(&self, _pid: u32) -> Option<ClaudePidMeta> {
        // Intentionally returns None until the session's verified profile config_dir
        // is passed in explicitly (never scans ~/.claude or arbitrary home directories).
        None
    }
}

/// Returns the platform default read-only [`OsEvidenceQuery`].
pub fn default_os_evidence_query() -> Arc<dyn OsEvidenceQuery> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacOsEvidenceQuery)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(NoopOsEvidenceQuery)
    }
}
