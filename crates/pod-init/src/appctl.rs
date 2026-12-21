//! `workspace-ctl app status|save|sync|check|hydrate`: the tool server's code paths as
//! one-shot commands, with the usual `--json` envelope.

use agent_devbox_protocol::{Envelope, ExitCode, SaveStatus, ToolError, ToolResult};
use serde_json::Value;

use crate::api::error_body_from_tool;
use crate::project::{self, AppWorkspace, HydrateOutcome};
use crate::tools::{self, describe_error};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Status,
    /// Without a request ID a new one is generated and printed, so a retry can reuse it.
    Save {
        message: Option<String>,
        request_id: Option<String>,
    },
    Sync {
        force: bool,
    },
    Check,
    Hydrate,
}

#[derive(Debug, Clone)]
pub struct AppCtlOutcome {
    pub exit_code: u8,
    /// `Envelope<T>` for `--json`.
    pub json: Value,
    /// Plain text for people. Errors are already formatted for stderr.
    pub text: String,
    pub is_error: bool,
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn success(json: Value, text: String, exit_code: u8) -> AppCtlOutcome {
    AppCtlOutcome {
        exit_code,
        json: serde_json::to_value(Envelope::ok(json)).unwrap_or(Value::Null),
        text,
        is_error: false,
    }
}

fn failure(err: &ToolError) -> AppCtlOutcome {
    let body = error_body_from_tool(err);
    let exit_code = body.code.exit_code() as u8;
    AppCtlOutcome {
        exit_code,
        json: serde_json::to_value(Envelope::<Value>::err_full(body)).unwrap_or(Value::Null),
        text: describe_error(err),
        is_error: true,
    }
}

/// Text for a save: the outcome, the request ID, and one line per file that was not saved
/// with its reason. The list is already bounded by the save.
fn save_text(result: &ToolResult, request_id: &str) -> String {
    match result {
        ToolResult::Saved(response) => {
            let status = match response.status {
                SaveStatus::Saved => "saved",
                // A partial answer without a new commit: everything else already matched.
                SaveStatus::SavedPartial if response.commit == response.parent => {
                    "nothing new to save; the files below are still not saved"
                }
                SaveStatus::SavedPartial => "saved except the files below",
                SaveStatus::Unchanged => "unchanged (the draft already matches)",
            };
            let mut text = format!(
                "Draft {}: {status}\nRequest ID: {request_id}\n",
                response.commit
            );
            for file in &response.rejected {
                text.push_str(&format!(
                    "  not saved: {} ({}: {})\n",
                    file.path, file.reason, file.detail
                ));
            }
            text
        }
        ToolResult::Synced { commit, files } => format!(
            "Nothing to save: this disk had no edits and the saved draft had moved on, so the project now holds draft {commit} ({files} files)\nRequest ID: {request_id}\n"
        ),
        _ => format!("Request ID: {request_id}\n"),
    }
}

pub async fn run_app_ctl(ws: &AppWorkspace, action: AppAction) -> AppCtlOutcome {
    match run(ws, action).await {
        Ok(outcome) => outcome,
        Err(err) => failure(&err),
    }
}

async fn run(ws: &AppWorkspace, action: AppAction) -> Result<AppCtlOutcome, ToolError> {
    match action {
        AppAction::Status => {
            let result = project::status(ws).await?;
            let text = match &result {
                ToolResult::Status {
                    app_id,
                    base_commit,
                    dirty,
                    changed,
                    tree_digest,
                    behind,
                    draft_commit,
                } => {
                    let draft = match (draft_commit, behind) {
                        (None, _) => "(not reachable)".to_string(),
                        (Some(commit), true) => format!("{commit} (this disk is behind it)"),
                        (Some(commit), false) => format!("{commit} (this disk is based on it)"),
                    };
                    let mut text = format!(
                        "App:     {}\nBase:    {}\nDraft:   {draft}\nDigest:  {tree_digest}\nUnsaved: {}\n",
                        if app_id.is_empty() { "(none)" } else { app_id },
                        if base_commit.is_empty() {
                            "(none)"
                        } else {
                            base_commit
                        },
                        if *dirty { "yes" } else { "no" },
                    );
                    for line in changed {
                        text.push_str(&format!("  {line}\n"));
                    }
                    if let Some(note) = project::behind_note(&result) {
                        text.push_str(&format!("{note}\n"));
                    }
                    text
                }
                _ => String::new(),
            };
            Ok(success(to_json(&result), text, 0))
        }
        AppAction::Save {
            message,
            request_id,
        } => {
            let request_id =
                request_id.unwrap_or_else(|| uuid::Uuid::new_v4().as_simple().to_string());
            let result = match project::save(ws, &request_id, message).await {
                Ok(result) => result,
                Err(mut err) => {
                    err.message
                        .push_str(&format!(" (request ID {request_id}; reuse it to retry)"));
                    return Err(err);
                }
            };
            let text = save_text(&result, &request_id);
            let mut json = to_json(&result);
            json["request_id"] = Value::String(request_id);
            Ok(success(json, text, 0))
        }
        AppAction::Sync { force } => {
            let result = project::sync(ws, force).await?;
            let text = match &result {
                ToolResult::Synced { commit, files } => {
                    format!("Project replaced with draft {commit} ({files} files)\n")
                }
                _ => String::new(),
            };
            Ok(success(to_json(&result), text, 0))
        }
        AppAction::Check => {
            let result = tools::check(ws, None).await?;
            let (text, passed) = match &result {
                ToolResult::Checked { passed, checks } => {
                    let mut text = String::new();
                    for check in checks {
                        text.push_str(&format!(
                            "{} {}\n",
                            if check.passed { "PASS" } else { "FAIL" },
                            check.name
                        ));
                        if !check.passed && !check.detail.is_empty() {
                            for line in check.detail.lines() {
                                text.push_str(&format!("    {line}\n"));
                            }
                        }
                    }
                    (text, *passed)
                }
                _ => (String::new(), false),
            };
            // A failed check is a failed command for shells and scripts.
            Ok(success(to_json(&result), text, u8::from(!passed)))
        }
        AppAction::Hydrate => {
            let outcome = project::hydrate(ws).await?;
            let text = match &outcome {
                HydrateOutcome::Hydrated { commit, files } => {
                    format!("Project filled from draft {commit} ({files} files)\n")
                }
                HydrateOutcome::NotEmpty => {
                    "The project already has files; nothing was written. Use sync to replace them.\n"
                        .to_string()
                }
                HydrateOutcome::NoApp => {
                    "This workspace has no app; nothing was written.\n".to_string()
                }
            };
            Ok(success(to_json(&outcome), text, ExitCode::Ok as u8))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{app_context, snapshot, spawn_api, Fixture, MockApi};

    #[tokio::test]
    async fn one_shot_commands_use_the_envelope_and_exit_codes() {
        let lock = b"lock v1\n";
        let draft = snapshot(
            "c1",
            &[("README.md", b"# hi\n", false), ("uv.lock", lock, false)],
        );
        let state = MockApi::new(Some(app_context(&draft, &[("uv.lock", lock)])), draft);
        let url = spawn_api(state.clone()).await;
        let fx = Fixture::new(Some(&url));

        let out = run_app_ctl(&fx.ws, AppAction::Hydrate).await;
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.json["ok"], true);
        assert_eq!(out.json["data"]["status"], "hydrated");
        let out = run_app_ctl(&fx.ws, AppAction::Hydrate).await;
        assert_eq!(out.json["data"]["status"], "not_empty");

        fx.write("README.md", b"# hello\n");
        let out = run_app_ctl(&fx.ws, AppAction::Status).await;
        assert_eq!(out.json["data"]["dirty"], true);
        assert!(out.text.contains("M README.md"), "{}", out.text);

        let out = run_app_ctl(
            &fx.ws,
            AppAction::Save {
                message: None,
                request_id: Some("fixed-id".into()),
            },
        )
        .await;
        assert_eq!(out.exit_code, 0, "{}", out.text);
        assert_eq!(out.json["data"]["kind"], "saved");
        assert_eq!(out.json["data"]["request_id"], "fixed-id");
        assert_eq!(state.lock().unwrap().saves[0].request_id, "fixed-id");

        fx.write("uv.lock", b"lock v2\n");
        let out = run_app_ctl(&fx.ws, AppAction::Check).await;
        assert_eq!(out.exit_code, 1);
        assert_eq!(out.json["data"]["passed"], false);
        assert!(out.text.contains("FAIL dependencies"), "{}", out.text);

        let out = run_app_ctl(
            &fx.ws,
            AppAction::Save {
                message: None,
                request_id: None,
            },
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.exit_code, ExitCode::ConflictOrQuota as u8);
        assert_eq!(out.json["ok"], false);
        assert_eq!(
            out.json["error"]["details"]["reason"],
            "dependencies_frozen"
        );
        assert!(out.text.contains("reuse it to retry"), "{}", out.text);

        let out = run_app_ctl(&fx.ws, AppAction::Sync { force: false }).await;
        assert_eq!(out.json["error"]["details"]["reason"], "workspace_dirty");
        let out = run_app_ctl(&fx.ws, AppAction::Sync { force: true }).await;
        assert_eq!(out.exit_code, 0, "{}", out.text);
        assert_eq!(fx.read("uv.lock"), lock);
    }

    fn save_action(request_id: &str) -> AppAction {
        AppAction::Save {
            message: None,
            request_id: Some(request_id.into()),
        }
    }

    #[tokio::test]
    async fn save_and_status_name_refused_files_and_a_draft_that_moved_on() {
        let draft = snapshot("c1", &[("README.md", b"# hi\n", false)]);
        let state = MockApi::new(Some(app_context(&draft, &[])), draft);
        let url = spawn_api(state.clone()).await;
        let fx = Fixture::new(Some(&url));
        run_app_ctl(&fx.ws, AppAction::Hydrate).await;

        let big = vec![b'x'; agent_devbox_protocol::limits::MAX_SAVE_FILE_BYTES + 1];
        fx.write("data/big.json", &big);
        fx.write("README.md", b"# v2\n");
        let out = run_app_ctl(&fx.ws, save_action("r1")).await;
        assert_eq!(out.exit_code, 0, "{}", out.text);
        assert!(
            out.text
                .starts_with("Draft c2: saved except the files below\n"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("  not saved: data/big.json (file_too_large: 524289 bytes;"),
            "{}",
            out.text
        );
        let data = &out.json["data"];
        assert_eq!(data["status"], "saved_partial");
        assert_eq!(data["rejected"][0]["path"], "data/big.json");
        assert_eq!(data["rejected"][0]["reason"], "file_too_large");
        assert_eq!(data["request_id"], "r1");

        // Another chat saved a different README: this disk is behind and has its own edit.
        state.lock().unwrap().draft = snapshot("c9", &[("README.md", b"# theirs\n", false)]);
        let out = run_app_ctl(&fx.ws, AppAction::Status).await;
        assert!(
            out.text.contains("Draft:   c9 (this disk is behind it)"),
            "{}",
            out.text
        );
        assert!(out.text.contains("  A data/big.json\n"), "{}", out.text);
        assert!(
            out.text.contains("behind: the saved draft is at c9"),
            "{}",
            out.text
        );
        assert_eq!(out.json["data"]["behind"], true);
        assert_eq!(out.json["data"]["draft_commit"], "c9");
        assert_eq!(out.json["data"]["changed"][0], "A data/big.json");

        // With the oversize file gone the disk has no edits, so a save takes the newer draft.
        std::fs::remove_file(fx.path("data/big.json")).unwrap();
        let out = run_app_ctl(&fx.ws, save_action("r2")).await;
        assert_eq!(out.exit_code, 0, "{}", out.text);
        assert!(
            out.text
                .contains("the project now holds draft c9 (1 files)"),
            "{}",
            out.text
        );
        assert_eq!(out.json["data"]["kind"], "synced");
        assert_eq!(out.json["data"]["request_id"], "r2");
        assert_eq!(fx.read("README.md"), b"# theirs\n");
    }
}
