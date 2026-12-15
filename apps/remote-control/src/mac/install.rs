//! macOS: the program's own path and start at login. There is no system
//! service: the lobby is the host, and "start with the computer" (the
//! settings' 开机自启) is a per-user LaunchAgent that starts it hidden in the
//! menu bar at login and starts it again if it ever crashes (not after 退出).
//! It keeps running while the screen is locked, so the Mac stays reachable;
//! before the first login (FileVault) nothing of the user's runs at all.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use iroh::EndpointId;

pub fn live_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe()
}

pub fn service_exe() -> Option<PathBuf> {
    None
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// No service on the Mac.
pub fn service_running() -> Option<bool> {
    None
}

const AGENT_LABEL: &str = "com.remote-control.lobby";

fn agent_plist() -> PathBuf {
    crate::macsys::home_dir().join("Library/LaunchAgents").join(format!("{AGENT_LABEL}.plist"))
}

/// Start the lobby (hidden, in the menu bar) at login, or not.
pub fn set_auto_start(auto: bool) -> Result<()> {
    set_autostart(&live_exe()?, auto)
}

pub fn can_control_service() -> bool {
    false
}

pub fn start_service() -> Result<()> {
    bail!("the background service is Windows only")
}

pub fn stop_service_now() -> Result<()> {
    Ok(())
}

pub fn set_autostart(exe: &Path, on: bool) -> Result<()> {
    let plist = agent_plist();
    if !on {
        if plist.exists() {
            std::fs::remove_file(&plist).with_context(|| format!("remove {}", plist.display()))?;
        }
        return Ok(());
    }
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>lobby</string>
        <string>--hidden</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        esc(&exe.to_string_lossy())
    );
    if let Some(dir) = plist.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist, body).with_context(|| format!("write {}", plist.display()))?;
    Ok(())
}

/// Whether the lobby starts at login.
#[allow(dead_code)]
pub fn auto_start_enabled() -> bool {
    agent_plist().exists()
}

pub fn report_to_lobby(_user_key: Option<&Path>) -> Result<()> {
    Ok(())
}

pub fn install(_allow: &[EndpointId], _user_key: Option<&Path>, _lobby: Option<u32>) -> Result<()> {
    bail!(
        "the background service is Windows only; on a Mac, `remote-control set autostart on` (or the lobby's settings) starts the lobby at login"
    )
}

pub fn uninstall(_user_key: Option<&Path>, _lobby: Option<u32>) -> Result<()> {
    Ok(())
}

pub fn status() -> Result<()> {
    println!("service: not available on macOS (the lobby hosts; start at login: {})", if auto_start_enabled() { "on" } else { "off" });
    Ok(())
}

pub fn current_process_is_system() -> bool {
    false
}

pub fn process_image_path(_pid: u32) -> Option<PathBuf> {
    None
}

pub fn service_pid() -> Option<u32> {
    None
}

pub fn spawn_in_active_console_user(_exe: &Path) -> Result<u32> {
    bail!("the background service is Windows only")
}

pub fn stop_service_and_wait_exit() -> Result<Option<u32>> {
    Ok(None)
}

pub fn start_service_fresh() -> Result<u32> {
    bail!("the background service is Windows only")
}
