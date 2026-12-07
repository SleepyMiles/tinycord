//! In-app updates from the GitHub "latest" release.
//!
//! Every build records the commit it was made from; the release notes say
//! which commit the newest tinycord.exe is. Different = there's an update.
//! Installing downloads the new exe next to the running one, renames the
//! running exe to tinycord.old.exe (Windows allows that), puts the new one in
//! its place and restarts. The old file is deleted on the next start.

use parking_lot::Mutex;
use std::path::PathBuf;
use std::time::Duration;

const API: &str = "https://api.github.com/repos/SleepyMiles/tinycord/releases/tags/latest";
const OLD_NAME: &str = "tinycord.old.exe";
const NEW_NAME: &str = "tinycord.new.exe";

/// Commit this exe was built from ("dev" for local builds).
pub const BUILD_SHA: &str = env!("TINYCORD_SHA");

#[derive(Clone, PartialEq, Debug)]
pub enum Update {
    Idle,
    Checking,
    UpToDate,
    Available { version: String, url: String, size: u64 },
    Downloading(u8),
    /// The new exe is in place at this path; restart to use it.
    Ready(PathBuf),
    Failed(String),
}

static STATE: Mutex<Update> = Mutex::new(Update::Idle);

pub fn status() -> Update {
    STATE.lock().clone()
}

fn set(u: Update) {
    *STATE.lock() = u;
    crate::state::changed();
}

/// Run `f` on a thread of its own with a small async runtime (so a slow
/// download never holds up voice or the UI).
fn spawn<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    std::thread::spawn(move || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            rt.block_on(f);
        }
    });
}

fn client(timeout: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("tinycord/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(timeout))
        .build()
        .map_err(|e| e.to_string())
}

/// Look for a newer build. `quiet`: started automatically, so only speak up
/// when there is one.
pub fn check(quiet: bool) {
    {
        let mut s = STATE.lock();
        if matches!(*s, Update::Checking | Update::Downloading(_) | Update::Ready(_)) {
            return;
        }
        *s = Update::Checking;
    }
    crate::state::changed();
    spawn(async move {
        match latest().await {
            Ok(Some(u)) => {
                if let Update::Available { version, .. } = &u {
                    tracing::info!("update available: {version}");
                    crate::state::set_status(format!("Update available: tinycord {version}. Click Update!"));
                }
                set(u);
            }
            Ok(None) => {
                set(Update::UpToDate);
                if !quiet {
                    crate::state::set_status(format!("tinycord {} is up to date", env!("CARGO_PKG_VERSION")));
                }
            }
            Err(e) => {
                tracing::warn!("update check failed: {e}");
                if quiet {
                    set(Update::Idle);
                } else {
                    crate::state::set_status(format!("Couldn't check for updates: {e}"));
                    set(Update::Failed(e));
                }
            }
        }
    });
}

/// Some(Available) when the newest release is a different build than us.
async fn latest() -> Result<Option<Update>, String> {
    let text = client(30)?
        .get(API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(parse_release(&v))
        .and_then(|r| r.ok_or_else(|| "the release page looks different than expected".to_string()))
        .map(|(sha, version, url, size)| {
            (sha != BUILD_SHA).then_some(Update::Available { version, url, size })
        })
}

/// (commit, version text, download url, size) from the release JSON.
fn parse_release(v: &serde_json::Value) -> Option<(String, String, String, u64)> {
    let body = v["body"].as_str()?;
    let sha: String = body
        .split("Built from ")
        .nth(1)?
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if sha.len() < 7 {
        return None;
    }
    let version = body
        .split("Version ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .map(|x| x.trim_end_matches('.').to_string())
        .unwrap_or_else(|| format!("build {}", &sha[..7]));
    let asset = v["assets"].as_array()?.iter().find(|a| a["name"] == "tinycord.exe")?;
    let url = asset["browser_download_url"].as_str()?.to_string();
    let size = asset["size"].as_u64().unwrap_or(0);
    Some((sha, version, url, size))
}

/// Download and put the new exe in place (then `restart`).
pub fn install() {
    let Update::Available { url, size, .. } = status() else { return };
    set(Update::Downloading(0));
    spawn(async move {
        match download(&url, size).await {
            Ok(exe) => {
                tracing::info!("update installed, restarting");
                set(Update::Ready(exe));
            }
            Err(e) => {
                tracing::warn!("update failed: {e}");
                crate::state::set_status(format!("Update failed: {e}"));
                set(Update::Failed(e));
            }
        }
    });
}

async fn download(url: &str, size: u64) -> Result<PathBuf, String> {
    use std::io::Write;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("can't find tinycord's folder")?.to_path_buf();
    let new = dir.join(NEW_NAME);
    let old = dir.join(OLD_NAME);
    let mut resp = client(600)?
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let total = resp.content_length().unwrap_or(size).max(1);
    let mut f = std::fs::File::create(&new)
        .map_err(|e| format!("can't write in {} ({e})", dir.display()))?;
    let mut got = 0u64;
    let mut shown = 0u8;
    let fail = |e: String| {
        let _ = std::fs::remove_file(dir.join(NEW_NAME));
        e
    };
    loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => return Err(fail(e.to_string())),
        };
        if got == 0 && !chunk.starts_with(b"MZ") {
            drop(f);
            return Err(fail("the download isn't a Windows program".into()));
        }
        f.write_all(&chunk).map_err(|e| fail(e.to_string()))?;
        got += chunk.len() as u64;
        let pct = (got * 100 / total).min(99) as u8;
        if pct != shown {
            shown = pct;
            set(Update::Downloading(pct));
        }
    }
    f.sync_all().map_err(|e| fail(e.to_string()))?;
    drop(f);
    if (size > 0 && got != size) || got < 1_000_000 {
        return Err(fail("the download was cut short".into()));
    }
    // Swap: running exe -> .old, new -> exe name.
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| fail(format!("can't replace tinycord.exe ({e})")))?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(fail(format!("can't replace tinycord.exe ({e})")));
    }
    Ok(exe)
}

/// Start the new exe. The caller closes this one right after.
pub fn restart(exe: &std::path::Path) -> bool {
    match std::process::Command::new(exe).spawn() {
        Ok(_) => true,
        Err(e) => {
            crate::state::set_status(format!("Updated. Start tinycord again ({e})"));
            false
        }
    }
}

/// On start: remove what an earlier update left behind.
pub fn cleanup() {
    std::thread::spawn(|| {
        let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) else {
            return;
        };
        let _ = std::fs::remove_file(dir.join(NEW_NAME));
        let old = dir.join(OLD_NAME);
        // The old process may still be closing for a moment.
        for _ in 0..20 {
            if !old.exists() || std::fs::remove_file(&old).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_release() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"body":"Version 0.4.9. Built from 402be39395bae71d62ebd5388600ccc007926d7e. Download tinycord.exe below.",
                "assets":[{"name":"tinycord.exe","browser_download_url":"https://x/tinycord.exe","size":7259648}]}"#,
        )
        .unwrap();
        let (sha, ver, url, size) = parse_release(&v).unwrap();
        assert_eq!(sha, "402be39395bae71d62ebd5388600ccc007926d7e");
        assert_eq!(ver, "0.4.9");
        assert_eq!(url, "https://x/tinycord.exe");
        assert_eq!(size, 7259648);
        // Older releases had no version line.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"body":"Built from 402be39395bae71d62ebd5388600ccc007926d7e. Download tinycord.exe below.",
                "assets":[{"name":"tinycord.exe","browser_download_url":"u","size":1}]}"#,
        )
        .unwrap();
        assert_eq!(parse_release(&v).unwrap().1, "build 402be39");
    }
}
