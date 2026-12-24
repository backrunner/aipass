use super::*;
const API: &str = "https://api.factory.ai";
const WORKOS: &str = "https://api.workos.com/user_management";
const CLIENT: &str = "client_01HNM792M5G5G1A2THWPXKFMXB";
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
        .header("X-Client-Version", "0.231.0")
        .header("User-Agent", "factory-cli/0.231.0");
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
async fn renew(c: &Context, auth: &Value, org: &str) -> std::result::Result<Value, RefreshFailure> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", s(auth, "refresh")),
        ("client_id", CLIENT),
    ];
    if !org.is_empty() {
        form.push(("organization_id", org));
    }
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
            a = renew(c, &a, org).await.map_err(|e| e.message)?;
            a["orgId"] = json!(org);
        }
    }
    who(c, &mut a).await?;
    Ok(a)
}
fn login_org(orgs: &Value) -> Result<Option<&str>> {
    match orgs["workosOrgIds"].as_array().map(Vec::as_slice) {
        Some([org]) => org.as_str().filter(|id| !id.is_empty()).map(Some).ok_or_else(|| "Invalid Factory organization".into()),
        Some([_, _, ..]) => Err("Factory returned several organizations; connect an API key for the intended organization".into()),
        _ => Ok(None),
    }
}

pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    let mut next = c.auth.clone();
    let expiry = next["expires"].as_u64().unwrap_or(0);
    if next["type"] != "api" && !s(&next, "refresh").is_empty() && expiry <= now() + 120000 {
        let _refresh = c.refresh_guard()?;
        match renew(c, &next, s(&next, "orgId")).await {
            Ok(rotated) => {
                next = rotated;
                // Persistence failure must never be treated as a retryable
                // issuer failure: this grant has already been spent.
                c.save(next.clone()).await?;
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
fn parse_usage(v: &Value, models: &Value) -> Result<Value> {
    if !v["limits"]["standard"].is_object() {
        return Err("Factory account reported no limits".into());
    }
    let mut windows = Vec::new();
    let core: Vec<_> = models
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, _)| {
            !id.starts_with("claude")
                && !id.starts_with("gpt")
                && !id.starts_with("grok")
                && !id.starts_with("gemini")
                && !id.starts_with("o3")
                && !id.starts_with("o4")
        })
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
                let mut out = json!({"name":format!("{pool} {label}"),"used":used,"span":span,"resetsAt":timestamp(&w["windowEnd"]),"aside":v["extraUsageAllowed"] == true && v["extraUsageBalanceCents"].as_f64().unwrap_or(0.0)>0.0});
                out[if pool == "core" {
                    "models"
                } else {
                    "notModels"
                }] = json!(core);
                windows.push(out);
            }
        }
    }
    // SubscriptionSnapshot carries balances separately; a display-only window
    // loses its amount at that boundary and would render as unknown usage.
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

pub(super) async fn generate(c: &mut Context, model: &Value, mut body: Value) -> Result<()> {
    let wire = s(model, "wire");
    aipass_proxy_conversion::providers::factory_request(wire, &mut body)?;
    let response = send(generation(c, wire, &body)?).await?;
    c.pipe(response).await
}
fn generation(c: &Context, wire: &str, body: &Value) -> Result<RequestBuilder> {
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
    let upstream = match s(body, "model") {
        id if id.starts_with("claude") => "anthropic",
        id if id.starts_with("grok") => "xai",
        id if id.starts_with("gpt") || id.starts_with("o3") || id.starts_with("o4") => "openai",
        "glm-5.2" | "nemotron-3-ultra" => "baseten",
        "mistral-medium-3.5" => "mistral",
        _ => "fireworks",
    };
    let endpoint = format!(
        "{}/api/llm/{}/v1{}",
        root.trim_end_matches('/'),
        if wire == "anthropic" { "a" } else { "o" },
        path(wire)
    );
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
    fn extra_balance_survives_the_snapshot_boundary_including_explicit_zero() {
        for (cents, expected) in [(250, "$2.50"), (0, "$0.00")] {
            let out = parse_usage(
                &json!({"limits":{"standard":{"fiveHour":{"usedPercent":100}}},
                "extraUsageBalanceCents":cents,"extraUsageAllowed":true}),
                &json!({"gpt-5":{}}),
            )
            .unwrap();
            assert_eq!(out["balance"], expected);
            assert_eq!(out["windows"].as_array().unwrap().len(), 1);
            assert_eq!(out["windows"][0]["aside"], cents > 0);
        }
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
