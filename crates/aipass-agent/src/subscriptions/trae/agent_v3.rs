//! Trae CN `agent-v3` AES-256-GCM body sealing, inline resource upload, and
//! 1-hour per-account preference cache when `llm_utils_chat` returns `4011`.
use super::*;
use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aipass_proxy_conversion::providers::trae::agent_v3::{
    build_v3_payload, crc32_hex, flatten_conversation, AgentV3Stream, InlineImage, V3_CLIENT_CODE,
    V3_CLIENT_VERSION, V3_PATH,
};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const UPLOAD_HOST: &str = "https://api5-normal.mchost.guru";
const UPLOAD_URL_PATH: &str = "/api/ide/v1/get_resource_upload_url";
const UPLOAD_COMMIT_PATH: &str = "/api/ide/v1/commit_resource_upload_result";
const CACHE_TTL_MS: u64 = 60 * 60 * 1000;
const BASE_KEY: [u8; 32] = [
    0x61, 0x95, 0xf2, 0x4c, 0xa4, 0xd4, 0x30, 0xf8, 0xa4, 0x83, 0x3d, 0xe7, 0xdb, 0x8d, 0xac, 0x37,
    0xd1, 0x48, 0xa0, 0x84, 0xe7, 0x46, 0x4a, 0x35, 0x1f, 0xfa, 0x68, 0x58, 0x5c, 0x16, 0xb9, 0x55,
];

pub(super) struct SealedBody {
    pub body: String,
    pub pin: String,
    pub at: String,
}

fn ghash_mul(x: u128, h: u128) -> u128 {
    let mut z = 0u128;
    let mut v = h;
    for i in 0..128 {
        if (x >> (127 - i)) & 1 != 0 {
            z ^= v;
        }
        let lsb = v & 1;
        v >>= 1;
        if lsb != 0 {
            v ^= 0xe100_0000_0000_0000_0000_0000_0000_0000;
        }
    }
    z
}

fn ghash(h: u128, aad: &[u8], ct: &[u8]) -> u128 {
    let mut y = 0u128;
    for slice in [aad, ct] {
        for chunk in slice.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            y = ghash_mul(y ^ u128::from_be_bytes(block), h);
        }
    }
    let mut len_block = [0u8; 16];
    len_block[..8].copy_from_slice(&((aad.len() as u64) * 8).to_be_bytes());
    len_block[8..].copy_from_slice(&((ct.len() as u64) * 8).to_be_bytes());
    ghash_mul(y ^ u128::from_be_bytes(len_block), h)
}

fn aes256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plain: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let cipher = aes::Aes256::new_from_slice(key).expect("32-byte AES-256 key");
    let mut h_block = GenericArray::from([0u8; 16]);
    cipher.encrypt_block(&mut h_block);
    let h = u128::from_be_bytes(h_block.into());

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;

    let mut ct = Vec::with_capacity(plain.len());
    for (idx, chunk) in plain.chunks(16).enumerate() {
        let ctr = 2u32.wrapping_add(idx as u32);
        let mut cb = [0u8; 16];
        cb[..12].copy_from_slice(nonce);
        cb[12..].copy_from_slice(&ctr.to_be_bytes());
        let mut ks = GenericArray::from(cb);
        cipher.encrypt_block(&mut ks);
        for (p, k) in chunk.iter().zip(ks.iter()) {
            ct.push(p ^ k);
        }
    }

    let s = ghash(h, aad, &ct);
    let mut j0_enc = GenericArray::from(j0);
    cipher.encrypt_block(&mut j0_enc);
    let tag_u128 = s ^ u128::from_be_bytes(j0_enc.into());
    (ct, tag_u128.to_be_bytes())
}

#[cfg(test)]
fn aes256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ct: &[u8],
    tag: &[u8; 16],
) -> Option<Vec<u8>> {
    let cipher = aes::Aes256::new_from_slice(key).ok()?;
    let mut h_block = GenericArray::from([0u8; 16]);
    cipher.encrypt_block(&mut h_block);
    let h = u128::from_be_bytes(h_block.into());

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s = ghash(h, aad, ct);
    let mut j0_enc = GenericArray::from(j0);
    cipher.encrypt_block(&mut j0_enc);
    let expected = (s ^ u128::from_be_bytes(j0_enc.into())).to_be_bytes();
    let diff = expected
        .iter()
        .zip(tag.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if diff != 0 {
        return None;
    }
    let (plain, _) = aes256_gcm_encrypt(key, nonce, aad, ct);
    Some(plain)
}

pub(super) fn seal_with(plain: &[u8], salt: [u8; 8], nonce: [u8; 12], at_secs: u64) -> SealedBody {
    let mut key = BASE_KEY;
    for (k, s) in key[..8].iter_mut().zip(&salt) {
        *k ^= *s;
    }
    let at = at_secs.to_string();
    let (ct, tag) = aes256_gcm_encrypt(&key, &nonce, at.as_bytes(), plain);
    let mut combined = Vec::with_capacity(12 + ct.len() + 16);
    combined.extend_from_slice(&nonce);
    combined.extend_from_slice(&ct);
    combined.extend_from_slice(&tag);
    let pin = salt.iter().map(|b| format!("{b:02x}")).collect();
    SealedBody {
        body: STANDARD.encode(combined),
        pin,
        at,
    }
}

pub(super) fn seal(plain: &[u8], now_ms: u64) -> SealedBody {
    let mut salt = [0u8; 8];
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    seal_with(plain, salt, nonce, now_ms / 1000)
}

fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn v3_headers(
    c: &Context,
    req: RequestBuilder,
    device_id: &str,
    machine_id: &str,
    sealed: Option<&SealedBody>,
) -> Result<RequestBuilder> {
    let token = c.token()?;
    let trace = random_hex(16);
    let span = random_hex(8);
    let mut r = req
        .header("Content-Type", "application/json")
        .header(
            "Accept",
            if sealed.is_some() {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .header("User-Agent", "TraeClient/TTNet")
        .header("Authorization", format!("Cloud-IDE-JWT {token}"))
        .header("X-Cloudide-Token", token)
        .header("X-Ide-Token", token)
        .header("X-Uid", s(&c.auth["metadata"], "userId"))
        .header("X-App-Id", "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8")
        .header("App-Version", V3_CLIENT_VERSION)
        .header("X-App-Version", V3_CLIENT_VERSION)
        .header("X-Ide-Version", V3_CLIENT_VERSION)
        .header("X-Ide-Version-Code", V3_CLIENT_CODE)
        .header("X-App-Version-Code", V3_CLIENT_CODE)
        .header("X-Ide-Version-Type", "stable")
        .header("X-Plugin-Channel", "stable_cn")
        .header("Package-Type", "stable_cn")
        .header("X-Device-Id", device_id)
        .header("X-Machine-Id", machine_id)
        .header("X-Device-Type", "windows")
        .header("X-Device-Cpu", "Intel")
        .header("X-OS-Version", "Windows 11 Pro")
        .header("X-Device-Brand", "All%20Series")
        .header("Request-Traffic-Type", "prod")
        .header("X-User-Region", "CN")
        .header("X-Harness", "1")
        .header("X-Bridge-Transport", "aha")
        .header("X-Agent-Host-Type", "0")
        .header("X-Lgw-Req-Sdk-Type", "3")
        .header("X-Custom-Trace-Id", &trace)
        .header("Traceparent", format!("00-{trace}-{span}-01"))
        .header("X-Flow-Traceparent", format!("04-{trace}-{span}-01"))
        .header("X-Request-Id", format!("req_{}", uuid::Uuid::new_v4()))
        .header("X-Trae-Request-Id", uuid::Uuid::new_v4().to_string());
    if let Some(s) = sealed {
        r = r
            .header("X-Request-Pin", &s.pin)
            .header("X-Requested-At", &s.at)
            .header("X-Requested-At-Ms", now().to_string());
    }
    Ok(r)
}

fn v3_pref_cache() -> &'static Mutex<BTreeMap<String, u64>> {
    static PREF: OnceLock<Mutex<BTreeMap<String, u64>>> = OnceLock::new();
    PREF.get_or_init(Default::default)
}

fn uploaded_image_cache() -> &'static Mutex<BTreeMap<String, (String, u64)>> {
    static IMGS: OnceLock<Mutex<BTreeMap<String, (String, u64)>>> = OnceLock::new();
    IMGS.get_or_init(Default::default)
}

pub(super) fn prefers_v3(account_key: &str, at_ms: u64) -> bool {
    if account_key.is_empty() {
        return false;
    }
    let Ok(mut map) = v3_pref_cache().lock() else {
        return false;
    };
    map.retain(|_, ts| at_ms.saturating_sub(*ts) < CACHE_TTL_MS);
    map.contains_key(account_key)
}

pub(super) fn remember_v3(account_key: &str, at_ms: u64) {
    if account_key.is_empty() {
        return;
    }
    if let Ok(mut map) = v3_pref_cache().lock() {
        map.retain(|_, ts| at_ms.saturating_sub(*ts) < CACHE_TTL_MS);
        if map.len() >= 256 && !map.contains_key(account_key) {
            if let Some(first) = map.keys().next().cloned() {
                map.remove(&first);
            }
        }
        map.insert(account_key.to_owned(), at_ms);
    }
}

fn find_override_resource_id(v: &Value) -> Option<String> {
    match v {
        Value::Object(map) => {
            if let Some(id) = map
                .get("override_resource_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(id.to_owned());
            }
            for child in map.values() {
                if let Some(found) = find_override_resource_id(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(find_override_resource_id),
        _ => None,
    }
}

fn unwrap_ide_envelope(v: &Value) -> Value {
    for key in ["Result", "result", "data"] {
        if v[key].is_object() {
            return v[key].clone();
        }
    }
    v.clone()
}

async fn upload_image(
    c: &Context,
    device_id: &str,
    machine_id: &str,
    img: &InlineImage,
) -> Result<String> {
    let uid = s(&c.auth["metadata"], "userId");
    let digest = format!("{:x}", Sha256::digest(&img.data));
    let cache_key = format!("{uid}|{digest}");
    let at = now();
    if let Ok(mut map) = uploaded_image_cache().lock() {
        map.retain(|_, (_, ts)| at.saturating_sub(*ts) < CACHE_TTL_MS);
        if let Some((id, _)) = map.get(&cache_key) {
            return Ok(id.clone());
        }
    }

    let target_name = format!("{}.{}", uuid::Uuid::new_v4(), img.ext);
    let url_req = v3_headers(
        c,
        c.client.post(format!("{UPLOAD_HOST}{UPLOAD_URL_PATH}")),
        device_id,
        machine_id,
        None,
    )?
    .json(&json!({"targets": [target_name], "biz_type": "image"}));
    let url_env = json_request(url_req).await?;
    let info = unwrap_ide_envelope(&url_env);
    let store = &info["store_infos"][0];
    let store_uri = s(store, "store_uri");
    let raw_host = info["upload_hosts"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .or_else(|| info["upload_hosts"].as_str())
        .unwrap_or("");
    if store_uri.is_empty() || raw_host.is_empty() {
        return Err("Trae image upload returned no storage destination".into());
    }
    let host = if raw_host.starts_with("http://") || raw_host.starts_with("https://") {
        raw_host.trim_end_matches('/').to_owned()
    } else {
        format!("https://{}", raw_host.trim_end_matches('/'))
    };
    let put_resp = send(
        c.client
            .put(format!("{host}/{store_uri}"))
            .header("Authorization", s(store, "auth"))
            .header("Content-CRC32", crc32_hex(&img.data))
            .header("Content-Type", img.mime)
            .body(img.data.clone()),
    )
    .await?;
    if !put_resp.status().is_success() {
        return Err(format!(
            "Trae image storage PUT returned HTTP {}",
            put_resp.status().as_u16()
        ));
    }

    let commit_req = v3_headers(
        c,
        c.client.post(format!("{UPLOAD_HOST}{UPLOAD_COMMIT_PATH}")),
        device_id,
        machine_id,
        None,
    )?
    .json(&json!({
        "oids": [store_uri],
        "success_oids": [store_uri],
        "session_key": info["session_key"],
        "biz_type": "image"
    }));
    let committed = json_request(commit_req).await.ok();
    let final_id = committed
        .as_ref()
        .and_then(find_override_resource_id)
        .or_else(|| find_override_resource_id(&url_env))
        .unwrap_or_else(|| store_uri.to_owned());

    if let Ok(mut map) = uploaded_image_cache().lock() {
        if map.len() >= 500 && !map.contains_key(&cache_key) {
            if let Some(first) = map.keys().next().cloned() {
                map.remove(&first);
            }
        }
        map.insert(cache_key, (final_id.clone(), at));
    }
    Ok(final_id)
}

pub(super) async fn generate_v3(
    c: &mut Context,
    m: &Value,
    body: &Value,
    device_id: &str,
    machine_id: &str,
    account_key: &str,
) -> Result<()> {
    use aipass_proxy_conversion::providers::ProviderStream;
    let messages = body["messages"]
        .as_array()
        .ok_or("Trae messages must be an array")?;
    let flat = flatten_conversation(messages, m["attachment"] == true)
        .ok_or("Trae agent-v3 cannot encode this conversation")?;
    let mut image_ids = Vec::with_capacity(flat.images.len());
    for img in &flat.images {
        image_ids.push(upload_image(c, device_id, machine_id, img).await?);
    }
    let at_ms = now();
    let payload = build_v3_payload(
        body,
        &flat,
        &image_ids,
        s(&c.auth["metadata"], "userId"),
        device_id,
        c.token()?,
        s(m, "id"),
        &c.session,
        &random_hex(12),
        &random_hex(12),
        s(body, "reasoning_effort"),
        at_ms,
    )?;
    let sealed = seal(payload.to_string().as_bytes(), at_ms);
    let api_base = super::base(c)?;
    let req = v3_headers(
        c,
        c.client.post(format!("{api_base}{V3_PATH}")),
        device_id,
        machine_id,
        Some(&sealed),
    )?
    .body(sealed.body);
    let response = send(req).await?;
    let mut decoder = AgentV3Stream::new(s(body, "model"), &format!("chatcmpl-{}", hex_id()), body);
    let res = c.converted(response, &mut decoder).await;
    if res.is_ok() && decoder.has_output() {
        remember_v3(account_key, now());
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nist_aes_256_gcm_and_trae_v3_seal_roundtrip_match_wire_spec() {
        // NIST SP 800-38D Test Case 14 (AES-256, K=0, IV=0, P=0^128, A=empty):
        let zero_key = [0u8; 32];
        let zero_iv = [0u8; 12];
        let (ct, tag) = aes256_gcm_encrypt(&zero_key, &zero_iv, b"", &[0u8; 16]);
        let ct_hex: String = ct.iter().map(|b| format!("{b:02x}")).collect();
        let tag_hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(ct_hex, "cea7403d4d606b6e074ec5d3baf39d18");
        assert_eq!(tag_hex, "d0d1c8a799996bf0265b98b5d48ab919");

        // Trae v3 seal/unseal roundtrip with pin XOR + ASCII timestamp AAD:
        let salt = [0, 1, 2, 3, 4, 5, 6, 7];
        let nonce = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        let plain = br#"{"hello":"world"}"#;
        let sealed = seal_with(plain, salt, nonce, 1_700_000_000);
        assert_eq!(sealed.pin, "0001020304050607");
        assert_eq!(sealed.at, "1700000000");
        let raw = STANDARD.decode(&sealed.body).unwrap();
        assert_eq!(&raw[..12], &nonce);
        assert_eq!(raw.len(), 12 + plain.len() + 16);

        let mut key = BASE_KEY;
        for (k, s) in key[..8].iter_mut().zip(&salt) {
            *k ^= *s;
        }
        let tag_arr: [u8; 16] = raw[raw.len() - 16..].try_into().unwrap();
        let recovered = aes256_gcm_decrypt(
            &key,
            &nonce,
            sealed.at.as_bytes(),
            &raw[12..raw.len() - 16],
            &tag_arr,
        )
        .unwrap();
        assert_eq!(recovered, plain);
        assert!(aes256_gcm_decrypt(
            &key,
            &nonce,
            b"1700000001",
            &raw[12..raw.len() - 16],
            &tag_arr
        )
        .is_none());
    }
}
