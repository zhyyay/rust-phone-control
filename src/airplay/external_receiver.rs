//! Lifecycle management for an optional, separately installed AirPlay receiver.
//!
//! This module deliberately does not bundle or link a third-party receiver.
//! The caller supplies an executable path and arguments, keeping licensing and
//! installation responsibilities separate from the Apache-2.0 application.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use anyhow::{Context, Result, bail};

/// Owns one external receiver process.
///
/// The process is started with inherited stdout/stderr so its diagnostics stay
/// visible in the application's log console. stdin is disconnected to prevent
/// a child process from waiting for interactive input.
pub struct ExternalReceiver {
    executable: PathBuf,
    child: Child,
    exit_status: Option<ExitStatus>,
}

impl ExternalReceiver {
    /// Start an externally installed receiver without invoking a shell.
    ///
    /// Arguments are passed as individual OS strings; no shell parsing or
    /// command-string interpolation is performed.
    pub fn start<I, S>(executable: impl AsRef<Path>, args: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::start_with_env(
            executable,
            args,
            std::iter::empty::<(&'static str, &'static str)>(),
        )
    }

    /// Start the receiver with explicit environment variables for the media
    /// output contract. Environment values are passed directly to the child.
    pub fn start_with_env<I, S, K, V>(
        executable: impl AsRef<Path>,
        args: I,
        environment: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let executable = executable.as_ref().to_path_buf();
        if executable.as_os_str().is_empty() {
            bail!("external AirPlay receiver executable path is empty");
        }

        let child = Command::new(&executable)
            .args(args)
            .envs(environment)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| {
                format!("start external AirPlay receiver '{}'", executable.display())
            })?;

        tracing::info!(
            executable = %executable.display(),
            pid = child.id(),
            "External AirPlay receiver process started"
        );

        Ok(Self {
            executable,
            child,
            exit_status: None,
        })
    }

    /// Process identifier of the receiver process.
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    /// Executable path used to start this receiver.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Poll for an unexpected exit without blocking the UI thread.
    ///
    /// Returns `None` while the process is running and the exit status once
    /// it has terminated. The observed status is cached for later polls.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        if let Some(status) = self.exit_status {
            return Ok(Some(status));
        }

        let status = self
            .child
            .try_wait()
            .context("poll external AirPlay receiver process")?;
        if let Some(status) = status {
            self.exit_status = Some(status);
            tracing::warn!(
                executable = %self.executable.display(),
                ?status,
                "External AirPlay receiver process exited"
            );
        }
        Ok(status)
    }

    /// Stop the receiver and wait for the operating system to reap it.
    ///
    /// This is a forced process stop. A receiver-specific graceful shutdown
    /// command can be added once the selected backend exposes a stable API.
    pub fn stop(&mut self) -> Result<ExitStatus> {
        if let Some(status) = self.exit_status {
            return Ok(status);
        }

        if let Some(status) = self
            .child
            .try_wait()
            .context("check external AirPlay receiver before stopping")?
        {
            self.exit_status = Some(status);
            return Ok(status);
        }

        tracing::info!(
            executable = %self.executable.display(),
            pid = self.child.id(),
            "Stopping external AirPlay receiver process"
        );
        self.child
            .kill()
            .context("terminate external AirPlay receiver process")?;
        let status = self
            .child
            .wait()
            .context("wait for external AirPlay receiver process to stop")?;
        self.exit_status = Some(status);
        tracing::info!(
            executable = %self.executable.display(),
            ?status,
            "External AirPlay receiver process stopped"
        );
        Ok(status)
    }
}

impl Drop for ExternalReceiver {
    fn drop(&mut self) {
        if self.exit_status.is_some() {
            return;
        }

        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.exit_status = Some(status);
            }
            Ok(None) => {
                tracing::warn!(
                    executable = %self.executable.display(),
                    pid = self.child.id(),
                    "External AirPlay receiver dropped while still running; terminating it"
                );
                if let Err(error) = self.child.kill() {
                    tracing::warn!(%error, "Could not terminate external AirPlay receiver during drop");
                }
                if let Err(error) = self.child.wait() {
                    tracing::warn!(%error, "Could not reap external AirPlay receiver during drop");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not poll external AirPlay receiver during drop");
                if let Err(kill_error) = self.child.kill() {
                    tracing::warn!(%kill_error, "Could not terminate external AirPlay receiver during drop");
                }
                let _ = self.child.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ExternalReceiver;
    use std::time::{Duration, Instant};

    #[test]
    fn reports_child_exit_without_blocking() {
        let mut receiver = ExternalReceiver::start("cmd.exe", ["/C", "exit", "7"])
            .expect("start short-lived child");

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = receiver.try_wait().expect("poll child") {
                break status;
            }
            assert!(Instant::now() < deadline, "child process did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(status.code(), Some(7));
        assert_eq!(
            receiver
                .try_wait()
                .expect("cached exit status")
                .and_then(|s| s.code()),
            Some(7)
        );
    }

    #[test]
    fn passes_media_endpoint_environment_to_child() {
        let mut receiver = ExternalReceiver::start_with_env(
            "powershell.exe",
            [
                "-NoProfile",
                "-Command",
                "if ($env:RUST_PHONE_CONTROL_RTP_URL -eq 'udp://127.0.0.1:50123') { exit 0 } else { exit 9 }",
            ],
            [("RUST_PHONE_CONTROL_RTP_URL", "udp://127.0.0.1:50123")],
        )
        .expect("start child with media endpoint");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = receiver.try_wait().expect("poll child") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "environment test child did not exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn stop_reaps_a_running_child() {
        let mut receiver = ExternalReceiver::start(
            "powershell.exe",
            ["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
        )
        .expect("start long-running child");

        let status = receiver.stop().expect("stop child");
        assert!(status.code().is_some());
        assert_eq!(
            receiver.try_wait().expect("cached stopped status"),
            Some(status)
        );
    }
}
