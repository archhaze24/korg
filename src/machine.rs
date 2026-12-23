//! A single writer publishes atomic snapshots. Cancellation names a job, never a PID.
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Default, Serialize)]
struct Snapshot {
    version: u8,
    pid: u32,
    fetch: Option<FetchResult>,
    id: String,
    status: &'static str,
    event: String,
    message: String,
    plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cd_flacs: Option<usize>,
    error: String,
    warning: String,
}

#[derive(Serialize)]
pub(crate) struct FetchResult {
    pub track: PathBuf,
    pub outcome: &'static str,
    pub saved: usize,
    pub kept: usize,
    pub unavailable: usize,
}

pub(crate) struct Job {
    dir: PathBuf,
    _lock: File,
    snapshot: Mutex<Snapshot>,
}

impl Job {
    pub fn start(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = File::options().write(true).create(true).truncate(false).open(dir.join("job.lock"))?;
        lock.try_lock().context("job directory busy")?;
        let snapshot = Snapshot {
            version: 1,
            pid: std::process::id(),
            id: uuid::Uuid::new_v4().to_string(),
            status: "running",
            event: "start".into(),
            message: "Starting".into(),
            ..Snapshot::default()
        };
        let job = Self { dir: dir.into(), _lock: lock, snapshot: Mutex::new(snapshot) };
        job.publish(&job.snapshot.lock().unwrap())?;
        Ok(job)
    }

    fn publish(&self, snapshot: &Snapshot) -> Result<()> {
        let data = serde_json::to_vec(snapshot)?;
        crate::fsutil::atomic_write(&self.dir.join("status.json"), &data)?;
        // A disconnected observer must not interrupt filename restoration.
        let _ = writeln!(std::io::stdout().lock(), "{}", String::from_utf8_lossy(&data));
        Ok(())
    }

    pub fn cancelled(&self) -> bool {
        fs::read_to_string(self.dir.join("cancel")).is_ok_and(|id| id.trim() == self.snapshot.lock().unwrap().id)
    }

    pub fn event(&self, kind: &str, message: &str) {
        let mut s = self.snapshot.lock().unwrap();
        s.event = kind.into();
        s.message = message.chars().take(512).collect();
        match kind {
            "plan" => s.plan = s.message.clone(),
            "cd_flacs" => s.cd_flacs = message.parse().ok(),
            "error" => s.error = s.message.clone(),
            "warning" => s.warning = s.message.clone(),
            _ => {}
        }
        let _ = self.publish(&s);
    }

    pub fn fetched(&self, result: FetchResult) {
        self.snapshot.lock().unwrap().fetch = Some(result);
    }

    pub fn finish(&self, result: &Result<ExitCode>) -> Result<()> {
        let mut s = self.snapshot.lock().unwrap();
        s.status = match result {
            Ok(code) if *code == ExitCode::SUCCESS => "done",
            Ok(code) if *code == ExitCode::from(130) => "cancelled",
            Ok(_) => "failed",
            Err(err) => {
                s.error = format!("{err:#}").chars().take(512).collect();
                "failed"
            }
        };
        s.event = "finish".into();
        self.publish(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_job_and_run_specific_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let job = Job::start(dir.path()).unwrap();
        assert!(Job::start(dir.path()).is_err());
        let id = job.snapshot.lock().unwrap().id.clone();
        fs::write(dir.path().join("cancel"), id).unwrap();
        assert!(job.cancelled());
        job.finish(&Ok(ExitCode::from(130))).unwrap();
        let status: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("status.json")).unwrap()).unwrap();
        assert_eq!(status["status"], "cancelled");
        drop(job);
        assert!(!Job::start(dir.path()).unwrap().cancelled());
    }
}
