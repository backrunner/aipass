mod credentials;
mod framed;
mod updates;
pub use credentials::{AddArgs, UpdateArgs};
pub use framed::Framed;
pub use updates::*;

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "aipass",
    version,
    about = "Local-first AI Provider credential manager"
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub json: bool,
    #[arg(long, global = true, env = "AIPASS_VAULT_DIR")]
    pub vault: Option<PathBuf>,
    #[arg(long, global = true, env = "AIPASS_MASTER_PASSWORD")]
    pub password: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Check or install AIPass version updates without unlocking the vault.
    SelfUpdate(SelfUpdateArgs),
    Doctor,
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    Vault {
        #[command(subcommand)]
        command: Framed<VaultCommand>,
    },
    Secret {
        #[command(subcommand)]
        command: Framed<SecretCommand>,
    },
    Accounts {
        #[command(subcommand)]
        command: AccountsCommand,
    },
    NativeHost {
        #[command(subcommand)]
        command: Framed<NativeHostCommand>,
    },
    Agent {
        #[command(subcommand)]
        command: AgentSubcommand,
    },
    Proxy {
        #[command(subcommand)]
        command: Framed<ProxyCommand>,
    },
    /// Unlock the vault with master password
    Unlock,
    Lock,
    Init {
        #[arg(long)]
        password: Option<String>,
    },
    /// Add a provider credential to the vault.
    #[command(visible_aliases = ["credential", "credentials"])]
    Add(Framed<AddArgs>),
    List {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        archived: bool,
        #[arg(long)]
        all: bool,
    },
    Update(Framed<UpdateArgs>),
    Archive {
        id: Uuid,
    },
    Restore {
        id: Uuid,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    Search {
        query: String,
    },
    Probe {
        id: Uuid,
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
    },
    Get(Framed<GetArgs>),
    Copy {
        id: Uuid,
        #[arg(long, default_value = "api_key")]
        field: String,
    },
    Env {
        id: Uuid,
        #[arg(long, value_enum, default_value = "shell")]
        format: EnvFormat,
    },
    Inject {
        id: Uuid,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    Exec {
        id: Uuid,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    Configure(Framed<ToolSwitchArgs>),
    Switch(Framed<ToolSwitchArgs>),
    Tool {
        #[command(subcommand)]
        command: ToolCommand,
    },
    Rollback {
        operation_id: Uuid,
    },
    Sync(Framed<SyncArgs>),
}

#[derive(Args)]
pub struct GetArgs {
    pub id: Uuid,
    /// Read this exact key instead of the site's primary key.
    #[arg(long, conflicts_with = "field", requires = "reveal")]
    pub secret_id: Option<String>,
    #[arg(long)]
    pub field: Option<String>,
    #[arg(long)]
    pub reveal: bool,
}

#[derive(Args)]
pub struct ToolSwitchArgs {
    #[arg(value_enum)]
    pub tool: ToolArg,
    pub id: String,
    #[arg(long)]
    pub secret_id: Option<String>,
    #[arg(long, value_enum, default_value = "helper")]
    pub mode: ConfigureMode,
    #[arg(long, value_enum)]
    pub codex_api_key_mode: Option<CodexApiKeyModeArg>,
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args)]
pub struct SyncArgs {
    #[arg(long)]
    pub dir: Option<PathBuf>,
    #[arg(long)]
    pub icloud: bool,
    #[arg(long)]
    pub onedrive: bool,
    #[arg(long, env = "AIPASS_WEBDAV_URL")]
    pub webdav_url: Option<String>,
    #[arg(long, env = "AIPASS_WEBDAV_USERNAME")]
    pub webdav_username: Option<String>,
    #[arg(long, env = "AIPASS_WEBDAV_PASSWORD")]
    pub webdav_password: Option<String>,
}

#[derive(Subcommand)]
pub enum NativeHostCommand {
    Manifest {
        #[arg(long)]
        host_path: Option<PathBuf>,
        #[arg(
            long = "extension-id",
            env = "AIPASS_EXTENSION_ID",
            value_delimiter = ',',
            required = true
        )]
        extension_id: Vec<String>,
    },
    Install {
        #[arg(long)]
        host_path: Option<PathBuf>,
        #[arg(
            long = "extension-id",
            env = "AIPASS_EXTENSION_ID",
            value_delimiter = ',',
            required = true
        )]
        extension_id: Vec<String>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "chrome")]
        browser: BrowserArg,
    },
}

#[derive(Subcommand)]
pub enum AgentSubcommand {
    Install,
    Uninstall,
    Status,
    Start,
    Stop,
}

#[derive(Subcommand)]
pub enum ProxyCommand {
    Status,
    Start,
    Stop,
    ConfigGet,
    ConfigSet {
        #[arg(long)]
        file: PathBuf,
    },
    RouteList,
    RouteCreate(Framed<RouteCreateArgs>),
    RouteDelete {
        route_id: Uuid,
    },
    RouteSetEnabled {
        route_id: Uuid,
        #[arg(long)]
        enabled: bool,
    },
    RouteSelect {
        route_id: Uuid,
    },
    TokenRotate {
        route_id: Uuid,
    },
    Logs {
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    Usage {
        #[arg(long)]
        days: Option<u32>,
        #[arg(long, default_value = "0")]
        timezone_offset_minutes: i32,
    },
    UsageClear,
    GroupList,
    GroupSwitch {
        route_id: Uuid,
        group: String,
    },
    GroupEnable {
        route_id: Uuid,
        group: String,
    },
    GroupDisable {
        route_id: Uuid,
        group: String,
    },
    TargetList {
        route_id: Uuid,
    },
    TargetAdd(Framed<TargetAddArgs>),
    TargetRemove {
        route_id: Uuid,
        target_id: Uuid,
    },
    TargetEnable {
        route_id: Uuid,
        target_id: Uuid,
    },
    TargetDisable {
        route_id: Uuid,
        target_id: Uuid,
    },
    TargetSetPriority {
        route_id: Uuid,
        target_id: Uuid,
        #[arg(long)]
        priority: u16,
    },
    TargetSetWeight {
        route_id: Uuid,
        target_id: Uuid,
        #[arg(long)]
        weight: u32,
    },
    RouteUpdateTarget {
        route_id: Uuid,
        #[arg(long)]
        target_index: usize,
        #[arg(long)]
        weight: Option<u32>,
    },
    RouteApply {
        #[arg(value_enum)]
        tool: ToolArg,
        route_id: Uuid,
    },
    ProviderUpdate {
        provider_id: Uuid,
        #[arg(long)]
        prefer_websocket: Option<bool>,
        #[arg(long)]
        max_concurrent_requests: Option<u32>,
    },
}

#[derive(Args)]
pub struct RouteCreateArgs {
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub provider_id: Uuid,
    #[arg(long)]
    pub secret_id: String,
    #[arg(long, value_enum, default_value = "open_ai_responses")]
    pub inbound_protocol: ProxyProtocolArg,
    #[arg(long, value_enum, default_value = "open_ai_responses")]
    pub upstream_protocol: ProxyProtocolArg,
    #[arg(long, default_value = "false")]
    pub conversion_enabled: bool,
}

#[derive(Args)]
pub struct TargetAddArgs {
    pub route_id: Uuid,
    #[arg(long)]
    pub provider_id: Uuid,
    #[arg(long)]
    pub secret_id: String,
    #[arg(long)]
    pub group: Option<String>,
    #[arg(long, default_value = "100")]
    pub priority: u16,
    #[arg(long, default_value = "1")]
    pub weight: u32,
}

#[derive(Clone, ValueEnum)]
pub enum ProxyProtocolArg {
    AnthropicMessages,
    OpenAiResponses,
    OpenAiChatCompletions,
}

#[derive(Subcommand)]
pub enum VaultCommand {
    Status,
    ChangePassword {
        #[arg(long)]
        new_password: String,
    },
    Rotate {
        #[arg(long, default_value = "manual.rotate")]
        reason: String,
    },
    Devices,
    RevokeDevice {
        id: Uuid,
    },
    Export {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, env = "AIPASS_EXPORT_PASSWORD")]
        export_password: String,
    },
    Import {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, env = "AIPASS_EXPORT_PASSWORD")]
        export_password: String,
    },
}

#[derive(Subcommand)]
pub enum SecretCommand {
    List {
        id: Uuid,
    },
    Add {
        id: Uuid,
        #[arg(long)]
        label: String,
        #[arg(long, env = "AIPASS_INPUT_API_KEY")]
        api_key: String,
        /// Gateway group this key belongs to (relay gateways hold one key per group).
        #[arg(long)]
        group: Option<String>,
        /// Wire format this key speaks; falls back to the provider's interface.
        #[arg(long, value_enum)]
        interface: Option<InterfaceArg>,
    },
    Remove {
        id: Uuid,
        #[arg(long)]
        label: String,
    },
}

#[derive(Subcommand)]
pub enum AccountsCommand {
    /// Read or update this subscription's explicit account policy.
    Policy {
        id: Uuid,
        #[arg(long)]
        allow_paid_credits: Option<bool>,
        #[arg(long)]
        auto_reset_credits: Option<bool>,
        #[arg(long, conflicts_with = "disable_native_switch")]
        native_group: Option<Uuid>,
        #[arg(long)]
        disable_native_switch: bool,
        #[arg(long)]
        return_preferred: Option<bool>,
    },
    /// Spend one available Codex allowance reset credit. Retries reuse an unfinished operation.
    Reset {
        id: Uuid,
        #[arg(long)]
        credit_id: Option<String>,
        #[arg(long)]
        request_id: Option<Uuid>,
    },
    /// Connect supported subscriptions from this device's existing vendor stores.
    Import {
        #[arg(long = "provider")]
        provider_ids: Vec<String>,
        /// Provider configuration directory; requires exactly one --provider.
        #[arg(long)]
        directory: Option<PathBuf>,
    },
    Refresh {
        #[arg(long = "provider")]
        provider_ids: Vec<String>,
    },
}

#[derive(Clone, ValueEnum)]
pub enum InterfaceArg {
    OpenaiCompatible,
    AnthropicMessages,
    Gemini,
    AzureOpenai,
    Bedrock,
    CustomHttp,
}

#[derive(Clone, ValueEnum)]
pub enum CredentialKindArg {
    Api,
    Oauth,
}

#[derive(Clone, ValueEnum)]
pub enum AuthArg {
    Bearer,
    XApiKey,
    GoogleApiKey,
    AzureApiKey,
    AwsProfile,
    CustomHeader,
}

#[derive(Clone, ValueEnum)]
pub enum ToolArg {
    Codex,
    ClaudeCode,
    GeminiCli,
    #[value(name = "opencode")]
    OpenCode,
    Grok,
    Pi,
    Cursor,
    KimiCode,
    Zed,
    DeepseekHarness,
    AntigravityCli,
    MuseCode,
    HermesAgent,
    CommandCode,
    Codebuddy,
    Workbuddy,
    VscodeChat,
    Cline,
    Trae,
    Qoder,
    Zcode,
    JetbrainsCopilot,
}

#[derive(Clone, ValueEnum)]
pub enum EnvFormat {
    Shell,
    Json,
}

#[derive(Clone, ValueEnum)]
pub enum ConfigureMode {
    Official,
    Helper,
    Env,
    Plaintext,
}

#[derive(Clone, ValueEnum)]
pub enum CodexApiKeyModeArg {
    ExperimentalBearerToken,
    AuthJson,
}

#[derive(Clone, ValueEnum)]
pub enum BrowserArg {
    Chrome,
    Chromium,
    Edge,
    Brave,
}

#[derive(Subcommand)]
pub enum ToolCommand {
    Status {
        #[arg(value_enum)]
        tool: ToolArg,
    },
    Login {
        #[arg(value_enum)]
        tool: ToolArg,
        id: String,
        #[arg(long)]
        secret_id: Option<String>,
    },
    LoginPoll {
        ticket: Uuid,
    },
    LoginCode {
        ticket: Uuid,
        code: String,
    },
    LoginCancel {
        ticket: Uuid,
    },
}
