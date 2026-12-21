//! 2 つの chronotope の間で、1 人の所有者の会話履歴を同期する。
//!
//! アプリの中で動かす chronotope（内蔵）とサーバーに、オフラインの間も別々に記録し、つながったときに
//! 互いの分を取り込む使い方を想定している。会話のイベントは追記だけで、ID は記録する側が決めるので、
//! 両方向に足りない分を `record_events` で送れば同じ内容になる。会話履歴以外（主張・記事など）は、
//! ID を記録先が決めるため同期しない。
//!
//! 通信の仕方と主体（誰の履歴か）は [`Peer`] の実装が決める。両側とも同じ所有者として答えることを確かめてから送る。

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::future::Future;

const PAGE: usize = 1000;
const BUDGET_MS: u64 = 2000;

/// chronotope の Agent API を呼べる相手。
pub trait Peer: Sync {
    /// `body` を `/v1/{path}` に POST し、応答の JSON を返す。
    fn call(&self, path: &'static str, body: Json) -> impl Future<Output = Result<Json, PeerError>> + Send;
}

/// 呼び出しの失敗。`status` は相手が答えたときの HTTP ステータス。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerError {
    pub status: Option<u16>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

/// どちら側の、どの操作が失敗したか。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncError {
    pub side: Side,
    pub op: &'static str,
    pub error: PeerError,
}

impl SyncError {
    /// 相手が同期の操作を知らない、古い chronotope か。
    pub fn is_unsupported(&self) -> bool {
        self.op == "history_changes" && self.error.status == Some(400)
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = match self.side {
            Side::Local => "local",
            Side::Remote => "remote",
        };
        write!(f, "{} on the {side} chronotope failed: {}", self.op, self.error.message)
    }
}

impl std::error::Error for SyncError {}

/// どこまで送ったか。相手と所有者の組ごとに保存し、次の [`sync`] に渡す。
/// 失っても、最初から照合し直すだけで重複はしない。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncState {
    /// remote から取り込んだ位置（remote の `history_changes` のカーソル）。
    pub pulled: Option<String>,
    /// remote へ送った位置（local の `history_changes` のカーソル）。
    pub pushed: Option<String>,
}

/// 同期で動いたイベントの数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub pulled: usize,
    pub pushed: usize,
    /// 送れなかったイベントと理由（暗号化されている、相手の同じ記録順に別のイベントがある、など）。
    /// 元の側には残り、次の同期では送り直さない。
    pub skipped: Vec<(String, String)>,
}

/// 向きごとの、送る側と受け取る側。
struct Transfer<'a, F, T> {
    from: &'a F,
    from_side: Side,
    to: &'a T,
    to_side: Side,
}

/// `remote` の新しいイベントを `local` に取り込み、`local` の新しいイベントを `remote` へ送る。
///
/// `save` はページごとに、進んだ位置とそこまでの結果で呼ばれるので、位置を保存する。途中で失敗しても、次は続きから
/// 再開できる。失敗すると結果は返らず、飛ばしたイベントは次も送り直さないので、[`SyncReport::skipped`] も `save` で受け取る。
pub async fn sync<L: Peer, R: Peer>(
    local: &L,
    remote: &R,
    state: &mut SyncState,
    mut save: impl FnMut(&SyncState, &SyncReport) + Send,
) -> Result<SyncReport, SyncError> {
    let mut report = SyncReport::default();
    let pull = Transfer { from: remote, from_side: Side::Remote, to: local, to_side: Side::Local };
    loop {
        let (cursor, more) = pull.page(state.pulled.as_deref(), &mut report.pulled, &mut report.skipped).await?;
        if state.pulled != cursor {
            state.pulled = cursor;
            save(state, &report);
        }
        if !more {
            break;
        }
    }
    let push = Transfer { from: local, from_side: Side::Local, to: remote, to_side: Side::Remote };
    loop {
        let (cursor, more) = push.page(state.pushed.as_deref(), &mut report.pushed, &mut report.skipped).await?;
        if state.pushed != cursor {
            state.pushed = cursor;
            save(state, &report);
        }
        if !more {
            break;
        }
    }
    Ok(report)
}

impl<F: Peer, T: Peer> Transfer<'_, F, T> {
    /// `cursor` の次の 1 ページを送り、進んだ位置と、続きがあるかを返す。
    async fn page(&self, cursor: Option<&str>, moved: &mut usize, skipped: &mut Vec<(String, String)>) -> Result<(Option<String>, bool), SyncError> {
        let page = query(self.from, self.from_side, "history_changes", json!({ "cursor": cursor, "limit": PAGE })).await?;
        let mut events = strings(&page["events"]);
        if !events.is_empty() {
            let answer = query(self.to, self.to_side, "history_missing", json!({ "events": events })).await?;
            if answer["owner"] != page["owner"] {
                // 委任を無視する相手などに、別の所有者の履歴として記録しない。
                let message = format!("it answers for {}, not {}", answer["owner"], page["owner"]);
                return Err(SyncError { side: self.to_side, op: "history_missing", error: PeerError { status: None, message } });
            }
            events = strings(&answer["missing"]);
        }
        while !events.is_empty() {
            let part = query(self.from, self.from_side, "history_export", json!({ "events": events })).await?;
            for w in part["withheld"].as_array().into_iter().flatten() {
                skipped.push((text(&w["event_id"]), text(&w["reason"])));
            }
            *moved += self.record(part["events"].as_array().cloned().unwrap_or_default(), skipped).await?;
            match part["next"].as_u64().map(|n| n as usize) {
                Some(next) if (1..=events.len()).contains(&next) => drop(events.drain(..next)),
                _ => break,
            }
        }
        let next = page["cursor"].as_str().map(str::to_string);
        // 続きがあると言いながら進まない相手と、同じやり取りを繰り返さない。
        let more = page["has_more"] == true && next.as_deref() != cursor;
        Ok((next, more))
    }

    /// `events` を記録する。まとめて拒否されたら半分ずつに分け、原因のイベントだけを飛ばす。
    async fn record(&self, events: Vec<Json>, skipped: &mut Vec<(String, String)>) -> Result<usize, SyncError> {
        let mut recorded = 0;
        let mut batches = vec![events];
        while let Some(mut batch) = batches.pop() {
            if batch.is_empty() {
                continue;
            }
            match self.to.call("write", json!({ "op": "record_events", "events": batch })).await {
                Ok(reply) if reply["events"].as_array().is_some_and(|acks| acks.len() == batch.len()) => recorded += batch.len(),
                Ok(_) => {
                    let error = PeerError { status: None, message: "the reply does not acknowledge every event".into() };
                    return Err(SyncError { side: self.to_side, op: "record_events", error });
                }
                Err(error) if matches!(error.status, Some(400 | 409 | 413)) => {
                    if batch.len() == 1 {
                        skipped.push((text(&batch[0]["event_id"]), error.message));
                    } else {
                        let rest = batch.split_off(batch.len() / 2);
                        batches.push(rest);
                        batches.push(batch);
                    }
                }
                Err(error) => return Err(SyncError { side: self.to_side, op: "record_events", error }),
            }
        }
        Ok(recorded)
    }
}

async fn query<P: Peer>(peer: &P, side: Side, op: &'static str, mut body: Json) -> Result<Json, SyncError> {
    body["op"] = json!(op);
    body["budget_ms"] = json!(BUDGET_MS);
    let mut reply = peer.call("query", body).await.map_err(|error| SyncError { side, op, error })?;
    let results = reply["results"].take();
    if !results["owner"].is_string() {
        let error = PeerError { status: None, message: "the reply is not that of chronotope".into() };
        return Err(SyncError { side, op, error });
    }
    Ok(results)
}

fn strings(v: &Json) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Json::as_str).map(str::to_string).collect()
}

fn text(v: &Json) -> String {
    v.as_str().unwrap_or_default().to_string()
}
