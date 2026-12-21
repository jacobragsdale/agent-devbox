//! One table for what a stable `reason` means to the person: its exit code and its hint.
//!
//! The same reason can come from the management API (an error envelope) or from the
//! workspace helper (a tool error relayed over SSH). Both paths go through this module, so
//! `writer_session_replaced` or `dependencies_frozen` exits and reads the same either way.
//! Hints name commands for the CLI and tools for MCP, so a known reason's hint replaces
//! whatever the sender wrote.

use agent_devbox_protocol::{reasons, ErrorCode, ToolError};
use serde_json::{json, Value};

use crate::error::CliError;

/// Most `ambiguous_name` candidates named in a message.
const MAX_CANDIDATES: usize = 20;

pub const RECONCILE_AFTER_RESTORE: &str = "agent-devbox admin reconcile --after-restore";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Cli,
    Mcp,
}

/// Exit code for reasons whose meaning does not depend on which side sent them.
pub fn exit_code_for(reason: &str) -> Option<ErrorCode> {
    match reason {
        reasons::WRITER_SESSION_ACTIVE
        | reasons::WRITER_SESSION_REPLACED
        | reasons::REVISION_MISMATCH
        | reasons::SAVE_PARENT_MISMATCH
        | reasons::DEPENDENCIES_FROZEN
        | reasons::WORKSPACE_DIRTY
        | reasons::APP_BUSY
        | reasons::TEMPLATE_UNKNOWN => Some(ErrorCode::Conflict),
        reasons::PATH_OUTSIDE_PROJECT | reasons::AMBIGUOUS_NAME => Some(ErrorCode::InvalidInput),
        reasons::WORKSPACE_HELD => Some(ErrorCode::SetupRequired),
        _ => None,
    }
}

pub fn hint_for(reason: &str, surface: Surface, app: Option<&str>) -> Option<String> {
    let app = app.unwrap_or("<app>");
    let cli = surface == Surface::Cli;
    let hint = match reason {
        reasons::WRITER_SESSION_ACTIVE if cli => format!(
            "Another chat or terminal is editing this app. Finish there, or run `agent-devbox app open {app} --take-over` (this disconnects the other chat)."
        ),
        reasons::WRITER_SESSION_ACTIVE => "Another chat is editing this app. Ask the person whether to take over; only then call app_open again with take_over true (it disconnects the other chat).".into(),
        reasons::WRITER_SESSION_REPLACED if cli => format!(
            "Another chat took over this app. Run `agent-devbox app open {app} --take-over` to take it back."
        ),
        reasons::WRITER_SESSION_REPLACED => "Another chat took over this app. Ask the person before calling app_open with take_over true; it disconnects the other chat.".into(),
        reasons::DEPENDENCIES_FROZEN => {
            let tail = if cli {
                "Undo the change to the dependency files, use what the template already includes, or ask for a template upgrade."
            } else {
                "Undo the change to the dependency files and offer the person a way to do it with what the template already includes, or suggest asking for a template upgrade."
            };
            format!("This template's package manifests and lockfiles cannot change: workspaces have no internet access and builds install offline from the locked versions. {tail}")
        }
        reasons::SAVE_PARENT_MISMATCH if cli => format!(
            "The saved draft changed since this workspace last synced (a restore, a rollback or a save elsewhere), and the workspace has edits of its own. Ask which to keep: `agent-devbox app sync {app}` loads the saved draft (add --force to discard the unsaved edits), then redo any edits worth keeping and save again."
        ),
        reasons::SAVE_PARENT_MISMATCH => "The saved draft changed since this workspace last synced (a restore, a rollback or a save elsewhere), and the workspace has edits of its own. Ask the person which to keep, then call sync (force true discards the unsaved edits), redo any edits worth keeping and save again.".into(),
        reasons::APP_BUSY => "Another save or read of this app is running. Try again in a moment.".into(),
        reasons::TEMPLATE_UNKNOWN if cli => "An administrator must fix this app's template before it can be saved. The edits stay on the workspace disk until then.".into(),
        reasons::TEMPLATE_UNKNOWN => "An administrator must fix this app's template before it can be saved. Tell the person; the edits stay in the workspace until then.".into(),
        reasons::AMBIGUOUS_NAME if cli => "Several people or groups have that display name. Run the command again with the email address (or directory ID) of the one you mean.".into(),
        reasons::AMBIGUOUS_NAME => "Several people or groups have that display name. Ask the person which one they mean, then call again with that one's email address (or directory ID).".into(),
        reasons::RESTORE_PENDING if cli => format!(
            "The service was restored from a backup and waits for an administrator to run `{RECONCILE_AFTER_RESTORE}`. Nothing else can proceed until then."
        ),
        reasons::RESTORE_PENDING => format!(
            "The service was restored from a backup and waits for an administrator to run `{RECONCILE_AFTER_RESTORE}`. Tell the person; retrying will not help until then."
        ),
        _ => return None,
    };
    Some(hint)
}

fn reason_of(err: &CliError) -> Option<String> {
    err.details
        .as_ref()?
        .get("reason")?
        .as_str()
        .map(str::to_string)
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

/// Applies the table to an error from the API or the helper, for CLI output.
pub fn explain_cli(mut err: CliError, app: Option<&str>) -> CliError {
    let Some(reason) = reason_of(&err) else {
        return err;
    };
    if let Some(code) = exit_code_for(&reason) {
        err.code = code;
    }
    if let Some(hint) = hint_for(&reason, Surface::Cli, app) {
        err.hint = Some(hint);
    }
    if reason == reasons::AMBIGUOUS_NAME {
        err.message = with_candidates(err.message, err.details.as_ref());
    }
    if reason == reasons::RESTORE_PENDING {
        let details = err.details.get_or_insert_with(|| json!({}));
        if let Value::Object(map) = details {
            map.insert("next_action".into(), json!(RECONCILE_AFTER_RESTORE));
        }
    }
    err
}

/// Applies the table to a tool error, for MCP results.
pub fn explain_tool(mut err: ToolError, app: Option<&str>) -> ToolError {
    if let Some(hint) = hint_for(&err.reason, Surface::Mcp, app) {
        err.hint = Some(hint);
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::tool_to_cli;

    fn api_error(code: ErrorCode, reason: &str, hint: Option<&str>) -> CliError {
        CliError {
            code,
            message: "server said no".into(),
            hint: hint.map(str::to_string),
            details: Some(json!({ "reason": reason })),
        }
    }

    fn helper_error(reason: &str) -> ToolError {
        ToolError {
            reason: reason.into(),
            message: "helper said no".into(),
            hint: Some("helper hint".into()),
        }
    }

    #[test]
    fn api_and_helper_errors_with_one_reason_exit_and_read_the_same() {
        for reason in [
            reasons::WRITER_SESSION_REPLACED,
            reasons::DEPENDENCIES_FROZEN,
            reasons::SAVE_PARENT_MISMATCH,
        ] {
            // The server may pick any status for these; the reason decides.
            for code in [
                ErrorCode::Conflict,
                ErrorCode::InvalidInput,
                ErrorCode::Internal,
            ] {
                let from_api = explain_cli(
                    api_error(code, reason, Some("server hint")),
                    Some("tracker"),
                );
                let from_helper = explain_cli(tool_to_cli(helper_error(reason)), Some("tracker"));
                assert_eq!(from_api.code, ErrorCode::Conflict, "{reason}");
                assert_eq!(from_api.exit_code(), from_helper.exit_code(), "{reason}");
                assert_eq!(from_api.hint, from_helper.hint, "{reason}");
                assert!(from_api.hint.is_some());
            }
        }
        let replaced = explain_cli(
            api_error(ErrorCode::Conflict, reasons::WRITER_SESSION_REPLACED, None),
            Some("tracker"),
        );
        assert!(replaced
            .hint
            .unwrap()
            .contains("agent-devbox app open tracker --take-over"));
    }

    #[test]
    fn a_parent_mismatch_points_at_sync_on_both_surfaces() {
        let cli = explain_cli(
            api_error(ErrorCode::Conflict, reasons::SAVE_PARENT_MISMATCH, None),
            Some("tracker"),
        );
        assert!(cli.hint.unwrap().contains("agent-devbox app sync tracker"));
        let mcp = explain_tool(helper_error(reasons::SAVE_PARENT_MISMATCH), Some("tracker"));
        assert!(mcp.hint.unwrap().contains("call sync"));
    }

    #[test]
    fn a_pending_restore_names_the_reconcile_command() {
        let err = explain_cli(
            api_error(ErrorCode::SetupRequired, reasons::RESTORE_PENDING, None),
            None,
        );
        assert_eq!(err.code, ErrorCode::SetupRequired, "server's code kept");
        let details = err.details.unwrap();
        assert_eq!(details["next_action"], RECONCILE_AFTER_RESTORE);
        assert_eq!(details["reason"], reasons::RESTORE_PENDING);
        assert!(err.hint.unwrap().contains(RECONCILE_AFTER_RESTORE));
    }

    #[test]
    fn busy_unknown_template_and_ambiguous_names() {
        for (reason, code, words) in [
            (
                reasons::APP_BUSY,
                ErrorCode::Conflict,
                "Try again in a moment",
            ),
            (
                reasons::TEMPLATE_UNKNOWN,
                ErrorCode::Conflict,
                "An administrator must fix this app's template",
            ),
            (
                reasons::AMBIGUOUS_NAME,
                ErrorCode::InvalidInput,
                "email address",
            ),
        ] {
            let cli = explain_cli(
                api_error(ErrorCode::Internal, reason, None),
                Some("tracker"),
            );
            assert_eq!(cli.code, code, "{reason}");
            assert!(cli.hint.unwrap().contains(words), "{reason}");
            let mcp = explain_tool(helper_error(reason), Some("tracker"));
            assert!(mcp.hint.unwrap().contains(words), "{reason}");
        }

        let mut err = api_error(ErrorCode::InvalidInput, reasons::AMBIGUOUS_NAME, None);
        err.details = Some(json!({
            "reason": reasons::AMBIGUOUS_NAME,
            "candidates": [
                { "principal_id": "2222", "kind": "user", "display_name": "Bob" },
                { "principal_id": "4444", "kind": "group", "display_name": "Bob" },
            ],
        }));
        let err = explain_cli(err, Some("tracker"));
        assert!(err.message.ends_with(
            "candidates:\n  Bob (user, directory ID 2222)\n  Bob (group, directory ID 4444)"
        ));
        assert_eq!(
            err.details.unwrap()["candidates"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn unknown_reasons_keep_the_senders_code_and_hint() {
        let err = explain_cli(
            api_error(ErrorCode::NotFound, "something_new", Some("server hint")),
            None,
        );
        assert_eq!(err.code, ErrorCode::NotFound);
        assert_eq!(err.hint.as_deref(), Some("server hint"));
    }
}
