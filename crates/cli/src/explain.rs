//! Hints for reasons whose way out is in this client rather than in the sender's message.
//!
//! The management API and the workspace helper word their own hints. Only the client knows
//! its tool names, so for these reasons its hint replaces theirs.

use agent_devbox_protocol::{reasons, ToolError};
use serde_json::Value;

use crate::error::CliError;

/// Most `ambiguous_name` candidates named in a message.
const MAX_CANDIDATES: usize = 20;

fn hint_for(reason: &str) -> Option<&'static str> {
    Some(match reason {
        reasons::WRITER_SESSION_ACTIVE => "Another chat is editing this app. Ask the person whether to take over; only then call app_open with take_over true (it disconnects the other chat).",
        reasons::WRITER_SESSION_REPLACED => "Another chat took over this app. Ask the person before calling app_open with take_over true; it disconnects the other chat.",
        reasons::AMBIGUOUS_NAME => "Several people or groups have that display name. Use the email address or directory ID of the one that is meant; ask the person if unsure.",
        reasons::RESTORE_PENDING => "The service was restored from a backup. Retrying will not help until an administrator runs `agent-devbox admin reconcile --after-restore`.",
        _ => return None,
    })
}

/// `message` followed by the candidates the server listed for an `ambiguous_name`, so they
/// survive surfaces that keep only the message (MCP tool errors have no details).
pub fn with_candidates(message: String, details: Option<&Value>) -> String {
    let Some(candidates) = details
        .and_then(|d| d.get("candidates"))
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    else {
        return message;
    };
    let field = |c: &Value, k: &str| c.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    let mut lines: Vec<String> = candidates
        .iter()
        .take(MAX_CANDIDATES)
        .map(|c| {
            format!(
                "  {} ({}, directory ID {})",
                field(c, "display_name"),
                field(c, "kind"),
                field(c, "principal_id")
            )
        })
        .collect();
    if candidates.len() > MAX_CANDIDATES {
        lines.push(format!(
            "  … and {} more",
            candidates.len() - MAX_CANDIDATES
        ));
    }
    format!("{message}\ncandidates:\n{}", lines.join("\n"))
}

pub fn explain_cli(mut err: CliError) -> CliError {
    let reason = err.detail("reason").unwrap_or_default();
    if let Some(hint) = hint_for(reason) {
        if reason == reasons::AMBIGUOUS_NAME {
            err.message = with_candidates(err.message, err.details.as_ref());
        }
        err.hint = Some(hint.into());
    }
    err
}

pub fn explain_tool(mut err: ToolError) -> ToolError {
    if let Some(hint) = hint_for(&err.reason) {
        err.hint = Some(hint.into());
    }
    err
}

#[test]
fn known_reasons_get_this_clients_hint_and_others_keep_the_senders() {
    let api_error = |details: Value| CliError {
        code: agent_devbox_protocol::ErrorCode::InvalidInput,
        message: "server said no".into(),
        hint: Some("server hint".into()),
        details: Some(details),
    };
    let err = explain_cli(api_error(serde_json::json!({
        "reason": reasons::AMBIGUOUS_NAME,
        "candidates": [
            { "principal_id": "2222", "kind": "user", "display_name": "Bob" },
            { "principal_id": "4444", "kind": "group", "display_name": "Bob" },
        ],
    })));
    assert!(err.message.ends_with(
        "candidates:\n  Bob (user, directory ID 2222)\n  Bob (group, directory ID 4444)"
    ));
    assert!(err.hint.unwrap().contains("email address"));

    let replaced = serde_json::json!({ "reason": reasons::WRITER_SESSION_REPLACED });
    let tool = explain_tool(ToolError::from(api_error(replaced)));
    assert!(tool.hint.unwrap().contains("take_over true"));

    let other = explain_cli(api_error(serde_json::json!({ "reason": "something_new" })));
    assert_eq!(other.hint.as_deref(), Some("server hint"));
}
