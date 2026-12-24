//! ZCode desktop 3.x–4.2 native credential decryption, location keys, and zai_cn linked BigModel.
use super::*;
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn decrypt(key: &[u8], v: &Value) -> Option<String> {
    let p = v
        .as_str()?
        .strip_prefix("enc:v1:")?
        .split('.')
        .collect::<Vec<_>>();
    if p.len() != 3 {
        return None;
    }
    let iv: [u8; 12] = URL_SAFE_NO_PAD
        .decode(p[0].trim_end_matches('='))
        .ok()?
        .try_into()
        .ok()?;
    let mut bytes = URL_SAFE_NO_PAD.decode(p[2].trim_end_matches('=')).ok()?;
    bytes.extend(URL_SAFE_NO_PAD.decode(p[1].trim_end_matches('=')).ok()?);
    let plain = Aes256Gcm::new_from_slice(key)
        .ok()?
        .decrypt((&iv).into(), bytes.as_slice())
        .ok()?;
    String::from_utf8(plain).ok()
}

fn clean_scalar(raw: Option<String>) -> String {
    let Some(s) = raw else {
        return String::new();
    };
    let trimmed = s.trim();
    if let Ok(Value::String(unquoted)) = serde_json::from_str::<Value>(trimmed) {
        unquoted.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn profile_id(user_info_json: Option<String>, family: &str) -> String {
    let Some(text) = user_info_json else {
        return String::new();
    };
    let Ok(u) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    if u["id"].is_string() && u["username"].is_string() && u["displayName"].is_string() {
        return s(&u, "id").to_owned();
    }
    if matches!(family, "zai" | "zai_cn") {
        if let Some(id) = crate::community::identity_value(&u["user_id"]).filter(|s| !s.is_empty())
        {
            return id;
        }
    }
    crate::community::identity_value(&u["user_id"])
        .or_else(|| crate::community::identity_value(&u["id"]))
        .or_else(|| crate::community::identity_value(&u["email"]))
        .unwrap_or_default()
}

fn family_token(store: &Value, key: &[u8], family: &str) -> (String, Vec<String>) {
    let active = clean_scalar(decrypt(key, &store["oauth:active_provider"]));
    if family == "bigmodel"
        && (active == "zai_cn" || store.get("oauth:bigmodel:access_token").is_none())
    {
        if let Some(linked) = decrypt(key, &store["oauth:linked_bigmodel"])
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            let tok = clean_scalar(
                linked["accessToken"]
                    .as_str()
                    .or(linked["access_token"].as_str())
                    .map(str::to_owned),
            );
            let me = profile_id(decrypt(key, &store["oauth:zai_cn:user_info"]), "zai_cn");
            let linked_uid =
                crate::community::identity_value(&linked["userId"]).unwrap_or_default();
            if !tok.is_empty() && (me.is_empty() || linked_uid.is_empty() || linked_uid == me) {
                let mut ids = Vec::new();
                if let Some(cid) = crate::community::identity_value(&linked["customerId"])
                    .filter(|s| !s.is_empty())
                {
                    ids.push(cid);
                }
                if !me.is_empty() && !ids.contains(&me) {
                    ids.push(me);
                }
                return (tok, ids);
            }
        }
    }
    let tok = clean_scalar(decrypt(key, &store[format!("oauth:{family}:access_token")]));
    let me = profile_id(
        decrypt(key, &store[format!("oauth:{family}:user_info")]),
        family,
    );
    let ids = if me.is_empty() { vec![] } else { vec![me] };
    (tok, ids)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

struct LocatedKey {
    version: u8,
    name: String,
    site: String,
    origin: String,
    account: String,
    org: String,
    project: String,
    api_key_id: String,
    is_team: bool,
}

fn parse_project_locations(store: &Value, key: &[u8]) -> Vec<LocatedKey> {
    let mut found = Vec::new();
    let Some(entries) = store.as_object() else {
        return found;
    };
    for (name, val) in entries {
        let (version, rest) = if let Some(r) = name.strip_prefix("project-key-location:v2:") {
            (2u8, r)
        } else if let Some(r) = name.strip_prefix("project-key-location:v1:") {
            (1u8, r)
        } else {
            continue;
        };
        let Some(decoded) = percent_decode(rest) else {
            continue;
        };
        let Ok(Value::Array(at)) = serde_json::from_str::<Value>(&decoded) else {
            continue;
        };
        if at.len() < 5 {
            continue;
        }
        let site = at[1].as_str().unwrap_or("");
        if !matches!(site, "zai" | "bigmodel") {
            continue;
        }
        let scene = crate::community::identity_value(&at[4]).unwrap_or_default();
        if scene != "1" {
            continue;
        }
        let Some(loc_raw) = decrypt(key, val) else {
            continue;
        };
        let Ok(loc) = serde_json::from_str::<Value>(&loc_raw) else {
            continue;
        };
        let org = crate::community::identity_value(&loc["organizationId"]).unwrap_or_default();
        let project = crate::community::identity_value(&loc["projectId"]).unwrap_or_default();
        let api_key_id = crate::community::identity_value(&loc["apiKeyId"]).unwrap_or_default();
        if org.is_empty() || project.is_empty() || api_key_id.is_empty() {
            continue;
        }
        found.push(LocatedKey {
            version,
            name: name.clone(),
            site: site.to_owned(),
            origin: at[0].as_str().unwrap_or("").to_owned(),
            account: crate::community::identity_value(&at[2]).unwrap_or_default(),
            org,
            project,
            api_key_id,
            is_team: !at[3].is_null()
                && crate::community::identity_value(&at[3]).is_some_and(|s| !s.is_empty()),
        });
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.version));
    found
}

fn resolve_store_dir(home: &Path, explicit_root: Option<PathBuf>, settings: &Value) -> PathBuf {
    if let Some(root) = explicit_root {
        return root;
    }
    if let Some(moved) = settings["dataBaseDir"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        let candidate = PathBuf::from(moved);
        if candidate.is_absolute()
            && std::fs::symlink_metadata(&candidate).is_ok_and(|m| !m.file_type().is_symlink())
        {
            let nested = candidate.join(".zcode/v2");
            if nested.join("credentials.json").is_file() {
                return nested;
            }
            if candidate.join("credentials.json").is_file() {
                return candidate;
            }
        }
    }
    home.join(".zcode/v2")
}

pub(super) fn import(source: &Value) -> Result<Value> {
    let home = home()?;
    let explicit_root = native_import::root(source);
    let setting_dir = explicit_root
        .clone()
        .unwrap_or_else(|| home.join(".zcode/v2"));
    let settings = read_json(&setting_dir.join("setting.json")).unwrap_or(Value::Null);
    let store_dir = resolve_store_dir(&home, explicit_root, &settings);
    let selected = native_import::selector(source);
    let store = read_json(&store_dir.join("credentials.json"))?;
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    };
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let seed = std::env::var("ZCODE_CREDENTIAL_SECRET").unwrap_or_else(|_| {
        format!(
            "zcode-credential-fallback:{os}:{}:{}",
            home.display(),
            user.rsplit('\\').next().unwrap_or("")
        )
    });
    let key = Sha256::digest(seed.as_bytes());
    import_from_values(&store, &settings, &key, selected)
}

pub(super) fn import_from_values(
    store: &Value,
    settings: &Value,
    key: &[u8],
    selected: &str,
) -> Result<Value> {
    let mut key_owner = String::new();
    let jwt = clean_scalar(decrypt(key, &store["zcodejwttoken"]))
        .trim_start_matches("Bearer ")
        .to_owned();
    let mut st = json!({
        "site": "zai",
        "device": uuid::Uuid::new_v4().to_string(),
        "source": "zcode",
        "jwt": jwt,
        "key": ""
    });

    for (name, v) in store.as_object().ok_or("invalid ZCode credential store")? {
        if name.contains(":coding-plan:")
            && name.ends_with(":api-key")
            && (selected.is_empty() || selected == format!("key:{name}"))
        {
            if let Some(k) = decrypt(key, v).filter(|k| k.contains('.')) {
                let site = if name.contains(":bigmodel-") {
                    "bigmodel"
                } else {
                    "zai"
                };
                if s(&st, "key").is_empty() || site == "zai" {
                    st["key"] = json!(k);
                    st["site"] = json!(site);
                    key_owner = name
                        .split_once(":coding-plan:")
                        .map(|(user, _)| user.to_owned())
                        .unwrap_or_default();
                }
            }
        }
    }

    if s(&st, "key").is_empty() {
        let preferred_sites = if settings["providerFamilyDomain"] == "bigmodel"
            || clean_scalar(decrypt(key, &store["oauth:active_provider"])) == "zai_cn"
        {
            ["bigmodel", "zai"]
        } else {
            ["zai", "bigmodel"]
        };
        let locations = parse_project_locations(store, key);
        'site_loop: for site in preferred_sites {
            let (tok, ids) = family_token(store, key, site);
            if tok.is_empty() {
                continue;
            }
            for loc in &locations {
                if loc.site != site || loc.is_team {
                    continue;
                }
                if !selected.is_empty()
                    && selected != format!("loc:{}", loc.name)
                    && selected != format!("key:{}", loc.name)
                {
                    continue;
                }
                if !ids.is_empty() && !loc.account.is_empty() && !ids.contains(&loc.account) {
                    continue;
                }
                let origin = if loc.origin.starts_with("https://") {
                    loc.origin.as_str()
                } else {
                    root(site)
                };
                st["site"] = json!(site);
                st["token"] = json!(tok);
                st["pat"] = json!({
                    "origin": origin,
                    "org": loc.org,
                    "project": loc.project,
                    "apiKeyId": loc.api_key_id,
                    "expiresAt": 0,
                });
                key_owner = if !loc.account.is_empty() {
                    loc.account.clone()
                } else {
                    ids.first().cloned().unwrap_or_default()
                };
                break 'site_loop;
            }
        }
    }

    for site in ["zai", "bigmodel"] {
        let sel = &settings["providerFamilyConnectionSelections"][site];
        if sel["kind"] == "team-coding-plan"
            && (selected.is_empty() || selected == format!("team:{site}"))
        {
            let (tok, ids) = family_token(store, key, site);
            if !tok.is_empty() {
                st["site"] = json!(site);
                st["org"] =
                    json!(crate::community::identity_value(&sel["organizationId"])
                        .unwrap_or_default());
                st["project"] =
                    json!(crate::community::identity_value(&sel["projectId"]).unwrap_or_default());
                st["token"] = json!(tok);
                st["key"] = json!("");
                st.as_object_mut().unwrap().remove("pat");
                key_owner = ids.first().cloned().unwrap_or_default();
                break;
            }
        }
    }

    if ((selected.starts_with("key:") || selected.starts_with("loc:"))
        && s(&st, "key").is_empty()
        && !st["pat"].is_object())
        || (selected.starts_with("team:") && s(&st, "token").is_empty())
    {
        return Err("Selected ZCode sign-in is unavailable".into());
    }

    let mut identity = key_owner;
    if identity.is_empty() {
        let target_site = s(&st, "site");
        let (_, ids) = family_token(store, key, target_site);
        if let Some(first_id) = ids.first() {
            identity = first_id.clone();
        }
    }
    if identity.is_empty() && !s(&st, "jwt").is_empty() {
        let c = claims(s(&st, "jwt"));
        identity = crate::community::identity_value(&c["user_id"])
            .or_else(|| crate::community::identity_value(&c["sub"]))
            .unwrap_or_default();
    }
    if s(&st, "key").is_empty()
        && s(&st, "jwt").is_empty()
        && s(&st, "token").is_empty()
        && !st["pat"].is_object()
    {
        return Err("ZCode is not signed in".into());
    }
    if !selected.is_empty() && !identity.is_empty() {
        let org = if !s(&st, "org").is_empty() {
            s(&st, "org")
        } else {
            s(&st["pat"], "org")
        };
        let proj = if !s(&st, "project").is_empty() {
            s(&st, "project")
        } else {
            s(&st["pat"], "project")
        };
        identity = format!("{}::{}::{org}::{proj}", identity, s(&st, "site"));
    }
    let access = if !s(&st, "key").is_empty() {
        s(&st, "key")
    } else if !s(&st, "jwt").is_empty() {
        s(&st, "jwt")
    } else {
        "zcode-pending-pat"
    };
    Ok(json!({
        "type": "oauth",
        "access": access,
        "refresh": st.to_string(),
        "expires": 0,
        "accountId": identity
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::OsRng;
    use aes_gcm::AeadCore;

    fn encrypt_value(key: &[u8], plain: &str) -> Value {
        let cipher = Aes256Gcm::new_from_slice(key).unwrap();
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ct = cipher.encrypt(&nonce, plain.as_bytes()).unwrap();
        let (body, tag) = ct.split_at(ct.len() - 16);
        json!(format!(
            "enc:v1:{}.{}.{}",
            URL_SAFE_NO_PAD.encode(nonce),
            URL_SAFE_NO_PAD.encode(tag),
            URL_SAFE_NO_PAD.encode(body)
        ))
    }

    #[test]
    fn imports_v2_project_location_preferring_v2_over_v1_and_linked_bigmodel_zai_cn() {
        let key = Sha256::digest(b"zcode-test-secret");
        let v1_key = format!(
            "project-key-location:v1:{}",
            url::form_urlencoded::byte_serialize(
                json!(["https://bigmodel.cn", "bigmodel", "cust-42", null, 1, "sel"])
                    .to_string()
                    .as_bytes()
            )
            .collect::<String>()
            .replace('+', "%20")
        );
        let v2_key = format!(
            "project-key-location:v2:{}",
            url::form_urlencoded::byte_serialize(
                json!(["https://bigmodel.cn", "bigmodel", "cust-42", null, 1, "sel"])
                    .to_string()
                    .as_bytes()
            )
            .collect::<String>()
            .replace('+', "%20")
        );
        let store = json!({
            "oauth:active_provider": encrypt_value(&key, "zai_cn"),
            "oauth:zai_cn:user_info": encrypt_value(&key, &json!({"user_id": "cn-u1", "email": "a@b.cn"}).to_string()),
            "oauth:linked_bigmodel": encrypt_value(
                &key,
                &json!({"userId": "cn-u1", "customerId": "cust-42", "accessToken": "bm-linked-jwt"}).to_string()
            ),
            v1_key: encrypt_value(&key, &json!({"organizationId":"org-old","projectId":"proj-old","apiKeyId":"k-old"}).to_string()),
            v2_key: encrypt_value(&key, &json!({"organizationId":"org-v2","projectId":"proj-v2","apiKeyId":"k-v2"}).to_string()),
        });
        let auth = import_from_values(&store, &json!({}), &key, "").unwrap();
        assert_eq!(auth["accountId"], "cust-42");
        let st: Value = serde_json::from_str(s(&auth, "refresh")).unwrap();
        assert_eq!(st["site"], "bigmodel");
        assert_eq!(st["token"], "bm-linked-jwt");
        assert_eq!(st["pat"]["org"], "org-v2");
        assert_eq!(st["pat"]["project"], "proj-v2");
        assert_eq!(st["pat"]["apiKeyId"], "k-v2");
    }
}
