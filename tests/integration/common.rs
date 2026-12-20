use serde_json::Value;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

/// Helper struct to manage test daemon lifecycle
pub struct TestDaemon {
    pub _temp_dir: TempDir,
    pub daemon_process: Child,
    pub config_path: Option<std::path::PathBuf>,
}

impl TestDaemon {
    /// Get the path to the tomat binary for testing
    ///
    /// This is necessary because:
    /// - Local development: binary is in target/debug/tomat or target/release/tomat
    /// - NixOS builds: cargo sets CARGO_BIN_EXE_tomat to the actual binary location
    /// - Different build profiles may use different target directories
    pub fn get_binary_path() -> String {
        // Check if CARGO_BIN_EXE_tomat is set (preferred method for cargo test)
        if let Ok(binary_path) = std::env::var("CARGO_BIN_EXE_tomat") {
            return binary_path;
        }

        // Fallback: detect based on CARGO_MANIFEST_DIR and profile
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };

        if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
            return format!("{}/target/{}/tomat", manifest_dir, profile);
        }

        // Final fallback for local development
        format!("target/{}/tomat", profile)
    }

    /// Start a new test daemon with a temporary socket
    pub fn start() -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_config(None)
    }

    /// Start a new test daemon with a temporary socket and optional config
    pub fn start_with_config(
        config_path: Option<&std::path::Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let binary_path = Self::get_binary_path();

        // Start daemon with custom socket path and testing flag to disable notifications
        let mut cmd = Command::new(&binary_path);
        cmd.arg("daemon")
            .arg("run") // Use the internal run command for testing
            .env("XDG_RUNTIME_DIR", temp_dir.path())
            .env("TOMAT_TESTING", "1") // Disable notifications during testing
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        if let Some(config) = config_path {
            cmd.env("TOMAT_CONFIG", config);
        }

        let mut daemon_process = cmd.spawn().map_err(|e| {
            format!(
                "Failed to start daemon with binary '{}': {}",
                binary_path, e
            )
        })?;

        // Wait a bit for daemon to start
        thread::sleep(Duration::from_millis(100));

        // Check if daemon is still running
        if let Some(exit_status) = daemon_process.try_wait()? {
            return Err(format!("Daemon exited early with status: {}", exit_status).into());
        }

        Ok(TestDaemon {
            _temp_dir: temp_dir,
            daemon_process,
            config_path: config_path.map(|p| p.to_path_buf()),
        })
    }

    /// Send a command to the test daemon
    pub fn send_command(&self, args: &[&str]) -> Result<Value, Box<dyn std::error::Error>> {
        let binary_path = Self::get_binary_path();
        let mut cmd = Command::new(&binary_path);
        cmd.args(args).env("XDG_RUNTIME_DIR", self._temp_dir.path());

        // Pass config path if available
        if let Some(config_path) = &self.config_path {
            cmd.env("TOMAT_CONFIG", config_path);
        }

        let output = cmd
            .output()
            .map_err(|e| format!("Failed to run command with binary '{}': {}", binary_path, e))?;

        if !output.status.success() {
            return Err(format!(
                "Command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }

        let stdout = String::from_utf8(output.stdout)?;
        if stdout.trim().is_empty() {
            return Ok(Value::Null);
        }

        // Try to parse as JSON for status commands
        match serde_json::from_str(&stdout) {
            Ok(json) => Ok(json),
            Err(_) => Ok(Value::String(stdout.trim().to_string())),
        }
    }

    /// Send shutdown command directly via socket for fast graceful shutdown
    fn shutdown_gracefully(&self) -> bool {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixStream;

        let socket_path = self._temp_dir.path().join("tomat.sock");

        if let Ok(mut stream) = UnixStream::connect(socket_path) {
            let message = r#"{"command":"shutdown","args":null}"#;
            if stream
                .write_all(format!("{}\n", message).as_bytes())
                .is_ok()
                && stream.flush().is_ok()
            {
                // Read response to ensure command was processed
                let reader = std::io::BufReader::new(stream);
                if let Some(Ok(_response)) = reader.lines().next() {
                    return true;
                }
            }
        }
        false
    }

    /// Get current timer status as JSON
    pub fn get_status(&self) -> Result<Value, Box<dyn std::error::Error>> {
        self.send_command(&["status"])
    }

    /// Wait until the timer reaches the expected phase, whether running or paused.
    pub fn wait_for_phase(
        &self,
        expected_phase: &str,
        max_wait: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let start = std::time::Instant::now();
        let max_duration = Duration::from_secs(max_wait);

        loop {
            let status = self.get_status()?;
            if let Some(class) = status.get("class").and_then(|v| v.as_str()) {
                let phase = class.strip_suffix("-paused").unwrap_or(class);
                if phase == expected_phase {
                    return Ok(());
                }
            }

            if start.elapsed() >= max_duration {
                return Err(format!(
                    "Timeout waiting for {expected_phase} phase. Last status: {status}"
                )
                .into());
            }

            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        // Try graceful shutdown via direct socket communication (fast path)
        if self.shutdown_gracefully() {
            // Wait very briefly for graceful exit (daemon should exit immediately)
            for _ in 0..5 {
                if self.daemon_process.try_wait().ok().flatten().is_some() {
                    return; // Daemon exited gracefully
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        // Fallback to force kill if still running
        let _ = self.daemon_process.kill();
        let _ = self.daemon_process.wait();
    }
}
