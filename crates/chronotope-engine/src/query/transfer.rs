//! 別の KnowledgeBase と会話履歴を同期するための読み取り（`history_changes` / `history_missing` / `history_export`）。
//!
//! - `history_changes` は、この KB に記録された順（受信時刻ではない）にイベント ID を返す。オフラインだった端末が
//!   古い時刻のイベントを後から記録しても、カーソルより後に現れるので取りこぼさない。
//! - `history_missing` で相手に無いイベントだけに絞り、`history_export` で `record_events` にそのまま渡せる形を取り出す。
//!
//! 対象は呼び出し元（委任されていれば委任元）の履歴だけで、ほかの所有者は指定できない。

use super::QCtx;
use super::history::{event_content, visible};
use crate::history::Unindexed;
use base64::Engine as _;
use chronotope_core::model::*;
use chronotope_core::*;
use serde_json::{Value as Json, json};

const MAX_CHANGES: usize = 5000;
/// 1 回の `history_export` で返す原文の合計の目安。1 件目は、超えていても返す。
const MAX_EXPORT_BYTES: usize = 4 * 1024 * 1024;

/// `<記録位置>:<取得 ID>`。取得 ID は、データを作り直した KB で古いカーソルが別の位置を指すのを見分けるため。
fn cursor(ctx: &QCtx, doc: u32) -> Option<String> {
    ctx.kb.history.get(doc).map(|ev| format!("{doc}:{}", ev.acquisition))
}

/// カーソルの次に読む位置。この KB のカーソルでなければ None。
fn after(ctx: &QCtx, c: &str) -> Option<u32> {
    let doc = c.split(':').next()?.parse::<u32>().ok()?;
    (cursor(ctx, doc)? == c).then_some(doc + 1)
}

/// `cursor` より後に記録されたイベントの ID。カーソルがこの KB のものでなければ、先頭から返して `reset` を立てる。
pub(super) fn changes(ctx: &QCtx, given: Option<&str>, limit: usize) -> Json {
    let h = &ctx.kb.history;
    let owner = ctx.principal.owner_id();
    let limit = limit.clamp(1, MAX_CHANGES);
    let begin = given.and_then(|c| after(ctx, c));
    let reset = given.is_some() && begin.is_none();
    let mut docs = h.owner_docs(owner);
    docs.remove_range(..begin.unwrap_or(0));
    let mut events = vec![];
    let mut last = None;
    for doc in docs.iter().take(limit) {
        last = Some(doc);
        if let Some(ev) = h.get(doc).filter(|e| visible(ctx, e)) {
            events.push(ev.event_id.clone());
        }
    }
    let next = last.and_then(|d| cursor(ctx, d)).or_else(|| given.filter(|_| !reset).map(str::to_string));
    json!({ "owner": owner, "events": events, "cursor": next, "has_more": docs.len() > limit as u64, "reset": reset })
}

fn check_ids(events: &[String]) -> Result<()> {
    if events.len() > MAX_CHANGES {
        return Err(Error::invalid(format!("at most {MAX_CHANGES} events can be given at once")));
    }
    Ok(())
}

/// `events` のうち、この KB に記録されていないもの。
pub(super) fn missing(ctx: &QCtx, events: &[String]) -> Result<Json> {
    check_ids(events)?;
    let owner = ctx.principal.owner_id();
    let missing: Vec<&String> = events.iter().filter(|id| ctx.kb.history.doc(owner, id).is_none()).collect();
    Ok(json!({ "owner": owner, "missing": missing }))
}

/// `events` を先頭から、`record_events` に渡せる形で返す。大きさか時間の上限で途中までになることがあり、
/// `next` が続きの位置（すべて返せば null）。原文を渡せないイベントは `withheld` に理由とともに入れる。
///
/// 暗号化して保存した原文は渡さない。平文の写しが別の KB に残ると、鍵を破棄しても消せなくなるため。
pub(super) fn export(ctx: &QCtx, events: &[String]) -> Result<Json> {
    check_ids(events)?;
    let owner = ctx.principal.owner_id();
    let mut out = vec![];
    let mut withheld = vec![];
    let mut size = 0;
    let mut done = 0;
    for id in events {
        if done > 0 && (size >= MAX_EXPORT_BYTES || ctx.out_of_budget()) {
            break;
        }
        done += 1;
        let mut withhold = |reason: &str| withheld.push(json!({ "event_id": id, "reason": reason }));
        let Some(ev) = ctx.kb.history.event(owner, id).filter(|e| visible(ctx, e)) else {
            withhold("not found");
            continue;
        };
        let snapshot = ctx.kb.store.acquisitions.get(&ev.acquisition).and_then(|a| a.snapshot_ref.as_ref());
        if snapshot.is_some_and(|s| s.encrypted_with.is_some()) {
            withhold("content is encrypted");
            continue;
        }
        let bytes = match event_content(ctx, ev)? {
            Ok(bytes) => bytes,
            Err(why) => {
                withhold(Unindexed::as_str(why));
                continue;
            }
        };
        size += bytes.len();
        let mut j = serde_json::to_value(&ev.fields).map_err(|e| Error::Storage(e.to_string()))?;
        j["event_id"] = json!(ev.event_id);
        j["received_at"] = json!(ev.fields.received_at.map(|t| t.to_iso()));
        j["media_type"] = json!(snapshot.and_then(|s| s.media_type.as_ref()));
        match String::from_utf8(bytes) {
            Ok(text) => j["content"] = json!(text),
            Err(e) => j["content_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(e.as_bytes())),
        }
        if let Some(source) = ctx.kb.store.sources.get(&ev.source) {
            j["conversation_title"] = json!(source.title);
            // 所有者だけが見える既定の可視性は、受け取る側でも既定になる。
            if source.visibility != (Visibility::Private { owner: ev.owner.clone() }) {
                j["visibility"] = json!(source.visibility);
            }
        }
        out.push(j);
    }
    Ok(json!({ "owner": owner, "events": out, "withheld": withheld, "next": (done < events.len()).then_some(done) }))
}
