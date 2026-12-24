use super::*;
const API: &str = "https://api.commandcode.ai";
const BASE: &str = "https://api.commandcode.ai/provider/v1";
const CLI_VERSION: &str = "1.96.1";

fn cli_get(client: &Client, path: &str, token: &str) -> RequestBuilder {
    client
        .get(format!("{API}{path}"))
        .bearer_auth(token)
        .header("User-Agent", "cli")
        .header("x-command-code-version", CLI_VERSION)
        .header("x-cli-surface", "cli")
        .header("x-cli-environment", "production")
}

pub(super) fn provider_session_id(auth: &Value, token: &str, session: &str) -> String {
    let owner = crate::community::identity(auth)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("key:{:x}", sha2::Sha256::digest(token.as_bytes())));
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"aipass:commandcode:session\0");
    hasher.update(owner.as_bytes());
    hasher.update(b"\0");
    hasher.update(session.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}
fn plan_info(id: &str) -> (&'static str, f64) {
    let id = id.to_lowercase().replace('_', "-");
    for (p, name, amount) in [
        ("individual-provider", "Provider", 15.0),
        ("individual-pro-v1", "Pro", 80.0),
        ("individual-goat", "GOAT", 70.0),
        ("individual-ultra", "Ultra", 300.0),
        ("individual-max", "Max", 150.0),
        ("individual-pro", "Pro", 30.0),
        ("individual-go", "Go", 10.0),
        ("teams-pro", "Teams Pro", 40.0),
    ] {
        if id.starts_with(p) {
            return (name, amount);
        }
    }
    ("", 0.0)
}
pub(super) async fn login(c: &mut Context, method: usize) -> Result<Value> {
    let a = if method == 1 {
        read_json(
            &native_import::root(&c.auth)
                .unwrap_or(home()?.join(".commandcode"))
                .join("auth.json"),
        )?
    } else {
        let callback = loopback::Loopback::bind(&[0]).await?;
        let state = format!("{}{}", hex_id(), hex_id());
        let mut url = url::Url::parse("https://commandcode.ai/studio/auth/cli").unwrap();
        url.query_pairs_mut()
            .append_pair(
                "callback",
                &format!("http://127.0.0.1:{}/callback", callback.port),
            )
            .append_pair("state", &state)
            .append_pair("mode", "redirect");
        c.challenge(
            url.as_str(),
            "Approve an API key in Command Code Studio.",
            false,
        )
        .await?;
        callback
            .wait(
                &["https://commandcode.ai", "https://staging.commandcode.ai"],
                |cb| cb.method == "POST" && cb.path == "/callback" && cb.fields["state"] == state,
            )
            .await?
            .fields
    };
    if s(&a, "apiKey").is_empty() {
        return Err("Command Code returned no API key".into());
    }
    let me = if method == 1 && !s(&a, "userId").is_empty() {
        json!({"user":{"id":a["userId"],"email":a["email"]}})
    } else {
        json_request(cli_get(&c.client, "/v1/whoami", s(&a, "apiKey"))).await?
    };
    Ok(
        json!({"type":"api","key":a["apiKey"],"metadata":{"userId":me["user"]["id"].as_str().or(a["userId"].as_str()),"email":me["user"]["email"],"cli":method==1}}),
    )
}
pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    if native_import::root(&c.auth).is_some() {
        let mut next = login(c, 1).await?;
        crate::community::ensure_owner(&c.auth, &next)?;
        if next["key"] != c.auth["key"] {
            c.save(next).await?;
        } else {
            native_import::erase(&mut next);
        }
    }
    if now().saturating_sub(c.auth["metadata"]["planAt"].as_u64().unwrap_or(0)) < 600000 {
        return Ok(());
    }
    let v = match json_request(cli_get(&c.client, "/v1/billing/subscriptions", c.token()?)).await {
        Ok(v) => v,
        Err(_) if c.auth["metadata"]["planAt"].as_u64().unwrap_or(0) > 0 => return Ok(()),
        Err(e) => return Err(e),
    };
    if v["success"] == false {
        return Err("Command Code could not read the subscription".into());
    }
    let mut next = c.auth.clone();
    apply_subscription(&mut next, &v["data"]);
    c.save(next).await
}

fn apply_subscription(auth: &mut Value, d: &Value) {
    let active =
        !s(d, "planId").is_empty() && !matches!(s(d, "status"), "canceled" | "incomplete_expired");
    let id = if active { s(d, "planId") } else { "" };
    let (name, _) = plan_info(id);
    if !auth["metadata"].is_object() {
        auth["metadata"] = json!({});
    }
    auth["metadata"]["planId"] = json!(id);
    auth["metadata"]["plan"] = json!(if active {
        if name.is_empty() {
            id
        } else {
            name
        }
    } else {
        "No plan"
    });
    if active {
        auth["metadata"]["currentPeriodStart"] = d["currentPeriodStart"].clone();
        auth["metadata"]["currentPeriodEnd"] = d["currentPeriodEnd"].clone();
    } else if let Some(meta) = auth["metadata"].as_object_mut() {
        meta.remove("currentPeriodStart");
        meta.remove("currentPeriodEnd");
    }
    auth["metadata"]["planAt"] = json!(now());
}
fn go(c: &Context) -> bool {
    c.auth["metadata"]["plan"] == "Go"
}
pub(super) async fn models(c: &mut Context) -> Result<Value> {
    let mut req = c.client.get(format!("{BASE}/models"));
    if !go(c) {
        req = req.bearer_auth(c.token()?).header("x-api-key", c.token()?);
    }
    let v = json_request(req).await?;
    let mut out = json!({});
    let table: Value = serde_json::from_str(include_str!("commandcode_go.json"))
        .map_err(|_| "invalid Go model table")?;
    for m in v["data"]
        .as_array()
        .or(v["models"].as_array())
        .into_iter()
        .flatten()
    {
        let id = m["id"].as_str().or(m["name"].as_str()).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        if go(c)
            && table["refused"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v == id)
        {
            continue;
        }
        let lower = id.to_lowercase();
        if go(c)
            && [
                "image",
                "embedding",
                "whisper",
                "tts",
                "dall-e",
                "flux",
                "imagen",
                "speech",
            ]
            .iter()
            .any(|x| lower.contains(x))
        {
            continue;
        }
        let eps = m["supported_endpoints"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim_end_matches('/').trim_start_matches("/v1"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let wire = select_wire(go(c), id, &eps);
        let known = table["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["id"] == id);
        let mut item = model(
            id,
            m["display_name"]
                .as_str()
                .or(m["name"].as_str())
                .unwrap_or(id),
            wire,
            BASE,
            m["context_length"]
                .as_u64()
                .or_else(|| known.and_then(|k| k["context"].as_u64()))
                .unwrap_or(0),
            0,
        );
        item["variants"] = json!({});
        if let Some(k) = known {
            for e in k["efforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                item["variants"][e] = json!({"reasoningEffort":e});
            }
        }
        out[id] = item;
    }
    Ok(out)
}
fn select_wire(is_go: bool, id: &str, eps: &[&str]) -> &'static str {
    if is_go {
        "chat"
    } else if eps.contains(&"/messages") || (eps.is_empty() && id.contains("claude")) {
        "anthropic"
    } else if eps.contains(&"/responses") {
        "responses"
    } else if eps.contains(&"/chat/completions") {
        "chat"
    } else if id.contains("claude") {
        "anthropic"
    } else {
        "chat"
    }
}

fn period_span(start: &Value, end: &Value) -> Option<u64> {
    let parse = |s: &str| {
        time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
    };
    let s = parse(&device::date(start)?)?;
    let e = parse(&device::date(end)?)?;
    u64::try_from((e - s).whole_seconds())
        .ok()
        .filter(|n| *n > 0)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|n| n.is_finite())
}
pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    let mut metadata = c.auth["metadata"].clone();
    if metadata["currentPeriodEnd"].is_null() && metadata["plan"] != "No plan" {
        if let Ok(sub) =
            json_request(cli_get(&c.client, "/v1/billing/subscriptions", c.token()?)).await
        {
            if sub["success"] != false {
                let mut probe = json!({"metadata": metadata});
                apply_subscription(&mut probe, &sub["data"]);
                metadata = probe["metadata"].clone();
            }
        }
    }
    let v = json_request(cli_get(&c.client, "/v1/billing/credits", c.token()?)).await?;
    parse_usage(&v, &metadata)
}
fn parse_usage(v: &Value, metadata: &Value) -> Result<Value> {
    let mut windows = vec![];
    for (name, span, key) in [("5 hours", 18000, "fiveHour"), ("Weekly", 604800, "weekly")] {
        let x = &v["windowLimits"][key];
        if let (Some(u), Some(cap)) = (number(&x["used"]), number(&x["cap"]).filter(|n| *n > 0.0)) {
            windows.push(json!({"name":name,"used":(100.0*u.max(0.0)/cap).min(100.0),"span":span,"resetsAt":device::date(&x["resetAt"])}));
        }
    }
    let mut left = 0.0;
    let mut known = false;
    for k in ["monthlyCredits", "purchasedCredits", "freeCredits"] {
        if let Some(n) = number(&v["credits"][k]) {
            left += n.max(0.0);
            known = true;
        }
    }
    let credit_plan = v["credits"]["planId"].as_str().filter(|s| !s.is_empty());
    let id = credit_plan.unwrap_or_else(|| s(metadata, "planId"));
    let (plan, monthly) = plan_info(id);
    let mut out = json!({"plan":if plan.is_empty() {s(metadata, "plan")} else {plan}});
    if let Some(current) = number(&v["credits"]["monthlyCredits"])
        .filter(|_| monthly > 0.0)
        .map(|n| n.max(0.0))
    {
        let pool = monthly.max(current) + left - current;
        let mut credit_window = json!({
            "name": "Credits",
            "used": 100.0 * (pool - left) / pool,
            "display": format!("${:.2} / ${pool:.2}", pool - left)
        });
        let same_plan = credit_plan.is_none_or(|cp| {
            let mp = s(metadata, "planId");
            mp.is_empty() || cp == mp
        });
        if same_plan {
            if let Some(resets_at) = device::date(&metadata["currentPeriodEnd"]) {
                credit_window["resetsAt"] = json!(resets_at);
                if let Some(span) = period_span(
                    &metadata["currentPeriodStart"],
                    &metadata["currentPeriodEnd"],
                ) {
                    credit_window["span"] = json!(span);
                }
            }
        }
        windows.push(credit_window);
    }
    if known {
        out["balance"] = json!(format!("${left:.2}"));
    }
    if !known && windows.is_empty() {
        return Err("Command Code returned no credit or allowance data".into());
    }
    out["windows"] = json!(windows);
    Ok(out)
}
pub(super) async fn generate(c: &mut Context, m: &Value, mut body: Value) -> Result<()> {
    if !go(c) {
        let wire = s(m, "wire");
        let model_id = body["model"]
            .as_str()
            .or(m["api"]["id"].as_str())
            .unwrap_or("")
            .to_owned();
        aipass_proxy_conversion::providers::commandcode::prepare_provider_request(
            wire, &model_id, &mut body,
        );
        let token = c.token()?;
        let session_id = provider_session_id(&c.auth, token, &c.session);
        let mut req = c
            .client
            .post(format!("{BASE}{}", path(wire)))
            .bearer_auth(token)
            .header("x-api-key", token)
            .header("CommandCode-Session-Id", session_id);
        if wire == "anthropic" {
            req = req.header("anthropic-version", "2023-06-01");
        }
        return c.pipe(send(req.json(&body)).await?).await;
    }
    use aipass_proxy_conversion::providers::commandcode::{generate_body, GoStream};
    let date = time::OffsetDateTime::now_utc().date().to_string();
    let mut adjusted = body.clone();
    let levels = m["variants"]
        .as_object()
        .map(|v| v.keys().map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(e) = body["reasoning_effort"].as_str() {
        if e == "none" {
            adjusted.as_object_mut().unwrap().remove("reasoning_effort");
        } else {
            adjusted["reasoning_effort"] = json!(
                aipass_proxy_conversion::providers::commandcode::fit_effort(e, &levels)
            );
        }
    }
    let req = generate_body(&adjusted, &date, vendor_platform())?;
    let response = send(
        c.client
            .post(format!("{API}/v1/generate"))
            .bearer_auth(c.token()?)
            .header("User-Agent", "cli")
            .header("x-command-code-version", CLI_VERSION)
            .header("x-cli-surface", "cli")
            .header("x-cli-environment", "production")
            .header("x-project-slug", "aipass")
            .header("x-taste-learning", "false")
            .header("x-session-id", &c.session)
            .json(&req),
    )
    .await?;
    let mut convert = GoStream::new(s(&body, "model"), &format!("chatcmpl-{}", hex_id()));
    c.converted(response, &mut convert).await
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    #[test]
    fn resets_are_dates_and_the_current_plan_overrides_cached_metadata() {
        let v = json!({"credits":{"planId":"individual-goat-monthly","monthlyCredits":35,"purchasedCredits":5,"freeCredits":0},
            "windowLimits":{"fiveHour":{"used":3,"cap":10,"resetAt":1790000000000i64}}});
        let out = parse_usage(&v, &json!({"planId":"individual-go-monthly","plan":"Go"})).unwrap();
        assert_eq!(out["plan"], "GOAT");
        assert_eq!(out["balance"], "$40.00");
        assert_eq!(
            out["windows"][0]["resetsAt"],
            device::date(&json!(1790000000)).unwrap()
        );
        assert!((out["windows"][1]["used"].as_f64().unwrap() - 100.0 * 35.0 / 75.0).abs() < 1e-8);
    }
    #[test]
    fn absent_monthly_credits_do_not_mean_the_plan_is_spent() {
        let out = parse_usage(
            &json!({"credits":{"purchasedCredits":5}}),
            &json!({"planId":"individual-go-monthly"}),
        )
        .unwrap();
        assert_eq!(out["windows"], json!([]));
        assert_eq!(out["balance"], "$5.00");
        assert_eq!(
            parse_usage(&json!({"credits":{"monthlyCredits":0}}), &json!({})).unwrap()["balance"],
            "$0.00"
        );
        assert!(parse_usage(&json!({}), &json!({})).is_err());
        assert!(parse_usage(&json!({"credits":{"monthlyCredits":"NaN"}}), &json!({})).is_err());
    }
    #[test]
    fn prefers_responses_before_chat_populates_period_span_and_derives_session_uuid() {
        assert_eq!(
            select_wire(false, "gpt-6-sol", &["/chat/completions", "/responses"]),
            "responses"
        );
        assert_eq!(
            select_wire(true, "gpt-6-sol", &["/chat/completions", "/responses"]),
            "chat"
        );
        assert_eq!(
            select_wire(
                false,
                "claude-sonnet-5",
                &["/chat/completions", "/messages"]
            ),
            "anthropic"
        );
        let out = parse_usage(
            &json!({"credits":{"monthlyCredits":60,"purchasedCredits":0,"freeCredits":0}}),
            &json!({
                "planId":"individual-goat",
                "plan":"GOAT",
                "currentPeriodStart":"2026-09-28T16:16:42.000Z",
                "currentPeriodEnd":"2026-10-28T16:16:42.000Z"
            }),
        )
        .unwrap();
        assert_eq!(out["windows"][0]["name"], "Credits");
        assert_eq!(out["windows"][0]["span"], 30 * 86_400);
        assert_eq!(out["windows"][0]["resetsAt"], "2026-10-28T16:16:42Z");

        let a1 = json!({"type":"api","key":"k1","metadata":{"userId":"u1"}});
        let a2 = json!({"type":"api","key":"k2","metadata":{"userId":"u2"}});
        let sid1 = provider_session_id(&a1, "k1", "conv-1");
        assert_eq!(sid1, provider_session_id(&a1, "k1", "conv-1"));
        assert_ne!(sid1, provider_session_id(&a1, "k1", "conv-2"));
        assert_ne!(sid1, provider_session_id(&a2, "k2", "conv-1"));
        assert!(uuid::Uuid::parse_str(&sid1).is_ok());
    }
}
