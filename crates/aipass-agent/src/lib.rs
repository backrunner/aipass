pub mod autostart;
pub mod bundled;
pub(crate) mod ccswitch;
pub mod claude_bridge;
pub mod claude_cli;
pub mod client;
pub mod cloudkit;
mod community;
pub(crate) mod control_panel;
pub mod desktop;
pub mod ipc;
pub(crate) mod language;
pub mod launcher;
pub mod logging;
pub(crate) mod oauth;
pub(crate) mod official_accounts;
pub(crate) mod operation_log;
pub mod paths;
mod plugin_wasi;
mod power;
pub mod pricing;
mod provider_plugins;
pub use plugin_wasi::run as run_wasi_plugin;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use provider_plugins::sandbox::run_native_plugin;
mod provider_runtime;
pub mod proxy_service;
pub mod server;
pub mod session;
mod subscription_import;
mod subscription_policy;
mod subscriptions;
pub(crate) mod sync_watch;
mod tool_credentials;
mod tool_switch;
pub mod updates;
pub(crate) mod usage_probe;
pub(crate) mod vault_sync;
pub(crate) mod websocket_capability;
#[cfg(windows)]
pub(crate) mod windows_process;
pub mod windows_service;

#[cfg(target_os = "macos")]
pub use autostart::{
    ensure_autostart as ensure_agent_autostart, ensure_tray_autostart_with_socket,
    install_tray_autostart_with_socket, stop_tray_autostart_with_socket,
    suspend_autostart as suspend_agent_autostart, suspend_tray_autostart,
    uninstall_tray_autostart_with_socket,
};
pub use autostart::{
    install_autostart as install_agent_autostart, install_tray_autostart,
    query_autostart as query_agent_autostart, query_tray_autostart,
    stop_autostart as stop_agent_autostart, stop_tray_autostart,
    uninstall_autostart as uninstall_agent_autostart, uninstall_tray_autostart,
    AgentAutostartStatus, TrayAutostartStatus,
};
pub use client::{AgentClient, AgentClientConfig, AgentCommandError};
pub use launcher::{agent_binary_candidates, agent_binary_path};
pub use paths::{
    agent_runtime_dir, agent_service_name, agent_socket_path, canonical_vault_dir, cloud_sync_dir,
    default_vault_dir, namespace_for_vault_dir,
};
pub use server::{run_server, ServerOptions};
pub use windows_service::{
    install_service as install_windows_service, query_service as query_windows_service,
    run_dispatcher as run_windows_service_dispatcher, start_service as start_windows_service,
    stop_service as stop_windows_service, uninstall_service as uninstall_windows_service,
    WindowsServiceStatus,
};
pub mod proxy_recovery;
