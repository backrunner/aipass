use super::*;
mod login;
mod task;
use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use aipass_proxy_conversion::providers::qoder::{
    classify_error_status, encode_body, extract_paid_confirm_code, mend_illegal_ref_on_error,
    mend_tool_schemas_proactively, QoderStream, CLIENT_VERSION,
};
pub(super) use login::login;
use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};
use sha2::{Digest, Sha256};

const CHAT_PATH: &str = "/algo/api/v2/service/pro/sse/agent_chat_generation?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1";

fn site(c: &Context) -> (&'static str, &'static str, &'static str, &'static str) {
    if c.provider == "qoder-cn" {
        (
            "https://qoder.cn",
            "https://openapi.qoder.com.cn",
            "https://gateway.qoder.com.cn",
            "e883ade2-e6e3-4d6d-adf7-f92ceff5fdcb",
        )
    } else {
        (
            "https://qoder.com",
            "https://openapi.qoder.sh",
            "https://api3.qoder.sh",
            "732aef47-9cf2-46a2-95fe-4cebb5d0d1fa",
        )
    }
}

const RSA_KEY: &str = "-----BEGIN PUBLIC KEY-----\nMIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDA8iMH5c02LilrsERw9t6Pv5Nc\n4k6Pz1EaDicBMpdpxKduSZu5OANqUq8er4GM95omAGIOPOh+Nx0spthYA2BqGz+l\n6HRkPJ7S236FZz73In/KVuLnwI8JJ2CbuJap8kvheCCZpmAWpb/cPx/3Vr/J6I17\nXcW+ML9FoCI6AOvOzwIDAQAB\n-----END PUBLIC KEY-----";

fn cosy_request(
    c: &Context,
    url: &str,
    body: &str,
    req: RequestBuilder,
    chat_post: bool,
) -> Result<RequestBuilder> {
    let machine = s(&c.auth, "machineId");
    if machine.is_empty() {
        return Err("Qoder account has no machine ID; reconnect".into());
    }
    let id = hex_id();
    let key = &id.as_bytes()[..16];
    let raw = json!({
        "uid": c.auth["uid"],
        "aid": "",
        "name": c.auth["name"].as_str().unwrap_or(""),
        "email": c.auth["email"].as_str().unwrap_or(""),
        "security_oauth_token": c.token()?
    })
    .to_string();
    let mut buf = raw.as_bytes().to_vec();
    buf.resize(buf.len() + 16, 0);
    let encrypted = cbc::Encryptor::<aes::Aes128>::new_from_slices(key, key)
        .map_err(|_| "Qoder encryption failed")?
        .encrypt_padded_mut::<Pkcs7>(&mut buf, raw.len())
        .map_err(|_| "Qoder encryption failed")?;
    let info = STANDARD.encode(encrypted);
    let rsa =
        RsaPublicKey::from_public_key_pem(RSA_KEY).map_err(|_| "invalid Qoder signing key")?;
    let wrapped = STANDARD.encode(
        rsa.encrypt(&mut rand_core::OsRng, Pkcs1v15Encrypt, key)
            .map_err(|_| "Qoder key wrapping failed")?,
    );
    let payload = STANDARD.encode(
        json!({
            "version": "v1",
            "requestId": hex_id(),
            "info": info,
            "cosyVersion": CLIENT_VERSION,
            "ideVersion": ""
        })
        .to_string(),
    );
    let path = url::Url::parse(url)
        .map_err(|_| "invalid Qoder URL")?
        .path()
        .trim_start_matches("/algo")
        .to_owned();
    let ts = now() / 1000;
    let signature = format!(
        "{:x}",
        md5::compute(format!("{payload}\n{wrapped}\n{ts}\n{body}\n{path}"))
    );
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    };
    let mut out = req
        .header("Accept", "application/json")
        .header("Accept-Encoding", "identity")
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            format!("Bearer COSY.{payload}.{signature}"),
        )
        .header("Cosy-Business-Product", "app")
        .header("Cosy-Business-Type", "agent")
        .header("Cosy-ClientType", "10")
        .header("Cosy-Data-Policy", "disagree")
        .header("Cosy-Date", ts.to_string())
        .header("Cosy-Key", wrapped)
        .header("Cosy-MachineId", machine)
        .header("Cosy-MachineOS", format!("{}_{os}", std::env::consts::ARCH))
        .header("Cosy-Scene", "app")
        .header(
            "Cosy-User",
            c.auth["uid"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| c.auth["uid"].to_string()),
        )
        .header("Cosy-Version", CLIENT_VERSION)
        .header("Login-Version", "v2");

    if chat_post {
        let runtime = &c.auth["runtimeIdentity"];
        for name in ["Cosy-MachineCode", "Cosy-MachineToken", "Cosy-MachineType"] {
            if let Some(val) = runtime
                .get(name)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                out = out.header(name, val);
            }
        }
    } else {
        out = out
            .header("Cosy-ClientIp", machine)
            .header("Cosy-MachineToken", machine)
            .header("Cosy-MachineType", "5");
    }
    Ok(out)
}

fn cosy(c: &Context, url: &str, body: &str, req: RequestBuilder) -> Result<RequestBuilder> {
    cosy_request(c, url, body, req, false)
}

fn device_expiry(v: &Value) -> u64 {
    v["expires_at"]
        .as_str()
        .and_then(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(|t| t.unix_timestamp().max(0) as u64 * 1000)
        .unwrap_or_else(|| expires_after(&v["expires_in"], 86400, 1000))
}

pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    if c.auth["expires"].as_u64().unwrap_or(0) > now() + 300000 {
        return Ok(());
    }
    let device = c.auth["deviceChat"] == true;
    let _refresh = c.refresh_guard()?;
    let v = c
        .refresh_json(
            "refresh",
            c.client
                .post(format!(
                    "{}/api/v1/{}/refresh",
                    site(c).1,
                    if device { "deviceToken" } else { "jobToken" }
                ))
                .json(&json!({"refresh_token":c.auth["refresh"]})),
        )
        .await?;
    let token = v["token"]
        .as_str()
        .or(v["device_token"].as_str())
        .ok_or("Qoder refresh returned no access token")?;
    if s(&v, "refresh_token").is_empty() {
        return Err("Qoder refresh returned no refresh token".into());
    }
    let mut next = c.auth.clone();
    next["access"] = json!(token);
    next["refresh"] = v["refresh_token"].clone();
    next["expires"] = json!(if device {
        device_expiry(&v)
    } else {
        expires_after(&v["expires_in"], 86400000, 1)
    });
    if device {
        next["deviceToken"] = next["access"].clone();
        next["deviceRefresh"] = next["refresh"].clone();
    }
    c.save(next).await
}

fn parse_model_catalog(list: &Value, gateway: &str, include_enterprise: bool) -> Value {
    let mut out = json!({});
    let mut seen = std::collections::HashSet::new();
    let app_iter = list["app"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| (v, false));
    let chat_iter = list["chat"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| (v, false));
    let ent_iter = list["byok_enterprise"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|_| include_enterprise)
        .filter(|v| v["source"] == "organization")
        .map(|v| (v, true));

    for (raw, from_enterprise) in app_iter.chain(chat_iter).chain(ent_iter) {
        let id = s(raw, "key");
        let enabled = if from_enterprise {
            raw.get("enable") != Some(&json!(false))
        } else {
            raw["enable"] == true
        };
        if !enabled || matches!(id, "" | "auto" | "default") || !seen.insert(id.to_owned()) {
            continue;
        }
        let mut item = model(
            id,
            raw["display_name"].as_str().unwrap_or(id),
            "chat",
            gateway,
            raw["max_input_tokens"].as_u64().unwrap_or(0),
            0,
        );
        item["qoder_config"] = raw.clone();
        item["attachment"] = json!(raw["is_vl"] == true);
        item["reasoning"] =
            json!(raw["is_reasoning"] == true || !raw["thinking_config"]["enabled"].is_null());
        item["variants"] = json!({});
        for (e, _) in raw["thinking_config"]["enabled"]["efforts"]
            .as_object()
            .into_iter()
            .flatten()
        {
            item["variants"][e] = json!({"reasoningEffort":e});
        }
        let is_free = if raw["source"] == "organization" {
            false
        } else if let Some(price) = raw["price_factor"].as_f64().or(raw["priceFactor"].as_f64()) {
            let promotion = raw
                .get("promotion")
                .or(raw.get("prommotion"))
                .unwrap_or(&Value::Null);
            price == 0.0
                && !(promotion["active"] == true
                    && promotion["before_promotion_price_factor"]
                        .as_f64()
                        .or(promotion["beforePromotionPriceFactor"].as_f64())
                        .is_some_and(|v| v > 0.0))
        } else {
            raw["is_free"] == true || raw["isFree"] == true
        };
        item["free"] = json!(is_free);
        out[id] = item;
    }
    out
}

pub(super) async fn models(c: &mut Context) -> Result<Value> {
    let url = format!("{}/algo/api/v2/model/list?Encode=1", site(c).2);
    let list = json_request(cosy(c, &url, "", c.client.get(&url))?).await?;
    Ok(parse_model_catalog(&list, site(c).2, c.provider == "qoder"))
}

fn fmt_credits(n: f64) -> String {
    if (n - n.round()).abs() < 1e-9 {
        format!("{}", n.round() as i64)
    } else {
        let s = format!("{n:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn dedicated_package_title(b: &Value) -> Option<String> {
    let labels = b["displayLabels"]
        .as_array()
        .or_else(|| b["display_labels"].as_array())?;
    let entry = labels.iter().find(|x| {
        x["dimension"]
            .as_str()
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("title"))
    })?;
    let i18n = entry["valueI18n"]
        .as_object()
        .or_else(|| entry["value_i18n"].as_object())?;
    let pairs: Vec<(String, String)> = i18n
        .iter()
        .filter_map(|(k, v)| {
            let text = v.as_str()?.trim();
            (!text.is_empty()).then(|| {
                (
                    k.trim().replace('_', "-").to_ascii_lowercase(),
                    text.to_owned(),
                )
            })
        })
        .collect();
    pairs
        .iter()
        .find(|(k, _)| k == "en-us")
        .or_else(|| {
            pairs
                .iter()
                .find(|(k, _)| k == "en" || k.starts_with("en-"))
        })
        .or_else(|| pairs.first())
        .map(|(_, v)| v.clone())
}

fn parse_usage(env: &Value, enterprise_quota: Option<&Value>) -> Result<Value> {
    let enterprise = env["displayMode"] == "enterprise";
    let u = if enterprise {
        match enterprise_quota.filter(|v| v.is_object()) {
            Some(q) => q,
            None => return Ok(json!({"plan":"Enterprise","windows":[]})),
        }
    } else {
        let u = &env["qoderUsage"];
        if env["displayMode"] != "qoder" || !u.is_object() {
            return Err("Qoder returned no quota data".into());
        }
        u
    };

    let raw_plan = u["userType"].as_str().or(u["user_type"].as_str());
    let plan = if enterprise {
        Some("Enterprise")
    } else {
        raw_plan.map(|p| if p == "personal_standard" { "Free" } else { p })
    };
    let until = timestamp(
        u.get("expiresAt")
            .or(u.get("expires_at"))
            .unwrap_or(&Value::Null),
    );

    let mut windows: Vec<Value> = Vec::new();
    let mut turn_pools: Vec<(usize, f64, f64, String)> = Vec::new();

    for (a, b, default_name) in [
        ("userQuota", "user_quota", "Credits"),
        ("addOnQuota", "add_on_quota", "Add-on credits"),
        (
            "orgResourcePackage",
            "org_resource_package",
            "Shared credits",
        ),
    ] {
        let pool = u.get(a).or(u.get(b)).unwrap_or(&Value::Null);
        if !pool.is_object() {
            continue;
        }
        let total = pool["total"].as_f64().or(pool["cap"].as_f64());
        let Some(t) = total.filter(|n| *n > 0.0) else {
            continue;
        };
        let Some(used) = pool["used"]
            .as_f64()
            .or_else(|| pool["remaining"].as_f64().map(|n| t - n))
            .filter(|n| *n >= 0.0)
        else {
            continue;
        };
        let unit = pool["unit"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("credits");
        let name = pool["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_name);
        let mut w = json!({
            "name": name,
            "used": (100.0 * used / t).min(100.0),
            "display": format!("{} / {} {unit}", fmt_credits(used), fmt_credits(t))
        });
        if default_name == "Credits" && !until.is_null() {
            w["resetsAt"] = until.clone();
        }
        let idx = windows.len();
        windows.push(w);
        turn_pools.push((idx, used.min(t), t, unit.to_owned()));
    }

    if turn_pools.len() > 1 && turn_pools.iter().all(|p| p.3 == turn_pools[0].3) {
        let sum_used: f64 = turn_pools.iter().map(|p| p.1).sum();
        let sum_total: f64 = turn_pools.iter().map(|p| p.2).sum();
        let unit = &turn_pools[0].3;
        let mut has_reset = false;
        for (idx, _, _, _) in &turn_pools {
            if !windows[*idx]["resetsAt"].is_null() {
                has_reset = true;
            }
            windows[*idx]["aside"] = json!(true);
        }
        let mut total_win = json!({
            "name": "Total credits",
            "used": (100.0 * sum_used / sum_total).min(100.0),
            "display": format!("{} / {} {unit}", fmt_credits(sum_used), fmt_credits(sum_total))
        });
        if has_reset && !until.is_null() {
            total_win["resetsAt"] = until.clone();
        }
        windows.insert(0, total_win);
    }

    if !enterprise && windows.is_empty() {
        let has_zero_cap = [
            ("userQuota", "user_quota"),
            ("addOnQuota", "add_on_quota"),
            ("orgResourcePackage", "org_resource_package"),
        ]
        .iter()
        .any(|(a, b)| {
            let p = u.get(*a).or(u.get(*b)).unwrap_or(&Value::Null);
            p.is_object() && p["total"].as_f64().or(p["cap"].as_f64()) == Some(0.0)
        });
        if has_zero_cap {
            windows.push(json!({
                "name": "Credits",
                "used": 100.0,
                "display": "0 credits left"
            }));
        }
    }

    if enterprise
        && (u["isQuotaExceeded"] == true || u["is_quota_exceeded"] == true)
        && !windows
            .iter()
            .any(|w| w["aside"] != true && w["used"].as_f64().is_some_and(|n| n >= 100.0))
    {
        windows.push(json!({
            "name": "Usage limit",
            "used": 100.0,
            "display": "Quota exceeded"
        }));
    }

    for pkg in u["dedicatedResourcePackages"]
        .as_array()
        .or(u["dedicated_resource_packages"].as_array())
        .into_iter()
        .flatten()
    {
        if !pkg.is_object() {
            continue;
        }
        let total = pkg["total"].as_f64().or(pkg["cap"].as_f64());
        let Some(t) = total.filter(|n| *n > 0.0) else {
            continue;
        };
        let Some(used) = pkg["used"]
            .as_f64()
            .or_else(|| pkg["remaining"].as_f64().map(|n| t - n))
            .filter(|n| *n >= 0.0)
        else {
            continue;
        };
        let unit = pkg["unit"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("credits");
        let base_name = dedicated_package_title(pkg)
            .or_else(|| {
                pkg["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "Dedicated credits".to_owned());
        let mut k = 1usize;
        let unique_name = loop {
            let candidate = if k == 1 {
                base_name.clone()
            } else {
                format!("{base_name} {k}")
            };
            if !windows.iter().any(|w| w["name"] == candidate) {
                break candidate;
            }
            k += 1;
        };
        windows.push(json!({
            "name": unique_name,
            "used": (100.0 * used / t).min(100.0),
            "display": format!("{} / {} {unit}", fmt_credits(used), fmt_credits(t)),
            "aside": true
        }));
    }

    let mut out = json!({"plan": plan, "windows": windows});
    if !until.is_null() {
        out["until"] = until;
    }
    Ok(out)
}

pub(super) async fn usage(c: &mut Context) -> Result<Value> {
    let api = site(c).1;
    let mut env = None;
    for attempt in 0..2 {
        let (status, v) = raw_json(
            c.client
                .get(format!("{api}/sash/api/v2/me/usage"))
                .bearer_auth(s(&c.auth, "deviceToken"))
                .header("Cosy-ClientType", "10")
                .header("User-Agent", "Qoder"),
        )
        .await?;
        if attempt == 0 && status == 401 {
            let _refresh = c.refresh_guard()?;
            let dt = c
                .refresh_json(
                    "deviceRefresh",
                    c.client
                        .post(format!("{api}/api/v1/deviceToken/refresh"))
                        .json(&json!({"refresh_token":c.auth["deviceRefresh"]})),
                )
                .await?;
            let mut next = c.auth.clone();
            next["deviceToken"] = dt["token"]
                .as_str()
                .or(dt["device_token"].as_str())
                .map(|s| json!(s))
                .ok_or("Qoder device refresh returned no token")?;
            if s(&dt, "refresh_token").is_empty() {
                return Err("Qoder device refresh returned no refresh token".into());
            }
            next["deviceRefresh"] = dt["refresh_token"].clone();
            if next["deviceChat"] == true {
                next["access"] = next["deviceToken"].clone();
                next["refresh"] = next["deviceRefresh"].clone();
                next["expires"] = json!(device_expiry(&dt));
            }
            c.save(next).await?;
            continue;
        }
        if status != 200 {
            return Err(format!("Qoder usage returned HTTP {status}"));
        }
        env = Some(v);
        break;
    }
    let env = env.ok_or("Qoder account-page credentials expired")?;
    let mut enterprise_quota = None;
    if env["displayMode"] == "enterprise" && c.provider == "qoder" {
        if let Ok((200, q)) = raw_json(
            c.client
                .get(format!("{api}/api/v2/quota/usage"))
                .bearer_auth(s(&c.auth, "deviceToken"))
                .header("Cosy-ClientType", "10")
                .header("User-Agent", "Qoder")
                .timeout(Duration::from_secs(5)),
        )
        .await
        {
            let expected_uid = identifier(&c.auth["uid"]);
            let quota_uid =
                identifier(q.get("userId").or(q.get("user_id")).unwrap_or(&Value::Null));
            if quota_uid.is_empty() || expected_uid.is_empty() || quota_uid == expected_uid {
                enterprise_quota = Some(q);
            }
        }
    }
    parse_usage(&env, enterprise_quota.as_ref())
}

pub(super) fn refused_content(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|v| v["code"] == 406 || v["code"] == "406")
}

async fn emit_qoder_error(c: &mut Context, status: u16, message: &str) -> Result<()> {
    c.headers(status, json!([["content-type", "application/json"]]))
        .await?;
    let payload = json!({"error": {"message": message, "type": "qoder_error"}});
    c.data(payload.to_string().as_bytes()).await?;
    c.emit(json!({"type": "end"})).await
}

pub(super) async fn generate(c: &mut Context, m: &Value, body: Value) -> Result<()> {
    use aipass_proxy_conversion::providers::ProviderStream;
    let mut config = m["qoder_config"].clone();
    if !config.is_object() {
        let live = models(c).await?;
        config = live[s(&body, "model")]["qoder_config"].clone();
    }
    if !config.is_object() {
        return Err("Qoder model is unknown or disabled".into());
    }
    let model_key = s(&config, "key").to_owned();
    let task = task::Task::for_request(c, &body)?;
    let mut req_json = task.request(&body, &config)?;
    mend_tool_schemas_proactively(&model_key, &mut req_json);

    let url = format!("{}{CHAT_PATH}", site(c).2);
    let mut paid_confirmed = false;
    let mut mend_attempts = 0usize;

    loop {
        let body_text = req_json.to_string();
        let wire = encode_body(body_text.as_bytes());
        let mut req = cosy_request(c, &url, &wire, c.client.post(&url), true)?
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .header("X-Model-Key", s(&config, "key"))
            .header("X-Model-Source", s(&config, "source"));
        if paid_confirmed {
            req = req.header("Cosy-Paid-Confirmed", "true");
        }
        let response = send(req.body(wire)).await?;

        if !response.status().is_success() {
            let http_status = response.status().as_u16();
            let raw = read_bytes(response, LIMIT).await?;
            let raw_str = String::from_utf8_lossy(&raw);
            if mend_attempts < 2 && mend_illegal_ref_on_error(&model_key, &raw_str, &mut req_json) {
                mend_attempts += 1;
                let fresh_id = uuid::Uuid::new_v4().to_string();
                req_json["request_id"] = json!(fresh_id);
                req_json["chat_record_id"] = json!(fresh_id);
                continue;
            }
            if c.policy.allow_paid_credits
                && !paid_confirmed
                && extract_paid_confirm_code(&raw_str).is_some()
            {
                paid_confirmed = true;
                continue;
            }
            if refused_content(&raw) {
                return emit_qoder_error(c, 400, "Qoder content safety check refused this request")
                    .await;
            }
            let (status, message) = classify_error_status(http_status, &raw_str);
            return emit_qoder_error(c, status, &message).await;
        }

        let mut converter =
            QoderStream::for_request(s(&body, "model"), &format!("chatcmpl-{}", hex_id()), &body);
        let mut stream = response.bytes_stream();
        let mut sent_headers = false;
        let mut retry_turn = false;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "Qoder stream interrupted")?;
            match converter.push(&chunk) {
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
                    if !sent_headers && !converter.has_output() {
                        let raw_err = converter.last_error();
                        if mend_attempts < 2
                            && mend_illegal_ref_on_error(&model_key, raw_err, &mut req_json)
                        {
                            mend_attempts += 1;
                            let fresh_id = uuid::Uuid::new_v4().to_string();
                            req_json["request_id"] = json!(fresh_id);
                            req_json["chat_record_id"] = json!(fresh_id);
                            retry_turn = true;
                            break;
                        }
                        if c.policy.allow_paid_credits
                            && !paid_confirmed
                            && extract_paid_confirm_code(raw_err).is_some()
                        {
                            paid_confirmed = true;
                            retry_turn = true;
                            break;
                        }
                        let status = converter.failure_status().unwrap_or(502);
                        return emit_qoder_error(c, status, &err).await;
                    }
                    return Err(err);
                }
            }
        }
        if retry_turn {
            continue;
        }
        let tail = converter.finish()?;
        for frame in tail {
            if !sent_headers {
                c.headers(200, json!([["content-type", "text/event-stream"]]))
                    .await?;
                sent_headers = true;
            }
            c.data(&frame).await?;
        }
        if converter.has_output() {
            task.answered();
        }
        return c.emit(json!({"type": "end"})).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_headers_omit_client_ip_and_default_machine_token_unless_runtime_identity_exists() {
        let (mut c, _, _) = super::super::tests::context(Client::new());
        c.auth = json!({"type":"oauth","access":"tok","uid":"u1","machineId":"mach-1"});
        let list_req = cosy(
            &c,
            "https://api3.qoder.sh/algo/api/v2/model/list",
            "",
            c.client.get("https://api3.qoder.sh/algo/api/v2/model/list"),
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(list_req.headers()["Cosy-ClientIp"], "mach-1");
        assert_eq!(list_req.headers()["Cosy-MachineToken"], "mach-1");
        assert_eq!(list_req.headers()["Cosy-MachineType"], "5");
        assert_eq!(list_req.headers()["Cosy-Version"], "1.1.107-hotfix.5");

        let chat_req = cosy_request(
            &c,
            "https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation",
            "body",
            c.client
                .post("https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation"),
            true,
        )
        .unwrap()
        .build()
        .unwrap();
        assert!(!chat_req.headers().contains_key("Cosy-ClientIp"));
        assert!(!chat_req.headers().contains_key("Cosy-MachineToken"));
        assert!(!chat_req.headers().contains_key("Cosy-MachineType"));

        c.auth["runtimeIdentity"] = json!({"Cosy-MachineToken":"rt-tok","Cosy-MachineType":"2"});
        let rt_req = cosy_request(
            &c,
            "https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation",
            "body",
            c.client
                .post("https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation"),
            true,
        )
        .unwrap()
        .build()
        .unwrap();
        assert!(!rt_req.headers().contains_key("Cosy-ClientIp"));
        assert_eq!(rt_req.headers()["Cosy-MachineToken"], "rt-tok");
        assert_eq!(rt_req.headers()["Cosy-MachineType"], "2");
    }

    #[test]
    fn model_catalog_merges_app_before_chat_and_includes_byok_enterprise_on_qoder_com() {
        let listing = json!({
            "app": [{"key": "shared", "display_name": "App Winner", "enable": true}],
            "chat": [
                {"key": "shared", "display_name": "Chat Loser", "enable": true},
                {"key": "chat_only", "display_name": "Chat Only", "enable": true, "price_factor": 0}
            ],
            "byok_enterprise": [
                {"key": "org_flash", "display_name": "Org Flash", "source": "organization", "enterprise_model_id": "ent-9", "price_factor": 0},
                {"key": "personal_byok", "display_name": "Ignored", "source": "user"}
            ]
        });
        let intl = parse_model_catalog(&listing, "https://api3.qoder.sh", true);
        assert_eq!(intl["shared"]["name"], "App Winner");
        assert_eq!(intl["chat_only"]["free"], true);
        assert_eq!(
            intl["org_flash"]["qoder_config"]["enterprise_model_id"],
            "ent-9"
        );
        assert_eq!(intl["org_flash"]["free"], false);
        assert!(intl.get("personal_byok").is_none());

        let cn = parse_model_catalog(&listing, "https://gateway.qoder.com.cn", false);
        assert!(cn.get("org_flash").is_none());
    }

    #[test]
    fn usage_combines_total_credits_maps_free_plan_and_marks_dedicated_packages_aside() {
        let env = json!({
            "displayMode": "qoder",
            "qoderUsage": {
                "userType": "personal_standard",
                "expiresAt": 1800000000,
                "userQuota": {"total": 200, "used": 50},
                "addOnQuota": {"total": 100, "used": 25},
                "dedicatedResourcePackages": [{
                    "total": 500,
                    "used": 100,
                    "displayLabels": [{
                        "dimension": "title",
                        "valueI18n": {"zh_CN": "旗舰包", "en_US": "SOTA Model Pack"}
                    }]
                }]
            }
        });
        let out = parse_usage(&env, None).unwrap();
        assert_eq!(out["plan"], "Free");
        let windows = out["windows"].as_array().unwrap();
        assert_eq!(windows[0]["name"], "Total credits");
        assert_eq!(windows[0]["used"], 25.0);
        assert!(windows[0].get("aside").is_none());
        assert_eq!(windows[1]["name"], "Credits");
        assert_eq!(windows[1]["aside"], true);
        assert_eq!(windows[2]["name"], "Add-on credits");
        assert_eq!(windows[2]["aside"], true);
        assert_eq!(windows[3]["name"], "SOTA Model Pack");
        assert_eq!(windows[3]["aside"], true);

        let zero_free = json!({
            "displayMode": "qoder",
            "qoderUsage": {"userType": "personal_standard", "userQuota": {"total": 0, "used": 0}}
        });
        let zero_out = parse_usage(&zero_free, None).unwrap();
        assert_eq!(zero_out["windows"][0]["used"], 100.0);

        let ent_env = json!({"displayMode": "enterprise"});
        let ent_q = json!({"orgResourcePackage": {"total": 1000, "used": 400}});
        let ent_out = parse_usage(&ent_env, Some(&ent_q)).unwrap();
        assert_eq!(ent_out["plan"], "Enterprise");
        assert_eq!(ent_out["windows"][0]["used"], 40.0);
    }
}
