//! Repairs for stored messages: exact `NewMsgId`s recovered from the edge, and appmsg kinds
//! recomputed from the appmsg's own `<type>`.
//!
//! Message keys never change here. They carry the rounded id the edge produced before
//! 2026-10-28 and stay opaque identifiers that attachments, transcripts and identity rows join on.

use super::{ApiError, SharedState};
use axum::{extract::State, Json};
use gewe_skill_core::{classify_appmsg_content, ids::legacy_id_string};
use gewe_skill_types::NormalizedMessage;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};
use std::collections::BTreeMap;

const APPMSG_KINDS: &str =
    "'AppMsg', 'Link', 'File', 'FileNotice', 'ChatRecord', 'MiniProgram', 'Quote'";

fn default_dry_run() -> bool {
    true
}

fn page_limit(limit: Option<i64>, default: i64) -> i64 {
    limit.unwrap_or(default).clamp(1, 5000)
}

#[derive(Deserialize)]
pub(super) struct ReclassifyRequest {
    #[serde(default = "default_dry_run")]
    dry_run: bool,
    #[serde(default)]
    after_id: i64,
    limit: Option<i64>,
}

/// One page of `msg_type` 49 messages: appmsg type and kind recomputed from the appmsg's own
/// `<type>`, the `kind` column and `message_json` updated unless `dry_run`.
pub(super) async fn reclassify_appmsg(
    State(state): State<SharedState>,
    Json(request): Json<ReclassifyRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(reclassify_page(&state.db, &request).await?))
}

async fn reclassify_page(db: &SqlitePool, request: &ReclassifyRequest) -> Result<Value, ApiError> {
    let rows = sqlx::query(&format!(
        "SELECT id, message_json FROM messages WHERE id > ? AND kind IN ({APPMSG_KINDS}) ORDER BY id LIMIT ?"
    ))
    .bind(request.after_id)
    .bind(page_limit(request.limit, 2000))
    .fetch_all(db)
    .await?;
    let mut transitions = BTreeMap::<String, u64>::new();
    let mut samples = Vec::new();
    let mut changed = 0_u64;
    let mut concurrent_updates = 0_u64;
    let mut next_after_id = request.after_id;
    let mut tx = db.begin().await?;
    for row in &rows {
        let id: i64 = row.get("id");
        next_after_id = id;
        let original: &str = row.get("message_json");
        let Ok(mut message) = serde_json::from_str::<NormalizedMessage>(original) else {
            continue;
        };
        if message.msg_type != Some(49) {
            continue;
        }
        let Some(content) = message
            .raw_content
            .as_deref()
            .or(message.content_xml.as_deref())
        else {
            continue;
        };
        let (appmsg_type, kind) = classify_appmsg_content(content);
        if appmsg_type == message.appmsg_type && kind == message.kind {
            continue;
        }
        let transition = format!(
            "{:?}/{} -> {kind:?}/{}",
            message.kind,
            type_label(message.appmsg_type),
            type_label(appmsg_type)
        );
        if samples.len() < 20 {
            samples.push(
                json!({ "id": id, "message_key": message.message_key, "change": transition }),
            );
        }
        *transitions.entry(transition).or_default() += 1;
        message.appmsg_type = appmsg_type;
        message.kind = kind;
        if !request.dry_run {
            let updated = sqlx::query(
                "UPDATE messages SET kind = ?, message_json = ? WHERE id = ? AND message_json = ?",
            )
            .bind(format!("{:?}", message.kind))
            .bind(serde_json::to_string(&message)?)
            .bind(id)
            .bind(original)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                concurrent_updates += 1;
                continue;
            }
        }
        changed += 1;
    }
    if request.dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(json!({
        "ok": true,
        "dry_run": request.dry_run,
        "scanned": rows.len(),
        "changed": changed,
        "concurrent_updates": concurrent_updates,
        "changes": transitions,
        "samples": samples,
        "next_after_id": next_after_id,
    }))
}

fn type_label(value: Option<i64>) -> String {
    value.map_or_else(|| "-".to_string(), |value| value.to_string())
}

#[derive(Deserialize)]
pub(super) struct CandidateRequest {
    #[serde(default)]
    after_id: i64,
    /// Oldest `received_at` to consider; the edge keeps callback text for 30 days.
    since: String,
    limit: Option<i64>,
}

/// Messages since `since` whose `new_msg_id` is not known to be exact.
pub(super) async fn exact_id_candidates(
    State(state): State<SharedState>,
    Json(request): Json<CandidateRequest>,
) -> Result<Json<Value>, ApiError> {
    let mut after_id = request.after_id;
    if after_id == 0 {
        // Start at the window instead of walking every older row.
        let first: Option<i64> =
            sqlx::query_scalar("SELECT MIN(id) FROM messages WHERE received_at >= ?")
                .bind(&request.since)
                .fetch_one(&state.db)
                .await?;
        after_id = first.map_or(i64::MAX - 1, |id| id - 1);
    }
    let rows = sqlx::query(
        "SELECT id, message_key, message_json FROM messages WHERE id > ? AND received_at >= ? ORDER BY id LIMIT ?",
    )
    .bind(after_id)
    .bind(&request.since)
    .bind(page_limit(request.limit, 500))
    .fetch_all(&state.db)
    .await?;
    let mut items = Vec::new();
    let mut next_after_id = after_id;
    for row in &rows {
        next_after_id = row.get("id");
        let key: String = row.get("message_key");
        if !(key.starts_with("v1:") || key.starts_with("v2:")) {
            continue;
        }
        let Ok(message) = serde_json::from_str::<NormalizedMessage>(row.get("message_json")) else {
            continue;
        };
        if message.new_msg_id_exact || message.new_msg_id.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        items.push(json!({ "message_key": key, "new_msg_id": message.new_msg_id }));
    }
    Ok(Json(json!({
        "ok": true,
        "scanned": rows.len(),
        "items": items,
        "next_after_id": next_after_id,
    })))
}

#[derive(Deserialize)]
pub(super) struct ExactIdItem {
    message_key: String,
    new_msg_id: Option<String>,
    msg_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ExactIdRequest {
    #[serde(default = "default_dry_run")]
    dry_run: bool,
    items: Vec<ExactIdItem>,
}

/// Store exact ids read from the edge. An id is only accepted when it rounds to what the message
/// already holds, so a wrong row can never be overwritten.
pub(super) async fn apply_exact_ids(
    State(state): State<SharedState>,
    Json(request): Json<ExactIdRequest>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(apply_exact_ids_impl(&state.db, request).await?))
}

async fn apply_exact_ids_impl(db: &SqlitePool, request: ExactIdRequest) -> Result<Value, ApiError> {
    let mut counts = BTreeMap::<&str, u64>::new();
    let mut tx = db.begin().await?;
    for item in request.items {
        let outcome = apply_one(&mut tx, &item, request.dry_run).await?;
        *counts.entry(outcome).or_default() += 1;
    }
    if request.dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(json!({ "ok": true, "dry_run": request.dry_run, "counts": counts }))
}

fn digits(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|id| {
        !id.is_empty()
            && id
                .trim_start_matches('-')
                .chars()
                .all(|c| c.is_ascii_digit())
    })
}

async fn apply_one(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    item: &ExactIdItem,
    dry_run: bool,
) -> Result<&'static str, ApiError> {
    let Some(exact) = digits(item.new_msg_id.as_deref()) else {
        return Ok("no_exact_id");
    };
    let Some(row) = sqlx::query("SELECT id, message_json FROM messages WHERE message_key = ?")
        .bind(&item.message_key)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok("not_found");
    };
    let id: i64 = row.get("id");
    let original: String = row.get("message_json");
    let mut message: NormalizedMessage = serde_json::from_str(&original)?;
    if message.new_msg_id_exact {
        return Ok("already_exact");
    }
    let stored = message.new_msg_id.as_deref().unwrap_or_default();
    if legacy_id_string(exact) != legacy_id_string(stored) {
        return Ok("mismatched");
    }
    message.new_msg_id = Some(exact.to_string());
    if let Some(msg_id) = digits(item.msg_id.as_deref()) {
        let stored_msg_id = message.msg_id.as_deref().unwrap_or_default();
        if stored_msg_id.is_empty() || legacy_id_string(msg_id) == legacy_id_string(stored_msg_id) {
            message.msg_id = Some(msg_id.to_string());
        }
    }
    message.new_msg_id_exact = true;
    if dry_run {
        return Ok("updated");
    }
    let result =
        sqlx::query("UPDATE messages SET message_json = ? WHERE id = ? AND message_json = ?")
            .bind(serde_json::to_string(&message)?)
            .bind(id)
            .bind(&original)
            .execute(&mut **tx)
            .await?;
    Ok(if result.rows_affected() == 1 {
        "updated"
    } else {
        "concurrent_update"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{init_db, insert_message};
    use gewe_skill_core::normalize_callback;
    use gewe_skill_types::NormalizedKind;

    /// Kind names as the `kind` column stores them.
    fn kind_column(kind: &NormalizedKind) -> String {
        format!("{kind:?}")
    }

    async fn db() -> SqlitePool {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        init_db(&db).await.unwrap();
        db
    }

    fn rounded_message(new_msg_id: &str, content: &str, kind: NormalizedKind) -> NormalizedMessage {
        let body = json!({
            "Appid": "wx_test_app",
            "Wxid": "wxid_account",
            "TypeName": "AddMsg",
            "Data": {
                "MsgId": 1_700_000_001,
                "NewMsgId": serde_json::from_str::<Value>(new_msg_id).unwrap(),
                "MsgType": 49,
                "FromUserName": { "string": "12345@chatroom" },
                "ToUserName": { "string": "wxid_account" },
                "Content": { "string": content },
                "CreateTime": 1_770_000_000
            }
        });
        let mut message = normalize_callback(&body, "2026-10-20T00:00:00.000Z")
            .unwrap()
            .message;
        // Rows written before the fix: the old regex took the first <type>.
        message.kind = kind;
        message.appmsg_type = Some(1);
        message
    }

    async fn stored(db: &SqlitePool, key: &str) -> (String, NormalizedMessage) {
        let row = sqlx::query("SELECT kind, message_json FROM messages WHERE message_key = ?")
            .bind(key)
            .fetch_one(db)
            .await
            .unwrap();
        (
            row.get("kind"),
            serde_json::from_str(row.get("message_json")).unwrap(),
        )
    }

    const IOS_QUOTE: &str = "wxid_sender:\n<msg><appmsg><title>好</title><refermsg><type>1</type><svrid>1</svrid></refermsg><type>57</type></appmsg></msg>";

    #[tokio::test]
    async fn reclassify_fixes_kinds_only_on_apply() {
        let db = db().await;
        let message = rounded_message("7203458012345725000", IOS_QUOTE, NormalizedKind::AppMsg);
        let key = message.message_key.clone();
        let mut tx = db.begin().await.unwrap();
        insert_message(&mut tx, &message).await.unwrap();
        tx.commit().await.unwrap();

        let dry = ReclassifyRequest {
            dry_run: true,
            after_id: 0,
            limit: None,
        };
        let report = reclassify_page(&db, &dry).await.unwrap();
        assert_eq!(report["changed"], 1);
        assert_eq!(report["changes"]["AppMsg/1 -> Quote/57"], 1);
        assert_eq!(stored(&db, &key).await.0, "AppMsg");

        let apply = ReclassifyRequest {
            dry_run: false,
            after_id: 0,
            limit: None,
        };
        reclassify_page(&db, &apply).await.unwrap();
        let (kind, message) = stored(&db, &key).await;
        assert_eq!(kind, kind_column(&NormalizedKind::Quote));
        assert_eq!(message.kind, NormalizedKind::Quote);
        assert_eq!(message.appmsg_type, Some(57));
        assert_eq!(reclassify_page(&db, &apply).await.unwrap()["changed"], 0);
    }

    #[tokio::test]
    async fn exact_ids_only_replace_matching_rounded_values() {
        let db = db().await;
        let message = rounded_message("7203458012345725000", IOS_QUOTE, NormalizedKind::Quote);
        let key = message.message_key.clone();
        assert_eq!(key, "v1:wx_test_app:7203458012345725000");
        assert!(!message.new_msg_id_exact);
        let mut tx = db.begin().await.unwrap();
        insert_message(&mut tx, &message).await.unwrap();
        tx.commit().await.unwrap();

        let item = |id: &str| ExactIdItem {
            message_key: key.clone(),
            new_msg_id: Some(id.to_string()),
            msg_id: Some("1700000001".to_string()),
        };
        let wrong = ExactIdRequest {
            dry_run: false,
            items: vec![item("7203458012345726409")],
        };
        assert_eq!(
            apply_exact_ids_impl(&db, wrong).await.unwrap()["counts"]["mismatched"],
            1
        );
        let dry = ExactIdRequest {
            dry_run: true,
            items: vec![item("7203458012345725409")],
        };
        assert_eq!(
            apply_exact_ids_impl(&db, dry).await.unwrap()["counts"]["updated"],
            1
        );
        assert!(!stored(&db, &key).await.1.new_msg_id_exact);

        let apply = ExactIdRequest {
            dry_run: false,
            items: vec![
                item("7203458012345725409"),
                ExactIdItem {
                    message_key: "v1:wx_test_app:404".into(),
                    new_msg_id: Some("404".into()),
                    msg_id: None,
                },
            ],
        };
        let report = apply_exact_ids_impl(&db, apply).await.unwrap();
        assert_eq!(report["counts"]["updated"], 1);
        assert_eq!(report["counts"]["not_found"], 1);
        let (_, message) = stored(&db, &key).await;
        assert_eq!(message.new_msg_id.as_deref(), Some("7203458012345725409"));
        assert!(message.new_msg_id_exact);
        assert_eq!(message.message_key, key);
        let again = ExactIdRequest {
            dry_run: false,
            items: vec![item("7203458012345725409")],
        };
        assert_eq!(
            apply_exact_ids_impl(&db, again).await.unwrap()["counts"]["already_exact"],
            1
        );
    }
}
