//! The I/O thread of one terminal: PTY to screen, input to PTY, and the end
//! of the program.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::pty::{self, Process};
use super::screen::Parser;
use super::status::Look as _;
use super::{ExitStatus, Shared};

/// Output parsed under one lock. The UI can take a snapshot between batches.
const BATCH: usize = 64 * 1024;
/// Output read after the program ended. A background job that keeps writing
/// must not delay the exit status for ever.
const LAST_OUTPUT: usize = 4 * 1024 * 1024;
/// How long the processes get after SIGHUP before SIGKILL.
pub(super) const HANGUP_GRACE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(10);

struct Io {
    shared: Arc<Shared>,
    process: Process,
    parser: Parser,
    buffer: Vec<u8>,
    /// The program side of the PTY is closed.
    closed: bool,
    /// Our own hold on that side, until the program's output is read.
    slave: Option<File>,
    hangup_grace: Duration,
}

pub(super) fn run(shared: Arc<Shared>, process: Process, slave: File, hangup_grace: Duration) {
    let mut io = Io {
        shared,
        process,
        parser: Parser::default(),
        buffer: Vec::with_capacity(BATCH),
        closed: false,
        slave: Some(slave),
        hangup_grace,
    };
    let mut ended = !io.shared.queue.watch_exit(io.process.id());

    while !io.shared.shutdown.load(Ordering::Acquire) {
        let mut changed = false;
        let mut exited = false;
        if ended && !io.process.is_reaped() {
            exited = io.finish();
            changed |= exited;
        } else if io.read(BATCH) > 0 {
            changed = true;
            io.drop_gone_jobs();
            (io.shared.output)(io.process.id() as u32);
        }
        changed |= io.expire_sync();
        io.write();
        if changed {
            io.shared.notify();
        }
        if io.shared.untold.swap(false, Ordering::AcqRel) || changed {
            io.shared.report_status();
        }
        if exited {
            (io.shared.exited)();
        }
        let timeout = io
            .parser
            .ansi
            .sync_timeout()
            .sync_timeout()
            .map(|at| at.saturating_duration_since(Instant::now()));
        match io.shared.queue.wait(timeout) {
            Ok(exited) => ended |= exited,
            // The queue is broken. Stop, and let `hang_up` clean up.
            Err(_) => break,
        }
    }
    io.shared.close_input();
    io.hang_up(ended);
}

impl Io {
    /// Parse the output that is ready. Returns the number of bytes.
    fn read(&mut self, limit: usize) -> usize {
        if self.closed {
            return 0;
        }
        self.buffer.clear();
        let at_end = pty::read_ready(&self.shared.master, &mut self.buffer, limit);
        let count = self.buffer.len();
        if count > 0 {
            let sender = || self.process.foreground_job(&self.shared.master);
            #[cfg(test)]
            let audit_hook = self
                .shared
                .after_read_advance_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            #[cfg(test)]
            let (replies, audit_vals) = {
                let mut screen = self.shared.screen.lock();
                let seq_before = screen
                    .records
                    .loop_status_snapshot(None)
                    .map_or(0, |s| s.report_seq);
                let blocking_before = screen.records.human_turn_blocking();
                let replies = screen.advance(&mut self.parser, &self.buffer, sender, || {
                    self.shared.typed()
                });
                let seq_after = screen
                    .records
                    .loop_status_snapshot(None)
                    .map_or(0, |s| s.report_seq);
                let blocking_after = screen.records.human_turn_blocking();
                (
                    replies,
                    (seq_before, seq_after, blocking_before, blocking_after),
                )
            };
            #[cfg(test)]
            if let Some(hook) = audit_hook {
                hook(audit_vals.0, audit_vals.1, audit_vals.2, audit_vals.3);
                if audit_vals.1 < audit_vals.0.saturating_add(2) {
                    *self
                        .shared
                        .after_read_advance_hook
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
                }
            }
            #[cfg(not(test))]
            let replies =
                self.shared
                    .screen
                    .lock()
                    .advance(&mut self.parser, &self.buffer, sender, || {
                        self.shared.typed()
                    });
            self.shared.queue_replies(&replies);
        }
        if at_end {
            self.closed = true;
            self.shared.queue.forget_master(&self.shared.master);
            self.shared.close_input();
        }
        count
    }

    /// Drops what a job reported (and resets main-screen Kitty keyboard flags
    /// it enabled) when it is gone or the shell has the terminal again. What
    /// a stopped job reported is back when it has the terminal again.
    fn drop_gone_jobs(&mut self) {
        #[cfg(test)]
        if self.shared.suppress_auto_jobs.load(Ordering::Acquire) {
            return;
        }
        let mut screen = self.shared.screen.lock();
        if !screen.records.follows_jobs() && !screen.keyboard.has_main_owner() {
            return;
        }
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.process.id(),
        };
        let front = screen.records.jobs(jobs.session, &jobs);
        let gone = |job| front != Some(job) && (front.is_none() || !self.process.has_group(job));
        if screen.keyboard.drop_gone_job(gone) {
            screen.invalidate();
        }
    }

    /// Take what is left in the PTY, then let go of the slave side and take
    /// what came meanwhile. Closing it with output unread would lose that
    /// output, or wait for a reader that is this thread.
    fn read_the_rest(&mut self) {
        let mut total = 0;
        while total < LAST_OUTPUT {
            let count = self.read(BATCH);
            total += count;
            if count == 0 && self.slave.take().is_none() {
                break;
            }
        }
    }

    /// The program ended: take its last output, then publish the status.
    fn finish(&mut self) -> bool {
        self.read_the_rest();
        let status = match self.process.reap() {
            Ok(status) => match status.code() {
                Some(code) => ExitStatus::Code(code),
                None => ExitStatus::Signal(status.signal().unwrap_or(0)),
            },
            // Someone else reaped it, for example with SIGCHLD ignored.
            Err(_) => ExitStatus::Code(-1),
        };
        let mut screen = self.shared.screen.lock();
        let replies = screen.end_sync(&mut self.parser);
        screen.set_exit(status);
        screen.records.end_of_work();
        screen.records.forget_kept();
        screen.keyboard.reset_all();
        drop(screen);
        self.shared.queue_replies(&replies);
        true
    }

    fn expire_sync(&mut self) -> bool {
        let due = self
            .parser
            .ansi
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|at| at <= Instant::now());
        if due {
            let replies = self.shared.screen.lock().end_sync(&mut self.parser);
            self.shared.queue_replies(&replies);
        }
        due
    }

    /// Send queued input as far as the PTY takes it.
    ///
    /// Guarded loop spans are never merged across boundaries: right before
    /// every `master.write()` covering a guarded span (including partial,
    /// `EINTR`, and `WouldBlock` retries), the kernel foreground job is
    /// re-verified without holding `input` or `screen` locks. Note that
    /// `tcgetpgrp`/`proc_pidinfo` followed by `write(2)` are two separate
    /// syscalls and are not inherently atomic in the OS kernel; this shrinks
    /// the race window to the single syscall boundary.
    fn write(&mut self) {
        if self.closed {
            return;
        }
        let mut input = self.shared.input();
        #[cfg(test)]
        let blocked = self.shared.force_would_block.load(Ordering::Acquire);
        #[cfg(not(test))]
        let blocked = false;
        if !blocked {
            let input = &mut *input;
            while !input.deferred_replay.is_empty() && input.bytes.len() < super::INPUT_LIMIT {
                let base = input.bytes.len();
                let space = super::INPUT_LIMIT - base;
                let take = space.min(input.deferred_replay.len());
                input.bytes.extend(input.deferred_replay.drain(..take));
                while let Some(&off) = input.deferred_submit_offsets.front() {
                    if off <= take {
                        input.deferred_submit_offsets.pop_front();
                        input.human_submit_offsets.push_back(base + off);
                    } else {
                        break;
                    }
                }
                for off in &mut input.deferred_submit_offsets {
                    *off = off.saturating_sub(take);
                }
            }
        }
        #[cfg(test)]
        {
            if !input.bytes.is_empty() {
                let take_hook = self
                    .shared
                    .before_master_write_hook
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(hook) = take_hook {
                    let snapshot: Vec<u8> = input.bytes.iter().copied().collect();
                    drop(input);
                    hook(&snapshot);
                    input = self.shared.input();
                }
            }
        }
        let jobs = pty::Jobs {
            master: &self.shared.master,
            session: self.process.id(),
        };
        let mut notify = Vec::new();
        let mut master = &self.shared.master;
        while !input.bytes.is_empty() {
            if input.closed || self.shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            let front_guard = input
                .guard_spans
                .front()
                .filter(|span| span.offset == 0)
                .map(|span| {
                    (
                        span.id,
                        span.expected_job,
                        span.deadline,
                        span.stop_flag.clone(),
                        span.auth_guard.clone(),
                        span.require_deliverable_status,
                    )
                });
            if let Some((
                span_id,
                expected_job,
                deadline,
                stop_flag,
                auth_guard,
                require_deliverable_status,
            )) = front_guard
            {
                let stop_set = stop_flag
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire));
                let auth_revoked = auth_guard.as_ref().is_some_and(|guard| !guard.is_valid());
                if input.closed
                    || self.shared.shutdown.load(Ordering::Acquire)
                    || stop_set
                    || auth_revoked
                    || Instant::now() >= deadline
                {
                    if let Some(span) = input.remove_span_bytes(0) {
                        let outcome = if span.written > 0 {
                            super::GuardWriteOutcome::PartialUnknown
                        } else {
                            super::GuardWriteOutcome::RejectedZero
                        };
                        notify.push((span.result, outcome));
                    }
                    continue;
                }
                // Drop `input` while querying the kernel so we never hold the
                // mutex across process inspection syscalls.
                drop(input);
                let verified = jobs.verify_foreground_job(expected_job);
                // For Loop paste/Enter spans, acquire `Screen` FIRST and then
                // `Input` (matching the existing `Screen -> Input` lock order)
                // so no raw OSC 7501 status change can land between checking
                // `check_deliverable()` and the non-blocking `master.write()`.
                let (_screen_guard, status_ok) = if require_deliverable_status {
                    let screen = self.shared.screen.lock();
                    let ok = screen
                        .records
                        .loop_status_snapshot(Some(expected_job))
                        .is_some_and(|snap| snap.check_deliverable().is_ok());
                    (Some(screen), ok)
                } else {
                    (None, true)
                };
                input = self.shared.input();
                let still_front = input
                    .guard_spans
                    .front()
                    .is_some_and(|span| span.id == span_id && span.offset == 0);
                if !still_front {
                    continue;
                }
                if !verified
                    || !status_ok
                    || input.closed
                    || self.shared.shutdown.load(Ordering::Acquire)
                    || Instant::now() >= deadline
                    || jobs.group() != expected_job.0
                    || stop_flag
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Acquire))
                    || auth_guard.as_ref().is_some_and(|guard| !guard.is_valid())
                {
                    drop(_screen_guard);
                    if let Some(span) = input.remove_span_bytes(0) {
                        let outcome = if span.written > 0 {
                            super::GuardWriteOutcome::PartialUnknown
                        } else {
                            super::GuardWriteOutcome::RejectedZero
                        };
                        notify.push((span.result, outcome));
                    }
                    continue;
                }
                let span_remaining = input.guard_spans[0].remaining;
                let (front, _) = input.bytes.as_slices();
                let limit = span_remaining.min(front.len());
                #[cfg(test)]
                let (limit, after_partial) = {
                    let cap = self
                        .shared
                        .guarded_write_cap
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    match cap {
                        Some(cap) => (limit.min(cap.max_bytes), Some(cap.after_first_chunk)),
                        None => (limit, None),
                    }
                };
                let write_res = master.write(&front[..limit]);
                // Release `Screen` immediately after the non-blocking write.
                drop(_screen_guard);
                match write_res {
                    Ok(0) => break,
                    Ok(count) => {
                        drop(input.bytes.drain(..count));
                        let finished = {
                            let span = &mut input.guard_spans[0];
                            span.remaining = span.remaining.saturating_sub(count);
                            span.written = span.written.saturating_add(count);
                            span.remaining == 0
                        };
                        input.record_guarded_write(0, finished);
                        for later in input.guard_spans.iter_mut().skip(1) {
                            later.offset = later.offset.saturating_sub(count);
                        }
                        for off in &mut input.human_submit_offsets {
                            *off = off.saturating_sub(count);
                        }
                        if finished {
                            if let Some(span) = input.guard_spans.pop_front() {
                                notify.push((span.result, super::GuardWriteOutcome::Complete));
                            }
                        }
                        #[cfg(test)]
                        if let Some(after_partial) = after_partial {
                            drop(input);
                            after_partial(count);
                            input = self.shared.input();
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // The program side is closing. The next read sees it.
                    Err(_) => {
                        let cleared = input.human_submit_offsets.len() as u64
                            + input.deferred_submit_offsets.len() as u64;
                        input.human_submit_offsets.clear();
                        input.deferred_submit_offsets.clear();
                        if cleared > 0 {
                            self.shared
                                .human_submit_pending
                                .fetch_sub(cleared, Ordering::Release);
                        }
                        notify.extend(input.fail_all_spans());
                        input.bytes.clear();
                        input.deferred_replay.clear();
                        break;
                    }
                }
            } else {
                let (front, _) = input.bytes.as_slices();
                let limit = input
                    .guard_spans
                    .front()
                    .map_or(front.len(), |span| span.offset.min(front.len()));
                let will_finish_submit = input
                    .human_submit_offsets
                    .front()
                    .is_some_and(|&off| off <= limit);
                let pre_snapshot = if will_finish_submit {
                    // Snapshot foreground job & root report_seq BEFORE master.write
                    // without ever holding `input` while locking `screen`.
                    let expected_off = input.human_submit_offsets.front().copied();
                    drop(input);
                    let pre_job = jobs.live_foreground_job();
                    let pre_seq = {
                        let screen = self.shared.screen.lock();
                        screen
                            .records
                            .loop_status_snapshot(None)
                            .map_or(0, |s| s.report_seq)
                    };
                    input = self.shared.input();
                    if input.closed
                        || self.shared.shutdown.load(Ordering::Acquire)
                        || input.bytes.is_empty()
                    {
                        break;
                    }
                    if input.guard_spans.front().is_some_and(|s| s.offset == 0)
                        || input.human_submit_offsets.front().copied() != expected_off
                    {
                        continue;
                    }
                    Some((pre_job, pre_seq))
                } else {
                    None
                };
                let (front, _) = input.bytes.as_slices();
                let limit = input
                    .guard_spans
                    .front()
                    .map_or(front.len(), |span| span.offset.min(front.len()));
                match master.write(&front[..limit]) {
                    Ok(0) => break,
                    Ok(count) => {
                        drop(input.bytes.drain(..count));
                        for later in input.guard_spans.iter_mut() {
                            later.offset = later.offset.saturating_sub(count);
                        }
                        let mut finished_submits = 0u64;
                        while let Some(&off) = input.human_submit_offsets.front() {
                            if off <= count {
                                input.human_submit_offsets.pop_front();
                                finished_submits = finished_submits.saturating_add(1);
                            } else {
                                break;
                            }
                        }
                        for off in &mut input.human_submit_offsets {
                            *off = off.saturating_sub(count);
                        }
                        if finished_submits > 0 {
                            // Never lock `screen` while holding `input`. Anchor
                            // to the pre-write job snapshot so a foreground switch
                            // A -> B across `master.write` can never impersonate A.
                            drop(input);
                            #[cfg(test)]
                            {
                                let hook = self
                                    .shared
                                    .before_human_submit_snapshot_hook
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                if let Some(hook) = hook {
                                    hook();
                                }
                            }
                            let (live_job, base_seq) = match pre_snapshot {
                                Some((pre_job, pre_seq)) => {
                                    // Require BOTH pre-write and post-write kernel
                                    // foreground identities `(pgid, leader_born)` to
                                    // match; any change or unknown identity stays
                                    // conservatively unattributed (`None`).
                                    let post_job = jobs.live_foreground_job();
                                    let verified = match (pre_job, post_job) {
                                        (Some(pre), Some(post)) if pre == post => Some(pre),
                                        _ => None,
                                    };
                                    (verified, pre_seq)
                                }
                                None => (None, 0),
                            };
                            {
                                let mut screen = self.shared.screen.lock();
                                screen.records.begin_human_turn(live_job, base_seq);
                            }
                            self.shared
                                .human_submit_pending
                                .fetch_sub(finished_submits, Ordering::Release);
                            #[cfg(test)]
                            {
                                let hook = self
                                    .shared
                                    .after_human_submit_recorded_hook
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                if let Some(hook) = hook {
                                    hook();
                                }
                            }
                            input = self.shared.input();
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // The program side is closing. The next read sees it.
                    Err(_) => {
                        let cleared = input.human_submit_offsets.len() as u64
                            + input.deferred_submit_offsets.len() as u64;
                        input.human_submit_offsets.clear();
                        input.deferred_submit_offsets.clear();
                        if cleared > 0 {
                            self.shared
                                .human_submit_pending
                                .fetch_sub(cleared, Ordering::Release);
                        }
                        notify.extend(input.fail_all_spans());
                        input.bytes.clear();
                        input.deferred_replay.clear();
                        break;
                    }
                }
            }
        }
        let pending = !input.bytes.is_empty() || !input.deferred_replay.is_empty();
        drop(input);
        for (tx, outcome) in notify {
            let _ = tx.try_send(outcome);
        }
        self.shared
            .queue
            .watch_writable(&self.shared.master, pending);
    }

    /// Terminate and reap the program. `ended` is true when it already
    /// stopped but is not reaped yet.
    fn hang_up(&mut self, mut ended: bool) {
        // Nothing is signalled once something else has reaped the program.
        if !self.process.is_ours() {
            self.read_the_rest();
            return;
        }
        let job = self.process.foreground_job(&self.shared.master);
        for signal in [libc::SIGHUP, libc::SIGCONT] {
            self.process.signal(signal);
            if let Some(job) = job {
                pty::signal_group(job, signal);
            }
        }
        // Keep reading: a process cannot finish while its output is stuck.
        let stop_grace = self.shared.stop_grace.get().copied();
        let deadline = Instant::now() + stop_grace.unwrap_or(self.hangup_grace);
        // A stop of all tabs also waits for what runs beside the program in
        // its group, for example a command that a script started.
        let group = stop_grace.map(|_| self.process.id());
        while Instant::now() < deadline
            && (!ended
                || job.is_some_and(pty::group_exists)
                || group.is_some_and(|group| self.process.has_group(group)))
        {
            self.read(BATCH);
            ended |= self.shared.queue.wait(Some(POLL)).unwrap_or(false);
        }
        self.process.signal(libc::SIGKILL);
        if let Some(job) = job.filter(|&job| self.process.has_group(job)) {
            pty::signal_group(job, libc::SIGKILL);
        }
        while !self.process.try_reap() {
            self.read(BATCH);
            let _ = self.shared.queue.wait(Some(POLL));
        }
        self.read_the_rest();
    }
}
