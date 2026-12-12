//! User-domain LaunchAgents. A stopped login item can be loaded again
//! without changing either file observed by Background Task Management.
use super::*;
use anyhow::{bail, ensure};
use std::time::{Duration, Instant};

fn domain() -> String {
    format!("gui/{}", rustix::process::getuid().as_raw())
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("failed to run launchctl")
}

pub(super) fn launch_agent_running(name: &str) -> Result<bool> {
    let output = launchctl(&["print", &format!("{}/{name}", domain())])?;
    match output.status.code() {
        Some(0) => Ok(true),
        // launchctl reports an unknown service as 113. Execution errors
        // and an inaccessible domain are not proof of a successful quit.
        Some(113) => Ok(false),
        _ => bail!(
            "cannot inspect {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

pub(super) fn unload_launch_agent(name: &str) -> Result<()> {
    if !launch_agent_running(name)? {
        return Ok(());
    }
    let output = launchctl(&["bootout", &format!("{}/{name}", domain())])?;
    if !output.status.success() && launch_agent_running(name)? {
        // Some versions reject bootout from a descendant of the job.
        // Only use the compatibility operation if the service remains.
        let fallback = launchctl(&["remove", name])?;
        ensure!(
            fallback.status.success() || !launch_agent_running(name)?,
            "cannot stop {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // bootout may return before the shell has run its TERM trap. Never
    // race bootstrap against a removing job, or exit under live supervision.
    let deadline = Instant::now() + Duration::from_secs(4);
    while launch_agent_running(name)? {
        ensure!(
            Instant::now() < deadline,
            "AIPass supervisor {name} did not stop"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

pub(super) fn load_launch_agent(name: &str, plist: &Path) -> Result<()> {
    let output = launchctl(&["bootstrap", &domain(), &plist.to_string_lossy()])?;
    // RunAtLoad may have started the supervisor. Kickstart without -k
    // requests immediate execution without killing an existing child.
    if output.status.success() {
        let _ = launchctl(&["kickstart", &format!("{}/{name}", domain())])?;
    }
    ensure!(
        launch_agent_running(name)?,
        "cannot load {name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub(super) fn ensure_service(
    name: &str,
    paths: &MacosAutostartPaths,
    supervisor: &str,
    plist: &str,
    force: bool,
) -> Result<()> {
    let script_current = file_matches(&paths.supervisor_path, supervisor.as_bytes(), true);
    let plist_current = file_matches(&paths.plist_path, plist.as_bytes(), false);
    let loaded = launch_agent_running(name)?;
    if !force && script_current && plist_current && loaded {
        return Ok(());
    }

    fs::create_dir_all(&paths.log_dir)?;
    if !script_current {
        fs::create_dir_all(
            paths
                .supervisor_path
                .parent()
                .context("invalid supervisor path")?,
        )?;
        write_supervisor(&paths.supervisor_path, supervisor)?;
    }
    if !plist_current {
        fs::create_dir_all(
            paths
                .plist_path
                .parent()
                .context("invalid LaunchAgent path")?,
        )?;
        atomic_write_bytes(&paths.plist_path, plist.as_bytes())?;
    }
    if loaded {
        unload_launch_agent(name)?;
    }
    if force {
        let _ = launchctl(&["enable", &format!("{}/{name}", domain())])?;
    }
    load_launch_agent(name, &paths.plist_path)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn clear_stop_flag(paths: &MacosAutostartPaths) -> Result<()> {
    remove_if_present(&paths.stop_child_path)
}

fn supervisor_text(paths: &MacosAutostartPaths) -> Result<Option<String>> {
    match fs::read_to_string(&paths.supervisor_path) {
        Ok(script) => Ok(Some(script)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn assignment(key: &str, value: &Path) -> String {
    format!("{key}={}", shell_quote(&value.to_string_lossy()))
}

pub(super) fn owns_supervisor(
    paths: &MacosAutostartPaths,
    key: &str,
    binary: &Path,
    vault: &Path,
) -> Result<bool> {
    let expected = assignment(key, binary);
    let vault = assignment("VAULT", vault);
    Ok(supervisor_text(paths)?.is_some_and(|script| {
        script.lines().any(|line| line == expected) && script.lines().any(|line| line == vault)
    }))
}

fn legacy_label(name: &str) -> Result<(&'static str, String)> {
    if let Some(ns) = name.strip_prefix("com.aipass.tray.") {
        Ok(("DESKTOP", format!("dev.aipass.desktop.tray.{ns}")))
    } else {
        let ns = name
            .strip_prefix("com.aipass.agent.")
            .context("unknown login service")?;
        Ok(("AGENT", format!("dev.aipass.agent.{ns}")))
    }
}

pub(super) fn retire_legacy(
    name: &str,
    binary: &Path,
    vault: &Path,
    allow_stop: bool,
) -> Result<()> {
    let (key, old) = legacy_label(name)?;
    retire_if_owned(
        &old,
        &macos_paths(&old)?,
        &assignment(key, binary),
        vault,
        allow_stop,
    )
}

// Stop/uninstall callers identify the current installation by its generated
// supervisor. Compare the quoted assignments literally, never source a script.
pub(super) fn retire_matching_legacy(
    name: &str,
    paths: &MacosAutostartPaths,
    vault: &Path,
) -> Result<()> {
    let (key, old) = legacy_label(name)?;
    let legacy = macos_paths(&old)?;
    if !legacy.supervisor_path.try_exists()? {
        return Ok(());
    }
    let Some(script) = supervisor_text(paths)? else {
        return Ok(());
    };
    let prefix = format!("{key}=");
    if let Some(binary) = script.lines().find(|line| line.starts_with(&prefix)) {
        retire_if_owned(&old, &legacy, binary, vault, true)?;
    }
    Ok(())
}

pub(super) fn retire_if_owned(
    name: &str,
    paths: &MacosAutostartPaths,
    binary_line: &str,
    vault: &Path,
    allow_stop: bool,
) -> Result<()> {
    let Some(script) = supervisor_text(paths)? else {
        return Ok(());
    };
    let label = format!("LABEL={}", shell_quote(name));
    let vault_line = assignment("VAULT", vault);
    let plist_line = assignment("PLIST", &paths.plist_path);
    if ![label.as_str(), &vault_line, &plist_line, binary_line]
        .iter()
        .all(|expected| script.lines().any(|line| line == *expected))
    {
        return Ok(());
    }
    let tray = name.starts_with("dev.aipass.desktop.tray.");
    // Only retire the known pre-rename plist, including its child-lifetime
    // policy. An unrelated installation or hand-written job is left alone.
    let expected = macos_plist(name, paths, tray);
    if !file_matches(&paths.plist_path, expected.as_bytes(), false) {
        return Ok(());
    }
    // The old Agent job kills its child on unload. Defer retirement of a
    // live session to explicit repair/stop/update instead of dropping a proxy.
    if !tray
        && !allow_stop
        && crate::paths::agent_socket_path(vault)?.try_exists()?
        && launch_agent_running(name)?
    {
        return Ok(());
    }
    if tray {
        suspend_tray_service(name, paths)?;
    } else {
        unload_launch_agent(name)?;
    }
    remove_if_present(&paths.plist_path)?;
    remove_if_present(&paths.supervisor_path)
}
