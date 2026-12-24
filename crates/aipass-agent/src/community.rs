//! Account-scoped native Rust subscription adapters.
//! Only the Agent can commit credential rotations to the encrypted vault.
use crate::session::{map_vault_error, with_vault, AgentState, ServiceError, ServiceResult};
use crate::subscriptions::{Adapter, Operation};
use aipass_agent_protocol::{
    AgentErrorCode, AgentRequest, CommunityLoginInput, CommunityLoginStatus, SensitiveString,
};
use aipass_crypto::SecretString;
use aipass_provider_registry::{
    AuthScheme, CredentialKind, InterfaceType, ProviderEndpoint, ProviderKind,
    SubscriptionSnapshot, SubscriptionWindow,
};
use aipass_proxy::{
    ResolvedTarget, SubscriptionBackend, SubscriptionCodec, SubscriptionFuture,
    SubscriptionResponse, UpstreamKind, UpstreamProxyConfig,
};
use aipass_vault::{ProviderEntryInput, Vault};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use futures_util::{stream, Stream};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const KEY: &str = "community_account_v1";
const KEY_V2: &str = "community_account_v2";
const MAX_FRAME: u64 = 8 * 1024 * 1024;
const ACCOUNT_BUSY: &str = "community account is busy; retry after its current request";
pub(crate) const PROVIDERS: &[&str] = &[
    "codex",
    "copilot",
    "gemini-cli",
    "zcode",
    "qoder",
    "qoder-cn",
    "devin",
    "zed",
    "factory",
    "grok",
    "commandcode-plan",
    "mimo-app",
    "cursor",
    "kiro",
    "workbuddy",
    "workbuddy-ai",
    "opencode-go",
    "opencode-zen",
    "antigravity",
    "kimi-work",
    "minimax-code",
    "minimax-code-global",
    "cline",
    "trae-cn",
    "trae-global",
    "ollama-cloud",
    "kilo-gateway",
    "kimi-code-cn",
    "kimi-code",
    "minimax-m-plan-cn",
    "minimax-m-plan",
    "bailian-coding-plan",
    "mimo-plan",
    "stepfun-plan-cn",
    "stepfun-plan",
    "qwen-token-plan",
    "bailian-token-plan",
    "volcengine-coding-plan",
    "volcengine-agent-plan",
    "tencent-token-plan",
    "tencent-token-plan-enterprise",
];

fn known_provider(id: &str) -> bool {
    PROVIDERS.contains(&id) || crate::provider_plugins::is_plugin(id)
}

struct Run {
    process: Weak<Operation>,
    target: Option<ResolvedTarget>,
}
struct Login {
    status: CommunityLoginStatus,
    process: Weak<Operation>,
    created: Instant,
}
struct Inner {
    vault_dir: PathBuf,
    plugins: Mutex<crate::provider_plugins::Registry>,
    github_download: Mutex<()>,
    plugin_epoch: std::sync::atomic::AtomicU64,
    runs: Mutex<Vec<Run>>,
    accounts: Mutex<HashMap<Uuid, Weak<Mutex<()>>>>,
    logins: Mutex<HashMap<Uuid, Login>>,
    codec: SubscriptionCodec,
    devin_history: crate::subscriptions::devin::history::History,
    owners: Mutex<HashMap<Uuid, Uuid>>,
    recovery: Mutex<AuthRecovery>,
}

#[derive(Default)]
struct AuthRecovery {
    epoch: u64,
    pending: HashMap<Uuid, (Account, Account)>,
}
impl AuthRecovery {
    fn candidate(&mut self, id: Uuid, current: &Account) -> Option<Account> {
        let (before, next) = self.pending.get(&id)?;
        if current.generation == before.generation
            && current.local_binding == before.local_binding
            && current.revision == before.revision
            && current.auth.expose() == before.auth.expose()
        {
            return Some(next.clone());
        }
        // A committed write with a lost ACK, or a newer edit/re-login, wins.
        self.pending.remove(&id);
        None
    }
}
#[derive(Clone)]
pub(crate) struct CommunityBridge {
    inner: Arc<Inner>,
}
impl CommunityBridge {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            inner: Arc::new(Inner {
                vault_dir: path.to_owned(),
                plugins: Default::default(),
                github_download: Default::default(),
                plugin_epoch: Default::default(),
                runs: Mutex::new(Vec::new()),
                accounts: Mutex::new(HashMap::new()),
                logins: Mutex::new(HashMap::new()),
                codec: SubscriptionCodec::default(),
                devin_history: Default::default(),
                owners: Mutex::new(HashMap::new()),
                recovery: Mutex::new(AuthRecovery::default()),
            }),
        }
    }
    fn register(&self, p: &Arc<Operation>, target: Option<ResolvedTarget>) -> Result<(), String> {
        let mut runs = self
            .inner
            .runs
            .lock()
            .map_err(|_| "community workers unavailable")?;
        runs.retain(|r| r.process.strong_count() > 0);
        if runs.len() >= 64 {
            return Err("too many community operations".into());
        }
        runs.push(Run {
            process: Arc::downgrade(p),
            target,
        });
        Ok(())
    }
    pub(crate) fn account_lock(&self, id: Uuid) -> Result<Arc<Mutex<()>>, String> {
        let mut map = self
            .inner
            .accounts
            .lock()
            .map_err(|_| "account coordinator unavailable")?;
        map.retain(|_, v| v.strong_count() > 0);
        if let Some(v) = map.get(&id).and_then(Weak::upgrade) {
            return Ok(v);
        }
        let v = Arc::new(Mutex::new(()));
        map.insert(id, Arc::downgrade(&v));
        Ok(v)
    }
    fn load(&self, id: Uuid, marker: &str) -> Result<Account, String> {
        let mut account = self.load_raw(id, marker)?;
        let (epoch, recovered) = {
            let mut recovery = self
                .inner
                .recovery
                .lock()
                .map_err(|_| "account recovery unavailable")?;
            (recovery.epoch, recovery.candidate(id, &account))
        };
        if let Some(next) = recovered {
            let value: Value = serde_json::from_str(next.auth.expose())
                .map_err(|_| "invalid recovered account")?;
            self.update(
                id,
                marker,
                &mut account,
                &json!({"type":"auth","value":value}),
                epoch,
            )?;
        }
        Ok(account)
    }
    fn load_raw(&self, id: Uuid, marker: &str) -> Result<Account, String> {
        let raw: SensitiveString = crate::AgentClient::for_vault(self.inner.vault_dir.clone())
            .map_err(|_| "Agent unavailable")?
            .request(&AgentRequest::CommunityAccountRead {
                entry_id: id,
                marker: SensitiveString::new(marker),
            })
            .map_err(|_| "community account is locked or changed")?;
        decode(raw.expose()).map_err(|e| e.message)
    }
    fn update(
        &self,
        id: Uuid,
        marker: &str,
        account: &mut Account,
        frame: &Value,
        epoch: u64,
    ) -> Result<(), String> {
        let mut next = account.clone();
        match frame["type"].as_str() {
            Some("auth") => next.auth = SensitiveString::new(frame["value"].to_string()),
            Some("models") => next.models = frame["value"].clone(),
            Some("feedback") => {
                next.feedback = serde_json::from_value(frame["value"].clone())
                    .map_err(|_| "invalid subscription observation")?
            }
            _ => return Err("invalid account update".into()),
        }
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or("account revision overflow")?;
        {
            let mut recovery = self
                .inner
                .recovery
                .lock()
                .map_err(|_| "account recovery unavailable")?;
            if recovery.epoch != epoch {
                return Err("account operation revoked".into());
            }
            if frame["type"] == "auth" {
                let before: Value =
                    serde_json::from_str(account.auth.expose()).map_err(|_| "invalid account")?;
                ensure_owner(&before, &frame["value"])?;
                recovery.pending.insert(id, (account.clone(), next.clone()));
            }
        }
        let committed = crate::AgentClient::for_vault(self.inner.vault_dir.clone())
            .map_err(|_| "Agent unavailable")?
            .request::<Value>(&AgentRequest::CommunityAccountWrite {
                entry_id: id,
                marker: SensitiveString::new(marker),
                revision: account.revision,
                bundle: SensitiveString::new(
                    serde_json::to_string(&next).map_err(|_| "invalid account")?,
                ),
            });
        if committed.is_err() {
            // Auditing/transport may fail after the encrypted record committed.
            // Read back the exact revision before acknowledging that outcome.
            let saved = self.load_raw(id, marker)?;
            if saved.generation != next.generation
                || saved.local_binding != next.local_binding
                || saved.revision != next.revision
                || saved.auth.expose() != next.auth.expose()
                || saved.models != next.models
                || saved.feedback != next.feedback
            {
                return Err("account update refused; account is locked or changed".into());
            }
        }
        self.inner
            .recovery
            .lock()
            .map_err(|_| "account recovery unavailable")?
            .pending
            .remove(&id);
        *account = next;
        Ok(())
    }
    pub(crate) fn catalog(&self) -> Result<Value, String> {
        let mut worker = Adapter::start(None)?;
        self.register(&worker.process, None)?;
        worker.process.send(&json!({"op":"catalog"}))?;
        let frame = worker.next()?;
        if frame["type"] != "result" {
            return Err("invalid provider catalog".into());
        }
        let mut providers = frame["value"]
            .as_array()
            .ok_or("invalid provider catalog")?
            .clone();
        let registry = self
            .inner
            .plugins
            .lock()
            .map_err(|_| "Plugin registry unavailable")?;
        providers.extend(registry.catalog(&self.inner.vault_dir)?);
        Ok(Value::Array(providers))
    }
    pub(crate) fn plugin_epoch(&self) -> u64 {
        self.inner.plugin_epoch.load(Ordering::Acquire)
    }
    pub(crate) fn manage_plugin(
        &self,
        action: aipass_agent_protocol::SubscriptionPluginAction,
        epoch: u64,
    ) -> Result<Value, String> {
        if let aipass_agent_protocol::SubscriptionPluginAction::InspectGithub {
            repository,
            native,
        } = &action
        {
            let _download = self
                .inner
                .github_download
                .try_lock()
                .map_err(|_| "GitHub inspection already in progress")?;
            let preview = crate::provider_plugins::github::inspect(repository, *native)?;
            let mut registry = self
                .inner
                .plugins
                .lock()
                .map_err(|_| "Plugin registry unavailable")?;
            if self.inner.plugin_epoch.load(Ordering::Acquire) != epoch {
                return Err("Plugin operation revoked".into());
            }
            return Ok(registry.preview(preview));
        }
        let mut registry = self
            .inner
            .plugins
            .lock()
            .map_err(|_| "Plugin registry unavailable")?;
        if self.plugin_epoch() != epoch {
            return Err("Plugin operation revoked".into());
        }
        use aipass_agent_protocol::SubscriptionPluginAction::{Enable, EnableGithub};
        if matches!(action, Enable { .. } | EnableGithub { .. }) {
            let installation = registry.prepare_install(&self.inner.vault_dir, action)?;
            drop(registry);
            let verified = installation.verify()?;
            let mut registry = self
                .inner
                .plugins
                .lock()
                .map_err(|_| "Plugin registry unavailable")?;
            if self.plugin_epoch() != epoch {
                return Err("Plugin operation revoked".into());
            }
            return registry.commit_install(verified);
        }
        registry.manage(&self.inner.vault_dir, action)
    }
    pub(crate) fn cancel_plugins(&self) {
        if let Ok(mut registry) = self.inner.plugins.lock() {
            self.inner.plugin_epoch.fetch_add(1, Ordering::AcqRel);
            registry.cancel(None);
        }
    }
    fn worker(
        &self,
        provider: &str,
        proxy: Option<&UpstreamProxyConfig>,
        epoch: u64,
        login_digest: Option<&str>,
    ) -> Result<Adapter, String> {
        if !crate::provider_plugins::is_plugin(provider) {
            return Adapter::start_with_history(
                proxy,
                None,
                (provider == "devin").then(|| self.inner.devin_history.clone()),
            );
        }
        let mut registry = self
            .inner
            .plugins
            .lock()
            .map_err(|_| "Plugin registry unavailable")?;
        if self.inner.plugin_epoch.load(Ordering::Acquire) != epoch {
            return Err("Plugin operation revoked".into());
        }
        let launch = registry.launch(&self.inner.vault_dir, provider)?;
        if login_digest.is_some_and(|digest| digest != launch.digest) {
            return Err("Plugin login form changed; reopen it before signing in".into());
        }
        let worker = Adapter::start_with_plugin(proxy, Some(launch))?;
        registry.track(provider, &worker.process);
        Ok(worker)
    }
    pub(crate) fn login_start(
        &self,
        state: &Arc<AgentState>,
        input: CommunityLoginInput,
        proxy: UpstreamProxyConfig,
    ) -> Result<CommunityLoginStatus, String> {
        self.login_start_bound(state, input, proxy, None)
    }
    pub(crate) fn login_start_bound(
        &self,
        state: &Arc<AgentState>,
        input: CommunityLoginInput,
        proxy: UpstreamProxyConfig,
        target: Option<Uuid>,
    ) -> Result<CommunityLoginStatus, String> {
        if !known_provider(&input.provider) {
            return Err("unknown community provider".into());
        }
        if target.is_some() && input.entry_id.is_some() {
            return Err("conflicting sign-in targets".into());
        }
        let plugin_epoch = self.inner.plugin_epoch.load(Ordering::Acquire);
        if crate::provider_plugins::is_plugin(&input.provider) {
            with_vault(state, false, |_| Ok(())).map_err(|e| e.message)?;
        }
        let reconnect = input
            .entry_id
            .map(|id| reconnect::Target::capture(state, id, &input.provider))
            .transpose()
            .map_err(|e| e.message)?;
        let mut logins = self
            .inner
            .logins
            .lock()
            .map_err(|_| "sign-in coordinator unavailable")?;
        logins.retain(|_, l| l.created.elapsed() < Duration::from_secs(1200));
        if logins
            .values()
            .filter(|l| l.status.status == "pending")
            .count()
            >= 4
        {
            return Err("too many pending sign-ins".into());
        }
        let worker = self.worker(
            &input.provider,
            Some(&proxy),
            plugin_epoch,
            Some(input.plugin_digest.as_deref().unwrap_or_default()),
        )?;
        self.register(&worker.process, None)?;
        let ticket = Uuid::new_v4();
        let status = CommunityLoginStatus {
            ticket,
            status: "pending".into(),
            ..Default::default()
        };
        logins.insert(
            ticket,
            Login {
                status: status.clone(),
                process: Arc::downgrade(&worker.process),
                created: Instant::now(),
            },
        );
        drop(logins);
        let bridge = self.clone();
        let state = Arc::downgrade(state);
        std::thread::spawn(move || {
            let result = bridge.login_run(&state, ticket, worker, input, target, reconnect);
            if let Ok(mut logins) = bridge.inner.logins.lock() {
                if let Some(login) = logins.get_mut(&ticket) {
                    if login.status.status == "pending" {
                        match result {
                            Ok(id) => {
                                login.status.status = "complete".into();
                                login.status.entry_id = Some(id);
                            }
                            Err(e) => {
                                login.status.status = "failed".into();
                                login.status.error = Some(e);
                            }
                        }
                    }
                }
            }
        });
        Ok(status)
    }
    fn login_run(
        &self,
        state: &Weak<AgentState>,
        ticket: Uuid,
        mut worker: Adapter,
        input: CommunityLoginInput,
        target: Option<Uuid>,
        reconnect: Option<reconnect::Target>,
    ) -> Result<Uuid, String> {
        worker.process.send(&json!({"op":"login","provider":input.provider,"method":input.method,"inputs":input.inputs,"key":input.api_key,"nativeVerifyOnly":target.is_some()}))?;
        let mut auth = None;
        let mut models = json!({});
        loop {
            let frame = worker.next()?;
            match frame["type"].as_str() {
                Some("challenge") => {
                    let mut logins = self
                        .inner
                        .logins
                        .lock()
                        .map_err(|_| "sign-in coordinator unavailable")?;
                    let login = logins.get_mut(&ticket).ok_or("sign-in expired")?;
                    login.status.url = frame["value"]["url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    login.status.instructions =
                        frame["value"]["instructions"].as_str().map(str::to_owned);
                    login.status.user_code = frame["value"]["userCode"].as_str().map(str::to_owned);
                    login.status.method = frame["value"]["method"].as_str().map(str::to_owned);
                }
                Some("auth") => {
                    auth = Some(SensitiveString::new(frame["value"].to_string()));
                    worker.ack(&frame, true)?;
                }
                Some("models") => {
                    models = frame["value"].clone();
                    worker.ack(&frame, true)?;
                }
                Some("result") => {
                    let account = Account {
                        provider: input.provider,
                        generation: Uuid::new_v4(),
                        local_binding: None,
                        auth: auth.ok_or("sign-in returned no credentials")?,
                        models,
                        revision: 0,
                        feedback: Default::default(),
                        native_method: frame["value"]["nativeMethod"].as_u64().map(|v| v as usize),
                        identity: frame["value"]["identity"].as_str().unwrap_or("").to_owned(),
                    };
                    let state = state.upgrade().ok_or("Agent stopped")?;
                    let account_lock = reconnect
                        .as_ref()
                        .map(|t| self.account_lock(t.id()))
                        .transpose()?;
                    let _account_guard = account_lock
                        .as_ref()
                        .map(|l| l.try_lock().map_err(|_| ACCOUNT_BUSY))
                        .transpose()?;
                    // Holding the ticket lock makes cancellation linearizable with persistence.
                    let mut logins = self
                        .inner
                        .logins
                        .lock()
                        .map_err(|_| "sign-in coordinator unavailable")?;
                    if logins
                        .get(&ticket)
                        .is_none_or(|l| l.status.status != "pending")
                        || worker.process.canceled.load(Ordering::Acquire)
                    {
                        return Err("sign-in cancelled".into());
                    }
                    let id = reconnect::with_session(&state, reconnect.as_ref(), |vault| {
                        let id = if let Some(reconnect) = &reconnect {
                            reconnect.commit(vault, account)?
                        } else if let Some(id) = target {
                            if account.provider != "codex" {
                                return Err(invalid("native reauthentication requires Codex"));
                            }
                            let auth = serde_json::from_str(account.auth.expose())
                                .map_err(ServiceError::internal)?;
                            crate::tool_switch::bind_codex_login(vault, id, auth)?;
                            id
                        } else if matches!(
                            account.provider.as_str(),
                            "codex" | "grok" | "copilot" | "gemini-cli" | "devin"
                        ) {
                            let auth = serde_json::from_str(account.auth.expose())
                                .map_err(ServiceError::internal)?;
                            register_cli_with_models(
                                vault,
                                &account.provider,
                                auth,
                                Some(account.models),
                            )?
                        } else {
                            persist(vault, account)?
                        };
                        if state
                            .proxy
                            .lock()
                            .map_err(|_| invalid("proxy unavailable"))?
                            .refresh_provider_credentials(vault, id)
                            .is_err()
                        {
                            crate::logging::write_component_log(
                                crate::logging::AGENT_LOG,
                                "WARN",
                                "event=subscription.login.proxy_refresh_failed",
                            );
                        }
                        Ok(id)
                    })
                    .map_err(|e| e.message)?;
                    if let Some(login) = logins.get_mut(&ticket) {
                        login.status.status = "complete".into();
                        login.status.entry_id = Some(id);
                    }
                    drop(logins);
                    state.sync_revision.fetch_add(1, Ordering::Relaxed);
                    return Ok(id);
                }
                _ => return Err("unexpected sign-in response".into()),
            }
        }
    }
    pub(crate) fn login_poll(&self, ticket: Uuid) -> Result<CommunityLoginStatus, String> {
        self.inner
            .logins
            .lock()
            .map_err(|_| "sign-in coordinator unavailable")?
            .get(&ticket)
            .map(|l| l.status.clone())
            .ok_or_else(|| "sign-in expired".into())
    }
    pub(crate) fn login_code(&self, ticket: Uuid, code: &str) -> Result<(), String> {
        let logins = self
            .inner
            .logins
            .lock()
            .map_err(|_| "sign-in coordinator unavailable")?;
        let login = logins.get(&ticket).ok_or("sign-in expired")?;
        if login.status.status != "pending" || login.status.method.as_deref() != Some("code") {
            return Err("sign-in does not need a code".into());
        }
        login
            .process
            .upgrade()
            .ok_or("sign-in expired")?
            .send(&json!({"type":"code","code":code}))
    }
    pub(crate) fn login_cancel(&self, ticket: Uuid) -> Result<(), String> {
        let mut logins = self
            .inner
            .logins
            .lock()
            .map_err(|_| "sign-in coordinator unavailable")?;
        if let Some(login) = logins.get_mut(&ticket) {
            if login.status.status == "pending" {
                login.status.status = "cancelled".into();
                if let Some(p) = login.process.upgrade() {
                    p.kill();
                }
            }
        }
        Ok(())
    }
    pub(crate) fn refresh(
        &self,
        id: Uuid,
        marker: &str,
        proxy: &UpstreamProxyConfig,
    ) -> Result<Value, String> {
        self.account_operation(id, marker, proxy, "refresh")
    }
    pub(crate) fn verify_native(
        &self,
        id: Uuid,
        marker: &str,
        proxy: &UpstreamProxyConfig,
    ) -> Result<Value, String> {
        self.account_operation(id, marker, proxy, "native_verify")
    }
    fn account_operation(
        &self,
        id: Uuid,
        marker: &str,
        proxy: &UpstreamProxyConfig,
        op: &str,
    ) -> Result<Value, String> {
        self.account_operation_extra(id, marker, proxy, op, None)
    }
    pub(crate) fn reset(
        &self,
        id: Uuid,
        marker: &str,
        proxy: &UpstreamProxyConfig,
        request_id: Option<Uuid>,
        credit_id: Option<String>,
    ) -> Result<Value, String> {
        let account = self.load(id, marker)?;
        let attempt = if let Some(pending) = account
            .feedback
            .reset
            .as_ref()
            .filter(|r| r.outcome.is_none())
        {
            if request_id.is_some_and(|id| id != pending.request_id)
                || credit_id
                    .as_ref()
                    .is_some_and(|id| Some(id) != pending.credit_id.as_ref())
            {
                return Err(format!(
                    "Reset outcome unknown; retry operation {}",
                    pending.request_id
                ));
            }
            pending.clone()
        } else {
            crate::subscriptions::feedback::ResetAttempt {
                request_id: request_id.unwrap_or_else(Uuid::new_v4),
                credit_id,
                outcome: None,
            }
        };
        self.account_operation_extra(
            id,
            marker,
            proxy,
            "reset",
            Some(serde_json::to_value(attempt).map_err(|_| "Invalid reset")?),
        )
    }
    fn account_operation_extra(
        &self,
        id: Uuid,
        marker: &str,
        proxy: &UpstreamProxyConfig,
        op: &str,
        reset: Option<Value>,
    ) -> Result<Value, String> {
        let lock = self.account_lock(id)?;
        let _guard = lock.try_lock().map_err(|_| ACCOUNT_BUSY)?;
        let plugin_epoch = self.inner.plugin_epoch.load(Ordering::Acquire);
        let mut account = self.load(id, marker)?;
        let marker = format!("aipass:community:{}", account.generation);
        let epoch = self
            .inner
            .recovery
            .lock()
            .map_err(|_| "account recovery unavailable")?
            .epoch;
        let mut worker = self.worker(&account.provider, Some(proxy), plugin_epoch, None)?;
        self.register(&worker.process, None)?;
        let mut initial = self.initial_operation(op, &account, id)?;
        initial["reset"] = json!(reset);
        worker.process.send(&initial)?;
        loop {
            let frame = worker.next()?;
            match frame["type"].as_str() {
                Some("reload") => {
                    self.reread_for_worker(id, &marker, &mut account, &worker, &frame)?
                }
                Some("auth" | "models" | "feedback") => {
                    let result = self.update(id, &marker, &mut account, &frame, epoch);
                    worker.ack(&frame, result.is_ok())?;
                    if frame["type"] != "feedback" {
                        result?;
                    }
                }
                Some("result") => return Ok(frame["value"].clone()),
                _ => return Err("invalid refresh response".into()),
            }
        }
    }
    fn generate(
        &self,
        mut target: ResolvedTarget,
        mut payload: Value,
        session: Option<String>,
        protocol: aipass_proxy::Protocol,
        output: GenerationOutput,
    ) {
        let GenerationOutput {
            head,
            body_tx,
            body_rx,
            cancel,
        } = output;
        let mut head = Some(head);
        let result = (|| -> Result<(), String> {
            let id = target.config.provider_entry_id;
            let lock = self.account_lock(id)?;
            let _guard = lock.try_lock().map_err(|_| ACCOUNT_BUSY)?;
            if cancel.canceled.load(Ordering::Acquire) {
                return Err("request cancelled".into());
            }
            let plugin_epoch = self.inner.plugin_epoch.load(Ordering::Acquire);
            let mut account = self.load(id, &target.api_key)?;
            target.api_key = format!("aipass:community:{}", account.generation);
            let epoch = self
                .inner
                .recovery
                .lock()
                .map_err(|_| "account recovery unavailable")?
                .epoch;
            self.inner
                .owners
                .lock()
                .map_err(|_| "session coordinator unavailable")?
                .insert(target.config.id, account.generation);
            let mut worker = self.worker(
                &account.provider,
                target.upstream_proxy.as_ref(),
                plugin_epoch,
                None,
            )?;
            cancel.attach(&worker.process);
            self.register(&worker.process, Some(target.clone()))?;
            let mut initial = self.initial_operation("request", &account, id)?;
            initial["model"] = payload["model"].clone();
            initial["session"] = json!(session);
            initial["owner"] = json!(target.config.id);
            initial["binding"] = json!(crate::subscriptions::binding::for_account(
                &target.api_key,
                account.local_binding
            ));
            worker.process.send(&initial)?;
            let mut receiver = Some(body_rx);
            let mut wire = String::new();
            let mut bytes = 0usize;
            loop {
                let frame = worker.next()?;
                match frame["type"].as_str() {
                    Some("reload") => {
                        self.reread_for_worker(id, &target.api_key, &mut account, &worker, &frame)?
                    }
                    Some("auth" | "models" | "feedback") => {
                        let result = self.update(id, &target.api_key, &mut account, &frame, epoch);
                        worker.ack(&frame, result.is_ok())?;
                        if frame["type"] != "feedback" {
                            result?;
                        }
                    }
                    Some("prepared") => {
                        backend::prepared_wire(&mut wire, &frame)?;
                        payload["model"] = frame["value"]["model"].clone();
                        let body = match self.inner.codec.prepare_protocol(
                            &wire,
                            protocol,
                            payload.take(),
                            target.config.id,
                        ) {
                            Ok(body) => body,
                            Err(error) => {
                                head.take()
                                    .ok_or("duplicate provider preparation")?
                                    .send(Ok((error.into_response(), wire)))
                                    .map_err(|_| "request cancelled")?;
                                return Ok(());
                            }
                        };
                        worker
                            .process
                            .send(&json!({"type":"request","body":body}))?;
                    }
                    Some("devin_history_rejected")
                        if account.provider == "devin" && !wire.is_empty() =>
                    {
                        let response = SubscriptionResponse::rejected_request(hyper::StatusCode::BAD_REQUEST,
                            "Devin tool history changed, expired or belongs to a different account, conversation or model; start a new conversation");
                        head.take()
                            .ok_or("duplicate provider headers")?
                            .send(Ok((response, wire)))
                            .map_err(|_| "request cancelled")?;
                        return Ok(());
                    }
                    Some("headers") => {
                        if wire.is_empty() {
                            return Err("provider replied before preparation".into());
                        }
                        let status = hyper::StatusCode::from_u16(
                            frame["value"]["status"]
                                .as_u64()
                                .and_then(|s| u16::try_from(s).ok())
                                .ok_or("invalid provider status")?,
                        )
                        .map_err(|_| "invalid provider status")?;
                        let mut headers = hyper::HeaderMap::new();
                        for pair in frame["value"]["headers"].as_array().into_iter().flatten() {
                            if let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_str()) {
                                if let (Ok(k), Ok(v)) = (
                                    hyper::header::HeaderName::from_bytes(k.as_bytes()),
                                    hyper::header::HeaderValue::from_str(v),
                                ) {
                                    headers.append(k, v);
                                }
                            }
                        }
                        let response = SubscriptionResponse::upstream(
                            status,
                            headers,
                            Box::pin(Body {
                                receiver: receiver.take().ok_or("duplicate provider headers")?,
                                _cancel: cancel.clone(),
                            }),
                        );
                        head.take()
                            .ok_or("duplicate provider headers")?
                            .send(Ok((response, wire.clone())))
                            .map_err(|_| "request cancelled")?;
                    }
                    Some("data") => {
                        if head.is_some() {
                            return Err("provider sent data before headers".into());
                        }
                        let data = STANDARD
                            .decode(frame["value"].as_str().ok_or("invalid provider data")?)
                            .map_err(|_| "invalid provider data")?;
                        bytes += data.len();
                        if bytes > 128 * 1024 * 1024 {
                            return Err("provider response exceeds limit".into());
                        }
                        body_tx
                            .blocking_send(Ok(Bytes::from(data)))
                            .map_err(|_| "request cancelled")?;
                        worker.ack(&frame, true)?;
                    }
                    Some("end") => {
                        if head.is_some() {
                            return Err("provider completed without headers".into());
                        }
                        return Ok(());
                    }
                    _ => return Err("unexpected provider response".into()),
                }
            }
        })();
        if let Err(error) = result {
            if let Some(head) = head {
                let _ = head.send(Err(error));
            } else {
                let _ = body_tx.blocking_send(Err(std::io::Error::other(error).into()));
            }
        }
    }
}

mod account;
mod device;
pub(crate) use device::supports_local_authorization;
mod reconnect;
mod renewal;
mod scope;
pub(crate) use scope::read_runtime;
mod backend;
mod console;
mod display;
mod feedback;
mod history;
pub(crate) use history::owner as history_owner;
mod quota;
pub(crate) use account::{
    bind_cli, ensure_owner, identity, identity_value, is_account, legacy_scope_matches, read,
    register_cli, stored, write,
};
use account::{decode, invalid, persist, register_cli_with_models, Account};
#[cfg(test)]
use backend::Cancel;
pub(crate) use backend::Dispatch;
use backend::{Body, GenerationOutput};
pub(crate) use feedback::write_runtime;
use quota::now;
pub(crate) use quota::{native_quota, quota, refresh, refresh_due};

#[cfg(test)]
mod tests;
