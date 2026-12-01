//! Run tracking: progress per step and log lines, stored in the database so
//! the UI can show them. Writes are buffered and flushed at most every few
//! seconds to keep D1 row writes low.

use crate::store::{multi_insert, Lit};
use chrono::Utc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

/// Stop cleanly on SIGTERM/SIGINT (container shutdown): the current item
/// finishes, progress is saved and the run is recorded as interrupted.
pub fn install_signal_handler() {
    let _ = ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::SeqCst) {
            std::process::exit(130); // second signal: give up immediately
        }
        eprintln!("stop requested; finishing the current item");
    });
}

/// Run `f`, converting a panic into an error so one bad item (e.g. a malformed
/// PDF) is logged and skipped instead of crashing the whole run.
pub fn guard<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            Err(anyhow::anyhow!("internal error (panic): {msg}"))
        }
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Error out of a work loop once a stop was requested.
pub fn check_stop() -> anyhow::Result<()> {
    if stopping() {
        anyhow::bail!("interrupted: stop requested (SIGTERM)");
    }
    Ok(())
}

pub const FLUSH_EVERY: Duration = Duration::from_secs(10);
const MAX_BUFFERED_LOGS: usize = 100;
/// Cap on stored log lines per run (all lines still go to stderr).
pub const MAX_LOGS_PER_RUN: usize = 5000;
/// Runs kept; older runs and their logs are pruned when a new run starts.
pub const KEEP_RUNS: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub name: String,
    pub position: i64,
    pub done: u64,
    pub total: u64,
    pub detail: String,
    pub status: &'static str,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// In-memory state of the current run.
#[derive(Debug)]
pub struct Run {
    pub id: Option<i64>,
    pub step: Option<Step>,
    pub steps_started: i64,
    pub logs: Vec<String>,
    pub logs_stored: usize,
    pub errors: u64,
    pub last_flush: Instant,
}

impl Default for Run {
    fn default() -> Self {
        Self {
            id: None,
            step: None,
            steps_started: 0,
            logs: Vec::new(),
            logs_stored: 0,
            errors: 0,
            last_flush: Instant::now(),
        }
    }
}

pub fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

impl Run {
    pub fn current_step_name(&self) -> String {
        self.step
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_default()
    }

    /// Buffer a log line (row literal); returns false once the cap is reached.
    pub fn push_log(&mut self, level: Level, message: &str) -> bool {
        let Some(id) = self.id else { return false };
        if level == Level::Error {
            self.errors += 1;
        }
        if self.logs_stored + self.logs.len() >= MAX_LOGS_PER_RUN {
            return false;
        }
        let msg: String = message.chars().take(1000).collect();
        self.logs.push(format!(
            "({},{},{},{},{})",
            id.lit(),
            now().lit(),
            level.as_str().lit(),
            self.current_step_name().lit(),
            msg.lit()
        ));
        true
    }

    pub fn should_flush(&self) -> bool {
        self.logs.len() >= MAX_BUFFERED_LOGS || self.last_flush.elapsed() >= FLUSH_EVERY
    }

    /// Statements that persist buffered state.
    pub fn flush_statements(&mut self) -> Vec<String> {
        let Some(id) = self.id else { return vec![] };
        let mut st = Vec::new();
        if let Some(s) = &self.step {
            st.push(format!(
                "INSERT INTO pipeline_steps (run_id, step, position, done, total, detail, status, started_at, finished_at)
                 VALUES ({},{},{},{},{},{},{},{},{})
                 ON CONFLICT (run_id, step) DO UPDATE SET done = excluded.done, total = excluded.total,
                   detail = excluded.detail, status = excluded.status, finished_at = excluded.finished_at",
                id.lit(),
                s.name.lit(),
                s.position.lit(),
                (s.done as i64).lit(),
                (s.total as i64).lit(),
                s.detail.lit(),
                s.status.lit(),
                s.started_at.lit(),
                s.finished_at.lit()
            ));
        }
        st.push(format!(
            "UPDATE pipeline_runs SET updated_at = {}, errors = {}, current_step = {} WHERE run_id = {}",
            now().lit(),
            (self.errors as i64).lit(),
            self.step.as_ref().map(|s| s.name.as_str()).lit(),
            id.lit()
        ));
        let logs = std::mem::take(&mut self.logs);
        self.logs_stored += logs.len();
        st.extend(multi_insert(
            "INSERT INTO pipeline_logs (run_id, ts, level, step, message)",
            &logs,
            "",
        ));
        self.last_flush = Instant::now();
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_are_capped_and_counted() {
        let mut r = Run {
            id: Some(1),
            ..Default::default()
        };
        r.logs_stored = MAX_LOGS_PER_RUN - 1;
        assert!(r.push_log(Level::Error, "a"));
        assert!(!r.push_log(Level::Error, "b"));
        assert_eq!(r.errors, 2);
        let st = r.flush_statements();
        assert!(st.iter().any(|s| s.contains("INSERT INTO pipeline_logs")));
        assert!(r.logs.is_empty());
    }

    #[test]
    fn panics_become_errors() {
        let e = guard::<()>(|| panic!("boom")).unwrap_err();
        assert!(e.to_string().contains("boom"));
        assert_eq!(guard(|| Ok(5)).unwrap(), 5);
    }

    #[test]
    fn no_run_no_writes() {
        let mut r = Run::default();
        assert!(!r.push_log(Level::Info, "x"));
        assert!(r.flush_statements().is_empty());
    }
}
