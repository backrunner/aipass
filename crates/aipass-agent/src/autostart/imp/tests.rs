use super::*;
use std::process::Stdio;

#[test]
fn suspending_tray_supervision_preserves_the_desktop_child() {
    let temp = tempfile::Builder::new()
        .prefix("aipass-tray-")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = MacosAutostartPaths {
        plist_path: temp.path().join("tray.plist"),
        supervisor_path: temp.path().join("supervisor.sh"),
        log_dir: temp.path().to_path_buf(),
        out_log: temp.path().join("out.log"),
        err_log: temp.path().join("err.log"),
        supervisor_log: temp.path().join("supervisor.out.log"),
        supervisor_err_log: temp.path().join("supervisor.err.log"),
        stop_child_path: temp.path().join("stop-child"),
    };
    let service_name = format!("com.aipass.test.tray.{}", uuid::Uuid::new_v4());
    let desktop = temp.path().join("desktop.sh");
    let pid_path = temp.path().join("desktop.pid");
    write_supervisor(
                &desktop,
                &format!(
                    "#!/bin/sh\necho $$ > {pid}.pending\nmv {pid}.pending {pid}\n/bin/sleep 300 &\nchild=$!\ntrap 'kill \"$child\"; exit' TERM INT\nwait \"$child\"\n",
                    pid = shell_quote(&pid_path.display().to_string())
                ),
            )
            .unwrap();
    let script = macos_tray_supervisor_script(
        &service_name,
        &paths.plist_path,
        &desktop,
        &temp.path().join("vault"),
        &paths.out_log,
        &paths.err_log,
        &paths.stop_child_path,
        &temp.path().join("desktop.sock"),
    )
    .unwrap();
    write_supervisor(&paths.supervisor_path, &script).unwrap();
    fs::write(&paths.plist_path, macos_plist(&service_name, &paths, true)).unwrap();

    // Only register this fixture's unique service; never change HOME
    // or touch the user's real AIPass LaunchAgents or vault.
    struct Cleanup<'a> {
        service: &'a str,
        paths: &'a MacosAutostartPaths,
        pid_path: &'a Path,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = write_stop_child_flag(&self.paths.stop_child_path);
            let _ = unload_launch_agent(self.service);
            if let Ok(pid) = fs::read_to_string(self.pid_path) {
                let _ = Command::new("kill")
                    .arg(pid.trim())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    let _cleanup = Cleanup {
        service: &service_name,
        paths: &paths,
        pid_path: &pid_path,
    };
    load_launch_agent(&service_name, &paths.plist_path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pid_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let pid = fs::read_to_string(&pid_path).expect("supervised desktop started");
    assert!(launch_agent_running(&service_name).unwrap());

    // A previous interrupted stop must not make suspension kill the
    // process that is about to replace the bundle.
    write_stop_child_flag(&paths.stop_child_path).unwrap();
    suspend_tray_service(&service_name, &paths).unwrap();
    assert!(!paths.stop_child_path.exists());
    assert!(!launch_agent_running(&service_name).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success());
    assert!(paths.plist_path.exists());
    assert!(paths.supervisor_path.exists());

    // Reopening (or recovering a failed update) must not re-publish
    // unchanged files to Background Task Management.
    let plist = fs::read_to_string(&paths.plist_path).unwrap();
    let identity = || {
        use std::os::unix::fs::MetadataExt;
        [&paths.plist_path, &paths.supervisor_path].map(|path| {
            let meta = fs::metadata(path).unwrap();
            (meta.ino(), meta.modified().unwrap())
        })
    };
    let before = identity();
    for _ in 0..2 {
        ensure_service(&service_name, &paths, &script, &plist, false).unwrap();
        assert_eq!(before, identity());
    }
    assert!(launch_agent_running(&service_name).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(fs::read_to_string(&pid_path).unwrap(), pid);
    suspend_tray_service(&service_name, &paths).unwrap();
    assert!(Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success());
    // User quit unloads supervision first and lets the desktop exit itself.
    // The next supervisor retry interval must not create another desktop.
    assert!(Command::new("kill")
        .args(["-TERM", pid.trim()])
        .status()
        .unwrap()
        .success());
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(!launch_agent_running(&service_name).unwrap());
    assert_eq!(fs::read_to_string(&pid_path).unwrap(), pid);
    assert!(!Command::new("kill")
        .args(["-0", pid.trim()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success());
}

#[test]
fn macos_agent_supervisor_waits_for_existing_agent_and_suppresses_tray_launch() {
    let script = macos_supervisor_script(
        "dev.aipass.agent.test",
        Path::new("/tmp/dev.aipass.agent.test.plist"),
        Path::new("/tmp/aipass-agent"),
        Path::new("/tmp/aipass-vault"),
        Path::new("/tmp/agent.out.log"),
        Path::new("/tmp/agent.err.log"),
    );

    assert!(script.contains("pgrep -f \"aipass-agent --vault $VAULT\""));
    assert!(script.contains("wait_for_existing_agent"));
    assert!(script.contains("AIPASS_AGENT_SUPPRESS_TRAY=1 \"$AGENT\" --vault \"$VAULT\""));
}

#[test]
fn macos_tray_supervisor_launches_tray_target_and_waits_for_existing_desktop() {
    let script = macos_tray_supervisor_script(
        "dev.aipass.desktop.tray.test",
        Path::new("/tmp/dev.aipass.desktop.tray.test.plist"),
        Path::new("/tmp/aipass-desktop"),
        Path::new("/tmp/aipass-vault"),
        Path::new("/tmp/tray.out.log"),
        Path::new("/tmp/tray.err.log"),
        Path::new("/tmp/tray.stop-child"),
        Path::new("/tmp/desktop-dev-bundle.sock"),
    )
    .expect("tray supervisor script");

    assert!(script.contains("interruptible pgrep -f \"$DESKTOP\""));
    assert!(script.contains("interruptible sleep 2"));
    assert!(script.contains("interruptible sleep 1"));
    assert!(script.contains("wait_for_existing_desktop"));
    assert!(script.contains("AIPASS_WINDOW_TARGET=tray AIPASS_VAULT_DIR=\"$VAULT\" \"$DESKTOP\""));
    assert!(script.contains("SINGLETON_SOCKET='/tmp/desktop-dev-bundle.sock'"));
    assert!(script.contains("STOP_CHILD="));
    assert!(script.contains("if [ -f \"$STOP_CHILD\" ]; then"));
}

#[test]
fn autostart_file_match_requires_current_contents_and_executable_supervisor() {
    let temp = tempfile::tempdir().unwrap();
    let supervisor_path = temp.path().join("service.sh");
    let plist_path = temp.path().join("service.plist");
    fs::write(&supervisor_path, "supervisor").unwrap();
    fs::write(&plist_path, "plist").unwrap();
    fs::set_permissions(&supervisor_path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(file_matches(&supervisor_path, b"supervisor", true));
    assert!(file_matches(&plist_path, b"plist", false));
    fs::set_permissions(&supervisor_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!file_matches(&supervisor_path, b"supervisor", true));
    fs::set_permissions(&supervisor_path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!file_matches(&supervisor_path, b"changed", true));
    assert!(!file_matches(&plist_path, b"changed", false));
}

#[test]
fn retire_only_the_matching_legacy_login_jobs() {
    let temp = tempfile::Builder::new()
        .prefix("aipass-migration-")
        .tempdir_in("/tmp")
        .unwrap();
    let vault = temp.path().join("vault with 'quotes'");
    let namespace = crate::paths::namespace_for_vault_dir(&vault).unwrap();
    let desktop = temp.path().join("AIPass fixture.sh");
    let pid_path = temp.path().join("legacy.pid");
    let pid = shell_quote(&pid_path.display().to_string());
    write_supervisor(
        &desktop,
        &format!(
            "#!/bin/sh\necho $$ > {pid}.pending\nmv {pid}.pending {pid}\nexec /bin/sleep 120\n"
        ),
    )
    .unwrap();
    let old = format!("dev.aipass.desktop.tray.{namespace}");
    let paths = macos_paths_in(temp.path(), &old);
    let script = macos_tray_supervisor_script(
        &old,
        &paths.plist_path,
        &desktop,
        &vault,
        &paths.out_log,
        &paths.err_log,
        &paths.stop_child_path,
        &temp.path().join("desktop.sock"),
    )
    .unwrap();
    let plist = macos_plist(&old, &paths, true);
    assert!(!plist.contains("LimitLoadToSessionType"));
    assert!(
        macos_plist(&tray_service_name(&vault).unwrap(), &paths, true)
            .contains("LimitLoadToSessionType")
    );

    struct Cleanup<'a>(&'a str, &'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = unload_launch_agent(self.0);
            if let Ok(pid) = fs::read_to_string(self.1) {
                let _ = Command::new("kill").arg(pid.trim()).status();
            }
        }
    }
    let _cleanup = Cleanup(&old, &pid_path);
    ensure_service(&old, &paths, &script, &plist, false).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !pid_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let pid = fs::read_to_string(&pid_path).expect("legacy child started");
    let owned = format!("DESKTOP={}", shell_quote(&desktop.display().to_string()));
    assert!(owns_supervisor(&paths, "DESKTOP", &desktop, &vault).unwrap());
    assert!(!owns_supervisor(&paths, "DESKTOP", Path::new("/other"), &vault).unwrap());
    retire_if_owned(&old, &paths, "DESKTOP='/other'", &vault, true).unwrap();
    retire_if_owned(&old, &paths, &owned, Path::new("/another-vault"), true).unwrap();
    assert!(paths.plist_path.is_file());
    assert!(launch_agent_running(&old).unwrap());

    write_stop_child_flag(&paths.stop_child_path).unwrap();
    retire_if_owned(&old, &paths, &owned, &vault, true).unwrap();
    assert!(!launch_agent_running(&old).unwrap());
    assert!(!paths.plist_path.exists());
    assert!(!paths.supervisor_path.exists());
    assert!(!paths.stop_child_path.exists());
    assert!(Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success());
    retire_if_owned(&old, &paths, &owned, &vault, true).unwrap();

    let old = format!("dev.aipass.agent.{namespace}");
    let paths = macos_paths_in(temp.path(), &old);
    let binary = temp.path().join("aipass-agent");
    let script = macos_supervisor_script(
        &old,
        &paths.plist_path,
        &binary,
        &vault,
        &paths.out_log,
        &paths.err_log,
    );
    let owned = format!("AGENT={}", shell_quote(&binary.display().to_string()));
    write_supervisor(&paths.supervisor_path, &script).unwrap();
    fs::write(&paths.plist_path, "foreign plist").unwrap();
    retire_if_owned(&old, &paths, &owned, &vault, true).unwrap();
    assert!(paths.plist_path.exists());
    fs::write(&paths.plist_path, macos_plist(&old, &paths, false)).unwrap();
    retire_if_owned(&old, &paths, &owned, &vault, true).unwrap();
    assert!(!paths.plist_path.exists());
    assert!(!paths.supervisor_path.exists());
}
