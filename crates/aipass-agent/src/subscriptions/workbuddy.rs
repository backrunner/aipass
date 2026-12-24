use super::*;
mod scope;

struct ClientSpec {
    base: &'static str,
    domain: &'static str,
    app_name: &'static str,
    app_version: &'static str,
    cli_version: &'static str,
    lang: &'static str,
}

impl ClientSpec {
    fn app_ua(&self) -> String {
        format!("WorkBuddy/{}", self.app_version)
    }
    fn cli_ua(&self) -> String {
        format!(
            "WorkBuddy/{v} {name}/{v} CLI/{cli}",
            v = self.app_version,
            name = self.app_name,
            cli = self.cli_version
        )
    }
}

fn client_spec(provider: &str) -> ClientSpec {
    if provider == "workbuddy-ai" {
        ClientSpec {
            base: "https://www.workbuddy.ai",
            domain: "www.workbuddy.ai",
            app_name: "workbuddy-ai",
            app_version: "5.12.5",
            cli_version: "2.181.0",
            lang: "en",
        }
    } else {
        ClientSpec {
            base: "https://copilot.tencent.com",
            domain: "copilot.tencent.com",
            app_name: "WorkBuddy",
            app_version: "5.13.2",
            cli_version: "2.185.0",
            lang: "zh",
        }
    }
}

fn base(c: &Context) -> &'static str {
    client_spec(&c.provider).base
}
fn domain(c: &Context) -> &str {
    c.auth["domain"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(client_spec(&c.provider).domain)
}
fn sign(c: &Context, req: RequestBuilder) -> Result<RequestBuilder> {
    let spec = client_spec(&c.provider);
    let mut r = req
        .bearer_auth(c.token()?)
        .header("X-User-Id", s(&c.auth, "uid"))
        .header("X-Domain", domain(c))
        .header("X-Product", "SaaS")
        .header("X-IDE-Type", "WorkBuddy")
        .header("X-IDE-Name", "WorkBuddy")
        .header("X-IDE-Version", spec.app_version)
        .header("User-Agent", spec.app_ua());
    if let Some(enterprise) = c.auth["enterpriseId"].as_str().filter(|s| !s.is_empty()) {
        r = r
            .header("X-Enterprise-Id", enterprise)
            .header("X-Tenant-Id", enterprise);
    }
    if c.provider == "workbuddy-ai" {
        r = r.header("X-Requested-With", "XMLHttpRequest");
    }
    Ok(r)
}
async fn data(c: &Context, req: RequestBuilder) -> Result<Value> {
    let v = json_request(req.header("User-Agent", client_spec(&c.provider).app_ua())).await?;
    if v["code"].as_i64().unwrap_or(0) != 0 {
        return Err(format!(
            "WorkBuddy API refused the operation (code {})",
            v["code"]
        ));
    }
    Ok(v["data"].clone())
}
fn normalize_epoch_ms(v: &Value) -> Option<u64> {
    let n = v
        .as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
        })
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .filter(|n| *n > 0)?;
    Some(if n < 100_000_000_000 { n * 1000 } else { n })
}
fn merge(mut a: Value, token: &Value) -> Result<Value> {
    if s(token, "accessToken").is_empty() {
        return Err("WorkBuddy returned no access token".into());
    }
    a["access"] = token["accessToken"].clone();
    for (from, to) in [
        ("refreshToken", "refresh"),
        ("domain", "domain"),
        ("tokenType", "tokenType"),
    ] {
        if !s(token, from).is_empty() {
            a[to] = token[from].clone();
        }
    }
    for (at, within, to) in [
        ("expiresAt", "expiresIn", "expires"),
        ("refreshExpiresAt", "refreshExpiresIn", "refreshExpiresAt"),
    ] {
        if let Some(ms) = normalize_epoch_ms(&token[at]) {
            a[to] = json!(ms);
        } else if let Some(n) = token[within].as_u64().filter(|n| *n > 0) {
            a[to] = json!(expires_after(&json!(n), 3600, 1000));
        }
    }
    Ok(a)
}
pub(super) async fn login(c: &mut Context, method: usize) -> Result<Value> {
    if method == 1 {
        let root = if cfg!(target_os = "macos") {
            "Library/Application Support/CodeBuddyExtension"
        } else if cfg!(windows) {
            "AppData/Local/CodeBuddyExtension"
        } else {
            ".local/share/CodeBuddyExtension"
        };
        let file = native_import::root(&c.auth)
            .unwrap_or(home()?.join(root).join("Data/Public/auth"))
            .join(if c.provider == "workbuddy-ai" {
                "workbuddy-desktop-ai.info"
            } else {
                "workbuddy-desktop.info"
            });
        let v = read_json(&file)?;
        let mut a = merge(json!({"type":"oauth"}), &v["auth"])?;
        scope::bind(&mut a, &v["account"])?;
        if s(&a, "uid").is_empty() {
            return Err("WorkBuddy native account identity missing".into());
        }
        return Ok(a);
    }
    let spec = client_spec(&c.provider);
    let state = data(
        c,
        c.client
            .post(format!("{}/v2/plugin/auth/state", base(c)))
            .query(&[("platform", &c.provider)])
            .header("X-No-Authorization", "true")
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true")
            .json(&json!({})),
    )
    .await?;
    let mut url =
        url::Url::parse(s(&state, "authUrl")).map_err(|_| "WorkBuddy returned no sign-in URL")?;
    url.query_pairs_mut()
        .append_pair("version", spec.app_version)
        .append_pair("loginSessionId", &hex_id());
    c.challenge(url.as_str(), "Sign in to WorkBuddy in the browser.", false)
        .await?;
    let deadline = now() + 300000;
    let token = poll(
        c,
        "/v2/plugin/auth/token",
        s(&state, "state"),
        11217,
        deadline,
        false,
    )
    .await?;
    let mut a = merge(json!({"type":"oauth"}), &token)?;
    c.auth = a.clone();
    let who = poll(
        c,
        "/v2/plugin/login/account",
        s(&state, "state"),
        12151,
        deadline,
        true,
    )
    .await?;
    scope::bind(&mut a, &who)?;
    if s(&a, "uid").is_empty() {
        return Err("WorkBuddy returned no account identity".into());
    }
    Ok(a)
}
async fn poll(
    c: &Context,
    path: &str,
    state: &str,
    retry: i64,
    deadline: u64,
    auth: bool,
) -> Result<Value> {
    let ua = client_spec(&c.provider).app_ua();
    while now() < deadline {
        let mut r = c
            .client
            .get(format!("{}{path}", base(c)))
            .query(&[("state", state)])
            .header("User-Agent", &ua);
        if auth {
            r = r
                .bearer_auth(c.token()?)
                .header("X-Domain", domain(c))
                .header("X-No-User-Id", "true")
                .header("X-No-Enterprise-Id", "true");
        }
        let (status, v) = raw_json(r).await?;
        let code = v["code"].as_i64().unwrap_or(0);
        if status == 200 && code == 0 && v["data"].as_object().is_some_and(|m| !m.is_empty()) {
            return Ok(v["data"].clone());
        }
        if code != retry && code != 0 && ![408, 429].contains(&status) {
            return Err("WorkBuddy sign-in refused".into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err("WorkBuddy sign-in timed out".into())
}
pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    if native_import::root(&c.auth).is_some() {
        let mut next = login(c, 1).await?;
        crate::community::ensure_owner(&c.auth, &next)?;
        // Never replace a durably rotated grant with the older vendor-file snapshot.
        if next["access"] != c.auth["access"]
            && ((next["expires"].as_u64().unwrap_or(0) == 0
                && c.auth["expires"].as_u64().unwrap_or(0) == 0)
                || (next["expires"].as_u64().unwrap_or(0) > now()
                    && next["expires"].as_u64().unwrap_or(0)
                        >= c.auth["expires"].as_u64().unwrap_or(0)))
        {
            c.save(next).await?;
        } else {
            native_import::erase(&mut next);
        }
    }
    let expiry = c.auth["expires"].as_u64().unwrap_or(0);
    if expiry == 0 || expiry > now() + 60000 {
        return Ok(());
    }
    if s(&c.auth, "refresh").is_empty()
        || c.auth["refreshExpiresAt"]
            .as_u64()
            .is_some_and(|at| at > 0 && at <= now())
    {
        return if expiry > now() {
            Ok(())
        } else {
            Err("WorkBuddy refresh grant expired; reconnect the account".into())
        };
    }
    let _refresh = c.refresh_guard()?;
    let spec = client_spec(&c.provider);
    let v = crate::subscription_import::reader::PrivateAuth(
        c.refresh_json(
            "refresh",
            c.client
                .post(format!("{}/v2/plugin/auth/token/refresh", base(c)))
                .header("User-Agent", spec.app_ua())
                .header("X-Refresh-Token", s(&c.auth, "refresh"))
                .header("X-Auth-Refresh-Source", "plugin")
                .header("X-Domain", domain(c))
                .json(&json!({})),
        )
        .await?,
    );
    let code = v.0["code"].as_i64().unwrap_or(0);
    if code == 12153 {
        let _ = c
            .refused(
                br#"{"error":"invalid_grant","message":"WorkBuddy refresh token revoked (12153)"}"#,
            )
            .await;
        return Err("WorkBuddy refresh token was revoked; reconnect the account".into());
    }
    if code != 0 {
        return Err(format!("WorkBuddy API refused the operation (code {code})"));
    }
    c.save(merge(c.auth.clone(), &v.0["data"])?).await
}

fn encode_path_segment(segment: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn build_model(base_url: &str, id: &str, d: &Value) -> Value {
    let mut m = model(
        id,
        d["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
        "chat",
        base_url,
        d["maxInputTokens"].as_u64().unwrap_or(0),
        d["maxOutputTokens"].as_u64().unwrap_or(0),
    );
    m["attachment"] = json!(d["supportsImages"] == true);
    m["variants"] = json!({});
    if let Some(efforts) = d
        .pointer("/reasoning/supportedEfforts")
        .and_then(Value::as_array)
    {
        for e in efforts.iter().filter_map(Value::as_str) {
            m["variants"][e] = json!({"reasoningEffort":e});
        }
        if !efforts.is_empty() {
            m["reasoning"] = json!(true);
            if d["onlyReasoning"] != true
                && d.pointer("/reasoning/canDisableThinking") != Some(&json!(false))
            {
                m["variants"]["none"] = json!({"reasoningEffort":"none"});
            }
        }
    }
    let credits = d["credits"].as_f64().or_else(|| {
        d["credits"]
            .as_str()
            .and_then(|s| s.trim().trim_start_matches('x').parse().ok())
    });
    m["free"] = json!(credits == Some(0.0));
    m
}

fn fallback_catalog(provider: &str) -> Value {
    let Ok(catalog) = serde_json::from_str::<Value>(include_str!("catalog.json")) else {
        return json!({});
    };
    let mut models = catalog
        .as_array()
        .and_then(|arr| arr.iter().find(|p| p["id"] == provider))
        .map(|p| p["models"].clone())
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = models.as_object_mut() {
        for (_, m) in obj.iter_mut() {
            if m["wire"].is_null() {
                m["wire"] = json!("chat");
            }
        }
    }
    models
}

fn assemble_models(
    provider: &str,
    base_url: &str,
    cfg: &Value,
    enterprise_models: &[Value],
) -> Value {
    let mut standard = serde_json::Map::new();
    for agent in cfg["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["name"] == "cli")
    {
        for id in agent["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            let d = cfg["models"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["id"] == id)
                .unwrap_or(&Value::Null);
            standard.insert(id.to_owned(), build_model(base_url, id, d));
        }
    }
    let mut custom = serde_json::Map::new();
    for d in cfg["models"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(enterprise_models.iter())
    {
        let id = s(d, "id");
        if id.starts_with("custom:") && !standard.contains_key(id) && !custom.contains_key(id) {
            custom.insert(id.to_owned(), build_model(base_url, id, d));
        }
    }
    if standard.is_empty() {
        let mut merged = fallback_catalog(provider);
        if let Some(obj) = merged.as_object_mut() {
            for (id, entry) in custom {
                obj.insert(id, entry);
            }
        }
        return merged;
    }
    for (id, entry) in custom {
        standard.insert(id, entry);
    }
    Value::Object(standard)
}

async fn fetch_enterprise_models(c: &Context, base_url: &str, enterprise: &str) -> Vec<Value> {
    let url = format!(
        "{base_url}/console/enterprises/{}/config/models",
        encode_path_segment(enterprise)
    );
    let Ok(req) = sign(c, c.client.get(url)) else {
        return Vec::new();
    };
    let Ok(res) = send(
        req.header("Accept", "application/json")
            .timeout(Duration::from_secs(5)),
    )
    .await
    else {
        return Vec::new();
    };
    if !res.status().is_success() {
        return Vec::new();
    }
    let Ok(bytes) = read_bytes(res, LIMIT).await else {
        return Vec::new();
    };
    let Ok(env) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    if env["code"].as_i64().unwrap_or(0) != 0 {
        return Vec::new();
    }
    env["data"].as_array().cloned().unwrap_or_default()
}

pub(super) async fn models(c: &mut Context) -> Result<Value> {
    let spec = client_spec(&c.provider);
    let v = json_request(
        sign(c, c.client.get(format!("{}/v3/config", spec.base)))?
            .header("User-Agent", spec.cli_ua())
            .header("X-Requested-With", "XMLHttpRequest"),
    )
    .await?;
    if v["code"].as_i64().unwrap_or(0) != 0 {
        return Err("WorkBuddy model discovery refused".into());
    }
    let enterprise = s(&c.auth, "enterpriseId").trim().to_owned();
    let enterprise_models = if enterprise.is_empty() {
        Vec::new()
    } else {
        fetch_enterprise_models(c, spec.base, &enterprise).await
    };
    let base_url = format!("{}/v2", spec.base);
    Ok(assemble_models(
        &c.provider,
        &base_url,
        &v["data"],
        &enterprise_models,
    ))
}
pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    let spec = client_spec(&c.provider);
    let enterprise = !s(&c.auth, "enterpriseId").is_empty();
    let path = if enterprise {
        "/billing/meter/get-enterprise-user-usage"
    } else {
        "/billing/meter/get-user-resource-summary"
    };
    let sum = data(
        c,
        sign(c, c.client.post(format!("{}{path}", spec.base)))?
            .header("Accept-Language", spec.lang)
            .json(&json!({})),
    )
    .await?;
    scope::usage(&sum, enterprise, &c.models)
}

fn chat_request(c: &Context, model_id: &str) -> Result<RequestBuilder> {
    let spec = client_spec(&c.provider);
    let is_custom = model_id.starts_with("custom:") || model_id.starts_with("custom-local:");
    let mut req = sign(
        c,
        c.client.post(format!("{}/v2/chat/completions", spec.base)),
    )?
    .header("User-Agent", spec.cli_ua())
    .header("X-Requested-With", "XMLHttpRequest")
    .header("X-Agent-Type", "main")
    .header("X-Agent-Runtime", "local-agent")
    .header("X-Conversation-ID", &c.session)
    .header("X-Conversation-Request-ID", &c.session)
    .header("X-Conversation-Message-ID", hex_id())
    .header("X-Request-ID", hex_id());
    if !is_custom {
        req = req
            .header("X-Private-Data", "true")
            .header("X-Agent-Intent", "craft");
    }
    Ok(req)
}

pub(super) async fn generate(c: &mut Context, _: &Value, mut body: Value) -> Result<()> {
    aipass_proxy_conversion::providers::workbuddy_request(&mut body)?;
    let model_id = s(&body, "model").to_owned();
    let r = send(chat_request(c, &model_id)?.json(&body)).await?;
    c.pipe(r).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_private_data_headers_and_timestamp_normalization_match_client_policy() {
        let cn = client_spec("workbuddy");
        assert_eq!(cn.app_version, "5.13.2");
        assert_eq!(cn.cli_version, "2.185.0");
        assert_eq!(cn.cli_ua(), "WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0");
        let intl = client_spec("workbuddy-ai");
        assert_eq!(intl.app_version, "5.12.5");
        assert_eq!(intl.cli_version, "2.181.0");
        assert_eq!(
            intl.cli_ua(),
            "WorkBuddy/5.12.5 workbuddy-ai/5.12.5 CLI/2.181.0"
        );

        let merged = merge(
            json!({"type":"oauth"}),
            &json!({"accessToken":"tok","expiresAt":1_790_000_000u64,"refreshExpiresAt":1_795_000_000_000u64}),
        )
        .unwrap();
        assert_eq!(merged["expires"], 1_790_000_000_000u64);
        assert_eq!(merged["refreshExpiresAt"], 1_795_000_000_000u64);

        let (mut c, _, _) = super::super::tests::context(Client::new());
        c.provider = "workbuddy".into();
        c.auth = json!({"type":"oauth","access":"tok","uid":"u1"});
        let normal = chat_request(&c, "glm-5.3").unwrap().build().unwrap();
        assert_eq!(normal.headers()["X-Private-Data"], "true");
        assert_eq!(normal.headers()["X-Agent-Intent"], "craft");
        assert_eq!(normal.headers()["X-Agent-Type"], "main");
        assert_eq!(normal.headers()["X-Agent-Runtime"], "local-agent");
        assert_eq!(normal.headers()["X-IDE-Name"], "WorkBuddy");
        assert_eq!(normal.headers()["X-IDE-Version"], "5.13.2");

        for custom in ["custom:corp|deepseek", "custom-local:ollama"] {
            let req = chat_request(&c, custom).unwrap().build().unwrap();
            assert!(req.headers().get("X-Private-Data").is_none());
            assert!(req.headers().get("X-Agent-Intent").is_none());
            assert_eq!(req.headers()["X-Agent-Type"], "main");
            assert_eq!(req.headers()["X-Agent-Runtime"], "local-agent");
        }

        let billing = sign(&c, c.client.post("https://copilot.tencent.com/billing"))
            .unwrap()
            .build()
            .unwrap();
        assert!(billing.headers().get("X-Private-Data").is_none());
        assert!(billing.headers().get("X-Agent-Intent").is_none());
    }
    #[test]
    fn custom_and_enterprise_models_merge_onto_fallback_when_cli_agent_is_absent() {
        let out = assemble_models(
            "workbuddy",
            "https://copilot.tencent.com/v2",
            &json!({"agents":[],"models":[{"id":"custom:top","name":"Top Custom"},{"id":"custom-local:skip","name":"Local"}]}),
            &[json!({"id":"custom:ent|qwen","name":"Enterprise Qwen","maxInputTokens":128000})],
        );
        assert!(out.get("auto").is_some());
        assert!(out.get("custom:top").is_some());
        assert!(out.get("custom:ent|qwen").is_some());
        assert!(out.get("custom-local:skip").is_none());
    }
}
