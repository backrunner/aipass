#[cfg(target_os = "macos")]
mod macos_uninstall;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use anyhow::Context;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use aipass_storage::atomic_write_bytes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Command;

#[derive(Clone, Debug)]
pub struct AgentAutostartStatus {
    pub service_name: String,
    pub registered: bool,
    pub running: bool,
    pub install_path: Option<PathBuf>,
    pub supervisor_path: Option<PathBuf>,
    pub agent_binary: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct TrayAutostartStatus {
    pub service_name: String,
    pub registered: bool,
    pub running: bool,
    pub install_path: Option<PathBuf>,
    pub supervisor_path: Option<PathBuf>,
    pub desktop_binary: Option<PathBuf>,
}

pub fn install_autostart(agent_binary: &Path, vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::install(agent_binary, vault_dir)
}

#[cfg(target_os = "macos")]
pub fn ensure_autostart(agent_binary: &Path, vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::ensure(agent_binary, vault_dir)
}

/// Suspend the macOS supervisor without sending another IPC request to the
/// agent. Update recovery uses this after the agent has already been found
/// unavailable, so a wedged process cannot add another request timeout.
#[cfg(target_os = "macos")]
pub fn suspend_autostart(vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::suspend(vault_dir)
}

pub fn uninstall_autostart(vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::uninstall(vault_dir)
}

#[cfg(target_os = "macos")]
pub(crate) fn uninstall_owned_macos_agent(agent: &Path, vault: &Path) -> Result<()> {
    macos_uninstall::run(agent, vault)
}
#[cfg(target_os = "macos")]
pub(crate) fn ensure_macos_agent_stopped(agent: &Path) -> Result<()> {
    macos_uninstall::ensure_stopped(agent)
}

#[cfg(windows)]
pub(crate) fn owned_windows_vaults(agent: &Path) -> Result<Vec<PathBuf>> {
    imp::owned_vaults(agent)
}

pub fn stop_autostart(vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::stop(vault_dir)
}

pub fn query_autostart(vault_dir: &Path) -> Result<AgentAutostartStatus> {
    imp::query(vault_dir)
}

pub fn install_tray_autostart(
    desktop_binary: &Path,
    vault_dir: &Path,
) -> Result<TrayAutostartStatus> {
    imp::install_tray(desktop_binary, vault_dir)
}

#[cfg(target_os = "macos")]
pub fn install_tray_autostart_with_socket(
    desktop_binary: &Path,
    vault_dir: &Path,
    singleton_socket: &Path,
) -> Result<TrayAutostartStatus> {
    imp::install_tray_with_socket(desktop_binary, vault_dir, singleton_socket)
}

#[cfg(target_os = "macos")]
pub fn ensure_tray_autostart_with_socket(
    desktop_binary: &Path,
    vault_dir: &Path,
    singleton_socket: &Path,
) -> Result<TrayAutostartStatus> {
    imp::ensure_tray_with_socket(desktop_binary, vault_dir, singleton_socket)
}

pub fn uninstall_tray_autostart(vault_dir: &Path) -> Result<TrayAutostartStatus> {
    imp::uninstall_tray(vault_dir)
}

#[cfg(target_os = "macos")]
pub fn uninstall_tray_autostart_with_socket(
    vault_dir: &Path,
    singleton_socket: &Path,
) -> Result<TrayAutostartStatus> {
    imp::uninstall_tray_with_socket(vault_dir, singleton_socket)
}

pub fn stop_tray_autostart(vault_dir: &Path) -> Result<TrayAutostartStatus> {
    imp::stop_tray(vault_dir)
}

#[cfg(target_os = "macos")]
pub fn stop_tray_autostart_with_socket(
    vault_dir: &Path,
    singleton_socket: &Path,
) -> Result<TrayAutostartStatus> {
    imp::stop_tray_with_socket(vault_dir, singleton_socket)
}

/// Pause tray supervision while the desktop itself installs an update.
/// Unlike stop, this must neither signal the desktop child nor send it Quit.
#[cfg(target_os = "macos")]
pub fn suspend_tray_autostart(vault_dir: &Path) -> Result<TrayAutostartStatus> {
    imp::suspend_tray(vault_dir)
}

/// Stop supervision on explicit desktop quit, including a pre-rename
/// supervisor. A development build must leave another installation alone.
#[cfg(target_os = "macos")]
pub fn suspend_owned_tray(desktop: &Path, vault: &Path) -> Result<()> {
    imp::suspend_owned_tray(desktop, vault)
}

pub fn query_tray_autostart(vault_dir: &Path) -> Result<TrayAutostartStatus> {
    imp::query_tray(vault_dir)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shutdown_agent(vault_dir: &Path) {
    if let Ok(client) = crate::client::AgentClient::for_vault(vault_dir.to_path_buf()) {
        let _ = client.shutdown();
    }
}

fn tray_service_name(vault_dir: &Path) -> Result<String> {
    Ok(format!(
        "com.aipass.tray.{}",
        crate::paths::namespace_for_vault_dir(vault_dir)?
    ))
}

#[cfg(any(windows, test))]
mod windows_command;
#[cfg(windows)]
mod windows_registry;

/// Remove only login entries pointing at this exact installed desktop. An
/// uninstaller must also clean entries for custom vaults, without touching dev
/// installations or another copy of AIPass.
#[cfg(windows)]
pub fn uninstall_windows_tray_entries(desktop: &Path) -> Result<()> {
    imp::uninstall_entries(desktop)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    mod launchd;
    use crate::paths::agent_service_name;
    use aipass_agent_protocol::{read_frame, write_frame};
    use interprocess::local_socket::{prelude::*, GenericFilePath, Stream};
    use launchd::*;

    pub(super) fn install(agent_binary: &Path, vault_dir: &Path) -> Result<AgentAutostartStatus> {
        install_agent(agent_binary, vault_dir, true)
    }

    pub(super) fn ensure(agent_binary: &Path, vault_dir: &Path) -> Result<AgentAutostartStatus> {
        install_agent(agent_binary, vault_dir, false)
    }

    fn install_agent(
        agent_binary: &Path,
        vault_dir: &Path,
        force_reload: bool,
    ) -> Result<AgentAutostartStatus> {
        let service_name = agent_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        let agent_binary = absolute_path(agent_binary);
        let vault_dir = absolute_path(vault_dir);

        let supervisor = macos_supervisor_script(
            &service_name,
            &paths.plist_path,
            &agent_binary,
            &vault_dir,
            &paths.out_log,
            &paths.err_log,
        );
        let plist = macos_plist(&service_name, &paths, false);
        ensure_service(&service_name, &paths, &supervisor, &plist, force_reload)?;
        retire_legacy(&service_name, &agent_binary, &vault_dir, force_reload)?;

        Ok(AgentAutostartStatus {
            service_name: service_name.clone(),
            registered: paths.plist_path.exists(),
            running: launch_agent_running(&service_name)?,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            agent_binary: Some(agent_binary),
        })
    }

    pub(super) fn uninstall(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        let service_name = agent_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        retire_matching_legacy(&service_name, &paths, vault_dir)?;
        unload_launch_agent(&service_name)?;
        shutdown_agent(vault_dir);
        let _ = fs::remove_file(&paths.plist_path);
        let _ = fs::remove_file(&paths.supervisor_path);
        Ok(AgentAutostartStatus {
            service_name,
            registered: false,
            running: false,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            agent_binary: None,
        })
    }

    pub(super) fn stop(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        let status = suspend(vault_dir)?;
        shutdown_agent(vault_dir);
        Ok(status)
    }

    pub(super) fn suspend(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        let service_name = agent_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        retire_matching_legacy(&service_name, &paths, vault_dir)?;
        unload_launch_agent(&service_name)?;
        Ok(AgentAutostartStatus {
            service_name,
            registered: paths.plist_path.exists(),
            running: false,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            agent_binary: None,
        })
    }

    pub(super) fn query(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        let service_name = agent_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        Ok(AgentAutostartStatus {
            service_name: service_name.clone(),
            registered: paths.plist_path.exists(),
            running: launch_agent_running(&service_name)?,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            agent_binary: None,
        })
    }

    pub(super) fn install_tray(
        desktop_binary: &Path,
        vault_dir: &Path,
    ) -> Result<TrayAutostartStatus> {
        let singleton_socket = default_singleton_socket()?;
        install_tray_with_socket(desktop_binary, vault_dir, &singleton_socket)
    }

    pub(super) fn install_tray_with_socket(
        desktop_binary: &Path,
        vault_dir: &Path,
        singleton_socket: &Path,
    ) -> Result<TrayAutostartStatus> {
        install_tray_impl(desktop_binary, vault_dir, singleton_socket, true)
    }

    pub(super) fn ensure_tray_with_socket(
        desktop_binary: &Path,
        vault_dir: &Path,
        singleton_socket: &Path,
    ) -> Result<TrayAutostartStatus> {
        install_tray_impl(desktop_binary, vault_dir, singleton_socket, false)
    }

    fn install_tray_impl(
        desktop_binary: &Path,
        vault_dir: &Path,
        singleton_socket: &Path,
        force_reload: bool,
    ) -> Result<TrayAutostartStatus> {
        let service_name = tray_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        let desktop_binary = absolute_path(desktop_binary);
        let vault_dir = absolute_path(vault_dir);

        let supervisor = macos_tray_supervisor_script(
            &service_name,
            &paths.plist_path,
            &desktop_binary,
            &vault_dir,
            &paths.out_log,
            &paths.err_log,
            &paths.stop_child_path,
            singleton_socket,
        )?;
        let plist = macos_plist(&service_name, &paths, true);
        clear_stop_flag(&paths)?;
        ensure_service(&service_name, &paths, &supervisor, &plist, force_reload)?;
        retire_legacy(&service_name, &desktop_binary, &vault_dir, true)?;

        Ok(TrayAutostartStatus {
            service_name: service_name.clone(),
            registered: paths.plist_path.exists(),
            running: launch_agent_running(&service_name)?,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            desktop_binary: Some(desktop_binary),
        })
    }

    pub(super) fn uninstall_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        let singleton_socket = default_singleton_socket()?;
        uninstall_tray_with_socket(vault_dir, &singleton_socket)
    }

    pub(super) fn uninstall_tray_with_socket(
        vault_dir: &Path,
        singleton_socket: &Path,
    ) -> Result<TrayAutostartStatus> {
        let service_name = tray_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        let _ = write_stop_child_flag(&paths.stop_child_path);
        retire_matching_legacy(&service_name, &paths, vault_dir)?;
        unload_launch_agent(&service_name)?;
        request_tray_exit(singleton_socket);
        let _ = fs::remove_file(&paths.plist_path);
        let _ = fs::remove_file(&paths.supervisor_path);
        Ok(TrayAutostartStatus {
            service_name,
            registered: false,
            running: false,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            desktop_binary: None,
        })
    }

    pub(super) fn stop_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        let singleton_socket = default_singleton_socket()?;
        stop_tray_with_socket(vault_dir, &singleton_socket)
    }

    pub(super) fn stop_tray_with_socket(
        vault_dir: &Path,
        singleton_socket: &Path,
    ) -> Result<TrayAutostartStatus> {
        let service_name = tray_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        let _ = write_stop_child_flag(&paths.stop_child_path);
        retire_matching_legacy(&service_name, &paths, vault_dir)?;
        unload_launch_agent(&service_name)?;
        request_tray_exit(singleton_socket);
        Ok(TrayAutostartStatus {
            service_name,
            registered: paths.plist_path.exists(),
            running: false,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            desktop_binary: None,
        })
    }

    pub(super) fn query_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        let service_name = tray_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        Ok(TrayAutostartStatus {
            service_name: service_name.clone(),
            registered: paths.plist_path.exists(),
            running: launch_agent_running(&service_name)?,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            desktop_binary: None,
        })
    }

    pub(super) fn suspend_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        let service_name = tray_service_name(vault_dir)?;
        let paths = macos_paths(&service_name)?;
        retire_matching_legacy(&service_name, &paths, vault_dir)?;
        suspend_tray_service(&service_name, &paths)?;
        Ok(TrayAutostartStatus {
            service_name,
            registered: paths.plist_path.exists(),
            running: false,
            install_path: Some(paths.plist_path),
            supervisor_path: Some(paths.supervisor_path),
            desktop_binary: None,
        })
    }

    pub(super) fn suspend_owned_tray(desktop: &Path, vault: &Path) -> Result<()> {
        let service = tray_service_name(vault)?;
        let paths = macos_paths(&service)?;
        retire_legacy(&service, desktop, vault, true)?;
        if owns_supervisor(&paths, "DESKTOP", desktop, vault)? {
            suspend_tray_service(&service, &paths)?;
        }
        Ok(())
    }

    fn suspend_tray_service(service_name: &str, paths: &MacosAutostartPaths) -> Result<()> {
        clear_stop_flag(paths)?;
        // The tray LaunchAgent abandons its process group on unload. Its
        // TERM handler also leaves the child alive without the stop flag.
        // The caller is that child when the app was started at login.
        unload_launch_agent(service_name)
    }

    struct MacosAutostartPaths {
        plist_path: PathBuf,
        supervisor_path: PathBuf,
        log_dir: PathBuf,
        out_log: PathBuf,
        err_log: PathBuf,
        supervisor_log: PathBuf,
        supervisor_err_log: PathBuf,
        stop_child_path: PathBuf,
    }

    fn file_matches(path: &Path, expected: &[u8], executable: bool) -> bool {
        let contents_match = fs::read(path).is_ok_and(|contents| contents == expected);
        if !contents_match || !executable {
            return contents_match;
        }
        fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    fn macos_paths(service_name: &str) -> Result<MacosAutostartPaths> {
        Ok(macos_paths_in(&home_dir()?, service_name))
    }

    fn macos_paths_in(home: &Path, service_name: &str) -> MacosAutostartPaths {
        let log_dir = home.join("Library").join("Logs").join("AIPass");
        MacosAutostartPaths {
            plist_path: home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{service_name}.plist")),
            supervisor_path: home
                .join(".aipass")
                .join("autostart")
                .join(format!("{service_name}.sh")),
            out_log: log_dir.join(format!("{service_name}.out.log")),
            err_log: log_dir.join(format!("{service_name}.err.log")),
            supervisor_log: log_dir.join(format!("{service_name}.supervisor.out.log")),
            supervisor_err_log: log_dir.join(format!("{service_name}.supervisor.err.log")),
            stop_child_path: home
                .join(".aipass")
                .join("autostart")
                .join(format!("{service_name}.stop-child")),
            log_dir,
        }
    }

    fn macos_plist(
        service_name: &str,
        paths: &MacosAutostartPaths,
        abandon_process_group: bool,
    ) -> String {
        // The original dev.aipass.* jobs predate the Aqua metadata.
        let metadata = if service_name.starts_with("dev.aipass.") {
            ""
        } else {
            "  <key>LimitLoadToSessionType</key>\n  <string>Aqua</string>\n  <key>ProcessType</key>\n  <string>Background</string>\n"
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{}</string>
{metadata}  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>AbandonProcessGroup</key>
  <{}/>
  <key>StandardOutPath</key>
  <string>{}</string>
  <key>StandardErrorPath</key>
  <string>{}</string>
</dict>
</plist>
"#,
            xml_escape(service_name),
            xml_escape(&paths.supervisor_path.display().to_string()),
            abandon_process_group,
            xml_escape(&paths.supervisor_log.display().to_string()),
            xml_escape(&paths.supervisor_err_log.display().to_string()),
        )
    }

    fn macos_supervisor_script(
        service_name: &str,
        plist_path: &Path,
        agent_binary: &Path,
        vault_dir: &Path,
        out_log: &Path,
        err_log: &Path,
    ) -> String {
        format!(
            r#"#!/bin/sh
set -u

LABEL={}
PLIST={}
AGENT={}
VAULT={}
OUT_LOG={}
ERR_LOG={}
child=""

cleanup() {{
  rm -f "$PLIST" "$0"
  launchctl remove "$LABEL" >/dev/null 2>&1 || true
}}

terminate() {{
  if [ -n "$child" ]; then
    kill "$child" >/dev/null 2>&1 || true
    wait "$child" >/dev/null 2>&1 || true
  fi
  exit 0
}}

trap terminate TERM INT

if [ ! -x "$AGENT" ]; then
  cleanup
  exit 0
fi

agent_running() {{
  pgrep -f "aipass-agent --vault $VAULT" >/dev/null 2>&1
}}

wait_for_existing_agent() {{
  while agent_running; do
    sleep 2
  done
}}

while [ -x "$AGENT" ]; do
  wait_for_existing_agent
  AIPASS_AGENT_SUPPRESS_TRAY=1 "$AGENT" --vault "$VAULT" >>"$OUT_LOG" 2>>"$ERR_LOG" &
  child=$!
  while kill -0 "$child" >/dev/null 2>&1; do
    if [ ! -x "$AGENT" ]; then
      kill "$child" >/dev/null 2>&1 || true
      wait "$child" >/dev/null 2>&1 || true
      cleanup
      exit 0
    fi
    sleep 1
  done
  wait "$child" >/dev/null 2>&1 || true
  child=""
  sleep 2
done

cleanup
"#,
            shell_quote(service_name),
            shell_quote(&plist_path.display().to_string()),
            shell_quote(&agent_binary.display().to_string()),
            shell_quote(&vault_dir.display().to_string()),
            shell_quote(&out_log.display().to_string()),
            shell_quote(&err_log.display().to_string()),
        )
    }

    // Each argument maps to a named LaunchAgent/supervisor value in the shell script.
    #[allow(clippy::too_many_arguments)]
    fn macos_tray_supervisor_script(
        service_name: &str,
        plist_path: &Path,
        desktop_binary: &Path,
        vault_dir: &Path,
        out_log: &Path,
        err_log: &Path,
        stop_child_path: &Path,
        singleton_socket: &Path,
    ) -> Result<String> {
        Ok(format!(
            r#"#!/bin/sh
set -u

LABEL={}
PLIST={}
DESKTOP={}
VAULT={}
OUT_LOG={}
ERR_LOG={}
SINGLETON_SOCKET={}
STOP_CHILD={}
child=""

cleanup() {{
  rm -f "$PLIST" "$0" "$STOP_CHILD"
  launchctl remove "$LABEL" >/dev/null 2>&1 || true
}}

terminate() {{
  if [ -f "$STOP_CHILD" ]; then
    rm -f "$STOP_CHILD"
    if [ -n "$child" ]; then
      kill "$child" >/dev/null 2>&1 || true
      wait "$child" >/dev/null 2>&1 || true
    fi
  fi
  exit 0
}}

# The shell defers TERM while a foreground command runs. Even pgrep
# can stall under load. wait is interruptible and preserves the exit code.
interruptible() {{
  "$@" &
  wait "$!"
}}

desktop_running() {{
  interruptible pgrep -f "$DESKTOP" >/dev/null 2>&1
}}

wait_for_existing_desktop() {{
  while desktop_running; do
    interruptible sleep 2
  done
}}

trap terminate TERM INT

if [ ! -x "$DESKTOP" ]; then
  cleanup
  exit 0
fi

socket_dir=${{SINGLETON_SOCKET%/*}}
if [ "$socket_dir" != "$SINGLETON_SOCKET" ] && [ ! -d "$socket_dir" ]; then
  interruptible mkdir -p "$socket_dir" >/dev/null 2>&1 || true
fi

while [ -x "$DESKTOP" ]; do
  wait_for_existing_desktop
  AIPASS_WINDOW_TARGET=tray AIPASS_VAULT_DIR="$VAULT" "$DESKTOP" >>"$OUT_LOG" 2>>"$ERR_LOG" &
  child=$!
  while kill -0 "$child" >/dev/null 2>&1; do
    if [ ! -x "$DESKTOP" ]; then
      kill "$child" >/dev/null 2>&1 || true
      wait "$child" >/dev/null 2>&1 || true
      cleanup
      exit 0
    fi
    interruptible sleep 1
  done
  wait "$child" >/dev/null 2>&1 || true
  child=""
  interruptible sleep 2
done

cleanup
"#,
            shell_quote(service_name),
            shell_quote(&plist_path.display().to_string()),
            shell_quote(&desktop_binary.display().to_string()),
            shell_quote(&vault_dir.display().to_string()),
            shell_quote(&out_log.display().to_string()),
            shell_quote(&err_log.display().to_string()),
            shell_quote(&singleton_socket.display().to_string()),
            shell_quote(&stop_child_path.display().to_string()),
        ))
    }

    fn default_singleton_socket() -> Result<PathBuf> {
        Ok(desktop_runtime_dir()?.join("desktop-tray.sock"))
    }

    fn write_stop_child_flag(path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(atomic_write_bytes(path, b"stop\n")?)
    }

    fn request_tray_exit(socket_path: &Path) {
        let Ok(name) = socket_path.to_path_buf().to_fs_name::<GenericFilePath>() else {
            return;
        };
        let Ok(mut stream) = Stream::connect(name) else {
            return;
        };
        let request = serde_json::json!({
            "version": "0.0.0",
            "target": "tray",
            "command": "quit",
        });
        if write_frame(&mut stream, &request).is_ok() {
            let _: Result<serde_json::Value> = read_frame(&mut stream);
        }
    }

    fn desktop_runtime_dir() -> Result<PathBuf> {
        if let Some(explicit) = std::env::var_os("AIPASS_DESKTOP_RUNTIME_DIR") {
            Ok(PathBuf::from(explicit))
        } else {
            Ok(home_dir()?
                .join(".aipass")
                .join("run")
                .join("aipass-desktop"))
        }
    }

    #[cfg(test)]
    mod tests;
}

#[cfg(any(target_os = "linux", all(test, unix)))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[path = "autostart/linux_tray.rs"]
mod linux_tray;

#[cfg(any(target_os = "linux", all(test, unix)))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[path = "autostart/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as imp;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod imp {
    use super::*;

    pub(super) fn install(_agent_binary: &Path, vault_dir: &Path) -> Result<AgentAutostartStatus> {
        unsupported(vault_dir)
    }

    pub(super) fn uninstall(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        unsupported(vault_dir)
    }

    pub(super) fn stop(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        unsupported(vault_dir)
    }

    pub(super) fn query(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        unsupported(vault_dir)
    }

    pub(super) fn install_tray(
        _desktop_binary: &Path,
        vault_dir: &Path,
    ) -> Result<TrayAutostartStatus> {
        unsupported_tray(vault_dir)
    }

    pub(super) fn uninstall_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        unsupported_tray(vault_dir)
    }

    pub(super) fn stop_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        unsupported_tray(vault_dir)
    }

    pub(super) fn query_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        unsupported_tray(vault_dir)
    }

    fn unsupported(vault_dir: &Path) -> Result<AgentAutostartStatus> {
        Ok(AgentAutostartStatus {
            service_name: crate::paths::agent_service_name(vault_dir)?,
            registered: false,
            running: false,
            install_path: None,
            supervisor_path: None,
            agent_binary: None,
        })
    }

    fn unsupported_tray(vault_dir: &Path) -> Result<TrayAutostartStatus> {
        Ok(TrayAutostartStatus {
            service_name: tray_service_name(vault_dir)?,
            registered: false,
            running: false,
            install_path: None,
            supervisor_path: None,
            desktop_binary: None,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn write_supervisor(path: &Path, contents: &str) -> Result<()> {
    atomic_write_bytes(path, contents.as_bytes())?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|dir| dir.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn systemd_quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    )
}

#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
