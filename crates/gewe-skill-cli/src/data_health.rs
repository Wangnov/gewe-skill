use serde_json::Value;

/// Whether anything still transcribes voice automatically. Servers that report `mode` know
/// about on-ingest ASR too; older ones only expose the background worker flag.
pub(crate) fn asr_enabled(status: &Value) -> bool {
    let asr = &status["asr_background"];
    match asr["mode"].as_str() {
        Some(mode) => mode != "raw_audio_only",
        None => asr["enabled"].as_bool().unwrap_or(true),
    }
}

/// With ASR switched off, transcript gaps are not maintenance work: drop `asr_*` issues and
/// recount, keeping how many were skipped as evidence.
fn without_asr_issues(mut voice_issues: Value) -> Value {
    let Some(issues) = voice_issues
        .get("issues")
        .and_then(Value::as_array)
        .cloned()
    else {
        return voice_issues;
    };
    let (asr, kept): (Vec<Value>, Vec<Value>) = issues.into_iter().partition(|issue| {
        issue["issue_type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("asr_"))
    });
    let mut by_issue_type = serde_json::Map::new();
    let mut by_action = serde_json::Map::new();
    for issue in &kept {
        for (map, key) in [
            (&mut by_issue_type, "issue_type"),
            (&mut by_action, "recommended_action"),
        ] {
            if let Some(name) = issue[key].as_str() {
                let count = map.get(name).and_then(Value::as_u64).unwrap_or(0) + 1;
                map.insert(name.to_string(), serde_json::json!(count));
            }
        }
    }
    voice_issues["issue_count"] = serde_json::json!(kept.len());
    voice_issues["issues"] = Value::Array(kept);
    voice_issues["by_issue_type"] = Value::Object(by_issue_type);
    voice_issues["by_recommended_action"] = Value::Object(by_action);
    voice_issues["asr_issues_skipped"] = serde_json::json!(asr.len());
    voice_issues
}

/// Original-audio completeness: the voice evidence that matters when agents transcribe locally.
fn raw_audio(status: &Value) -> Value {
    let voice = &status["voice"];
    if voice["raw_audio"].is_object() {
        return voice["raw_audio"].clone();
    }
    // Older servers: derive it from the plain counters.
    let messages = voice["messages"].as_i64().unwrap_or(0);
    let missing = voice["missing_attachments"].as_i64().unwrap_or(0);
    serde_json::json!({
        "voice_messages": messages,
        "with_audio": (messages - missing).max(0),
        "missing_audio": missing,
        "complete": missing == 0,
    })
}

pub(crate) fn maintenance_data_health_report(
    status: Value,
    attachment_queue: Option<Value>,
    voice_issues: Value,
    edge_queue_checked: bool,
    voice_limit: i64,
    edge_queue_limit: u32,
) -> Value {
    let asr_enabled = asr_enabled(&status);
    let voice_issues = if asr_enabled {
        voice_issues
    } else {
        without_asr_issues(voice_issues)
    };
    let historical_failed_transcripts = status["voice"]["failed_transcripts"].as_u64().unwrap_or(0);
    let attachment_health = attachment_queue
        .as_ref()
        .and_then(|value| value.get("queue_health"))
        .and_then(Value::as_str)
        .unwrap_or("not_checked");
    let completed_not_ingested_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["completed_not_ingested_count"]))
        .unwrap_or(0);
    let retryable_terminal_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["retryable_terminal_count"]))
        .unwrap_or(0);
    let duplicate_job_key_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["duplicate_job_key_count"]))
        .unwrap_or(0);
    let duplicate_message_key_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["duplicate_message_key_count"]))
        .unwrap_or(0);
    let active_attachment_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["active_count"]))
        .unwrap_or(0);
    let stale_active_attachment_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["stale_active_count"]))
        .unwrap_or(0);
    let stale_active_after_minutes = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["stale_active_after_minutes"]))
        .unwrap_or(0);
    let non_retryable_terminal_count = attachment_queue
        .as_ref()
        .map(|value| value_u64_at(value, &["non_retryable_terminal_count"]))
        .unwrap_or(0);
    let voice_issue_count = value_u64_at(&voice_issues, &["issue_count"]);
    let missing_attachment_count =
        value_u64_at(&voice_issues, &["by_issue_type", "missing_attachment"]);
    let retryable_missing_attachment_count =
        count_voice_issues_matching(&voice_issues, Some("missing_attachment"), Some(true), None);
    let known_unavailable_voice_attachment_count = count_voice_issues_matching(
        &voice_issues,
        Some("missing_attachment"),
        Some(false),
        Some("explain_attachment_unavailable"),
    );
    let asr_pending_count = value_u64_at(&voice_issues, &["by_issue_type", "asr_pending"]);
    let asr_failed_count = value_u64_at(&voice_issues, &["by_issue_type", "asr_failed"]);
    let retryable_asr_failed_count =
        count_voice_issues_matching(&voice_issues, Some("asr_failed"), Some(true), None);
    let known_unavailable_asr_count = count_voice_issues_matching(
        &voice_issues,
        Some("asr_failed"),
        Some(false),
        Some("explain_asr_unavailable"),
    );

    let mut next_actions = Vec::<Value>::new();

    if !edge_queue_checked {
        next_actions.push(maintenance_action(
            10,
            "inspect_edge_attachment_queue",
            vec!["maintenance", "data-health", "--with-edge-queue"],
            "edge attachment queue was not checked, so media readiness is only partially known",
            true,
        ));
    }
    if duplicate_job_key_count > 0 {
        next_actions.push(maintenance_action(
            20,
            "investigate_attachment_queue_duplicate_jobs",
            vec!["maintenance", "attachment-queue-health", "--limit", "1000"],
            "duplicate edge attachment job keys can make bulk retries unsafe",
            true,
        ));
    }
    if retryable_terminal_count > 0 {
        next_actions.push(maintenance_action(
            30,
            "retry_failed_attachment_jobs",
            vec![
                "sync",
                "attachment-retry",
                "--status",
                "failed",
                "--limit",
                "20",
            ],
            "failed edge attachment jobs may be retried deliberately before media analysis",
            true,
        ));
    }
    if stale_active_attachment_count > 0 {
        next_actions.push(maintenance_action(
            35,
            "requeue_stale_active_attachment_jobs",
            vec!["sync", "attachment-requeue"],
            "some active edge attachment jobs appear stale and should be requeued before media analysis",
            true,
        ));
    }
    if completed_not_ingested_count > 0 {
        next_actions.push(maintenance_action(
            40,
            "sync_completed_attachments",
            vec!["sync", "attachments", "--limit", "50"],
            "edge has completed attachment downloads that are not yet present in memory",
            true,
        ));
    }
    if active_attachment_count > stale_active_attachment_count {
        next_actions.push(maintenance_action(
            50,
            "wait_or_requeue_active_attachment_jobs",
            vec!["sync", "attachment-requeue"],
            "some attachment jobs are still pending, processing, or scheduled for retry",
            false,
        ));
    }
    if retryable_missing_attachment_count > 0 {
        next_actions.push(maintenance_action(
            60,
            "repair_missing_voice_attachments",
            vec!["sync", "attachment-repair", "--asset-type", "voice"],
            if asr_enabled {
                "some voice messages still do not have synced audio attachments"
            } else {
                "some voice messages do not have their original audio synced yet; ASR is off, so the raw audio is the voice evidence (voice download --message-key <key> --repair fetches one)"
            },
            true,
        ));
    }
    if retryable_asr_failed_count > 0 {
        next_actions.push(maintenance_action(
            70,
            "inspect_failed_asr",
            vec!["maintenance", "voice-issues", "--limit", "50"],
            "some ASR attempts already failed; inspect provider or decoder errors before retrying",
            true,
        ));
    }
    if asr_pending_count > 0 {
        next_actions.push(maintenance_action(
            80,
            "backfill_pending_asr",
            vec!["maintenance", "asr-backfill", "--limit", "50"],
            "some voice attachments are present but not transcribed yet",
            true,
        ));
    }
    if next_actions.is_empty() {
        next_actions.push(maintenance_action(
            100,
            "ready_for_analysis",
            vec!["query", "messages"],
            "no blocking attachment or voice transcript maintenance issue was found in this bounded check",
            false,
        ));
    }

    let blocking_action_count = next_actions
        .iter()
        .filter(|action| {
            action
                .get("blocks_analysis")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let ready_for_analysis = blocking_action_count == 0 && edge_queue_checked;
    let overall_health = if duplicate_job_key_count > 0
        || retryable_terminal_count > 0
        || stale_active_attachment_count > 0
        || retryable_asr_failed_count > 0
    {
        "needs_attention"
    } else if completed_not_ingested_count > 0 || retryable_missing_attachment_count > 0 {
        "needs_attachment_sync"
    } else if asr_pending_count > 0 {
        "needs_asr"
    } else if !edge_queue_checked {
        "partial"
    } else if non_retryable_terminal_count > 0
        || known_unavailable_voice_attachment_count > 0
        || known_unavailable_asr_count > 0
    {
        "ready_with_known_gaps"
    } else {
        "healthy"
    };

    serde_json::json!({
        "ok": true,
        "query_mode": "maintenance_data_health",
        "overall_health": overall_health,
        "ready_for_analysis": ready_for_analysis,
        "confidence": if edge_queue_checked { "high" } else { "partial" },
        "limits": {
            "voice_limit": voice_limit,
            "edge_queue_limit": edge_queue_limit,
        },
        "summary": {
            "asr_enabled": asr_enabled,
            "asr_mode": status["asr_background"]["mode"].as_str().unwrap_or(if asr_enabled { "background_asr" } else { "raw_audio_only" }),
            "voice_raw_audio": raw_audio(&status),
            "historical_failed_transcripts": historical_failed_transcripts,
            "failed_transcripts_blocking": asr_enabled && historical_failed_transcripts > 0,
            "asr_issues_skipped": voice_issues["asr_issues_skipped"].as_u64().unwrap_or(0),
            "attachment_queue_checked": edge_queue_checked,
            "attachment_queue_health": attachment_health,
            "completed_not_ingested_count": completed_not_ingested_count,
            "retryable_terminal_count": retryable_terminal_count,
            "non_retryable_terminal_count": non_retryable_terminal_count,
            "duplicate_job_key_count": duplicate_job_key_count,
            "duplicate_message_key_count": duplicate_message_key_count,
            "multi_job_message_key_count": duplicate_message_key_count,
            "active_attachment_count": active_attachment_count,
            "stale_active_attachment_count": stale_active_attachment_count,
            "stale_active_after_minutes": stale_active_after_minutes,
            "voice_issue_count": voice_issue_count,
            "missing_voice_attachment_count": missing_attachment_count,
            "retryable_missing_voice_attachment_count": retryable_missing_attachment_count,
            "known_unavailable_voice_attachment_count": known_unavailable_voice_attachment_count,
            "asr_pending_count": asr_pending_count,
            "asr_failed_count": asr_failed_count,
            "retryable_asr_failed_count": retryable_asr_failed_count,
            "known_unavailable_asr_count": known_unavailable_asr_count,
            "blocking_action_count": blocking_action_count,
        },
        "next_actions": next_actions,
        "status": status,
        "attachment_queue": {
            "included": edge_queue_checked,
            "health": attachment_queue,
        },
        "voice": voice_issues,
        "agent_notes": [
            "run maintenance data-health before broad media or voice analysis when freshness matters",
            "ready_for_analysis is high-confidence only when --with-edge-queue was used",
            "next_actions are ordered so attachment sync and queue safety are handled before ASR",
            "stale active attachment jobs are treated as attention items because a healthy queue should not keep old pending, processing, or overdue retry_scheduled jobs forever",
            "multi_job_message_key_count can be normal for attachment variants such as image hd/normal/thumb and does not block analysis by itself",
            "non-retryable unavailable or purged media may still leave known gaps even when analysis can continue",
            "non-retryable ASR decoder failures are known transcript gaps and do not block broader analysis",
            "when asr_enabled is false (raw_audio_only), transcripts are not produced on the server: historical failed transcripts never block analysis, and agents fetch original audio with voice download --message-key <key> [--format wav] to transcribe locally"
        ]
    })
}

fn maintenance_action(
    priority: u32,
    action: &str,
    recommended_cli: Vec<&str>,
    reason: &str,
    blocks_analysis: bool,
) -> Value {
    serde_json::json!({
        "priority": priority,
        "action": action,
        "recommended_cli": recommended_cli,
        "reason": reason,
        "blocks_analysis": blocks_analysis,
    })
}

fn value_u64_at(value: &Value, path: &[&str]) -> u64 {
    let mut current = value;
    for segment in path {
        let Some(next) = current.get(*segment) else {
            return 0;
        };
        current = next;
    }
    current
        .as_u64()
        .or_else(|| current.as_i64().and_then(|value| u64::try_from(value).ok()))
        .unwrap_or(0)
}

fn count_voice_issues_matching(
    voice_issues: &Value,
    issue_type: Option<&str>,
    retryable: Option<bool>,
    recommended_action: Option<&str>,
) -> u64 {
    let Some(issues) = voice_issues.get("issues").and_then(Value::as_array) else {
        return 0;
    };
    issues
        .iter()
        .filter(|issue| {
            issue_type
                .map(|expected| issue.get("issue_type").and_then(Value::as_str) == Some(expected))
                .unwrap_or(true)
                && retryable
                    .map(|expected| {
                        issue.get("retryable").and_then(Value::as_bool) == Some(expected)
                    })
                    .unwrap_or(true)
                && recommended_action
                    .map(|expected| {
                        issue.get("recommended_action").and_then(Value::as_str) == Some(expected)
                    })
                    .unwrap_or(true)
        })
        .count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(mode: Option<&str>, enabled: bool) -> Value {
        let mut asr = json!({ "enabled": enabled });
        if let Some(mode) = mode {
            asr["mode"] = json!(mode);
        }
        json!({
            "asr_background": asr,
            "voice": { "messages": 4835, "missing_attachments": 419, "failed_transcripts": 3521 }
        })
    }

    fn voice_issues() -> Value {
        json!({
            "issue_count": 3,
            "by_issue_type": { "asr_failed": 1, "asr_pending": 1, "missing_attachment": 1 },
            "issues": [
                { "issue_type": "asr_failed", "retryable": true, "recommended_action": "retry_asr" },
                { "issue_type": "asr_pending", "retryable": true, "recommended_action": "transcribe_asr" },
                { "issue_type": "missing_attachment", "retryable": true, "recommended_action": "sync_attachment" }
            ]
        })
    }

    fn actions(report: &Value) -> Vec<String> {
        report["next_actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["action"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn disabled_asr_never_recommends_asr_work() {
        let report = maintenance_data_health_report(
            status(Some("raw_audio_only"), false),
            None,
            voice_issues(),
            true,
            200,
            1000,
        );
        let actions = actions(&report);
        assert!(!actions.iter().any(|a| a.contains("asr")), "{actions:?}");
        assert!(actions.contains(&"repair_missing_voice_attachments".to_string()));
        assert_eq!(report["summary"]["asr_enabled"], false);
        assert_eq!(report["summary"]["asr_mode"], "raw_audio_only");
        assert_eq!(report["summary"]["historical_failed_transcripts"], 3521);
        assert_eq!(report["summary"]["failed_transcripts_blocking"], false);
        assert_eq!(report["summary"]["asr_issues_skipped"], 2);
        assert_eq!(report["summary"]["asr_failed_count"], 0);
        assert_eq!(report["summary"]["voice_raw_audio"]["missing_audio"], 419);
        assert_eq!(report["summary"]["voice_raw_audio"]["with_audio"], 4416);
        assert_eq!(report["overall_health"], "needs_attachment_sync");
        assert_eq!(report["voice"]["issue_count"], 1);
    }

    #[test]
    fn disabled_asr_with_complete_audio_is_healthy() {
        let mut issues = voice_issues();
        issues["issues"].as_array_mut().unwrap().pop();
        let report =
            maintenance_data_health_report(status(None, false), None, issues, true, 200, 1000);
        assert_eq!(actions(&report), vec!["ready_for_analysis".to_string()]);
        assert_eq!(report["overall_health"], "healthy");
        assert_eq!(report["ready_for_analysis"], true);
    }

    #[test]
    fn enabled_asr_keeps_the_old_recommendations() {
        let report = maintenance_data_health_report(
            status(Some("background_asr"), true),
            None,
            voice_issues(),
            true,
            200,
            1000,
        );
        let actions = actions(&report);
        assert!(
            actions.contains(&"inspect_failed_asr".to_string()),
            "{actions:?}"
        );
        assert!(
            actions.contains(&"backfill_pending_asr".to_string()),
            "{actions:?}"
        );
        assert_eq!(report["summary"]["failed_transcripts_blocking"], true);
        assert_eq!(report["overall_health"], "needs_attention");
    }

    #[test]
    fn asr_enabled_prefers_mode_over_flag() {
        assert!(!asr_enabled(&status(Some("raw_audio_only"), true)));
        assert!(asr_enabled(&status(Some("asr_on_ingest"), false)));
        assert!(!asr_enabled(&status(None, false)));
        assert!(asr_enabled(&json!({})));
    }
}
