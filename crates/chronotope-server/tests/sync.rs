//! 会話履歴の同期。HTTP のルートを通す（通信だけ省く）ので、応答の形も本物と同じ。

use chronotope_core::model::Principal;
use chronotope_engine::{KbConfig, KnowledgeBase, WriteRequest};
use chronotope_server::http::{Shared, router};
use chronotope_server::sync::{Peer, PeerError, Side, SyncState, sync};
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

struct Node {
    kb: Shared,
    owner: &'static str,
    /// 受け付ける呼び出しの残り。0 になると、つながらない相手になる。
    calls: AtomicUsize,
}

impl Node {
    fn new(owner: &'static str) -> Self {
        let kb = KnowledgeBase::in_memory(KbConfig::default());
        Node { kb: Arc::new(RwLock::new(kb)), owner, calls: AtomicUsize::new(usize::MAX) }
    }

    fn write(&self, body: Value) -> Value {
        let req: WriteRequest = serde_json::from_value(body).unwrap();
        self.kb.write().write(&Principal::delegated("agent", self.owner), req).unwrap()
    }

    fn record(&self, conversation: &str, sequences: std::ops::RangeInclusive<u64>) {
        let events: Vec<Value> = sequences.map(|n| event(&format!("{conversation}-{n}"), conversation, n, &format!("発言 {n}"))).collect();
        for events in events.chunks(500) {
            self.write(json!({ "op": "record_events", "events": events }));
        }
    }

    /// 記録したイベントを、記録時刻などの KB ごとに違う項目を除いて、ID の順に返す。
    fn events(&self) -> Vec<Value> {
        let kb = self.kb.read();
        let mut ids: Vec<String> = kb.history().iter().filter(|e| e.owner == self.owner).map(|e| e.event_id.clone()).collect();
        ids.sort();
        let mut out = vec![];
        while !ids.is_empty() {
            let q = json!({ "op": "history_export", "budget_ms": 5000, "events": ids });
            let r = kb.query_json(&Principal::delegated("agent", self.owner), &q.to_string()).unwrap().results;
            out.extend(r["events"].as_array().unwrap().iter().cloned());
            ids.drain(..r["next"].as_u64().map_or(ids.len(), |n| n as usize));
        }
        out
    }
}

impl Peer for Node {
    async fn call(&self, path: &'static str, body: Value) -> Result<Value, PeerError> {
        let left = self.calls.load(Ordering::SeqCst);
        self.calls.store(left.saturating_sub(1), Ordering::SeqCst);
        if left == 0 {
            return Err(PeerError { status: None, message: "offline".into() });
        }
        let request = axum::http::Request::post(format!("/v1/{path}"))
            .header("x-chronotope-principal", "agent")
            .header("x-chronotope-on-behalf-of", self.owner)
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = router(self.kb.clone(), 64 * 1024 * 1024).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if status.is_success() { Ok(body) } else { Err(PeerError { status: Some(status.as_u16()), message: body["error"]["code"].to_string() }) }
    }
}

fn event(id: &str, conversation: &str, sequence: u64, content: &str) -> Value {
    json!({ "event_id": id, "conversation": conversation, "sequence": sequence, "kind": "message", "origin": "human", "content": content })
}

#[tokio::test]
async fn both_sides_end_up_with_the_same_events_and_nothing_is_sent_twice() {
    let (phone, server) = (Node::new("alice"), Node::new("alice"));
    // すべての項目・改行や前後の空白・バイナリが、そのまま渡る。
    phone.write(json!({ "op": "record_events", "events": [
        { "event_id": "full", "conversation": "p", "turn": "t1", "sequence": 1, "kind": "tool_result", "origin": "tool", "api_role": "tool",
          "speaker": "echo", "received_at": "2026-09-27T10:00:00.123+09:00", "response_id": "r1", "call_id": "c1", "parent_event": "x", "status": "error",
          "supersedes": "y", "derived_from": ["z"], "metadata": { "n": 1.5, "nested": { "a": [null, true] } },
          "content": "  原文🙏\r\n\t ", "conversation_title": "電話の会話" },
        { "event_id": "binary", "conversation": "p", "sequence": 2, "kind": "attachment", "origin": "human", "media_type": "image/png", "content_base64": "/wD+gA==" },
    ] }));
    phone.record("p2", 1..=3);
    server.record("s", 1..=2500);

    let mut state = SyncState::default();
    let report = sync(&phone, &server, &mut state, |_, _| {}).await.unwrap();
    assert_eq!((report.pulled, report.pushed, report.skipped.len()), (2500, 5, 0));
    assert_eq!(phone.events().len(), 2505);
    assert_eq!(phone.events(), server.events());
    let full = server.events().into_iter().find(|e| e["event_id"] == "full").unwrap();
    assert_eq!((&full["content"], &full["received_at"]), (&json!("  原文🙏\r\n\t "), &json!("2026-09-27T01:00:00.123Z")));
    assert_eq!(full["conversation_title"], "電話の会話");

    // 変化が無ければ何も送らず、進んだ位置も変わらない。
    let revisions = (phone.kb.read().store().head_seq, server.kb.read().store().head_seq);
    sync(&phone, &server, &mut state, |_, _| {}).await.unwrap();
    let settled = state.clone();
    let report = sync(&phone, &server, &mut state, |_, _| panic!("nothing to save")).await.unwrap();
    assert_eq!((report.pulled, report.pushed), (0, 0));
    assert_eq!(state, settled);
    assert_eq!((phone.kb.read().store().head_seq, server.kb.read().store().head_seq), revisions);

    // 進んだ位置を失っても、重複せず、元の端末が同じイベントを送り直しても受け付ける。
    let report = sync(&phone, &server, &mut SyncState::default(), |_, _| {}).await.unwrap();
    assert_eq!((report.pulled, report.pushed), (0, 0));
    let again = server.write(json!({ "op": "record_events", "events": [event("p2-1", "p2", 1, "発言 1")] }));
    assert_eq!(again["events"][0]["duplicate"], true);
}

#[tokio::test]
async fn devices_catch_up_through_the_server_however_late_they_connect() {
    let (phone, pad, server) = (Node::new("alice"), Node::new("alice"), Node::new("alice"));
    let (mut phone_state, mut pad_state) = (SyncState::default(), SyncState::default());
    pad.record("pad", 1..=2);
    sync(&pad, &server, &mut pad_state, |_, _| {}).await.unwrap();
    // 電話はずっと前の時刻に記録し、パッドが同期した後でつながる。
    phone.write(json!({ "op": "record_event", "event_id": "old", "conversation": "phone", "sequence": 1, "kind": "message", "origin": "human",
        "received_at": "2020-01-01T00:00:00Z", "content": "昔の発言" }));
    sync(&phone, &server, &mut phone_state, |_, _| {}).await.unwrap();
    let report = sync(&pad, &server, &mut pad_state, |_, _| {}).await.unwrap();
    assert_eq!((report.pulled, report.pushed), (1, 0));
    assert_eq!(pad.events(), phone.events());
}

#[tokio::test]
async fn an_interrupted_sync_goes_on_from_the_saved_position() {
    let (phone, server) = (Node::new("alice"), Node::new("alice"));
    server.record("s", 1..=2500);
    // 1 ページ目（変更・原文）と、2 ページ目の変更まで。
    server.calls.store(3, Ordering::SeqCst);
    let mut saved = SyncState::default();
    let mut state = SyncState::default();
    let error = sync(&phone, &server, &mut state, |s, _| saved = s.clone()).await.unwrap_err();
    assert_eq!((error.side, error.error.message.as_str()), (Side::Remote, "offline"));
    assert!(saved.pulled.is_some());
    assert_eq!(phone.events().len(), 1000);
    server.calls.store(usize::MAX, Ordering::SeqCst);
    let report = sync(&phone, &server, &mut saved, |_, _| {}).await.unwrap();
    assert_eq!(report.pulled, 1500);
}

#[tokio::test]
async fn a_server_with_new_data_is_filled_again_from_the_start() {
    let (phone, server) = (Node::new("alice"), Node::new("alice"));
    phone.record("p", 1..=3);
    server.record("s", 1..=3);
    let mut state = SyncState::default();
    sync(&phone, &server, &mut state, |_, _| {}).await.unwrap();
    // データを作り直したサーバー。前のカーソルは、同じ位置に別のイベントがあるので使えない。
    let server = Node::new("alice");
    server.record("t", 1..=5);
    let report = sync(&phone, &server, &mut state, |_, _| {}).await.unwrap();
    assert_eq!(report.pulled, 5);
    assert_eq!(phone.events().len(), 11);
}

#[tokio::test]
async fn an_event_that_cannot_be_recorded_does_not_hold_back_the_others() {
    let (phone, server) = (Node::new("alice"), Node::new("alice"));
    phone.record("c", 1..=9);
    server
        .write(json!({ "op": "record_event", "event_id": "other", "conversation": "c", "sequence": 5, "kind": "message", "origin": "human", "content": "別" }));
    let mut state = SyncState::default();
    let report = sync(&phone, &server, &mut state, |_, _| {}).await.unwrap();
    assert_eq!((report.pulled, report.pushed), (0, 8));
    // 取り込みと送信のそれぞれで、記録順 5 がぶつかる。どちらの側にも元のイベントが残る。
    let skipped: Vec<&str> = report.skipped.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(skipped, ["other", "c-5"]);
}

#[tokio::test]
async fn only_the_callers_own_history_moves_and_encrypted_content_stays() {
    let (alice, server) = (Node::new("alice"), Node::new("alice"));
    let bob = Node { kb: server.kb.clone(), owner: "bob", calls: AtomicUsize::new(usize::MAX) };
    bob.record("b", 1..=2);
    let key = alice.write(json!({ "op": "create_key" }));
    let mut secret = event("secret", "a", 1, "鍵を破棄したら読めなくなる");
    secret["encrypt_with"] = key["key_id"].clone();
    alice.write(json!({ "op": "record_events", "events": [secret, event("plain", "a", 2, "ふつうの発言")] }));
    let report = sync(&alice, &server, &mut SyncState::default(), |_, _| {}).await.unwrap();
    assert_eq!((report.pulled, report.pushed), (0, 1));
    assert_eq!(report.skipped, [("secret".to_string(), "content is encrypted".to_string())]);
    // 委任を別の所有者として扱う相手には、何も書かない。
    let error = sync(&alice, &bob, &mut SyncState::default(), |_, _| {}).await.unwrap_err();
    assert_eq!(error.op, "history_missing");
    assert_eq!(bob.events().len(), 2);
    assert_eq!(alice.events().len(), 1);
}
