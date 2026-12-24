//! ZCode 4.0+ Project Access Token (PAT) exchange and 120s-lead renewal.
use super::*;

pub(super) struct IssuedProjectKey {
    pub secret_or_token: String,
    pub pat: Option<Value>,
}

pub(super) fn business_auth(site: &str, token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.is_empty() || site == "bigmodel" || trimmed.starts_with("Bearer ") {
        trimmed.to_owned()
    } else {
        format!("Bearer {trimmed}")
    }
}

pub(super) struct PatLocation<'a> {
    pub api_root: &'a str,
    pub site: &'a str,
    pub device: &'a str,
    pub org: &'a str,
    pub project: &'a str,
    pub api_key_id: &'a str,
}

fn parse_pat_expiry_ms(data: &Value) -> u64 {
    if let Some(n) = data["expiresAt"]
        .as_u64()
        .or_else(|| {
            data["expiresAt"]
                .as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
        })
        .filter(|n| *n > 0)
    {
        return if n < 100_000_000_000 { n * 1000 } else { n };
    }
    if let Some(dt) = device::date(&data["expiresAt"]).and_then(|iso| {
        time::OffsetDateTime::parse(&iso, &time::format_description::well_known::Rfc3339).ok()
    }) {
        if dt.unix_timestamp() > 0 {
            return (dt.unix_timestamp() as u64).saturating_mul(1000);
        }
    }
    expires_after(&data["expiresIn"], 3600, 1000)
}

pub(super) async fn exchange_pat_at(
    c: &Context,
    auth: &str,
    loc: &PatLocation<'_>,
) -> Result<(String, u64)> {
    let mut url = url::Url::parse(loc.api_root).map_err(|_| "invalid ZCode API root")?;
    url.path_segments_mut()
        .map_err(|_| "invalid ZCode API root")?
        .extend([
            "api",
            "biz",
            "v1",
            "organization",
            loc.org,
            "projects",
            loc.project,
            "api_keys",
            loc.api_key_id,
            "access_tokens",
        ]);
    let scoped = json!({"site": loc.site, "org": loc.org, "project": loc.project});
    let payload = data(
        team(
            request(c, reqwest::Method::POST, url.as_str(), auth, loc.device),
            &scoped,
        )
        .json(&json!({
            "clientType": "zcode",
            "clientVersion": APP_VERSION,
        })),
    )
    .await?;
    let token = payload["accessToken"]
        .as_str()
        .or(payload["access_token"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or("ZCode returned no project access token")?
        .to_owned();
    let expires_at = parse_pat_expiry_ms(&payload);
    Ok((token, expires_at))
}

pub(super) async fn obtain_project_key(
    c: &Context,
    st: &Value,
    auth: &str,
    team_key: bool,
) -> Result<IssuedProjectKey> {
    let api_root = root(s(st, "site"));
    obtain_project_key_at(c, api_root, st, auth, team_key).await
}

pub(super) async fn obtain_project_key_at(
    c: &Context,
    api_root: &str,
    st: &Value,
    auth: &str,
    team_key: bool,
) -> Result<IssuedProjectKey> {
    let org = s(st, "org");
    let project = s(st, "project");
    let site = s(st, "site");
    let device = s(st, "device");
    let mut url = url::Url::parse(api_root).map_err(|_| "invalid ZCode API root")?;
    url.path_segments_mut()
        .map_err(|_| "invalid ZCode API root")?
        .extend([
            "api",
            "biz",
            "v1",
            "organization",
            org,
            "projects",
            project,
            "api_keys",
        ]);
    let req = |method| team(request(c, method, url.as_str(), auth, device), st);
    let name = if team_key {
        "zcode-team-api-key"
    } else {
        "zcode-api-key"
    };
    let list = data(req(reqwest::Method::GET)).await?;
    let mut id = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["name"] == name && (!team_key || k["keyType"] == 2 || k["keyType"] == "2"))
        .map(|k| s(k, "apiKey").to_owned())
        .unwrap_or_default();
    if id.is_empty() {
        let mut b = json!({"name": name, "usageScene": 1});
        if team_key {
            b["keyType"] = json!(2);
        }
        id = s(&data(req(reqwest::Method::POST).json(&b)).await?, "apiKey").into();
    }
    if id.is_empty() {
        return Err("ZCode returned no project key".into());
    }
    let mut copy_url = url.clone();
    copy_url
        .path_segments_mut()
        .map_err(|_| "invalid ZCode API root")?
        .extend(["copy", &id]);
    let (status, copy_body) = raw_json(team(
        request(c, reqwest::Method::GET, copy_url.as_str(), auth, device),
        st,
    ))
    .await?;
    let code = copy_body["code"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| copy_body["code"].to_string());
    if (200..300).contains(&status) && ["null", "0", "200"].contains(&code.as_str()) {
        let secret = s(&copy_body["data"], "secretKey");
        if !secret.is_empty() {
            return Ok(IssuedProjectKey {
                secret_or_token: format!("{id}.{secret}"),
                pat: None,
            });
        }
    }
    if matches!(status, 403 | 404)
        || matches!(code.as_str(), "403" | "404")
        || ((200..300).contains(&status) && s(&copy_body["data"], "secretKey").is_empty())
    {
        let (pat_token, expires_at) = exchange_pat_at(
            c,
            auth,
            &PatLocation {
                api_root,
                site,
                device,
                org,
                project,
                api_key_id: &id,
            },
        )
        .await?;
        return Ok(IssuedProjectKey {
            secret_or_token: pat_token,
            pat: Some(json!({
                "origin": api_root,
                "org": org,
                "project": project,
                "apiKeyId": id,
                "expiresAt": expires_at,
            })),
        });
    }
    Err(format!(
        "ZCode key secret unavailable (HTTP {status}, code {code})"
    ))
}

pub(super) async fn ensure_fresh_pat(c: &mut Context, st: &mut Value) -> Result<bool> {
    let expires_at = st["pat"]["expiresAt"].as_u64().unwrap_or(0);
    if !s(st, "key").is_empty() && expires_at > now().saturating_add(120_000) {
        return Ok(false);
    }
    let org = s(&st["pat"], "org").to_owned();
    let project = s(&st["pat"], "project").to_owned();
    let api_key_id = s(&st["pat"], "apiKeyId").to_owned();
    let site = s(st, "site").to_owned();
    let origin = st["pat"]["origin"]
        .as_str()
        .filter(|u| u.starts_with("https://"))
        .unwrap_or_else(|| root(&site))
        .to_owned();
    let raw_token = s(st, "token").to_owned();
    if org.is_empty() || project.is_empty() || api_key_id.is_empty() || raw_token.is_empty() {
        return Err("ZCode project access token metadata is incomplete; reconnect".into());
    }
    let auth_header = business_auth(&site, &raw_token);
    let device = s(st, "device").to_owned();
    let _guard = c.refresh_guard()?;
    let (pat_token, next_expires) = exchange_pat_at(
        c,
        &auth_header,
        &PatLocation {
            api_root: &origin,
            site: &site,
            device: &device,
            org: &org,
            project: &project,
            api_key_id: &api_key_id,
        },
    )
    .await?;
    st["key"] = json!(pat_token);
    st["pat"]["expiresAt"] = json!(next_expires);
    let mut next = c.auth.clone();
    next["access"] = st["key"].clone();
    next["expires"] = json!(next_expires);
    next["refresh"] = json!(st.to_string());
    c.save(next).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pat_exchanges_with_zcode_4_2_0_payload_and_normalizes_seconds_expiry() {
        let (client, url, server) = super::super::super::tests::https_fixture(json!({
            "code": 200,
            "success": true,
            "data": {
                "enable": true,
                "accessToken": "pat-token-1",
                "tokenType": "Bearer",
                "expiresIn": 3600,
                "expiresAt": 1_890_000_000u64
            }
        }))
        .await;
        let (c, _, _) = super::super::super::tests::context(client);
        let (tok, exp) = exchange_pat_at(
            &c,
            "bm-jwt",
            &PatLocation {
                api_root: &url,
                site: "bigmodel",
                device: "dev-1",
                org: "org-1",
                project: "proj-1",
                api_key_id: "key-1",
            },
        )
        .await
        .unwrap();
        assert_eq!(tok, "pat-token-1");
        assert_eq!(exp, 1_890_000_000_000u64);
        let wire = server.await.unwrap();
        assert!(wire.starts_with(
            "POST /api/biz/v1/organization/org-1/projects/proj-1/api_keys/key-1/access_tokens "
        ));
        assert!(wire.contains("\"clientType\":\"zcode\""));
        assert!(wire.contains("\"clientVersion\":\"4.2.0\""));
    }
}
