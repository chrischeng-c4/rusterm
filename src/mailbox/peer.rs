//! Server-side peer credential inspection and unique PTY-owner matching (#502).
//!
//! Never reads `argv`, environment variables, or terminal contents. On macOS,
//! uses `LOCAL_PEERPID`, `getsid`, and `proc_pidinfo` start times to match a
//! connecting Unix-socket peer against the session leader `(pid, started_us)`
//! recorded when the PTY owner spawned a live tab.
//!
//! Because tabs and local processes share the same macOS user account, this is
//! an application usage and identity contract rather than an OS-level security
//! isolation boundary. When reliable evidence is unavailable, ambiguous, or
//! from an independent OS session, matching conservatively returns `None`.

use std::os::unix::net::UnixStream;

use serde_json::Value;

/// OS session identity captured from a connecting Unix domain socket peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: u32,
    pub sid: u32,
    pub started_us: i64,
    pub leader_started_us: i64,
}

/// Session leader identity pinned when the PTY owner directly spawned a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnPin {
    pub leader_pid: u32,
    pub leader_started_us: i64,
}

/// Captures the `(leader_pid, leader_started_us)` pin right after spawning a
/// PTY child that leads its own OS session.
#[cfg(target_os = "macos")]
pub fn spawn_pin_for_pid(pid: u32) -> Option<SpawnPin> {
    if pid == 0 {
        return None;
    }
    let proc = crate::old_install::MacProcesses.one(pid)?;
    let leader_started_us = i64::try_from(proc.started_us).ok().filter(|&t| t > 0)?;
    if proc.sid != pid {
        return None;
    }
    Some(SpawnPin {
        leader_pid: pid,
        leader_started_us,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn spawn_pin_for_pid(_pid: u32) -> Option<SpawnPin> {
    None
}

/// Inspects the OS peer credentials of a connected Unix domain socket on macOS.
/// Returns `None` when the peer PID, session ID, or leader start time cannot
/// be reliably determined.
#[cfg(target_os = "macos")]
pub fn socket_peer_cred(stream: &UnixStream) -> Option<PeerCred> {
    use std::os::fd::AsRawFd;

    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `stream` owns an open Unix domain socket fd, and `size` matches `pid`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut size,
        )
    };
    let pid = u32::try_from(pid).ok().filter(|&p| rc == 0 && p > 0)?;
    let proc = crate::old_install::MacProcesses.one(pid)?;
    let started_us = i64::try_from(proc.started_us).ok().filter(|&t| t > 0)?;
    if proc.sid == 0 {
        return None;
    }
    let leader = if proc.sid == pid {
        proc.clone()
    } else {
        crate::old_install::MacProcesses.one(proc.sid)?
    };
    let leader_started_us = i64::try_from(leader.started_us).ok().filter(|&t| t > 0)?;
    Some(PeerCred {
        pid,
        sid: proc.sid,
        started_us,
        leader_started_us,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn socket_peer_cred(_stream: &UnixStream) -> Option<PeerCred> {
    None
}

/// Re-queries the single OS peer process and its session leader (never scans
/// all processes, never reads `argv`, env, or terminal contents).
#[cfg(all(target_os = "macos", not(test)))]
pub(crate) fn live_peer_cred(pid: u32) -> Option<PeerCred> {
    if pid == 0 {
        return None;
    }
    let proc = crate::old_install::MacProcesses.one(pid)?;
    let started_us = i64::try_from(proc.started_us).ok().filter(|&t| t > 0)?;
    if proc.sid == 0 {
        return None;
    }
    let leader = if proc.sid == pid {
        proc.clone()
    } else {
        crate::old_install::MacProcesses.one(proc.sid)?
    };
    let leader_started_us = i64::try_from(leader.started_us).ok().filter(|&t| t > 0)?;
    Some(PeerCred {
        pid,
        sid: proc.sid,
        started_us,
        leader_started_us,
    })
}

#[cfg(all(not(target_os = "macos"), not(test)))]
pub(crate) fn live_peer_cred(_pid: u32) -> Option<PeerCred> {
    None
}

/// Returns `true` only when `lookup(expected.pid)` returns an exact match for
/// `pid`, `sid`, process birth time, and session leader birth time.
pub(crate) fn peer_cred_matches_live(
    expected: &PeerCred,
    lookup: impl FnOnce(u32) -> Option<PeerCred>,
) -> bool {
    if expected.pid == 0
        || expected.sid == 0
        || expected.started_us <= 0
        || expected.leader_started_us <= 0
    {
        return false;
    }
    lookup(expected.pid).as_ref() == Some(expected)
}

/// Matches `peer` against `(tab_token, Option<SpawnPin>)` candidates.
/// Returns `Some(tab_token)` **only** when **exactly one** live candidate
/// matches both `leader_pid == peer.sid` and `leader_started_us == peer.leader_started_us`.
pub fn match_unique_tab<T>(
    peer: Option<&PeerCred>,
    candidates: impl IntoIterator<Item = (T, Option<SpawnPin>)>,
) -> Option<T> {
    let peer = peer?;
    if peer.sid == 0 || peer.leader_started_us <= 0 {
        return None;
    }
    let mut matched: Option<T> = None;
    for (token, pin) in candidates {
        let Some(pin) = pin else {
            continue;
        };
        if pin.leader_pid == peer.sid && pin.leader_started_us == peer.leader_started_us {
            if matched.is_some() {
                // Ambiguous match: conservatively refuse.
                return None;
            }
            matched = Some(token);
        }
    }
    matched
}

/// Rejects any client-supplied caller/identity fields on `mail.*` RPC payloads.
pub fn reject_self_claimed_caller_fields(params: &Value) -> Result<(), String> {
    let Some(obj) = params.as_object() else {
        return Err("Forbidden: mail RPC params must be a JSON object".into());
    };
    for key in obj.keys() {
        if matches!(
            key.as_str(),
            "_caller" | "caller" | "from" | "from_tab_id" | "profile_id" | "channel" | "rev"
        ) {
            return Err(format!(
                "Forbidden: self-claimed caller field '{key}' is not allowed on mail RPC"
            ));
        }
    }
    Ok(())
}
