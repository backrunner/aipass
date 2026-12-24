//! Read-only references to the ordinary Kimi desktop Work account.
use super::*;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};
const BASE: &str = "https://agent-gw.kimi.com/coding/v1";
const MEMBER: &str =
    "https://www.kimi.com/apiv2/kimi.gateway.membership.v2.MembershipService/GetSubscriptionStats";
const REFRESH: &str = "https://auth.kimi.com/api/account.gateway.v1.AuthService/RefreshToken";
const UA: &str = concat!("AIPass/", env!("CARGO_PKG_VERSION"), " KimiWork");

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn resolve_user_data_dir(user_data_dir: &Path) -> Result<PathBuf> {
    let storage = user_data_dir.join("daimon-storage.json");
    if is_symlink(&storage) {
        return Err("Kimi Work storage pointer must not be a symlink".into());
    }
    let share_dir = match std::fs::read_to_string(&storage) {
        Ok(raw) => {
            let trimmed = raw.trim_start_matches('\u{feff}');
            let parsed = serde_json::from_str::<Value>(trimmed).unwrap_or(Value::Null);
            match parsed.get("shareDir").and_then(Value::as_str) {
                Some(dir) if !dir.trim().is_empty() => {
                    let candidate = PathBuf::from(dir);
                    if !candidate.is_absolute() || has_parent_dir(&candidate) {
                        return Err("Kimi Work custom shareDir must be an absolute path".into());
                    }
                    if is_symlink(&candidate) {
                        return Err("Kimi Work custom shareDir must not be a symlink".into());
                    }
                    candidate
                }
                _ => user_data_dir.join("daimon-share"),
            }
        }
        Err(_) => user_data_dir.join("daimon-share"),
    };
    let daimon = share_dir.join("daimon");
    if is_symlink(&share_dir) || is_symlink(&daimon) || is_symlink(&daimon.join("config.json")) {
        return Err("Kimi Work configuration path must not use symlinks".into());
    }
    Ok(daimon)
}

pub(super) fn directory() -> Result<PathBuf> {
    let h = home()?;
    let parent = if cfg!(target_os = "macos") {
        h.join("Library/Application Support")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or(h.join("AppData/Roaming"))
    } else {
        aipass_config_writers::xdg_config_home(&h)
    };
    resolve_user_data_dir(&parent.join("kimi-desktop"))
}

fn resolve_root(c: &Context) -> Result<PathBuf> {
    let Some(root) = native_import::root(&c.auth) else {
        return directory();
    };
    if is_symlink(&root) {
        return Err("Kimi Work root path must not be a symlink".into());
    }
    let direct_cfg = root.join("config.json");
    if is_symlink(&direct_cfg) {
        return Err("Kimi Work config.json must not be a symlink".into());
    }
    if direct_cfg.exists() {
        return Ok(root);
    }
    if root.join("daimon-storage.json").exists() || root.join("daimon-share").exists() {
        return resolve_user_data_dir(&root);
    }
    Ok(root)
}

fn read(c: &Context) -> Result<crate::subscription_import::reader::PrivateAuth> {
    let dir = resolve_root(c)?;
    if is_symlink(&dir) || is_symlink(&dir.join("config.json")) {
        return Err("Kimi Work configuration path must not use symlinks".into());
    }
    let v = crate::subscription_import::reader::PrivateAuth(read_json(&dir.join("config.json"))?);
    validate(&v.0)?;
    Ok(v)
}
fn validate(v: &Value) -> Result<&str> {
    let creds = &v["credentials"];
    let work = &creds["kimiCode"];
    let uid = s(&creds["kimiWeb"], "userId");
    if s(work, "baseUrl").trim_end_matches('/') != BASE
        || s(work, "apiKey").is_empty()
        || s(&creds["kimiWeb"], "accessToken").is_empty()
        || uid.is_empty()
    {
        return Err("Open Kimi desktop and sign in to Work, then reconnect Kimi Work".into());
    }
    Ok(uid)
}
fn identity(v: &Value) -> Result<String> {
    Ok(format!(
        "{:x}",
        sha2::Sha256::digest(format!("aipass:kimi-work:{}", validate(v)?))
    ))
}
pub(super) async fn login(c: &mut Context, _method: usize) -> Result<Value> {
    let data = read(c)?;
    let root = resolve_root(c)?;
    Ok(
        json!({"type":"oauth","accountId":identity(&data.0)?,"nativeSource":{"provider":"kimi-work","root":root,"selector":""},"nativeDevice":cli_accounts::device()?}),
    )
}
pub(super) async fn fresh(c: &mut Context) -> Result<()> {
    let data = read(c)?;
    if c.auth["accountId"] != identity(&data.0)? {
        return Err("Kimi Work account changed; reconnect explicitly".into());
    }
    c.native_token = Some(aipass_agent_protocol::SensitiveString::new(s(
        &data.0["credentials"]["kimiCode"],
        "apiKey",
    )));
    Ok(())
}
pub(super) async fn models(c: &Context) -> Result<Value> {
    let v = json_request(
        c.client
            .get(format!("{BASE}/models"))
            .bearer_auth(c.token()?)
            .header("User-Agent", UA),
    )
    .await?;
    parse_models(&v)
}
fn parse_models(v: &Value) -> Result<Value> {
    let list = v["data"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 100)
        .ok_or("Kimi Work returned no models")?;
    if v["has_more"] == true {
        return Err("Kimi Work returned an incomplete model catalog".into());
    }
    let mut out = json!({});
    for row in list {
        let id = s(row, "id");
        if id.is_empty() || id.len() > 256 || id.chars().any(|c| c.is_whitespace() || c == '/') {
            continue;
        }
        let mut m = model(
            id,
            row["display_name"].as_str().unwrap_or(id),
            "chat",
            BASE,
            row["context_length"].as_u64().unwrap_or(262144).min(262144),
            32768,
        );
        m["reasoning"] = json!(row["supports_reasoning"] == true);
        m["attachment"] = json!(row["supports_image_in"] == true);
        m["variants"] = json!({});
        for option in row["reasoningEffortOptions"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let effort = s(option, "effort")
                .trim_start_matches("REASONING_EFFORT_")
                .to_ascii_lowercase();
            if !effort.is_empty()
                && effort.len() <= 64
                && effort
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                m["variants"][&effort] = json!({"reasoningEffort":effort});
            }
        }
        out[id] = m;
    }
    if out.as_object().is_none_or(|o| o.is_empty()) {
        return Err("Kimi Work returned no supported models".into());
    }
    Ok(out)
}
struct WebGrant {
    access: SecretString,
    refresh: SecretString,
    expires_ms: u64,
}

fn web_grants() -> &'static tokio::sync::Mutex<HashMap<String, WebGrant>> {
    static CACHE: OnceLock<tokio::sync::Mutex<HashMap<String, WebGrant>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn msh_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(windows) {
        "windows"
    } else {
        "web"
    }
}

async fn exchange_web_refresh(client: &Client, url: &str, refresh_token: &str) -> Result<WebGrant> {
    let v = crate::subscription_import::reader::PrivateAuth(
        json_request(
            client
                .post(url)
                .header("User-Agent", "kimi-desktop/3.2.17")
                .header("Connect-Protocol-Version", "1")
                .header("x-msh-platform", msh_platform())
                .header("x-msh-version", "3.2.17")
                .header("r-timezone", "UTC")
                .header("x-language", "en-US")
                .json(&json!({"refresh_token": refresh_token})),
        )
        .await?,
    );
    let access = v.0["access_token"]
        .as_str()
        .or(v.0["accessToken"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or("Kimi Work refresh returned no web access token")?;
    let next_refresh = v.0["refresh_token"]
        .as_str()
        .or(v.0["refreshToken"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token);
    let exp = expires(access);
    let expires_ms = if exp > 0 {
        exp
    } else {
        now().saturating_add(900_000)
    };
    Ok(WebGrant {
        access: SecretString::new(access.to_owned()),
        refresh: SecretString::new(next_refresh.to_owned()),
        expires_ms,
    })
}

async fn resolve_web_token(
    client: &Client,
    refresh_url: &str,
    account_id: &str,
    kimi_web: &Value,
    force_refresh: bool,
) -> Result<SecretString> {
    let disk_access = s(kimi_web, "accessToken");
    let disk_refresh = s(kimi_web, "refreshToken");
    let disk_exp = expires(disk_access);
    let disk_expired = force_refresh || (disk_exp > 0 && disk_exp <= now().saturating_add(60_000));
    if !disk_expired || disk_refresh.is_empty() {
        return Ok(SecretString::new(disk_access.to_owned()));
    }
    let lineage_key = format!(
        "{account_id}:{:x}",
        sha2::Sha256::digest(disk_refresh.as_bytes())
    );
    let mut cache = web_grants().lock().await;
    if !force_refresh {
        if let Some(grant) = cache
            .get(&lineage_key)
            .filter(|g| g.expires_ms > now().saturating_add(60_000))
        {
            return Ok(SecretString::new(grant.access.expose().to_owned()));
        }
    }
    let seed_refresh = cache
        .get(&lineage_key)
        .map(|g| g.refresh.expose().to_owned())
        .unwrap_or_else(|| disk_refresh.to_owned());
    let rotated = exchange_web_refresh(client, refresh_url, &seed_refresh).await?;
    let uid = s(kimi_web, "userId");
    if claims(rotated.access.expose())["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .is_some_and(|sub| !uid.is_empty() && sub != uid)
    {
        return Err("Kimi Work refreshed token belongs to another account".into());
    }
    let out = SecretString::new(rotated.access.expose().to_owned());
    if cache.len() >= 128 && !cache.contains_key(&lineage_key) {
        cache.clear();
    }
    cache.insert(lineage_key, rotated);
    Ok(out)
}

pub(super) async fn usage(c: &Context) -> Result<Value> {
    usage_at(c, MEMBER, REFRESH).await
}

async fn usage_at(c: &Context, member_url: &str, refresh_url: &str) -> Result<Value> {
    let data = read(c)?;
    let acct = identity(&data.0)?;
    if c.auth["accountId"] != acct {
        return Err("Kimi Work account changed; reconnect explicitly".into());
    }
    let kimi_web = &data.0["credentials"]["kimiWeb"];
    let mut force_refresh = false;
    let mut last_status = 0u16;
    let mut v = Value::Null;
    for attempt in 0..2 {
        let token =
            resolve_web_token(&c.client, refresh_url, &acct, kimi_web, force_refresh).await?;
        let (status, body) = raw_json(
            c.client
                .post(member_url)
                .bearer_auth(token.expose())
                .header("User-Agent", UA)
                .header("Connect-Protocol-Version", "1")
                .json(&json!({})),
        )
        .await?;
        last_status = status;
        v = body;
        if status == 401 && attempt == 0 && !s(kimi_web, "refreshToken").is_empty() {
            force_refresh = true;
            continue;
        }
        break;
    }
    if !(200..300).contains(&last_status) {
        return Err(format!("subscription API returned HTTP {last_status}"));
    }
    let used = device::percent(&v["subscriptionBalance"]["amountUsedRatio"])
        .filter(|n| *n >= 0.)
        .ok_or("Kimi Work returned no membership allowance")?;
    Ok(
        json!({"plan":"Kimi Work","windows":[{"name":"Membership","used":(used*100.).clamp(0.,100.)}]}),
    )
}
pub(super) async fn generate(c: &mut Context, _model: &Value, mut body: Value) -> Result<()> {
    aipass_proxy_conversion::providers::kimi::normalize_tools(&mut body)?;
    c.pipe(
        send(
            c.client
                .post(format!("{BASE}/chat/completions"))
                .bearer_auth(c.token()?)
                .header("User-Agent", UA)
                .json(&body),
        )
        .await?,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn native_reference_never_copies_tokens_and_rereads_rotations() {
        let dir = tempfile::tempdir().unwrap();
        let write = |uid: &str, token: &str| {
            std::fs::write(dir.path().join("config.json"), json!({"credentials":{"kimiCode":{"baseUrl":BASE,"apiKey":token},"kimiWeb":{"userId":uid,"accessToken":"fake-web-secret"}}}).to_string()).unwrap()
        };
        write("alice", "fake-work-secret");
        let (mut c, _, _) = super::super::tests::context(Client::new());
        c.provider = "kimi-work".into();
        c.auth = json!({"nativeSource":{"provider":"kimi-work","root":dir.path(),"selector":""}});
        c.auth = login(&mut c, 0).await.unwrap();
        assert_eq!(c.auth["type"], "oauth");
        assert!(!c.auth.to_string().contains("secret"));
        write("alice", "fake-rotated-token");
        fresh(&mut c).await.unwrap();
        assert_eq!(c.token().unwrap(), "fake-rotated-token");
        write("bob", "foreign-token");
        assert!(fresh(&mut c).await.unwrap_err().contains("account changed"));
        assert_eq!(c.token().unwrap(), "fake-rotated-token");
    }
    #[test]
    fn work_identity_is_bound_to_the_work_gateway_and_user() {
        let mut v = json!({"credentials":{"kimiCode":{"baseUrl":BASE,"apiKey":"fake-work"},"kimiWeb":{"userId":"alice","accessToken":"fake-web"}}});
        let a = identity(&v).unwrap();
        v["credentials"]["kimiWeb"]["userId"] = json!("bob");
        assert_ne!(a, identity(&v).unwrap());
        v["credentials"]["kimiCode"]["baseUrl"] = json!("https://api.kimi.com/coding/v1");
        assert!(identity(&v).is_err());
    }
    #[test]
    fn work_models_keep_standard_context_and_vendor_efforts() {
        let v=parse_models(&json!({"data":[{"id":"k3-agent","context_length":1048576,"reasoningEffortOptions":[{"effort":"REASONING_EFFORT_HIGH"}]}]})).unwrap();
        assert_eq!(v["k3-agent"]["limit"]["context"], 262144);
        assert_eq!(v["k3-agent"]["variants"]["high"]["reasoningEffort"], "high");
        assert!(parse_models(&json!({"data":[],"has_more":true})).is_err());
    }
    #[test]
    fn custom_share_dir_follows_absolute_pointer_and_rejects_relative_or_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let user_data = tmp.path().join("kimi-desktop");
        let custom_share = tmp.path().join("custom-share");
        std::fs::create_dir_all(custom_share.join("daimon")).unwrap();
        std::fs::create_dir_all(&user_data).unwrap();
        assert_eq!(
            resolve_user_data_dir(&user_data).unwrap(),
            user_data.join("daimon-share/daimon")
        );

        std::fs::write(
            user_data.join("daimon-storage.json"),
            format!("\u{feff}{}", json!({"version":1,"shareDir":custom_share})),
        )
        .unwrap();
        assert_eq!(
            resolve_user_data_dir(&user_data).unwrap(),
            custom_share.join("daimon")
        );

        std::fs::write(
            user_data.join("daimon-storage.json"),
            json!({"version":1,"shareDir":"relative/daimon-share"}).to_string(),
        )
        .unwrap();
        assert!(resolve_user_data_dir(&user_data).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("symlink-share");
            std::os::unix::fs::symlink(&custom_share, &link).unwrap();
            std::fs::write(
                user_data.join("daimon-storage.json"),
                json!({"version":1,"shareDir":link}).to_string(),
            )
            .unwrap();
            assert!(resolve_user_data_dir(&user_data).is_err());
        }
    }
    #[tokio::test]
    async fn expired_web_access_token_renews_via_refresh_token_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let make_jwt = |sub: &str, exp_secs: u64| {
            format!(
                "eyJhbGciOiJub25lIn0.{}.sig",
                URL_SAFE_NO_PAD.encode(json!({"sub":sub,"exp":exp_secs}).to_string())
            )
        };
        let expired_jwt = make_jwt("alice", 1_700_000_000);
        let fresh_jwt = make_jwt("alice", (now() / 1000) + 3600);
        let cfg_path = dir.path().join("config.json");
        let original = json!({
            "credentials": {
                "kimiCode": {"baseUrl": BASE, "apiKey": "work-key"},
                "kimiWeb": {
                    "userId": "alice",
                    "accessToken": expired_jwt,
                    "refreshToken": "desktop-refresh-1"
                }
            }
        })
        .to_string();
        std::fs::write(&cfg_path, &original).unwrap();

        let (refresh_client, refresh_url, refresh_req) = super::super::tests::https_fixture(
            json!({"access_token": fresh_jwt, "refresh_token": "rotated-refresh-2"}),
        )
        .await;
        let resolved = resolve_web_token(
            &refresh_client,
            &refresh_url,
            "acct-alice",
            &serde_json::from_str::<Value>(&original).unwrap()["credentials"]["kimiWeb"],
            false,
        )
        .await
        .unwrap();
        assert_eq!(resolved.expose(), fresh_jwt);
        let wire = refresh_req.await.unwrap();
        assert!(wire.contains("\"refresh_token\":\"desktop-refresh-1\""));
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original);
    }
}
