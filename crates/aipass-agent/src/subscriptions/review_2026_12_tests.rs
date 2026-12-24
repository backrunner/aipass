//! Regression tests for December 2026 regional, CLI, plan, and catalog maintenance.
use super::*;

#[tokio::test]
async fn clean_refresh_usage_clears_revoked_feedback_and_persists_update() {
    let (mut c, input, mut output) = tests::context(Client::new());

    let host = tokio::spawn(async move {
        let mut saw_revoked_set = false;
        let mut saw_revoked_clear = false;
        let mut saw_result = false;
        while let Some(frame) = output.recv().await {
            if frame["type"] == "feedback" {
                if frame["value"]["revoked"].is_string() {
                    saw_revoked_set = true;
                } else if frame["value"]["revoked"].is_null() {
                    saw_revoked_clear = true;
                }
            }
            if frame["type"] == "result" {
                saw_result = true;
            }
            if frame.get("id").is_some() {
                input
                    .send(json!({"type": "ack", "id": frame["id"], "ok": true}))
                    .await
                    .unwrap();
            }
            if saw_result {
                break;
            }
        }
        assert!(saw_revoked_set);
        assert!(saw_revoked_clear);
        assert!(saw_result);
    });

    c.refused(br#"{"error":{"code":"token_revoked"}}"#)
        .await
        .unwrap();
    assert!(c.check_revoked().is_err());

    let usage = json!({"plan": "GOAT", "windows": [{"name": "Credits", "used": 10.0}]});
    c.finish_refresh_usage(usage).await.unwrap();
    assert!(c.check_revoked().is_ok());
    assert!(c.feedback.revoked.is_none());
    drop(c);
    host.await.unwrap();
}

#[tokio::test]
async fn quota_unavailable_refresh_does_not_clear_revoked_account() {
    let (mut c, input, mut output) = tests::context(Client::new());
    c.provider = "stepfun-plan".into();
    c.auth = json!({"type": "api", "key": "step-key"});

    let ack_revoked = tokio::spawn(async move {
        let frame = output.recv().await.unwrap();
        assert_eq!(frame["type"], "feedback");
        assert!(frame["value"]["revoked"].is_string());
        input
            .send(json!({"type": "ack", "id": frame["id"], "ok": true}))
            .await
            .unwrap();
    });
    c.refused(br#"{"error":{"code":"token_revoked"}}"#)
        .await
        .unwrap();
    ack_revoked.await.unwrap();
    assert!(c.check_revoked().is_err());

    let usage = plans::usage(&c).await.unwrap();
    assert_eq!(usage["quotaUnavailable"], true);
    assert!(c.finish_refresh_usage(usage).await.is_err());
    assert!(c.check_revoked().is_err());
}

#[test]
fn catalog_includes_dec_2026_qoder_workbuddy_zcode_and_factory_models() {
    let catalog: Value = serde_json::from_str(include_str!("catalog.json")).unwrap();
    let providers = catalog.as_array().unwrap();
    for p in providers {
        let pid = s(p, "id");
        for (_, m) in p["models"].as_object().into_iter().flatten() {
            if let Some(owner) = m["providerID"].as_str() {
                assert_eq!(owner, pid);
            }
        }
    }
    let find = |id: &str| {
        providers
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("missing provider {id}"))
    };

    let qoder = find("qoder");
    assert_eq!(qoder["models"]["qmodel_latest"]["name"], "Qwen4-Max");

    let wb = find("workbuddy");
    for id in ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
        assert_eq!(wb["models"][id]["limit"]["context"], 1_000_000);
        assert_eq!(wb["models"][id]["limit"]["output"], 32_000);
        assert_eq!(wb["models"][id]["wire"], "chat");
    }

    let zcode = find("zcode");
    assert_eq!(zcode["models"]["GLM-5.3-Flash"]["attachment"], true);
    assert_eq!(
        zcode["models"]["GLM-5.3-Flash"]["modalities"]["input"],
        json!(["text", "image", "video", "pdf"])
    );

    let factory = find("factory");
    for id in [
        "gpt-6.3-astra",
        "gpt-6.3-astra-fast",
        "gemini-helium",
        "inkling-2-small",
        "mistral-5-flash",
        "mistral-5-nano",
        "glm-5.4",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "deepseek-v4.1-flash-1214",
        "muse-spark-1.2",
    ] {
        assert!(
            factory["models"][id].is_object(),
            "missing factory model {id}"
        );
    }
    assert_eq!(factory["models"]["gemini-helium"]["wire"], "gemini");
    assert_eq!(
        factory["models"]["gemini-helium"]["api"]["url"],
        "https://api.factory.ai/api/llm/g/v1"
    );
    assert_eq!(factory["models"]["muse-spark-1.2"]["attachment"], true);
    assert!(factory["models"]["muse-spark-1.2"]["modalities"]["input"]
        .as_array()
        .unwrap()
        .contains(&json!("image")));
}
