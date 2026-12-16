//! Background jobs started from the Admin page, each with a status line; one run at a time.

use std::{
    future::Future,
    sync::{Arc, Mutex, PoisonError},
};

#[derive(Clone, Default)]
pub struct Status {
    pub running: bool,
    pub message: Option<String>,
}

pub type SharedStatus = Arc<Mutex<Status>>;

/// Runs `job` unless one is already running; its summary or error becomes the status line.
/// False if it didn't start.
pub fn spawn(
    status: &SharedStatus,
    name: &'static str,
    job: impl Future<Output = anyhow::Result<String>> + Send + 'static,
) -> bool {
    {
        let mut s = status.lock().unwrap_or_else(PoisonError::into_inner);
        if s.running {
            return false;
        }
        *s = Status {
            running: true,
            message: Some(format!("{name} running…")),
        };
    }
    let status = status.clone();
    tokio::spawn(async move {
        // Its own task, so a panic surfaces as a JoinError instead of leaving `running` set.
        let message = match tokio::spawn(job).await {
            Ok(Ok(summary)) => summary,
            Ok(Err(e)) => {
                tracing::error!(error = ?e, "{name} failed");
                format!("{name} failed: {e:#}")
            }
            Err(e) => {
                tracing::error!(error = %e, "{name} crashed");
                format!("{name} crashed; see logs")
            }
        };
        tracing::info!(%message, "{name} finished");
        *status.lock().unwrap_or_else(PoisonError::into_inner) = Status {
            running: false,
            message: Some(message),
        };
    });
    true
}
