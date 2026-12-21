//! CLI verbs for managed apps: `app`, `deploy`, `release`, `access`, `confirm`, `admin`.
//!
//! Editing (files, commands, preview, checks, saves) needs a live workspace session, which
//! only the MCP server holds; these verbs use the management API alone. Nothing here can
//! confirm a release, rollback or grant. Those return the page where the owner (and, for a
//! new audience, an approver) confirms in a browser.

use agent_devbox_protocol::{
    AccessChangeResponse, AccessScope, ConfirmationRequired, ConfirmationView, ExitCode,
    HeldAction, ReleaseView,
};
use serde::Serialize;
use serde_json::Value;

use crate::args::{
    AccessCommand, AdminCommand, AppCommand, ConfirmCommand, DeployCommand, HeldActionArg,
    ReleaseCommand,
};
use crate::commands::{Ctx, Said};
use crate::error::CliResult;
use crate::ops;

/// The serde (wire) spelling of an enum value, such as `saved_partial`.
fn wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

fn confirmation_lines(c: &ConfirmationRequired) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Confirm in a browser ({}): {}",
            wire(&c.confirmation.required_role),
            c.confirmation.url
        ),
        format!(
            "  {} (expires {})",
            c.confirmation.summary,
            c.confirmation.expires_at.to_rfc3339()
        ),
    ];
    for also in &c.also_required {
        lines.push(format!(
            "Also required, by the {}: {}",
            wire(&also.required_role),
            also.url
        ));
        lines.push(format!("  {}", also.summary));
    }
    lines
}

pub async fn cmd_app(ctx: &Ctx<'_>, command: AppCommand) -> CliResult<ExitCode> {
    match command {
        AppCommand::Create {
            name,
            purpose,
            env,
            slug,
            template,
            request_id,
        } => {
            let change = ops::app_create(name, purpose, env, slug, template, request_id)?;
            ctx.change(change, |r| {
                let made = if r.created { "created" } else { "already exists:" };
                (
                    format!("{made} {} ({}, slug {})", r.app.name, r.app.id, r.app.slug),
                    Some(format!(
                        "ask your agent to open {} for editing (app_open)",
                        r.app.slug
                    )),
                )
            })
            .await
        }
        AppCommand::List { query } => {
            ctx.show(&ctx.client.app_list(query.as_deref()).await?, |l| {
                if l.apps.is_empty() {
                    return "no apps yet\nnext: agent-devbox app create --name <name> --purpose <purpose> --env <sbu/name>".into();
                }
                let mut lines = Vec::new();
                for a in &l.apps {
                    let live = a
                        .live_release
                        .map(|n| format!("live r{n}"))
                        .unwrap_or_else(|| "not live".into());
                    lines.push(format!(
                        "{}  {}  {}  {}  {live}",
                        a.id,
                        a.slug,
                        a.name,
                        wire(&a.state)
                    ));
                }
                lines.push("next: agent-devbox app status <slug>".into());
                lines.join("\n")
            })
        }
        AppCommand::Status { app } => ctx.show(&ctx.client.app_status(&app).await?, |s| {
            let mut lines = vec![
                format!("{} ({}, slug {})", s.app.name, s.app.id, s.app.slug),
                s.summary.clone(),
                format!(
                    "draft: {} saved {}{}",
                    short(&s.draft.commit),
                    s.draft.saved_at.to_rfc3339(),
                    if s.draft.ahead_of_latest_release {
                        " (not yet in a release)"
                    } else {
                        ""
                    }
                ),
            ];
            if let Some(ws) = &s.workspace {
                lines.push(format!("workspace: {}", wire(&ws.status)));
            }
            if let Some(disk) = s.disk_state {
                lines.push(format!("disk: {}", wire(&disk)));
            }
            for held in &s.held {
                lines.push(format!(
                    "held disk {} until {}: {}",
                    held.workspace_id,
                    held.held_until.to_rfc3339(),
                    held.reason
                ));
            }
            if let Some(live) = &s.live {
                lines.push(format!(
                    "production: release {}{}",
                    live.number,
                    live.prod
                        .url
                        .as_deref()
                        .map(|u| format!(" at {u}"))
                        .unwrap_or_default()
                ));
            }
            for c in &s.pending_confirmations {
                lines.push(format!(
                    "waiting for confirmation: {} ({})",
                    c.summary, c.url
                ));
            }
            lines.push(format!("next: {}", s.next_action));
            lines.join("\n")
        }),
        AppCommand::History { app, limit } => {
            ctx.show(&ctx.client.app_history(&app, limit).await?, |h| {
                if h.checkpoints.is_empty() {
                    return "no checkpoints".into();
                }
                let mut lines: Vec<String> = h
                    .checkpoints
                    .iter()
                    .map(|c| {
                        let releases = if c.releases.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "  [release {}]",
                                c.releases
                                    .iter()
                                    .map(u32::to_string)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        };
                        format!(
                            "{}  {}  {}  {}{releases}",
                            short(&c.commit),
                            c.saved_at.to_rfc3339(),
                            c.author_upn,
                            c.message
                        )
                    })
                    .collect();
                lines.push(format!(
                    "next: agent-devbox app restore {app} <commit>  or  agent-devbox deploy dev {app} --commit <commit>"
                ));
                lines.join("\n")
            })
        }
        AppCommand::Restore {
            app,
            commit,
            request_id,
        } => {
            ctx.change(ops::app_restore(&app, commit, request_id)?, |r| {
                let next = if r.workspace_sync_required {
                    "the open workspace still has the old files; ask your agent to run `sync`"
                } else {
                    "ask your agent to open the app (app_open)"
                };
                (
                    format!(
                        "draft restored from {}; new draft {}",
                        short(&r.restored_from),
                        short(&r.draft.commit)
                    ),
                    Some(next.into()),
                )
            })
            .await
        }
        AppCommand::Stop { app } => {
            ctx.change(ops::app_stop(&app, None)?, |_| {
                (
                    format!("stopped {app}; its disk is kept, with any unsaved work"),
                    Some("app_open in a chat resumes it".into()),
                )
            })
            .await
        }
    }
}

fn format_release(r: &ReleaseView) -> String {
    let mut lines = vec![format!(
        "release {} from {}: build {}{}",
        r.number,
        short(&r.source_commit),
        wire(&r.build),
        r.build_message
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default()
    )];
    lines.push(format!(
        "review: requested {}, observed {}{}",
        wire(&r.dev.requested),
        wire(&r.dev.observed),
        r.dev
            .url
            .as_deref()
            .map(|u| format!(" at {u}"))
            .unwrap_or_default()
    ));
    lines.push(format!(
        "production: requested {}, observed {}{}",
        wire(&r.prod.requested),
        wire(&r.prod.observed),
        r.prod
            .url
            .as_deref()
            .map(|u| format!(" at {u}"))
            .unwrap_or_default()
    ));
    lines.join("\n")
}

/// The number of the release a `deploy dev` recorded.
pub fn release_number(resp: &Value) -> Option<u64> {
    resp.get("number")
        .or_else(|| resp.get("release")?.get("number"))?
        .as_u64()
}

pub async fn cmd_deploy(ctx: &Ctx<'_>, command: DeployCommand) -> CliResult<ExitCode> {
    match command {
        DeployCommand::Dev {
            app,
            commit,
            request_id,
        } => {
            ctx.change(ops::deploy_dev(&app, commit, request_id)?, |r| {
                let next = format!("agent-devbox deploy status {app}");
                match release_number(r) {
                    Some(n) => (
                        format!("release {n} recorded; building a review version"),
                        Some(format!("{next} --release {n}")),
                    ),
                    None => ("building a review version".into(), Some(next)),
                }
            })
            .await
        }
        DeployCommand::Status { app, release } => {
            ctx.show(&ctx.client.release(&app, release).await?, format_release)
        }
    }
}

fn said_confirmation(lead: String, c: &ConfirmationRequired) -> Said {
    let mut lines = vec![lead];
    lines.extend(confirmation_lines(c));
    (
        lines.join("\n"),
        Some(format!(
            "Nothing changes until this is confirmed in a browser: {}. Check with: agent-devbox confirm status {}",
            c.confirmation.url, c.confirmation.id
        )),
    )
}

pub async fn cmd_release(ctx: &Ctx<'_>, command: ReleaseCommand) -> CliResult<ExitCode> {
    match command {
        ReleaseCommand::Request {
            app,
            number,
            request_id,
        } => {
            let change = ops::release_request(&app, number, request_id)?;
            ctx.change(change, |c| {
                said_confirmation(
                    format!("Release {number} is NOT published yet. It is published only after the owner confirms in a browser."),
                    c,
                )
            })
            .await
        }
        ReleaseCommand::Rollback {
            app,
            to,
            request_id,
        } => {
            ctx.change(ops::release_rollback(&app, to, request_id)?, |c| {
                said_confirmation(
                    "Production is NOT rolled back yet. It changes only after the owner confirms in a browser.".into(),
                    c,
                )
            })
            .await
        }
        ReleaseCommand::History { app } => {
            ctx.show(&ctx.client.release_list(&app).await?, |l| {
                if l.releases.is_empty() {
                    return format!("no releases\nnext: agent-devbox deploy dev {app}");
                }
                l.releases
                    .iter()
                    .map(|r| format_release(r).replace('\n', "; "))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
    }
}

fn scope_words(scope: &AccessScope) -> String {
    match scope {
        AccessScope::Prod => "production".into(),
        AccessScope::Review { release } => format!("review of release {release}"),
    }
}

fn said_access_change(resp: &AccessChangeResponse) -> Said {
    let mut lines: Vec<String> = resp
        .removed
        .iter()
        .map(|g| format!("removed {} from {}", g.display_name, scope_words(&g.scope)))
        .collect();
    for still in resp.still_allowed_via.iter().filter(|s| s.allowed) {
        lines.push(format!(
            "{} can still open it via {}",
            still.display_name,
            still.via.join(", ")
        ));
    }
    lines.push(format!("access revision {}", resp.access_revision));
    match &resp.pending {
        Some(pending) => {
            lines.push(
                "Nobody new can open it yet: access is added only after confirmation in a browser."
                    .into(),
            );
            said_confirmation(lines.join("\n"), pending)
        }
        None => (lines.join("\n"), None),
    }
}

pub async fn cmd_access(ctx: &Ctx<'_>, command: AccessCommand) -> CliResult<ExitCode> {
    match command {
        AccessCommand::List { app } => ctx.show(&ctx.client.access_list(&app).await?, |l| {
            let mut lines = vec![format!("owner: {}", l.owner_upn)];
            for g in &l.grants {
                lines.push(format!(
                    "{} ({}) {}{}",
                    g.display_name,
                    wire(&g.principal_kind),
                    scope_words(&g.scope),
                    g.expires_at
                        .map(|t| format!(", expires {}", t.to_rfc3339()))
                        .unwrap_or_default()
                ));
            }
            if l.grants.is_empty() {
                lines.push("no viewers".into());
            }
            lines.join("\n")
        }),
        AccessCommand::Check {
            app,
            principal,
            review,
        } => {
            let scope = ops::scope(review);
            let resp = ctx.client.access_check(&app, &principal, scope).await?;
            ctx.emit(&resp, |r| {
                format!(
                    "{} {} open {}: {}",
                    r.display_name,
                    if r.allowed { "can" } else { "cannot" },
                    scope_words(&r.scope),
                    r.via.join(", ")
                )
            })?;
            Ok(if resp.allowed {
                ExitCode::Ok
            } else {
                ExitCode::SetupOrAccess
            })
        }
        AccessCommand::Grant {
            app,
            principals,
            review,
            request_id,
        } => {
            let change = ops::access_change(&app, true, principals, review, request_id)?;
            ctx.change(change, said_access_change).await
        }
        AccessCommand::Revoke {
            app,
            principals,
            review,
            request_id,
        } => {
            let change = ops::access_change(&app, false, principals, review, request_id)?;
            ctx.change(change, said_access_change).await
        }
    }
}

pub async fn cmd_confirm(ctx: &Ctx<'_>, command: ConfirmCommand) -> CliResult<ExitCode> {
    let ConfirmCommand::Status { id } = command;
    ctx.show(&ctx.client.confirmation(&id).await?, format_confirmation)
}

fn format_confirmation(c: &ConfirmationView) -> String {
    let state = wire(&c.state);
    let mut text = format!("{} ({state}): {}", c.id, c.summary);
    match &c.decided_by_upn {
        Some(by) => text.push_str(&format!("\ndecided by {by}")),
        None => text.push_str(&format!(
            "\nconfirm at {} before {}",
            c.url,
            c.expires_at.to_rfc3339()
        )),
    }
    text
}

pub async fn cmd_admin(ctx: &Ctx<'_>, command: AdminCommand) -> CliResult<ExitCode> {
    match command {
        AdminCommand::Apps => ctx.show(&ctx.client.admin_apps().await?, |l| {
            if l.apps.is_empty() {
                return "no apps".into();
            }
            l.apps
                .iter()
                .map(|r| {
                    format!(
                        "{}  {}  {}  owner {}  repo {}  live {}  reviews {}  prod grants {}  held {}",
                        r.app.id,
                        r.app.slug,
                        wire(&r.app.state),
                        r.app.owner_upn,
                        r.repo_full_name,
                        r.live.as_ref().map(|l| l.number.to_string()).unwrap_or_else(|| "-".into()),
                        r.reviews,
                        r.prod_grants,
                        r.held_volumes
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }),
        AdminCommand::Pause { app, reason } => {
            ctx.change(ops::admin_pause(&app, reason)?, |_| {
                (
                    format!("paused {app}: viewers are denied at once"),
                    Some(format!("agent-devbox admin resume {app}")),
                )
            })
            .await
        }
        AdminCommand::Resume { app } => {
            ctx.change(ops::admin_resume(&app)?, |_| (format!("resumed {app}"), None))
                .await
        }
        AdminCommand::Held => ctx.show(&ctx.client.admin_held().await?, |l| {
            if l.held.is_empty() {
                return "no held disks".into();
            }
            l.held
                .iter()
                .map(|h| {
                    format!(
                        "{}  app {}  owner {}  {}  until {}  {}",
                        h.workspace_id,
                        h.app_id,
                        h.owner_upn,
                        wire(&h.disk_state),
                        h.held_until.to_rfc3339(),
                        h.reason
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }),
        AdminCommand::HeldRelease {
            workspace_id,
            action,
            days,
            reason,
        } => {
            let action = match action {
                HeldActionArg::Discard => HeldAction::Discard,
                HeldActionArg::Extend => HeldAction::Extend,
                HeldActionArg::Return => HeldAction::Return,
            };
            let change = ops::admin_held_release(&workspace_id, action, days, reason)?;
            ctx.change(change, |_| {
                (format!("{workspace_id}: {} done", wire(&action)), None)
            })
            .await
        }
        AdminCommand::Reconcile { after_restore } => {
            ctx.change(ops::admin_reconcile(after_restore), |r| {
                let mut lines = vec![
                    format!("apps rediscovered: {}", r.apps_rediscovered.len()),
                    format!("drafts advanced: {}", r.drafts_advanced.len()),
                    format!("releases rediscovered: {}", r.releases_rediscovered.len()),
                    format!("grants unproven (suspended): {}", r.grants_unproven.len()),
                    format!("confirmations invalidated: {}", r.confirmations_invalidated),
                ];
                lines.extend(r.notes.iter().cloned());
                (lines.join("\n"), None)
            })
            .await
        }
    }
}
