use super::*;
use crate::subscriptions::tests::{context, https_wire_fixture};
use aipass_proxy::{SubscriptionCodec, SubscriptionResponse};
use aipass_proxy_conversion::{
    providers::connect::{bytes, field_int, field_text, fields, frame, string, uint, Field},
    BuiltinConversionPlugin, ConversionPlugin, ProxyProtocol as P,
};

const MODEL: &str = "gemini-3-fixture";
const SIGNATURE: &str = "synthetic-signed-step";
fn tool_reply() -> Vec<u8> {
    let call = |id, name, args| {
        frame(
            0,
            &bytes(
                6,
                &[string(1, id), string(2, name), string(3, args)].concat(),
            ),
        )
    };
    [
        frame(0, &string(3, "Looking up")),
        call("native-a", "first", "{\"v\":1}"),
        call("native-b", "second", "{}"),
        frame(0, &string(10, "synthetic-")),
        frame(0, &string(10, "signed-step")),
        frame(0, &string(21, "gemini")),
        frame(0, &bytes(7, &[uint(2, 12), uint(3, 6)].concat())),
        frame(0, &uint(5, 10)),
        frame(2, b"{}"),
    ]
    .concat()
}
async fn run(
    history: &History,
    owner: Uuid,
    body: Value,
    reply: Vec<u8>,
) -> (Vec<u8>, tokio::task::JoinHandle<Vec<u8>>, bool) {
    let (client, url, server) = https_wire_fixture(reply).await;
    let (mut c, input, mut output) = context(client);
    c.provider = "devin".into();
    c.auth["metadata"] = json!({"server":url});
    c.history_owner = Some(owner);
    c.session_binding = crate::subscriptions::binding::for_account("fixture-marker", None);
    c.devin_history = Some(history.clone());
    let worker = tokio::spawn(async move {
        super::super::generate(&mut c, &json!({"devin_families":[]}), body).await
    });
    let mut wire = Vec::new();
    let mut rejected = false;
    while let Some(event) = output.recv().await {
        if event["type"] == "data" {
            wire.extend(STANDARD.decode(event["value"].as_str().unwrap()).unwrap());
        }
        if event["type"] == "devin_history_rejected" {
            rejected = true;
        }
        if let Some(id) = event.get("id") {
            input
                .send(json!({"type":"ack","id":id,"ok":true}))
                .await
                .unwrap();
        }
    }
    worker.await.unwrap().unwrap();
    (wire, server, rejected)
}
#[tokio::test]
async fn signed_parallel_turn_crosses_three_protocols_and_only_returns_to_its_issuer() {
    let owner = Uuid::new_v4();
    let history = History::default();
    let codec = SubscriptionCodec::default();
    let start = json!({"model":MODEL,"messages":[{"role":"user","content":"inspect"}]});
    let (out, server, rejected) = run(&history, owner, start, tool_reply()).await;
    assert!(!rejected);
    server.await.unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(!text.contains(SIGNATURE) && !text.contains("native-a"));
    let response = SubscriptionResponse::upstream(
        hyper::StatusCode::OK,
        Default::default(),
        Box::pin(futures_util::stream::once(async move {
            Ok(bytes::Bytes::from(out))
        })),
    );
    let mut normalized = codec
        .normalize(response, "chat", owner, false)
        .await
        .unwrap();
    let chunk = normalized.body.next().await.unwrap().unwrap();
    let assistant =
        serde_json::from_slice::<Value>(&chunk).unwrap()["choices"][0]["message"].clone();
    let a = &assistant["tool_calls"][0]["id"];
    let b = &assistant["tool_calls"][1]["id"];
    assert_ne!(a, b);
    let next = json!({"model":MODEL,"messages":[{"role":"user","content":"inspect"},assistant,
        {"role":"tool","tool_call_id":b,"content":"second result"},{"role":"tool","tool_call_id":a,"content":"first result"}]});
    for protocol in [
        P::OpenAiChatCompletions,
        P::AnthropicMessages,
        P::OpenAiResponses,
    ] {
        let client = BuiltinConversionPlugin
            .convert_request(P::OpenAiChatCompletions, protocol, next.clone())
            .unwrap();
        assert_eq!(history.owner(&client, &[]).unwrap(), Some(owner));
        let prepared = codec
            .prepare_protocol("chat", protocol, client, owner)
            .unwrap();
        let reply = [
            frame(0, &string(3, "done")),
            frame(0, &bytes(7, &[uint(2, 8), uint(3, 2)].concat())),
            frame(0, &uint(5, 1)),
            frame(2, b"{}"),
        ]
        .concat();
        let (_, server, rejected) = run(&history, owner, prepared, reply).await;
        assert!(!rejected);
        let request = server.await.unwrap();
        let start = request.windows(4).position(|v| v == b"\r\n\r\n").unwrap() + 4;
        let payload = fields(&request[start + 5..]).unwrap();
        let turns: Vec<_> = payload
            .iter()
            .filter_map(|(field, v)| match (field, v) {
                (3, Field::Bytes(data)) => Some(fields(data).unwrap()),
                _ => None,
            })
            .collect();
        let signed = turns.iter().find(|t| field_int(t, 2) == 2).unwrap();
        assert_eq!(field_text(signed, 12), SIGNATURE);
        assert_eq!(field_text(signed, 18), "gemini");
        assert_eq!(field_text(signed, 22), MODEL);
        assert_eq!(
            turns
                .iter()
                .filter(|t| field_int(t, 2) == 4)
                .map(|t| field_text(t, 7))
                .collect::<Vec<_>>(),
            ["native-b", "native-a"]
        );
    }
    let binding = crate::subscriptions::binding::for_account("fixture-marker", None);
    for (who, scope, session, model) in [
        (Uuid::new_v4(), binding.as_str(), "test-session", MODEL),
        (owner, "changed-login", "test-session", MODEL),
        (owner, binding.as_str(), "another-session", MODEL),
        (owner, binding.as_str(), "test-session", "new-model"),
    ] {
        assert!(history
            .restore(&mut next.clone(), who, scope, session, model)
            .is_err());
    }
    let mut changed = next.clone();
    let mut incomplete = next.clone();
    incomplete["messages"].as_array_mut().unwrap().pop();
    assert!(history
        .restore(&mut incomplete, owner, &binding, "test-session", MODEL)
        .is_err());
    let mut duplicated = next.clone();
    duplicated["messages"]
        .as_array_mut()
        .unwrap()
        .extend(next["messages"].as_array().unwrap()[1..].iter().cloned());
    assert!(history
        .restore(&mut duplicated, owner, &binding, "test-session", MODEL)
        .is_err());
    changed["messages"][1]["tool_calls"][0]["function"]["arguments"] = json!("{\"v\":2}");
    let (_, mut server, rejected) = run(&history, owner, changed, tool_reply()).await;
    assert!(rejected);
    assert!(tokio::time::timeout(Duration::from_millis(40), &mut server)
        .await
        .is_err());
    server.abort();
    history.retain_targets(&HashSet::new());
    assert!(history.owner(&next, &[]).is_err());
}

#[test]
fn late_completion_does_not_restore_a_revoked_or_aborted_run() {
    use aipass_proxy_conversion::providers::devin::DevinStream;
    let history = History::default();
    let owner = Uuid::new_v4();
    let ticket = history.begin(owner, "scope", "session", MODEL).unwrap();
    let mut stream = DevinStream::new(MODEL, "reply");
    stream.capture_turn(ticket.id, move |turn| ticket.complete(turn));
    stream.push(&tool_reply()).unwrap();
    history.retain_targets(&HashSet::new());
    assert!(stream.finish().is_err());
    drop(history.begin(owner, "scope", "session", MODEL).unwrap());
    assert!(history.0.lock().unwrap().is_empty());
}
