use super::*;
mod models;
mod native;
mod pat;
mod quota;

pub(super) const ZCODE: &str = "https://zcode.z.ai";
pub(super) const APP_VERSION: &str = "4.2.0";

pub(super) fn root(site: &str) -> &'static str {
    if site == "bigmodel" {
        "https://bigmodel.cn"
    } else {
        "https://api.z.ai"
    }
}

pub(super) fn base(site: &str) -> &'static str {
    if site == "bigmodel" {
        "https://open.bigmodel.cn/api/anthropic"
    } else {
        "https://api.z.ai/api/anthropic"
    }
}

pub(super) fn platform() -> String {
    format!(
        "{}-{}",
        if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(windows) {
            "win32"
        } else {
            "linux"
        },
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }
    )
}

pub(super) fn request(
    c: &Context,
    method: reqwest::Method,
    url: &str,
    auth: &str,
    device: &str,
) -> RequestBuilder {
    let mut r = c
        .client
        .request(method, url)
        .header("User-Agent", format!("ZCode/{APP_VERSION}"))
        .header("Accept", "application/json");
    if !auth.is_empty() {
        r = r.header("Authorization", auth);
    }
    if url.starts_with(ZCODE) && !device.is_empty() {
        r = r.header("X-Device-Mid", device);
    }
    r
}

pub(super) async fn data(r: RequestBuilder) -> Result<Value> {
    let v = json_request(r).await?;
    let code = v["code"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v["code"].to_string());
    if !["null", "0", "200"].contains(&code.as_str()) {
        return Err(format!("ZCode API refused the operation (code {code})"));
    }
    Ok(v["data"].clone())
}

pub(super) fn state(c: &Context) -> Result<Value> {
    if c.auth["type"] == "api" {
        Ok(json!({
            "site": c.auth["metadata"]["site"].as_str().unwrap_or("zai"),
            "key": c.auth["key"],
            "device": c.session,
        }))
    } else {
        serde_json::from_str(s(&c.auth, "refresh")).map_err(|_| "invalid ZCode account".into())
    }
}

pub(super) fn team(req: RequestBuilder, st: &Value) -> RequestBuilder {
    if !s(st, "org").is_empty() && !s(st, "project").is_empty() {
        req.header("Bigmodel-Organization", s(st, "org"))
            .header("Bigmodel-Project", s(st, "project"))
            .header(
                "Set-Language",
                if st["site"] == "bigmodel" { "zh" } else { "en" },
            )
    } else {
        req
    }
}

pub(super) async fn plan(c: &Context, st: &Value) -> Result<String> {
    let v = data(request(
        c,
        reqwest::Method::GET,
        &format!("{}/api/biz/subscription/list", root(s(st, "site"))),
        s(st, "key"),
        s(st, "device"),
    ))
    .await?;
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .find(|x| s(x, "status").eq_ignore_ascii_case("VALID"))
        .map(|x| s(x, "productName").to_owned())
        .unwrap_or_default())
}

pub(super) async fn start(c: &Context, st: &Value) -> Result<bool> {
    if s(st, "jwt").is_empty() || !s(st, "org").is_empty() || st["pat"].is_object() {
        return Ok(false);
    }
    if s(st, "key").is_empty() {
        return Ok(true);
    }
    Ok(plan(c, st).await?.is_empty())
}

async fn signed_in(c: &Context, site: &str, token: &str, jwt: &str, device: &str) -> Result<Value> {
    let auth = if site == "bigmodel" {
        token.to_owned()
    } else {
        let t = data(
            request(
                c,
                reqwest::Method::POST,
                "https://api.z.ai/api/auth/z/login",
                "",
                device,
            )
            .json(&json!({"token":token})),
        )
        .await?;
        if s(&t, "access_token").is_empty() {
            return Err("Z.ai returned no business token".into());
        }
        format!("Bearer {}", s(&t, "access_token"))
    };
    let info = data(request(
        c,
        reqwest::Method::GET,
        &format!("{}/api/biz/customer/getCustomerInfo", root(site)),
        &auth,
        device,
    ))
    .await?;
    let mut projects = Vec::new();
    for org in info["organizations"].as_array().into_iter().flatten() {
        for p in org["projects"].as_array().into_iter().flatten() {
            projects.push((org, p));
        }
    }
    projects.sort_by_key(|(o, p)| {
        (
            !s(o, "organizationName").contains("默认机构"),
            !s(p, "projectName").contains("默认项目"),
        )
    });
    for is_team in [false, true] {
        for (org, p) in &projects {
            let kind = p["projectType"] == 2 || p["projectType"] == "2";
            if kind != is_team {
                continue;
            }
            let mut st = json!({
                "site": site,
                "device": device,
                "jwt": jwt,
                "org": org["organizationId"],
                "project": p["projectId"],
                "token": auth
            });
            let name = if is_team {
                let d = data(team(
                    request(
                        c,
                        reqwest::Method::GET,
                        &format!(
                            "{}/api/biz/team/subscribe/product/querySubscribeDetail",
                            root(site)
                        ),
                        &auth,
                        device,
                    ),
                    &st,
                ))
                .await?;
                if d["hasSubscription"] == false
                    || !s(&d, "status").eq_ignore_ascii_case("EFFECTIVE")
                    || !s(&d, "memberGrantStatus").eq_ignore_ascii_case("VALID")
                {
                    continue;
                }
                s(&d, "productName").to_owned()
            } else {
                String::new()
            };
            let issued = pat::obtain_project_key(c, &st, &auth, is_team).await?;
            st["key"] = json!(issued.secret_or_token);
            if let Some(pat_meta) = issued.pat {
                st["pat"] = pat_meta;
            }
            if is_team {
                st["plan"] = json!(name);
                return Ok(st);
            }
            let name = plan(c, &st).await?;
            if !name.is_empty() {
                st.as_object_mut().unwrap().remove("org");
                st.as_object_mut().unwrap().remove("project");
                st["plan"] = json!(name);
                return Ok(st);
            }
            break;
        }
    }
    if !jwt.is_empty() {
        let st = json!({"site":site,"device":device,"jwt":jwt});
        let b = quota::start_balance(c, &st).await?;
        if b["plans"]
            .as_array()
            .into_iter()
            .flatten()
            .any(active_start_plan)
        {
            return Ok(st);
        }
    }
    Err("No active GLM Coding Plan, team seat, or ZCode Start Plan".into())
}

pub(super) async fn login(c: &mut Context, method: usize) -> Result<Value> {
    if method == 2 {
        return native::import(&c.auth);
    }
    let site = if method == 1 { "bigmodel" } else { "zai" };
    let poll = format!("Bearer {}{}", hex_id(), hex_id());
    let device = uuid::Uuid::new_v4().to_string();
    let flow = data(
        request(
            c,
            reqwest::Method::POST,
            &format!("{ZCODE}/api/v1/oauth/cli/init"),
            &poll,
            &device,
        )
        .json(&json!({"provider":site})),
    )
    .await?;
    let mut url =
        url::Url::parse(s(&flow, "authorize_url")).map_err(|_| "invalid ZCode sign-in URL")?;
    url.query_pairs_mut().append_pair(
        if site == "bigmodel" {
            "redirect"
        } else {
            "redirect_uri"
        },
        &format!(
            "{ZCODE}/app/oauth/login?redirect=zcode%3A%2F%2Foauth%2Fcallback&app_version={APP_VERSION}"
        ),
    );
    c.challenge(url.as_str(), "Sign in to ZCode in the browser.", false)
        .await?;
    let deadline = flow["expires_at"]
        .as_u64()
        .map(|n| n * 1000)
        .unwrap_or(now() + 300000);
    let interval = flow["poll_interval_sec"].as_u64().unwrap_or(1).max(1);
    while now() < deadline {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let mut url = url::Url::parse(&format!("{ZCODE}/api/v1/oauth/cli/poll/")).unwrap();
        url.path_segments_mut()
            .unwrap()
            .pop_if_empty()
            .push(s(&flow, "flow_id"));
        let got = data(request(
            c,
            reqwest::Method::GET,
            url.as_str(),
            &poll,
            &device,
        ))
        .await?;
        match s(&got, "status") {
            "" | "pending" => continue,
            "ready" => {}
            _ => return Err("ZCode sign-in declined".into()),
        }
        let token = got[site]["access_token"]
            .as_str()
            .or(got[site]["accessToken"].as_str())
            .ok_or("ZCode gave no token")?;
        let st = signed_in(c, site, token, s(&got, "token"), &device).await?;
        let expires_ms = st["pat"]["expiresAt"].as_u64().unwrap_or(0);
        return Ok(json!({
            "type": "oauth",
            "access": st["key"].as_str().filter(|s| !s.is_empty()).unwrap_or(s(&st, "jwt")),
            "refresh": st.to_string(),
            "expires": expires_ms,
            "accountId": got["user"]["user_id"].as_str().or(got["user"]["email"].as_str()).unwrap_or("")
        }));
    }
    Err("ZCode sign-in timed out".into())
}

pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    let mut st = state(c)?;
    if st["source"] == "zcode" {
        let next = native::import(&c.auth)?;
        if s(&next, "accountId").is_empty() || next["accountId"] != c.auth["accountId"] {
            return Err("ZCode native account changed; reconnect explicitly".into());
        }
        let mut new: Value = serde_json::from_str(s(&next, "refresh"))
            .map_err(|_| "invalid ZCode native account")?;
        // Preserve already-exchanged PAT access token while its location and expiry remain valid.
        if new["pat"].is_object()
            && st["pat"].is_object()
            && new["pat"]["org"] == st["pat"]["org"]
            && new["pat"]["project"] == st["pat"]["project"]
            && new["pat"]["apiKeyId"] == st["pat"]["apiKeyId"]
            && !s(&st, "key").is_empty()
        {
            new["key"] = st["key"].clone();
            new["pat"]["expiresAt"] = st["pat"]["expiresAt"].clone();
        }
        if new["key"] != st["key"] || new["jwt"] != st["jwt"] || new["pat"] != st["pat"] {
            let mut updated = next;
            updated["access"] = json!(if s(&new, "key").is_empty() {
                s(&new, "jwt")
            } else {
                s(&new, "key")
            });
            updated["refresh"] = json!(new.to_string());
            c.save(updated).await?;
            st = state(c)?;
        }
    }
    if st["pat"].is_object() {
        pat::ensure_fresh_pat(c, &mut st).await?;
    } else if !s(&st, "org").is_empty() && s(&st, "key").is_empty() {
        let auth_header = pat::business_auth(s(&st, "site"), s(&st, "token"));
        let issued = pat::obtain_project_key(c, &st, &auth_header, true).await?;
        st["key"] = json!(issued.secret_or_token);
        if let Some(pat_meta) = issued.pat {
            st["pat"] = pat_meta;
        }
        let mut next = c.auth.clone();
        next["access"] = st["key"].clone();
        next["expires"] = json!(st["pat"]["expiresAt"].as_u64().unwrap_or(0));
        next["refresh"] = json!(st.to_string());
        c.save(next).await?;
    }
    if start(c, &st).await? {
        let expiry = expires(s(&st, "jwt"));
        if expiry > 0 && expiry <= now() {
            return Err("ZCode Start Plan sign-in expired; reconnect".into());
        }
    }
    Ok(())
}

pub(super) async fn models(c: &mut Context) -> Result<Value> {
    models::list(c).await
}

pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    quota::usage(c).await
}

pub(super) enum StartPlanRejection {
    Upstream { status: u16, message: String },
    AccountRestricted(String),
}

pub(super) fn inspect_start_plan_json(status: u16, bytes: &[u8]) -> Option<StartPlanRejection> {
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    let code = parsed
        .get("code")
        .or_else(|| parsed.pointer("/error/code"))
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or_default();
    if status == 405 && code == "3012" {
        let msg = parsed["msg"]
            .as_str()
            .or(parsed.pointer("/error/message").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .unwrap_or("request blocked due to unusual activity");
        return Some(StartPlanRejection::AccountRestricted(format!(
            "ZCode Start Plan restricted this account (HTTP 405, code 3012): {msg}"
        )));
    }
    if status == 200 {
        let is_messages = parsed["type"] == "message" || parsed["content"].is_array();
        if !is_messages {
            let upstream_status = if code == "1113" { 429 } else { 502 };
            let detail = parsed["msg"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("empty envelope without Messages content");
            return Some(StartPlanRejection::Upstream {
                status: upstream_status,
                message: format!("ZCode Start Plan upstream error (code {code}): {detail}"),
            });
        }
    }
    None
}

pub(super) async fn generate(c: &mut Context, _: &Value, mut body: Value) -> Result<()> {
    let st = state(c)?;
    let is_start = start(c, &st).await?;
    let endpoint = if is_start {
        format!("{ZCODE}/api/v1/zcode-plan/anthropic/v1/messages")
    } else {
        format!("{}/v1/messages", base(s(&st, "site")))
    };
    let mut req = c
        .client
        .post(endpoint)
        .header("anthropic-version", "2023-06-01");
    if is_start {
        let date = time::OffsetDateTime::now_utc().date().to_string();
        let release = kernel_release();
        let triple = os_triple(&release);
        let context = aipass_proxy_conversion::providers::zcode::Environment {
            cwd: "",
            platform: vendor_platform(),
            shell: "",
            os_version: &triple,
            date: &date,
        };
        let device = s(&st, "device");
        aipass_proxy_conversion::providers::zcode::dress(
            &mut body,
            s(&st, "site"),
            device,
            &context,
        )?;
        req = req
            .bearer_auth(s(&st, "jwt"))
            .header("HTTP-Referer", ZCODE)
            .header(
                "User-Agent",
                format!("ZCode/{APP_VERSION} ai-sdk/anthropic/3.0.81"),
            )
            .header("X-ZCode-App-Version", APP_VERSION)
            .header("X-Title", "Z Code@electron")
            .header("X-Release-Channel", "production")
            .header("X-Client-Language", "en-US")
            .header("X-ZCode-Agent", "glm")
            .header("X-Client-Timezone", "UTC")
            .header("X-Platform", platform())
            .header(
                "X-Os-Category",
                if cfg!(target_os = "macos") {
                    "macos"
                } else {
                    std::env::consts::OS
                },
            )
            .header("X-Os-Version", &release)
            .header("x-request-id", uuid::Uuid::new_v4().to_string())
            .header("x-zcode-session-type", "main")
            .header("x-zcode-trace-id", uuid::Uuid::new_v4().to_string());
        if !device.is_empty() {
            req = req.header("X-Device-Mid", device);
        }
        let response = send(req.json(&body)).await?;
        let status = response.status().as_u16();
        let is_sse = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if status == 405 || (status == 200 && !is_sse) {
            let headers: Vec<_> = response
                .headers()
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|v| json!([k.as_str(), v])))
                .collect();
            let bytes = read_bytes(response, LIMIT).await?;
            match inspect_start_plan_json(status, &bytes) {
                Some(StartPlanRejection::AccountRestricted(err)) => return Err(err),
                Some(StartPlanRejection::Upstream {
                    status: err_status,
                    message,
                }) => {
                    c.headers(err_status, json!([["content-type", "application/json"]]))
                        .await?;
                    c.data(
                        json!({"type":"error","error":{"type":"api_error","message":message}})
                            .to_string()
                            .as_bytes(),
                    )
                    .await?;
                    return c.emit(json!({"type":"end"})).await;
                }
                None => {
                    if (200..300).contains(&status) {
                        let _ = c.served().await;
                    }
                    c.headers(status, json!(headers)).await?;
                    c.data(&bytes).await?;
                    return c.emit(json!({"type":"end"})).await;
                }
            }
        }
        return c.pipe(response).await;
    }
    req = req
        .bearer_auth(s(&st, "key"))
        .header("x-api-key", s(&st, "key"));
    c.pipe(send(req.json(&body)).await?).await
}

pub(super) fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|n| n.is_finite())
}

pub(super) fn active_start_plan(p: &Value) -> bool {
    let id = s(p, "plan_id").trim().to_lowercase();
    let name = s(p, "name").trim().to_lowercase();
    s(p, "status").trim().eq_ignore_ascii_case("active")
        && number(&p["ends_at"]).is_none_or(|t| t <= 0.0 || t * 1000.0 > now() as f64)
        && (id.is_empty() && name.is_empty()
            || [id, name]
                .iter()
                .any(|s| s.contains("start-plan") || s.contains("start plan")))
}

pub(super) fn kernel_release() -> String {
    #[cfg(unix)]
    {
        rustix::system::uname()
            .release()
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(not(unix))]
    {
        String::from("unknown")
    }
}

fn os_triple(release: &str) -> String {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        std::env::consts::ARCH
    };
    format!("{} {release} {arch}", vendor_platform())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_plan_rejects_empty_200_envelope_and_405_code_3012_while_preserving_messages() {
        let empty = br#"{"code":0,"msg":"","logid":"20261224"}"#;
        match inspect_start_plan_json(200, empty) {
            Some(StartPlanRejection::Upstream { status, .. }) => assert_eq!(status, 502),
            _ => panic!("expected upstream error for empty 200 envelope"),
        }
        let restricted =
            br#"{"code":3012,"msg":"request has been blocked due to unusual activity."}"#;
        match inspect_start_plan_json(405, restricted) {
            Some(StartPlanRejection::AccountRestricted(msg)) => assert!(msg.contains("3012")),
            _ => panic!("expected non-retriable account restriction for 405/3012"),
        }
        let ok_msg = br#"{"id":"msg_1","type":"message","content":[{"type":"text","text":"ok"}]}"#;
        assert!(inspect_start_plan_json(200, ok_msg).is_none());
    }

    #[test]
    fn kernel_release_excludes_platform_prefix_and_arch_suffix() {
        let rel = kernel_release();
        assert!(!rel.contains(' '));
        assert!(os_triple(&rel).contains(&rel));
    }
}
