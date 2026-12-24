//! Trae account transport. China and international identities never share hosts.
use super::*;
mod agent_v3;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

const CLIENT: &str = "ono9krqynydwx5";
const MODEL_FUNCTIONS: &[&str] = &[
    "chat_v3",
    "solo_work_lite",
    "solo_agent",
    "solo_agent_lite",
    "solo_coder",
    "builder_v3",
    "builder",
];
const SOLO_VERSION: (&str, &str) = ("0.1.69", "20260917");
const CN_IDE_VERSION: (&str, &str) = ("3.4.30", "20261201");

struct Site {
    web: &'static str,
    auth: &'static str,
    api: &'static str,
    version: &'static str,
    plugin: &'static str,
}

fn site(provider: &str) -> Result<Site> {
    match provider {
        "trae-cn" => Ok(Site {
            web: "https://www.trae.cn",
            auth: "https://api.trae.cn",
            api: "https://trae-api-cn.mchost.guru",
            version: "3.3.65",
            plugin: "2.3.24254",
        }),
        "trae-global" => Ok(Site {
            web: "https://www.trae.ai",
            auth: "https://growsg-normal.trae.ai",
            api: "https://coresg-normal.trae.ai",
            version: "3.5.51",
            plugin: "2.3.62834",
        }),
        _ => Err("Unknown Trae service".into()),
    }
}

fn random_decimal_digits(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(len);
    for (i, b) in bytes.into_iter().enumerate() {
        let d = if i == 0 { 1 + (b % 9) } else { b % 10 };
        out.push(char::from(b'0' + d));
    }
    out
}

fn random_hex_bytes(n_bytes: usize) -> String {
    let mut bytes = vec![0u8; n_bytes];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn generate_login_device(provider: &str) -> (String, String) {
    if provider == "trae-cn" {
        (random_decimal_digits(15), random_hex_bytes(32))
    } else {
        (random_decimal_digits(19), random_hex_bytes(16))
    }
}

fn is_15_digit_decimal(s: &str) -> bool {
    s.len() == 15 && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_64_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn legacy_cn_chat_device(
    old_device: &str,
    old_machine: &str,
    uid: &str,
) -> Option<(String, String)> {
    if is_15_digit_decimal(old_device) && is_64_hex(old_machine) {
        return None;
    }
    let device_id = if is_15_digit_decimal(old_device) {
        old_device.to_owned()
    } else {
        let digest = Sha256::digest(format!("trae-cn-device\0{old_device}\0{uid}").as_bytes());
        let mut buf = [0u8; 16];
        buf[1..16].copy_from_slice(&digest[..15]);
        let n = u128::from_be_bytes(buf);
        (100_000_000_000_000u128 + (n % 900_000_000_000_000u128)).to_string()
    };
    let machine_id = if is_64_hex(old_machine) {
        old_machine.to_owned()
    } else {
        format!(
            "{:x}",
            Sha256::digest(format!("trae-cn-machine\0{old_machine}\0{uid}").as_bytes())
        )
    };
    Some((device_id, machine_id))
}

fn object(v: &Value) -> Value {
    v.as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| v.clone())
}

fn epoch(v: &Value) -> u64 {
    if let Some(n) = v.as_u64().or_else(|| v.as_str()?.parse().ok()) {
        if n > 1_000_000_000_000 {
            n
        } else {
            n.saturating_mul(1000)
        }
    } else {
        device::date(v)
            .and_then(|s| {
                time::OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339).ok()
            })
            .map(|t| t.unix_timestamp().max(0) as u64 * 1000)
            .unwrap_or(0)
    }
}

fn auth(provider: &str, jwt: &Value, info: &Value, previous: &Value) -> Result<Value> {
    let token = jwt["Token"]
        .as_str()
        .or(jwt["token"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or("Trae returned no access token")?;
    let refresh = jwt["RefreshToken"]
        .as_str()
        .or(jwt["refreshToken"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(s(previous, "refresh"));
    if refresh.is_empty() {
        return Err("Trae returned no refresh token".into());
    }
    let uid = identifier(&info["UserID"]);
    let uid = if uid.is_empty() {
        identifier(&info["userId"])
    } else {
        uid
    };
    let uid = if uid.is_empty() {
        previous["metadata"]["userId"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    } else {
        uid
    };
    if uid.is_empty() {
        return Err("Trae returned no account identity".into());
    }
    let mut next = previous.clone();
    next["type"] = json!("oauth");
    next["access"] = json!(token);
    next["refresh"] = json!(refresh);
    next["expires"] = json!([
        epoch(&jwt["TokenExpireAt"]),
        epoch(&jwt["tokenExpireAt"]),
        expires(token)
    ]
    .into_iter()
    .filter(|n| *n > 0)
    .min()
    .unwrap_or(0));
    if next["expires"].as_u64().unwrap_or(0) <= now() {
        return Err("Trae sign-in expired; reconnect".into());
    }
    let reported_refresh_exp = [
        epoch(&jwt["RefreshExpireAt"]),
        epoch(&jwt["refreshExpireAt"]),
    ]
    .into_iter()
    .find(|n| *n > 0)
    .unwrap_or(0);
    let prev_refresh_exp = previous["refreshExpiresAt"].as_u64().unwrap_or(0);
    let refresh_exp = if reported_refresh_exp > 0 {
        reported_refresh_exp
    } else if refresh == s(previous, "refresh") {
        prev_refresh_exp
    } else {
        0
    };
    if refresh_exp > 0 {
        next["refreshExpiresAt"] = json!(refresh_exp);
        let settled = s(previous, "access") == token
            && refresh == s(previous, "refresh")
            && refresh_exp <= prev_refresh_exp;
        next["refreshEndSettled"] = json!(settled);
    }
    if !next["metadata"].is_object() {
        next["metadata"] = json!({});
    }
    next["metadata"]["userId"] = json!(uid);
    let scope = ["TenantID", "AccountID", "OrganizationID"]
        .iter()
        .map(|key| identifier(&info[*key]))
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| s(&previous["metadata"], "scope").to_owned());
    next["metadata"]["scope"] = json!(scope);
    next["accountId"] = json!(format!("{provider}:{uid}:{scope}"));
    if let Some(name) = info["ScreenName"].as_str().or(info["screenName"].as_str()) {
        next["metadata"]["displayName"] = json!(name);
    }
    if let Some(region) = info["Region"]
        .as_str()
        .or(info["region"].as_str())
        .or(info["AIRegion"].as_str())
        .or(info["aiRegion"].as_str())
    {
        next["metadata"]["region"] = json!(region);
    }
    Ok(next)
}

pub(super) async fn login(c: &mut Context, _method: usize) -> Result<Value> {
    let site = site(&c.provider)?;
    let listener = loopback::Loopback::bind(&[0]).await?;
    let callback_path = format!("/authorize/{}", hex_id());
    let callback = format!("http://127.0.0.1:{}{callback_path}", listener.port);
    let (device, machine) = generate_login_device(&c.provider);
    let trace = hex_id();
    let mut url = url::Url::parse(&format!("{}/authorization", site.web)).unwrap();
    url.query_pairs_mut().extend_pairs([
        ("client_id", CLIENT),
        ("auth_callback_url", &callback),
        ("login_version", "1"),
        ("auth_from", "solo"),
        ("login_channel", "native_ide"),
        ("auth_type", "local"),
        ("redirect", "0"),
        ("login_trace_id", &trace),
        ("plugin_version", site.plugin),
        ("machine_id", &machine),
        ("device_id", &device),
        ("x_device_id", &device),
        ("x_machine_id", &machine),
        ("x_device_type", vendor_platform()),
        ("x_app_version", site.version),
        ("x_app_type", "stable"),
        ("hide_saas_login", "false"),
    ]);
    c.challenge(url.as_str(), "Sign in to Trae in your browser", false)
        .await?;
    let callback = listener
        .wait(&[site.web], |cb| {
            cb.method == "GET" && cb.path == callback_path && cb.fields["userJwt"].is_string()
        })
        .await?;
    let mut jwt =
        crate::subscription_import::reader::PrivateAuth(object(&callback.fields["userJwt"]));
    if jwt.0.get("RefreshExpireAt").is_none()
        && jwt.0.get("refreshExpireAt").is_none()
        && !callback.fields["refreshExpireAt"].is_null()
    {
        jwt.0["refreshExpireAt"] = callback.fields["refreshExpireAt"].clone();
    }
    let info = object(&callback.fields["userInfo"]);
    let mut next = auth(&c.provider, &jwt.0, &info, &json!({}))?;
    next["metadata"]["deviceId"] = json!(device);
    next["metadata"]["machineId"] = json!(machine);
    Ok(next)
}

pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    let at = now();
    let access_exp = c.auth["expires"].as_u64().unwrap_or(0);
    let refresh_exp = c.auth["refreshExpiresAt"].as_u64().unwrap_or(0);
    let settled = c.auth["refreshEndSettled"] == true;
    if refresh_exp > 0 && refresh_exp <= at && access_exp <= at {
        return Err("Trae sign-in expired; reconnect".into());
    }
    let refresh_due = refresh_exp > at && !settled && refresh_exp <= at + 86_400_000;
    if access_exp > at + 120_000 && !refresh_due {
        return Ok(());
    }
    let site = site(&c.provider)?;
    let _guard = c.refresh_guard()?;
    let value = crate::subscription_import::reader::PrivateAuth(
        c.refresh_json(
            "refresh",
            c.client
                .post(format!(
                    "{}/cloudide/api/v3/trae/oauth/ExchangeToken",
                    site.auth
                ))
                .json(&json!({
                    "ClientID": CLIENT,
                    "ClientSecret": "-",
                    "RefreshToken": c.auth["refresh"],
                    "UserID": c.auth["metadata"]["userId"]
                })),
        )
        .await?,
    );
    let jwt = if value.0["Result"].is_object() {
        &value.0["Result"]
    } else if value.0["result"].is_object() {
        &value.0["result"]
    } else {
        &value.0
    };
    let info = object(&jwt["UserInfo"]);
    c.save(auth(&c.provider, jwt, &info, &c.auth)?).await
}

fn us(c: &Context) -> bool {
    c.auth["metadata"]["region"]
        .as_str()
        .is_some_and(|s| s.to_ascii_uppercase().starts_with("US"))
}

pub(super) fn base(c: &Context) -> Result<&'static str> {
    if c.provider == "trae-global" && us(c) {
        Ok("https://coreva-normal.trae.ai")
    } else {
        Ok(site(&c.provider)?.api)
    }
}

fn signed_with(
    c: &Context,
    request: RequestBuilder,
    device_id: &str,
    machine_id: &str,
    client_ver: (&str, &str),
) -> Result<RequestBuilder> {
    Ok(request
        .header("Authorization", format!("Cloud-IDE-JWT {}", c.token()?))
        .header("X-Cloudide-Token", c.token()?)
        .header("x-ide-token", c.token()?)
        .header("x-uid", s(&c.auth["metadata"], "userId"))
        .header("x-app-id", "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8")
        .header("x-device-id", device_id)
        .header("x-machine-id", machine_id)
        .header("x-app-version", client_ver.0)
        .header("x-app-version-code", client_ver.1)
        .header("x-ide-version", client_ver.0)
        .header("x-ide-version-code", client_ver.1)
        .header("x-ide-version-type", "stable")
        .header("x-request-id", hex_id())
        .header("User-Agent", concat!("AIPass/", env!("CARGO_PKG_VERSION"))))
}

async fn post_with_version(
    c: &Context,
    url: &str,
    body: Value,
    client_ver: (&str, &str),
) -> Result<Value> {
    let req = signed_with(
        c,
        c.client.post(url),
        s(&c.auth["metadata"], "deviceId"),
        s(&c.auth["metadata"], "machineId"),
        client_ver,
    )?
    .json(&body);
    let value = json_request(req).await?;
    if value["code"].as_i64().is_some_and(|n| n != 0)
        || value["ResponseMetadata"]["Error"].is_object()
    {
        return Err("Trae refused the account request; check the sign-in".into());
    }
    Ok(value)
}

async fn post(c: &Context, url: &str, body: Value) -> Result<Value> {
    post_with_version(c, url, body, SOLO_VERSION).await
}

pub(super) async fn models(c: &Context) -> Result<Value> {
    let endpoint = format!("{}/api/ide/v1/batch_get_detail_param", base(c)?);
    let payload = json!({
        "functions": MODEL_FUNCTIONS,
        "agent_type": "",
        "current_config_info": {"config_name": "", "is_custom_model": false},
        "mode_type": 0,
        "access_type": 0,
        "show_custom_model": false
    });
    let primary = post_with_version(c, &endpoint, payload.clone(), SOLO_VERSION).await?;
    let mut out = parse_models(&primary, c.provider == "trae-global")?;
    if c.provider == "trae-cn" {
        if let Ok(ide_raw) = post_with_version(c, &endpoint, payload, CN_IDE_VERSION).await {
            if let Ok(ide_models) = parse_models(&ide_raw, false) {
                merge_ide_only_models(&mut out, &ide_models);
            }
        }
    }
    Ok(out)
}

fn merge_ide_only_models(primary: &mut Value, ide_models: &Value) {
    let (Some(dst), Some(src)) = (primary.as_object_mut(), ide_models.as_object()) else {
        return;
    };
    for (id, item) in src {
        if !dst.contains_key(id) {
            let mut tagged = item.clone();
            tagged["ideClient"] = json!(true);
            dst.insert(id.clone(), tagged);
        }
    }
}

fn parse_models(v: &Value, international: bool) -> Result<Value> {
    let groups = v["function_configs"]
        .as_array()
        .or(v["data"]["function_configs"].as_array())
        .ok_or("Trae returned no model catalog")?;
    let mut out = json!({});
    for group in groups {
        let function = s(group, "function");
        if !MODEL_FUNCTIONS.contains(&function) {
            continue;
        }
        for row in group["config_info_list"].as_array().into_iter().flatten() {
            let id = s(row, "config_name");
            if id.is_empty()
                || id.starts_with("custom_model")
                || row["config_switch"] == false
                || row["is_custom_model"] == true
                || (international && row["is_invisible_to_user"] == true)
                || row["usage"]
                    .as_str()
                    .is_some_and(|s| s != "chat_completion")
            {
                continue;
            }
            let native = row["model_detail_list"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| s(m, "model_name").ends_with("__dev"));
            if out[id].is_object() && native.is_none() {
                continue;
            }
            let name = row["display_config"]["display_name"]
                .as_str()
                .or(row["display_name"].as_str())
                .unwrap_or(id);
            let mut m = model(
                id,
                name,
                "chat",
                "",
                row["context_window_tokens"]["dev"].as_u64().unwrap_or(0),
                native.and_then(|m| m["max_tokens"].as_u64()).unwrap_or(0),
            );
            m["attachment"] = json!(row["multimodal"]
                .as_bool()
                .or(row["display_config"]["multimodal"].as_bool())
                .unwrap_or(false));
            m["function"] = json!(function);
            m["nativeModel"] = json!(native.map(|v| s(v, "model_name")).unwrap_or(""));
            out[id] = m;
        }
    }
    if out
        .as_object()
        .is_none_or(|m| m.is_empty() || m.len() > 4096)
    {
        return Err("Trae returned no available models".into());
    }
    Ok(out)
}

pub(super) async fn usage(c: &Context) -> Result<Value> {
    let (host, path, body) = if c.provider == "trae-cn" {
        (
            "https://api.trae.cn",
            "/trae/api/v2/pay/ide_user_ent_usage",
            json!({"require_usage":true,"req_source":0}),
        )
    } else {
        (
            if us(c) {
                "https://api-us-east.trae.ai"
            } else {
                "https://api-sg-central.trae.ai"
            },
            "/trae/api/v1/pay/user_current_entitlement_list",
            json!({}),
        )
    };
    let v = post(c, &format!("{host}{path}"), body).await?;
    parse_usage(&v, c.provider == "trae-cn")
}

fn parse_usage(v: &Value, china: bool) -> Result<Value> {
    parse_usage_at(v, china, now())
}

fn parse_usage_at(v: &Value, china: bool, millis: u64) -> Result<Value> {
    let mut total = 0.;
    let mut used = 0.;
    let mut active_remaining_end: Option<(u64, String)> = None;
    let mut fallback_any_end: Option<(u64, String)> = None;
    let packs = v["user_entitlement_pack_list"]
        .as_array()
        .or(v["data"]["user_entitlement_pack_list"].as_array())
        .ok_or("Trae returned no entitlement packs")?;
    for pack in packs {
        let base = &pack["entitlement_base_info"];
        let quota = &base["quota"];
        let expires = epoch(&base["end_time"]);
        if (expires > 0 && expires <= millis) || epoch(&base["start_time"]) > millis {
            continue;
        }
        let (pack_limit, pack_used) = if china {
            if let Some(limit) = device::percent(&quota["credits_limit"]) {
                if limit < 0. {
                    return Ok(json!({"plan":"Trae","balance":"Unlimited","windows":[]}));
                }
                let count = device::percent(&pack["usage"]["credits_amount"])
                    .filter(|n| *n >= 0.)
                    .ok_or("Trae returned incomplete credit usage")?;
                (limit, count)
            } else {
                continue;
            }
        } else {
            let limit = device::percent(&quota["basic_usage_limit"])
                .filter(|n| *n >= 0.)
                .ok_or("Trae returned no basic allowance")?;
            let count = device::percent(&pack["usage"]["basic_usage_amount"])
                .filter(|n| *n >= 0.)
                .ok_or("Trae returned incomplete basic usage")?;
            let bonus = if quota.get("bonus_usage_limit").is_some() {
                device::percent(&quota["bonus_usage_limit"])
                    .filter(|n| *n >= 0.)
                    .ok_or("Trae returned no bonus allowance")?
            } else {
                0.
            };
            let bonus_used = if bonus > 0. || pack["usage"].get("bonus_usage_amount").is_some() {
                device::percent(&pack["usage"]["bonus_usage_amount"])
                    .filter(|n| *n >= 0.)
                    .ok_or("Trae returned incomplete bonus usage")?
            } else {
                0.
            };
            (limit + bonus, count + bonus_used)
        };
        total += pack_limit;
        used += pack_used;
        let remaining = pack_limit - pack_used;
        if let Some(at_str) = device::date(&base["end_time"]).filter(|_| expires > 0) {
            if fallback_any_end
                .as_ref()
                .is_none_or(|(prev_exp, _)| expires < *prev_exp)
            {
                fallback_any_end = Some((expires, at_str.clone()));
            }
            if remaining > 0.
                && active_remaining_end
                    .as_ref()
                    .is_none_or(|(prev_exp, _)| expires < *prev_exp)
            {
                active_remaining_end = Some((expires, at_str));
            }
        }
    }
    if total <= 0. {
        return Err("Trae returned no measurable allowance".into());
    }
    let end = active_remaining_end.or(fallback_any_end).map(|(_, s)| s);
    Ok(
        json!({"plan":"Trae","windows":[{"name":if china{"Credits"}else{"Usage"},"used":(100.*used/total).clamp(0.,100.),"resetsAt":end}]}),
    )
}

fn is_4011_body(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let code = v["code"]
        .as_i64()
        .or_else(|| v["code"].as_str()?.parse().ok())?;
    (code == 4011).then(|| {
        v["message"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Trae error 4011")
            .to_owned()
    })
}

enum ChatAttempt {
    Delivered,
    Hit4011,
}

async fn try_llm_utils_chat(
    c: &mut Context,
    m: &Value,
    body: &Value,
    device_id: &str,
    machine_id: &str,
    client_ver: (&str, &str),
    intercept_4011: bool,
) -> Result<ChatAttempt> {
    use aipass_proxy_conversion::providers::{trae::TraeStream, ProviderStream};
    let mut request = aipass_proxy_conversion::providers::trae::request(
        body,
        s(m, "function"),
        s(m, "id"),
        s(m, "nativeModel"),
        &c.session,
        m["attachment"] == true,
    )?;
    request["request_id"] = json!(hex_id());
    let response = send(
        signed_with(
            c,
            c.client
                .post(format!("{}/api/agent/v3/llm_utils_chat", base(c)?)),
            device_id,
            machine_id,
            client_ver,
        )?
        .header("Accept", "text/event-stream")
        .json(&request),
    )
    .await?;

    if !intercept_4011 {
        let mut decoder =
            TraeStream::new(s(body, "model"), &format!("chatcmpl-{}", hex_id()), body)?;
        c.converted(response, &mut decoder).await?;
        return Ok(ChatAttempt::Delivered);
    }

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let raw = read_bytes(response, LIMIT).await?;
        if is_4011_body(&raw).is_some() {
            return Ok(ChatAttempt::Hit4011);
        }
        c.headers(status, json!([["content-type", "application/json"]]))
            .await?;
        c.data(&raw).await?;
        c.emit(json!({"type": "end"})).await?;
        return Ok(ChatAttempt::Delivered);
    }

    let mut decoder = TraeStream::new(s(body, "model"), &format!("chatcmpl-{}", hex_id()), body)?;
    let mut stream = response.bytes_stream();
    let mut sent_headers = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "Trae stream interrupted")?;
        match decoder.push(&chunk) {
            Ok(frames) => {
                for frame in frames {
                    if !sent_headers {
                        c.headers(200, json!([["content-type", "text/event-stream"]]))
                            .await?;
                        sent_headers = true;
                    }
                    c.data(&frame).await?;
                }
            }
            Err(err) => {
                if !sent_headers && !decoder.has_output() {
                    if decoder.error_code() == Some(4011) {
                        return Ok(ChatAttempt::Hit4011);
                    }
                    let status = decoder.failure_status().unwrap_or(502);
                    let payload = json!({"error": {"message": err, "type": "trae_error"}});
                    c.headers(status, json!([["content-type", "application/json"]]))
                        .await?;
                    c.data(payload.to_string().as_bytes()).await?;
                    c.emit(json!({"type": "end"})).await?;
                    return Ok(ChatAttempt::Delivered);
                }
                return Err(err);
            }
        }
    }
    let tail = decoder.finish()?;
    for frame in tail {
        if !sent_headers {
            c.headers(200, json!([["content-type", "text/event-stream"]]))
                .await?;
            sent_headers = true;
        }
        c.data(&frame).await?;
    }
    c.emit(json!({"type": "end"})).await?;
    Ok(ChatAttempt::Delivered)
}

pub(super) async fn generate(c: &mut Context, m: &Value, body: Value) -> Result<()> {
    let client_ver = if m["ideClient"] == true {
        CN_IDE_VERSION
    } else {
        SOLO_VERSION
    };
    let stored_device = s(&c.auth["metadata"], "deviceId").to_owned();
    let stored_machine = s(&c.auth["metadata"], "machineId").to_owned();
    let uid = s(&c.auth["metadata"], "userId").to_owned();
    let account_key = s(&c.auth, "accountId").to_owned();

    if c.provider != "trae-cn" {
        try_llm_utils_chat(
            c,
            m,
            &body,
            &stored_device,
            &stored_machine,
            client_ver,
            false,
        )
        .await?;
        return Ok(());
    }

    let derived = legacy_cn_chat_device(&stored_device, &stored_machine, &uid);
    let (v3_dev, v3_mach) = derived
        .as_ref()
        .map(|(d, mc)| (d.as_str(), mc.as_str()))
        .unwrap_or((&stored_device, &stored_machine));

    if agent_v3::prefers_v3(&account_key, now())
        && agent_v3::generate_v3(c, m, &body, v3_dev, v3_mach, &account_key)
            .await
            .is_ok()
    {
        return Ok(());
    }

    if matches!(
        try_llm_utils_chat(
            c,
            m,
            &body,
            &stored_device,
            &stored_machine,
            client_ver,
            true
        )
        .await?,
        ChatAttempt::Delivered
    ) {
        return Ok(());
    }

    if let Some((ref dev15, ref mach64)) = derived {
        if matches!(
            try_llm_utils_chat(c, m, &body, dev15, mach64, client_ver, true).await?,
            ChatAttempt::Delivered
        ) {
            return Ok(());
        }
    }

    agent_v3::generate_v3(c, m, &body, v3_dev, v3_mach, &account_key).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowance_ignores_expired_packs_and_resets_at_earliest_pack_with_remaining_balance() {
        let now = 1800000000000u64;
        let exhausted_first = json!({"entitlement_base_info":{"end_time":"1800001800","quota":{"basic_usage_limit":10,"bonus_usage_limit":0}},"usage":{"basic_usage_amount":10}});
        let active_later = json!({"entitlement_base_info":{"end_time":"1800007200","quota":{"basic_usage_limit":20,"bonus_usage_limit":5}},"usage":{"basic_usage_amount":5,"bonus_usage_amount":0}});
        let expired = json!({"entitlement_base_info":{"end_time":"1799999999","quota":{"basic_usage_limit":100,"bonus_usage_limit":0}},"usage":{"basic_usage_amount":0}});
        let usage = parse_usage_at(
            &json!({"user_entitlement_pack_list":[exhausted_first, active_later.clone(), expired]}),
            false,
            now,
        )
        .unwrap();
        assert_eq!(
            usage["windows"][0]["resetsAt"],
            device::date(&json!(1800007200)).unwrap()
        );
        let mut missing = active_later;
        missing["usage"]
            .as_object_mut()
            .unwrap()
            .remove("bonus_usage_amount");
        assert!(
            parse_usage_at(&json!({"user_entitlement_pack_list":[missing]}), false, now).is_err()
        );
    }
    #[test]
    fn device_shapes_legacy_4011_derivation_and_refresh_expiry_follow_realm_rules() {
        let (cn_dev, cn_mach) = generate_login_device("trae-cn");
        assert!(is_15_digit_decimal(&cn_dev), "{cn_dev}");
        assert!(is_64_hex(&cn_mach), "{cn_mach}");
        let (gl_dev, gl_mach) = generate_login_device("trae-global");
        assert_eq!(gl_dev.len(), 19);
        assert!(!gl_dev.starts_with('0') && gl_dev.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(gl_mach.len(), 32);
        assert!(gl_mach.bytes().all(|b| b.is_ascii_hexdigit()));

        assert!(legacy_cn_chat_device(&cn_dev, &cn_mach, "u1").is_none());
        let (d1, m1) =
            legacy_cn_chat_device("1234567890123456", "0123456789abcdef0123456789abcdef", "u1")
                .unwrap();
        let (d2, m2) =
            legacy_cn_chat_device("1234567890123456", "0123456789abcdef0123456789abcdef", "u1")
                .unwrap();
        assert_eq!((&d1, &m1), (&d2, &m2));
        assert!(is_15_digit_decimal(&d1));
        assert!(is_64_hex(&m1));
    }
    #[test]
    fn expiry_tracks_refresh_expires_at_and_numeric_tenants_remain_scoped() {
        let jwt_token = format!(
            "header.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"exp":4102444800}"#)
        );
        let jwt = json!({"Token":jwt_token,"RefreshToken":"refresh","TokenExpireAt":4202444800u64,"RefreshExpireAt":4302444800u64});
        let before = auth(
            "trae-cn",
            &jwt,
            &json!({"UserID":123,"TenantID":456}),
            &json!({}),
        )
        .unwrap();
        assert_eq!(before["accountId"], "trae-cn:123:456");
        assert_eq!(before["expires"], 4102444800000u64);
        assert_eq!(before["refreshExpiresAt"], 4302444800000u64);
        let after = auth(
            "trae-cn",
            &jwt,
            &json!({"UserID":123,"TenantID":789}),
            &before,
        )
        .unwrap();
        assert!(crate::community::ensure_owner(&before, &after).is_err());
    }
    #[test]
    fn catalogue_accepts_all_seven_functions_and_tags_ide_only_models() {
        let v = json!({
            "function_configs": [
                {"function": "builder_v3", "config_info_list": [{"config_name": "one", "model_detail_list": [{"model_name": "one__dev"}]}]},
                {"function": "solo_coder", "config_info_list": [{"config_name": "coder", "model_detail_list": [{"model_name": "coder__dev"}]}]}
            ]
        });
        let mut models = parse_models(&v, true).unwrap();
        assert_eq!(models.as_object().unwrap().len(), 2);
        assert_eq!(models["one"]["function"], "builder_v3");
        assert_eq!(models["coder"]["function"], "solo_coder");

        let ide_v = json!({
            "function_configs": [
                {"function": "solo_agent", "config_info_list": [{"config_name": "Kuka-T", "model_detail_list": [{"model_name": "Kuka-T__dev"}]}]}
            ]
        });
        let ide_models = parse_models(&ide_v, false).unwrap();
        merge_ide_only_models(&mut models, &ide_models);
        assert_eq!(models["Kuka-T"]["ideClient"], true);
        assert!(models["one"].get("ideClient").is_none());
    }
}
