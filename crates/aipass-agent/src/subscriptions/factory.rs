use super::*;
use aipass_proxy_conversion::providers::factory::{
    has_declared_tools, prepare_request, restore_response_json, FactorySseRestorer, ToolAliases,
};

const API: &str = "https://api.factory.ai";
const WORKOS: &str = "https://api.workos.com/user_management";
const CLIENT: &str = "client_01HNM792M5G5G1A2THWPXKFMXB";
const DROID_VERSION: &str = "1.24.0";

fn base(auth: &Value) -> &'static str {
    if auth["region"] == "eu" {
        "https://api.eu.factory.ai"
    } else {
        API
    }
}

fn signed(c: &Context, request: RequestBuilder) -> Result<RequestBuilder> {
    let mut r = request
        .bearer_auth(c.token()?)
        .header("X-Factory-Client", "cli")
        .header("X-Client-Version", DROID_VERSION)
        .header("User-Agent", format!("factory-cli/{DROID_VERSION}"));
    if c.auth["type"] != "api" && !s(&c.auth, "activeOrganizationId").is_empty() {
        r = r.header("X-Factory-Org-Id", s(&c.auth, "activeOrganizationId"));
    }
    Ok(r)
}

struct RefreshFailure {
    message: String,
    refused: bool,
}
impl RefreshFailure {
    fn can_use(&self, expires: u64) -> bool {
        !self.refused && expires > now()
    }
}

fn refresh_form<'a>(auth: &'a Value, org: &'a str) -> Vec<(&'static str, &'a str)> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", s(auth, "refresh")),
        ("client_id", CLIENT),
    ];
    if !org.is_empty() {
        form.push(("organization_id", org));
    }
    form
}

async fn exchange_refresh_direct(
    c: &Context,
    auth: &Value,
    org: &str,
) -> std::result::Result<Value, RefreshFailure> {
    let form = refresh_form(auth, org);
    let (status, t) = raw_json(c.client.post(format!("{WORKOS}/authenticate")).form(&form))
        .await
        .map_err(|message| RefreshFailure {
            message,
            refused: false,
        })?;
    if !(200..300).contains(&status) {
        return Err(RefreshFailure {
            message: format!("Factory token refresh returned HTTP {status}"),
            refused: (400..500).contains(&status) && status != 429,
        });
    }
    renewed_auth(auth, &t).map_err(|message| RefreshFailure {
        message,
        refused: false,
    })
}

async fn renew(c: &mut Context, org: &str) -> std::result::Result<Value, RefreshFailure> {
    let before = c.auth.clone();
    let form = refresh_form(&before, org);
    let req = c.client.post(format!("{WORKOS}/authenticate")).form(&form);
    match c.refresh_json("refresh", req).await {
        Ok(t) => {
            if t.get("access").is_some_and(Value::is_string) && t.get("access_token").is_none() {
                return Ok(t);
            }
            renewed_auth(&c.auth, &t).map_err(|message| RefreshFailure {
                message,
                refused: false,
            })
        }
        Err(message) => {
            if c.auth["access"] != before["access"]
                && c.auth["expires"].as_u64().unwrap_or(0) > now()
            {
                return Ok(c.auth.clone());
            }
            let refused = [
                "HTTP 400",
                "HTTP 401",
                "HTTP 403",
                "expired",
                "revoked",
                "invalid_grant",
            ]
            .iter()
            .any(|marker| message.contains(marker));
            Err(RefreshFailure { message, refused })
        }
    }
}

fn renewed_auth(auth: &Value, t: &Value) -> Result<Value> {
    if s(t, "access_token").is_empty() {
        return Err("Factory sign-in expired; reconnect the account".into());
    }
    let mut next = auth.clone();
    next["access"] = t["access_token"].clone();
    next["expires"] = json!(expires(s(t, "access_token")));
    if !s(t, "refresh_token").is_empty() {
        next["refresh"] = t["refresh_token"].clone();
    }
    Ok(next)
}

async fn who(c: &Context, auth: &mut Value) -> Result<()> {
    let token = auth["access"]
        .as_str()
        .or(auth["key"].as_str())
        .ok_or("Factory credential missing")?;
    let mut request = c
        .client
        .get(format!("{}/api/cli/whoami", base(auth)))
        .bearer_auth(token)
        .header("X-Factory-Whoami-Extended", "true");
    if !s(auth, "activeOrganizationId").is_empty() {
        request = request.header("X-Factory-Org-Id", s(auth, "activeOrganizationId"));
    }
    let (status, v) = raw_json(request).await?;
    if status != 200 {
        return Err(format!("Factory account lookup returned HTTP {status}"));
    }
    apply_identity(auth, &v)
}

fn apply_identity(auth: &mut Value, v: &Value) -> Result<()> {
    if auth["type"] != "api" && !s(v, "orgId").is_empty() {
        let bound = s(auth, "activeOrganizationId");
        if !bound.is_empty() && bound != s(v, "orgId") {
            return Err("Factory organization changed; reconnect the account".into());
        }
        auth["activeOrganizationId"] = v["orgId"].clone();
    }
    auth["region"] = v["region"].clone();
    auth["premBaseHost"] = v["premBaseHostV2"].clone();
    if auth["accountId"].is_null() {
        auth["accountId"] = v["email"].clone();
    }
    auth["whoAt"] = json!(now());
    Ok(())
}

pub(super) async fn login(c: &mut Context, _: usize) -> Result<Value> {
    let dc = json_request(
        c.client
            .post(format!("{WORKOS}/authorize/device"))
            .form(&[("client_id", CLIENT)]),
    )
    .await?;
    let url = dc["verification_uri_complete"]
        .as_str()
        .or(dc["verification_uri"].as_str())
        .ok_or("Factory gave no sign-in URL")?;
    c.challenge(
        url,
        &format!("Sign in to Factory. Device code: {}", s(&dc, "user_code")),
        false,
    )
    .await?;
    let t = device::poll(
        c,
        &format!("{WORKOS}/authenticate"),
        device::Fields(vec![
            ("client_id".into(), CLIENT.into()),
            ("grant_type".into(), device::GRANT.into()),
            ("device_code".into(), s(&dc, "device_code").into()),
        ]),
        dc["expires_in"].as_u64().unwrap_or(300),
        dc["interval"].as_u64().unwrap_or(5).saturating_mul(1000),
    )
    .await?;
    let access = s(&t, "access_token");
    if access.is_empty() {
        return Err("Factory gave no access token".into());
    }
    let cl = claims(access);
    let mut a = json!({"type":"oauth","access":access,"refresh":t["refresh_token"],"expires":expires(access),"accountId":cl["email"].as_str().or(cl["sub"].as_str()).unwrap_or(""),"orgId":cl["org_id"]});
    if s(&cl, "org_id").is_empty() && !s(&a, "refresh").is_empty() {
        let orgs = json_request(
            c.client
                .get(format!("{API}/api/cli/org"))
                .bearer_auth(access),
        )
        .await?;
        if let Some(org) = login_org(&orgs)? {
            a = exchange_refresh_direct(c, &a, org)
                .await
                .map_err(|e| e.message)?;
            a["orgId"] = json!(org);
        }
    }
    who(c, &mut a).await?;
    Ok(a)
}

fn login_org(orgs: &Value) -> Result<Option<&str>> {
    match orgs["workosOrgIds"].as_array().map(Vec::as_slice) {
        Some([org]) => org
            .as_str()
            .filter(|id| !id.is_empty())
            .map(Some)
            .ok_or_else(|| "Invalid Factory organization".into()),
        Some([_, _, ..]) => Err(
            "Factory returned several organizations; connect an API key for the intended organization".into(),
        ),
        _ => Ok(None),
    }
}

pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    let mut next = c.auth.clone();
    let expiry = next["expires"].as_u64().unwrap_or(0);
    if next["type"] != "api" && !s(&next, "refresh").is_empty() && expiry <= now() + 120000 {
        let _refresh = c.refresh_guard()?;
        let org = s(&c.auth, "orgId").to_owned();
        match renew(c, &org).await {
            Ok(rotated) => {
                next = rotated;
                if next != c.auth {
                    c.save(next.clone()).await?;
                }
            }
            Err(error) if error.can_use(expiry) => {}
            Err(error) => return Err(error.message),
        }
    }
    if now().saturating_sub(next["whoAt"].as_u64().unwrap_or(0)) > 600000 {
        let identity = who(c, &mut next).await;
        if next["type"] != "api" {
            identity?;
        }
    }
    if next != c.auth {
        c.save(next).await?;
    }
    Ok(())
}

pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    let (status, v) = raw_json(signed(
        c,
        c.client
            .get(format!("{}/api/billing/limits", base(&c.auth))),
    )?)
    .await?;
    if status != 200 {
        return Err(format!("Factory usage returned HTTP {status}"));
    }
    parse_usage(&v, &c.models)
}

fn is_core_model(id: &str) -> bool {
    !id.starts_with("claude")
        && !id.starts_with("gpt")
        && !id.starts_with("grok")
        && !id.starts_with("gemini")
        && !id.starts_with("o1")
        && !id.starts_with("o3")
        && !id.starts_with("o4")
        && !id.starts_with("muse-")
}

fn parse_usage(v: &Value, models: &Value) -> Result<Value> {
    if !v["limits"]["standard"].is_object() {
        return Err("Factory account reported no limits".into());
    }
    let mut windows = Vec::new();
    let core: Vec<_> = models
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, _)| is_core_model(id))
        .map(|(id, _)| id.clone())
        .collect();
    for pool in ["standard", "core"] {
        for (key, span, label) in [
            ("fiveHour", 18000, "5 hours"),
            ("weekly", 604800, "Week"),
            ("monthly", 2592000, "Month"),
        ] {
            let w = &v["limits"][pool][key];
            if let Some(used) = w["usedPercent"].as_f64() {
                let mut out = json!({
                    "name": format!("{pool} {label}"),
                    "used": used,
                    "span": span,
                    "resetsAt": timestamp(&w["windowEnd"]),
                    "aside": v["extraUsageAllowed"] == true && v["extraUsageBalanceCents"].as_f64().unwrap_or(0.0) > 0.0
                });
                out[if pool == "core" {
                    "models"
                } else {
                    "notModels"
                }] = json!(core);
                windows.push(out);
            }
        }
    }
    let balance = device::percent(&v["extraUsageBalanceCents"])
        .filter(|n| *n >= 0.0)
        .map(|n| format!("${:.2}", n / 100.0));
    if windows.is_empty() && balance.is_none() {
        return Err("Factory returned no allowance or balance data".into());
    }
    Ok(json!({"windows":windows,"balance":balance}))
}

pub(super) fn normalize_models(models: &mut Value) {
    for (_, model) in models.as_object_mut().into_iter().flatten() {
        if model["wire"] == "responses" {
            model["temperature"] = json!(false);
        }
    }
}

fn resolve_model_id<'a>(model: &'a Value, body: &'a Value) -> &'a str {
    let from_body = s(body, "model");
    if !from_body.is_empty() {
        from_body
    } else {
        model
            .pointer("/api/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| s(model, "id"))
    }
}

fn api_provider(model_id: &str) -> &'static str {
    match model_id {
        id if id.starts_with("gemini") => "google",
        id if id.starts_with("glm-")
            || id == "deepseek-v4.1-flash-1214"
            || id.starts_with("nemotron-")
            || id.starts_with("beam-")
            || id == "muse-spark-open" =>
        {
            "baseten"
        }
        id if id.starts_with("mistral-") => "mistral",
        id if id.starts_with("claude-") || id.starts_with("claude") => "anthropic",
        id if id.starts_with("gpt-")
            || id.starts_with("gpt")
            || id.starts_with("o1")
            || id.starts_with("o3")
            || id.starts_with("o4") =>
        {
            "openai"
        }
        id if id.starts_with("grok-") || id.starts_with("grok") => "xai",
        _ => "fireworks",
    }
}

fn apply_fast_tier(wire: &str, model_id: &str, body: &mut Value) -> bool {
    if !model_id.ends_with("-fast") {
        return false;
    }
    match wire {
        "responses" => {
            if body.get("service_tier").is_none() || body["service_tier"].is_null() {
                body["service_tier"] = json!("priority");
            }
            false
        }
        "anthropic" => {
            if body.get("speed").is_none() || body["speed"].is_null() {
                body["speed"] = json!("fast");
            }
            true
        }
        _ => false,
    }
}

fn is_content_policy_rejected(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let code = v["code"].as_str().or_else(|| v["error"]["code"].as_str())?;
    if code != "content_policy_rejected" {
        return None;
    }
    let msg = v["error"]["message"]
        .as_str()
        .or_else(|| v["message"].as_str())
        .unwrap_or("Factory refused the request under content_policy_rejected");
    Some(msg.to_owned())
}

pub(super) async fn generate(c: &mut Context, model: &Value, body: Value) -> Result<()> {
    let wire = s(model, "wire");
    let model_id = resolve_model_id(model, &body).to_owned();
    let has_tools = has_declared_tools(&body);

    for alias_all in [false, true] {
        let mut attempt_body = body.clone();
        if !model_id.is_empty() && s(&attempt_body, "model").is_empty() {
            attempt_body["model"] = json!(model_id);
        }
        let fast_beta = apply_fast_tier(wire, &model_id, &mut attempt_body);
        let aliases = prepare_request(wire, &model_id, &mut attempt_body, alias_all)?;
        let response = send(generation(c, wire, &model_id, &attempt_body, fast_beta)?).await?;

        if response.status().as_u16() == 403
            && !response.headers().contains_key("x-factory-upstream-error")
        {
            let header_pairs = passthrough_headers(response.headers());
            let raw = read_bytes(response, LIMIT).await?;
            if let Some(message) = is_content_policy_rejected(&raw) {
                if !alias_all && has_tools {
                    continue;
                }
                return emit_content_policy_error(c, wire, &message).await;
            }
            c.headers(403, Value::Array(header_pairs)).await?;
            c.data(&raw).await?;
            return c.emit(json!({"type": "end"})).await;
        }

        if response.status().is_success() && !aliases.is_empty() {
            return pipe_restored(c, response, aliases).await;
        }
        return c.pipe(response).await;
    }
    Err("Factory request retry loop exhausted".into())
}

fn passthrough_headers(headers: &reqwest::header::HeaderMap) -> Vec<Value> {
    headers
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "content-length" | "content-encoding" | "transfer-encoding"
            )
        })
        .filter_map(|(name, val)| val.to_str().ok().map(|v| json!([name.as_str(), v])))
        .collect()
}

async fn emit_content_policy_error(c: &mut Context, wire: &str, message: &str) -> Result<()> {
    let payload = if wire == "anthropic" {
        json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": "content_policy_rejected",
                "message": message
            }
        })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "code": "content_policy_rejected"
            }
        })
    };
    c.headers(400, json!([["content-type", "application/json"]]))
        .await?;
    c.data(payload.to_string().as_bytes()).await?;
    c.emit(json!({"type": "end"})).await
}

async fn pipe_restored(c: &mut Context, response: Response, aliases: ToolAliases) -> Result<()> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let headers = Value::Array(passthrough_headers(response.headers()));

    if content_type.contains("text/event-stream") {
        c.headers(status, headers).await?;
        let mut restorer = FactorySseRestorer::new(aliases);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "Factory stream interrupted")?;
            let out = restorer.push(&chunk);
            if !out.is_empty() {
                c.data(&out).await?;
            }
        }
        let tail = restorer.finish();
        if !tail.is_empty() {
            c.data(&tail).await?;
        }
        return c.emit(json!({"type": "end"})).await;
    }

    if content_type.contains("json") {
        let raw = read_bytes(response, LIMIT).await?;
        let out = if let Ok(mut parsed) = serde_json::from_slice::<Value>(&raw) {
            if restore_response_json(&mut parsed, &aliases) {
                serde_json::to_vec(&parsed).map_err(|_| "invalid Factory JSON response")?
            } else {
                raw.to_vec()
            }
        } else {
            raw.to_vec()
        };
        c.headers(status, headers).await?;
        c.data(&out).await?;
        return c.emit(json!({"type": "end"})).await;
    }

    c.pipe(response).await
}

fn generation(
    c: &Context,
    wire: &str,
    model_id: &str,
    body: &Value,
    fast_beta: bool,
) -> Result<RequestBuilder> {
    let prem = s(&c.auth, "premBaseHost");
    let root = if prem.is_empty() {
        base(&c.auth).to_owned()
    } else if prem.contains("://") {
        prem.to_owned()
    } else {
        format!("https://{prem}")
    };
    let u = url::Url::parse(&root).map_err(|_| "invalid Factory organization host")?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return Err("invalid Factory organization host".into());
    }
    let upstream = api_provider(model_id);
    let trimmed_root = root.trim_end_matches('/');
    let endpoint = if wire == "gemini" {
        format!("{trimmed_root}/api/llm/g/v1/generate")
    } else {
        format!(
            "{trimmed_root}/api/llm/{}/v1{}",
            if wire == "anthropic" { "a" } else { "o" },
            path(wire)
        )
    };
    let mut req = signed(c, c.client.post(endpoint))?
        .header("x-api-provider", upstream)
        .header("x-session-id", &c.session)
        .header("x-assistant-message-id", uuid::Uuid::new_v4().to_string())
        .header("x-provider-routing-source", "registry_default");
    if upstream == "openai" {
        req = req.header("OpenAI-Platform", "org-bHuLtG1fGmYk5YaOihAAXFBw");
    }
    if wire == "anthropic" {
        req = req
            .header("x-api-key", "placeholder")
            .header("anthropic-version", "2023-06-01");
        if fast_beta {
            req = req.header("anthropic-beta", "fast-mode-2026-02-01");
        }
    }
    Ok(req.json(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_organization_and_host_survive_a_conflicting_identity_reply() {
        let mut auth = json!({"type":"oauth","activeOrganizationId":"bound","region":"eu","premBaseHost":"bound.example.test"});
        let before = auth.clone();
        assert!(apply_identity(
            &mut auth,
            &json!({"orgId":"other","region":"us","premBaseHostV2":"other.example.test"})
        )
        .is_err());
        assert_eq!(auth, before);
        assert!(login_org(&json!({"workosOrgIds":["one","two"]})).is_err());
        assert_eq!(
            login_org(&json!({"workosOrgIds":["one"]})).unwrap(),
            Some("one")
        );
    }
    #[test]
    fn extra_balance_survives_the_snapshot_boundary_including_explicit_zero_and_excludes_muse_from_core(
    ) {
        for (cents, expected) in [(250, "$2.50"), (0, "$0.00")] {
            let out = parse_usage(
                &json!({"limits":{"standard":{"fiveHour":{"usedPercent":100}},"core":{"fiveHour":{"usedPercent":25}}},
                "extraUsageBalanceCents":cents,"extraUsageAllowed":true}),
                &json!({"gpt-5":{},"muse-spark-1.2":{},"muse-spark-open":{},"glm-5.3":{}}),
            )
            .unwrap();
            assert_eq!(out["balance"], expected);
            assert_eq!(out["windows"].as_array().unwrap().len(), 2);
            assert_eq!(out["windows"][0]["aside"], cents > 0);
            assert_eq!(out["windows"][1]["models"], json!(["glm-5.3"]));
        }
    }
    #[test]
    fn droid_headers_gemini_route_provider_mapping_and_fast_tier_match_1_24_0() {
        let (mut c, _, _) = super::super::tests::context(Client::new());
        c.auth = json!({"type":"oauth","access":"tok","activeOrganizationId":"org_1"});
        let model = json!({"wire":"gemini","api":{"id":"gemini-4-neon"}});
        let mut body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
        let mid = resolve_model_id(&model, &body).to_owned();
        assert_eq!(mid, "gemini-4-neon");
        prepare_request("gemini", &mid, &mut body, false).unwrap();
        let req = generation(&c, "gemini", &mid, &body, false)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            req.url().as_str(),
            "https://api.factory.ai/api/llm/g/v1/generate"
        );
        assert_eq!(req.headers()["X-Client-Version"], "1.24.0");
        assert_eq!(req.headers()["User-Agent"], "factory-cli/1.24.0");
        assert_eq!(req.headers()["x-api-provider"], "google");

        for (id, expected) in [
            ("gemini-4-argon", "google"),
            ("glm-5.3", "baseten"),
            ("deepseek-v4.1-flash-1214", "baseten"),
            ("nemotron-3.5-super", "baseten"),
            ("beam-1.0", "baseten"),
            ("muse-spark-open", "baseten"),
            ("muse-spark-1.2", "fireworks"),
            ("mistral-large-4", "mistral"),
            ("claude-opus-5-5-fast", "anthropic"),
            ("gpt-6-sol-fast", "openai"),
            ("o1-pro", "openai"),
            ("grok-4.7", "xai"),
        ] {
            assert_eq!(api_provider(id), expected, "{id}");
        }

        let mut fast_resp = json!({"model":"gpt-6-sol-fast","input":"hi"});
        assert!(!apply_fast_tier(
            "responses",
            "gpt-6-sol-fast",
            &mut fast_resp
        ));
        assert_eq!(fast_resp["service_tier"], "priority");
        assert!(is_content_policy_rejected(
            br#"{"error":{"code":"content_policy_rejected","message":"refused"}}"#
        )
        .is_some());
    }
    #[test]
    fn cached_openai_catalog_and_request_agree_about_sampling() {
        let mut models = json!({"gpt":{"wire":"responses","temperature":true,"variants":{"high":{}}},"claude":{"wire":"anthropic","temperature":true}});
        normalize_models(&mut models);
        assert_eq!(models["gpt"]["temperature"], false);
        assert_eq!(models["gpt"]["variants"], json!({"high":{}}));
        assert_eq!(models["claude"]["temperature"], true);
        let mut body = json!({"instructions":"keep policy","temperature":0.3,"top_p":0.8,"reasoning":{"effort":"high"},"input":"hello"});
        aipass_proxy_conversion::providers::factory_request("responses", &mut body).unwrap();
        assert!(body.get("temperature").is_none() && body.get("top_p").is_none());
        assert_eq!(body["reasoning"], json!({"effort":"high"}));
        assert!(body["instructions"]
            .as_str()
            .unwrap()
            .ends_with("keep policy"));
        let stable = body.clone();
        aipass_proxy_conversion::providers::factory_request("responses", &mut body).unwrap();
        assert_eq!(body, stable);
        let mut claude = json!({"temperature":0.3,"top_p":0.8});
        aipass_proxy_conversion::providers::factory_request("anthropic", &mut claude).unwrap();
        assert_eq!(claude["temperature"], 0.3);
        assert_eq!(claude["top_p"], 0.8);
    }
    #[test]
    fn rotation_preserves_omitted_refresh_and_transient_failures_keep_only_unexpired_access() {
        let auth =
            json!({"type":"oauth","access":"old","refresh":"old-refresh","accountId":"alice"});
        let kept = renewed_auth(&auth, &json!({"access_token":"new"})).unwrap();
        assert_eq!(kept["refresh"], "old-refresh");
        let rotated = renewed_auth(
            &auth,
            &json!({"access_token":"new","refresh_token":"new-refresh"}),
        )
        .unwrap();
        assert_eq!(rotated["refresh"], "new-refresh");
        let transient = RefreshFailure {
            message: "network".into(),
            refused: false,
        };
        let refused = RefreshFailure {
            message: "invalid grant".into(),
            refused: true,
        };
        assert!(transient.can_use(now() + 60000));
        assert!(!transient.can_use(1));
        assert!(!refused.can_use(now() + 60000));
    }
    #[test]
    fn reset_accepts_numeric_milliseconds_and_iso_dates() {
        assert_eq!(
            timestamp(&json!(1793000000000i64)),
            timestamp(&json!("1793000000000"))
        );
        assert_eq!(
            timestamp(&json!(1793000000000i64)),
            timestamp(&json!(1793000000i64))
        );
        assert!(timestamp(&json!("soon")).is_null());
    }
}
