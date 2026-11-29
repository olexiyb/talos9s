//! Is a newer talos9s released? Asks GitHub for the latest release at start
//! (unless it did within the hour; the answer is kept in the state file) and
//! once a day while running, in the background with a short time limit, as
//! k9s does: an answer kept for a day hid a release made since. It is the
//! only connection talos9s makes outside the
//! clusters; `--no-update-check`, `TALOS9S_NO_UPDATE_CHECK` or the common
//! `DO_NOT_TRACK=1` turn it off.
//!
//! `U` in the tree installs it: the release installers put an updater
//! (`talos9s-update`) next to the binary, and talos9s runs that and starts
//! again. Builds from source or Nix have no updater, so they only show the
//! notice.

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use std::path::PathBuf;
use std::time::Duration;

/// The running version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where releases are listed, for people to read
pub const RELEASES_URL: &str = "https://github.com/olexiyb/talos9s/releases/latest";

const LATEST_API: &str = "https://api.github.com/repos/olexiyb/talos9s/releases/latest";

/// At start, skip the check when the last answer is younger: restarting a
/// few times in a row costs one request
pub const START_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// While running, between two checks (sessions left open for days)
pub const RUNNING_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound for the whole request
const TIMEOUT: Duration = Duration::from_secs(5);

/// `DO_NOT_TRACK` set to anything but empty, `0` or `false`
/// (<https://consoledonottrack.com>)
pub fn do_not_track() -> bool {
    std::env::var("DO_NOT_TRACK")
        .is_ok_and(|v| !matches!(v.trim().to_lowercase().as_str(), "" | "0" | "false"))
}

/// The latest release's version (without the `v`)
pub async fn fetch_latest() -> Result<String, String> {
    tokio::time::timeout(TIMEOUT, request())
        .await
        .map_err(|_| format!("no answer within {}s", TIMEOUT.as_secs()))?
}

async fn request() -> Result<String, String> {
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| e.to_string())?
        .https_only()
        .enable_http1()
        .build();
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build::<_, Empty<Bytes>>(https);
    let request = hyper::Request::get(LATEST_API)
        // GitHub refuses requests without one
        .header("user-agent", format!("talos9s/{VERSION}"))
        .header("accept", "application/vnd.github+json")
        .body(Empty::new())
        .map_err(|e| e.to_string())?;
    let response = client.request(request).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("GitHub answered {}", response.status()));
    }
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    json.get("tag_name")
        .and_then(|t| t.as_str())
        .map(|t| t.trim_start_matches('v').to_string())
        .ok_or_else(|| "no tag_name in the answer".to_string())
}

pub use talos9s_core::version::is_newer;

/// The updater the release installers put next to the binary
const UPDATER: &str = "talos9s-update";

/// What a self-update needs: the updater, and this binary's path to start
/// again from
#[derive(Debug, Clone, PartialEq)]
pub struct SelfUpdate {
    /// Read before the update: once the file is replaced, Linux reports the
    /// running binary's path as deleted
    pub exe: PathBuf,
    pub updater: PathBuf,
}

impl SelfUpdate {
    /// The updater next to this binary, or none (a build from source, Nix)
    pub fn find() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::next_to(exe)
    }

    fn next_to(exe: PathBuf) -> Option<Self> {
        let updater = exe
            .parent()?
            .join(format!("{UPDATER}{}", std::env::consts::EXE_SUFFIX));
        updater.is_file().then_some(Self { exe, updater })
    }

    /// Run the updater on the terminal (it reports what it downloads and
    /// installs there) and wait for it
    pub fn install(&self) -> Result<(), String> {
        match std::process::Command::new(&self.updater).status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("{UPDATER} exited with {status}")),
            Err(e) => Err(format!("couldn't run {}: {e}", self.updater.display())),
        }
    }

    /// Replace this process with the binary now installed, with the same
    /// arguments. Returns only when that failed (or where a process can't
    /// be replaced), with the reason.
    pub fn restart(&self) -> String {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            std::process::Command::new(&self.exe)
                .args(std::env::args_os().skip(1))
                .exec()
                .to_string()
        }
        #[cfg(not(unix))]
        {
            "start talos9s again to run it".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key shows only for installs that came with the updater
    #[test]
    fn finds_the_updater_only_next_to_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("talos9s");
        assert_eq!(SelfUpdate::next_to(exe.clone()), None);
        let updater = dir
            .path()
            .join(format!("{UPDATER}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&updater, "").unwrap();
        assert_eq!(
            SelfUpdate::next_to(exe.clone()),
            Some(SelfUpdate { exe, updater })
        );
    }

    #[test]
    fn a_failing_updater_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let update = SelfUpdate {
            exe: dir.path().join("talos9s"),
            updater: dir.path().join("missing"),
        };
        assert!(update.install().unwrap_err().contains("couldn't run"));
    }
}
