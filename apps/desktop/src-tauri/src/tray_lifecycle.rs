//! Repair and quit actions shared by native tray frontends.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn install_login_agent_async(app: AppHandle, feedback: TrayFeedback) {
    thread::spawn(move || {
        let result = crate::runtime_lifecycle::RUNTIME
            .register()
            .and_then(|registering| {
                let client = agent_client(&app)?;
                let desktop_binary = std::env::current_exe().map_err(|err| err.to_string())?;
                // Windows login starts the hidden desktop, which owns Agent
                // readiness. Normal tray repair must not require SCM/admin.
                #[cfg(not(windows))]
                {
                    let agent_binary =
                        aipass_agent::agent_binary_path().map_err(|err| err.to_string())?;
                    aipass_agent::install_agent_autostart(&agent_binary, &client.config.vault_dir)
                        .map_err(|err| err.to_string())?;
                }
                install_tray_autostart_for_current_desktop(
                    &desktop_binary,
                    &client.config.vault_dir,
                )?;
                drop(registering);
                ensure_agent_running_for_desktop(&client)
            });
        match result {
            Ok(_) => {
                feedback.reset_repair_text();
                refresh_status(&app, &feedback);
            }
            Err(err) => {
                eprintln!("failed to install AIPass agent autostart: {err}");
                feedback.agent_transient(&tr("tray.agent.autostartFailed"));
            }
        }
    });
}

fn prepare_quit(app: &AppHandle) -> Result<(), String> {
    let mut quitting = crate::runtime_lifecycle::RUNTIME.quit()?;
    #[cfg(target_os = "macos")]
    {
        // Drain registration before unloading supervision. Do not send
        // Quit to our own singleton or kill its child mid-shutdown.
        if !crate::singleton::should_install_tray_autostart() || crate::runtime_check::active() {
            return Ok(());
        }
        let stopped = agent_client(app).and_then(|client| {
            let desktop = std::env::current_exe().map_err(|err| err.to_string())?;
            aipass_agent::autostart::suspend_owned_tray(&desktop, &client.config.vault_dir)
                .map_err(|err| err.to_string())
        });
        if let Err(err) = stopped {
            *quitting = false;
            return Err(err);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, &mut quitting);
    Ok(())
}

pub(crate) fn finish_exit(_app: &AppHandle) {
    let _ = crate::secret_clipboard::clear_now();
    // AppKit's Quit menu, Cmd-Q and Dock termination can deliver Exit
    // directly. Never wait on a bundle installer that needs this event loop.
    #[cfg(target_os = "macos")]
    if !crate::ALLOW_PROCESS_EXIT.load(Ordering::SeqCst) {
        if let Ok(_no_update) = crate::runtime_lifecycle::RUNTIME.agent() {
            let _ = crate::logging::log_event("desktop.quit.requested", &[("source", "appkit")]);
            if let Err(err) = prepare_quit(_app) {
                eprintln!("failed to suspend tray during native quit: {err}");
            }
        }
    }
    let _ = crate::logging::log_event("desktop.exit.completed", &[]);
}

pub(super) fn quit_aipass_async(app: AppHandle, feedback: TrayFeedback) {
    static PENDING: AtomicBool = AtomicBool::new(false);
    if PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(move || {
        let _ = crate::logging::log_event("desktop.quit.requested", &[("source", "tray")]);
        let result = prepare_quit(&app);
        if let Err(err) = result {
            PENDING.store(false, Ordering::SeqCst);
            eprintln!("failed to stop AIPass tray autostart before quit: {err}");
            feedback.agent_transient(&tr("tray.quitFailed"));
            return;
        }
        crate::ALLOW_PROCESS_EXIT.store(true, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        crate::tray_swift::shutdown();
        let _ = crate::logging::log_event("desktop.quit.exiting", &[]);
        app.exit(0);
    });
}
