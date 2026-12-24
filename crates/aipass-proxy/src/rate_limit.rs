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

pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn parse_retry_after_ms(raw: &str) -> Option<Duration> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(value.parse::<u64>().map_or(MAX_RETRY_AFTER, |ms| {
            Duration::from_millis(ms).min(MAX_RETRY_AFTER)
        }));
    }
    let ms = value.parse::<f64>().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    let max_ms = MAX_RETRY_AFTER.as_millis() as f64;
    if ms >= max_ms {
        Some(MAX_RETRY_AFTER)
    } else {
        Some(Duration::from_secs_f64(ms / 1000.0))
    }
}

fn parse_retry_after_secs_or_date(raw: &str) -> Option<Duration> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(value.parse::<u64>().map_or(MAX_RETRY_AFTER, |secs| {
            Duration::from_secs(secs).min(MAX_RETRY_AFTER)
        }));
    }
    if let Ok(secs) = value.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(if secs >= MAX_RETRY_AFTER.as_secs_f64() {
                MAX_RETRY_AFTER
            } else {
                Duration::from_secs_f64(secs)
            });
        }
    }
    httpdate::parse_http_date(value).ok().map(|at| {
        at.duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(MAX_RETRY_AFTER)
    })
}

fn header_json_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Array(arr) => arr.first().and_then(header_json_text),
        _ => None,
    }
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_ms)
    {
        return Some(ms);
    }
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_secs_or_date)
}

pub(crate) fn carried_retry_after(value: &serde_json::Value) -> Option<Duration> {
    let root = rejection::unwrap_single(value);
    for ptr in ["/error/headers", "/response/error/headers", "/headers"] {
        let Some(headers) = root.pointer(ptr).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("retry-after-ms") {
                if let Some(delay) = header_json_text(v).and_then(|s| parse_retry_after_ms(&s)) {
                    return Some(delay.min(MAX_RETRY_AFTER));
                }
            }
        }
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("retry-after") {
                if let Some(delay) =
                    header_json_text(v).and_then(|s| parse_retry_after_secs_or_date(&s))
                {
                    return Some(delay.min(MAX_RETRY_AFTER));
                }
            }
        }
    }
    None
}

pub(crate) fn copilot_quota_cooldown(target: &ResolvedTarget, policy: &RetryPolicy) -> Duration {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Some(reset_secs) = target
        .quota
        .iter()
        .filter_map(|w| w.resets_at)
        .filter(|at| *at > now)
        .min()
    {
        return Duration::from_secs((reset_secs - now).clamp(60, 3600));
    }
    Duration::from_secs(policy.circuit_open_seconds.clamp(300, 3600))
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
        self.mark_with_delay(state, None);
    }

    pub(super) fn mark_with_delay(&self, state: &RuntimeState, override_delay: Option<Duration>) {
        let id = self.target;
        let delay = override_delay
            .map(|d| d.clamp(Duration::from_millis(1), MAX_RETRY_AFTER))
            .unwrap_or(self.delay);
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
        if let Err(err) = self.persist(&state.usage, now, delay) {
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

    fn persist(&self, store: &UsageStore, now: i64, delay: Duration) -> Result<(), ProxyError> {
        let mut db = store.connection.lock().map_err(|_| ProxyError::Poisoned)?;
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM proxy_rate_limits WHERE retry_at_ms <= ?1",
            [now],
        )?;
        let millis = delay.as_nanos().div_ceil(1_000_000);
        let deadline = now.saturating_add(i64::try_from(millis).unwrap_or(i64::MAX));
        tx.execute(
            "INSERT INTO proxy_rate_limits(provider_entry_id, secret_id, retry_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(provider_entry_id, secret_id) DO UPDATE SET retry_at_ms = MAX(retry_at_ms, excluded.retry_at_ms)",
            params![self.credential.0.to_string(), self.credential.1, deadline],
        )?;
        Ok(tx.commit()?)
    }
}
