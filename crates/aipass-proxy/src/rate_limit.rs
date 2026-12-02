//! Issuer waits follow a credential through route changes and proxy restarts.
use super::*;

#[derive(Default)]
pub(crate) struct CredentialRateLimits {
    entries: HashMap<(Uuid, String), (Instant, Duration)>,
}

impl CredentialRateLimits {
    pub(crate) fn load(store: &UsageStore) -> Result<Self, ProxyError> {
        let db = store.connection.lock().map_err(|_| ProxyError::Poisoned)?;
        let at = Instant::now();
        let now = unix_millis();
        db.execute(
            "DELETE FROM proxy_rate_limits WHERE retry_at_ms <= ?1",
            [now],
        )?;
        let mut stmt =
            db.prepare("SELECT provider_entry_id, secret_id, retry_at_ms FROM proxy_rate_limits")?;
        let mut rows = stmt.query([])?;
        let mut limits = Self::default();
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let provider = Uuid::parse_str(&raw)
                .map_err(|_| ProxyError::InvalidConfig("invalid stored cooldown owner".into()))?;
            let deadline: i64 = row.get(2)?;
            let delay = Duration::from_millis(deadline.saturating_sub(now).max(0) as u64);
            limits.entries.insert((provider, row.get(1)?), (at, delay));
        }
        Ok(limits)
    }

    pub(crate) fn remaining(&self, target: &ResolvedTarget) -> Duration {
        self.entries
            .get(&(
                target.config.provider_entry_id,
                target.config.secret_id.clone(),
            ))
            .map_or(Duration::ZERO, |(at, wait)| {
                wait.saturating_sub(at.elapsed())
            })
    }
}

fn unix_millis() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|at| at.duration_since(SystemTime::now()).unwrap_or_default())
}

pub(super) fn all_limited<'a>(
    state: &RuntimeState,
    targets: impl IntoIterator<Item = &'a ResolvedTarget>,
) -> Option<Duration> {
    let limits = state.rate_limits.lock().ok()?;
    targets
        .into_iter()
        .filter(|target| target.config.enabled)
        .map(|target| limits.remaining(target))
        .min()
        .filter(|wait| !wait.is_zero())
}

pub(super) fn limited_response(wait: Duration) -> Response<BoxBody> {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "upstream rate limit in effect",
    );
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0));
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, seconds.into());
    response
}

pub(crate) fn mark_rate_limited(
    state: &RuntimeState,
    target: &ResolvedTarget,
    delay: Option<Duration>,
    policy: &RetryPolicy,
) {
    LimitObservation::new(target, delay, policy).mark(state);
}

/// A response stream may outlive its route snapshot. Retain only local IDs.
pub(super) struct LimitObservation {
    target: Uuid,
    credential: (Uuid, String),
    delay: Duration,
}
impl LimitObservation {
    pub(super) fn new(
        target: &ResolvedTarget,
        delay: Option<Duration>,
        policy: &RetryPolicy,
    ) -> Self {
        Self {
            target: target.config.id,
            credential: (
                target.config.provider_entry_id,
                target.config.secret_id.clone(),
            ),
            delay: delay
                .unwrap_or(Duration::from_secs(policy.circuit_open_seconds))
                .max(Duration::from_secs(1)),
        }
    }
    pub(super) fn mark(&self, state: &RuntimeState) {
        let id = self.target;
        let delay = self.delay;
        let now = unix_millis();
        if let Ok(mut limits) = state.rate_limits.lock() {
            limits.entries.retain(|_, (at, wait)| at.elapsed() < *wait);
            let current = limits.entries.get(&self.credential);
            if current.is_none_or(|(at, wait)| delay > wait.saturating_sub(at.elapsed())) {
                limits
                    .entries
                    .insert(self.credential.clone(), (Instant::now(), delay));
            }
        }
        if let Err(err) = self.persist(&state.usage, now) {
            state.usage.log_diagnostic(
                "error",
                format!("event=proxy.cooldown.persist_failed target_id={id} error={err}"),
            );
        }
        if let Ok(mut health) = state.health.lock() {
            let health = health.entry(id).or_default();
            health.last_failure_at = Some(Instant::now());
            health.last_status = Some(429);
            health.consecutive_successes = 0;
            health.recovering = true;
        }
        clear_affinity_for_target(state, id);
        state.usage.log_diagnostic(
            "warn",
            format!(
                "event=proxy.target.rate_limited target_id={id} retry_after_ms={}",
                delay.as_millis()
            ),
        );
    }

    fn persist(&self, store: &UsageStore, now: i64) -> Result<(), ProxyError> {
        let mut db = store.connection.lock().map_err(|_| ProxyError::Poisoned)?;
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM proxy_rate_limits WHERE retry_at_ms <= ?1",
            [now],
        )?;
        let millis = self.delay.as_nanos().div_ceil(1_000_000);
        let deadline = now.saturating_add(i64::try_from(millis).unwrap_or(i64::MAX));
        tx.execute(
            "INSERT INTO proxy_rate_limits(provider_entry_id, secret_id, retry_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(provider_entry_id, secret_id) DO UPDATE SET retry_at_ms = MAX(retry_at_ms, excluded.retry_at_ms)",
            params![self.credential.0.to_string(), self.credential.1, deadline],
        )?;
        Ok(tx.commit()?)
    }
}
