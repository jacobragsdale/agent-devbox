//! Words the commands share, and `admin`.

use agent_devbox_protocol::{AccessScope, ConfirmationRequired, ExitCode};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::args::AdminCommand;
use crate::commands::Ctx;
use crate::error::CliResult;
use crate::ops;

/// The serde (wire) spelling of an enum value, such as `saved_partial`.
fn wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(crate) fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

pub(crate) fn minute(at: &DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

pub(crate) fn confirmation_lines(c: &ConfirmationRequired) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Confirm in a browser ({}): {}",
            wire(&c.confirmation.required_role),
            c.confirmation.url
        ),
        format!(
            "  {} The link works until {}.",
            c.confirmation.summary,
            minute(&c.confirmation.expires_at)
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

pub(crate) fn scope_words(scope: &AccessScope) -> String {
    match scope {
        AccessScope::Prod => "the published app".into(),
        AccessScope::Review { release } => format!("the review copy of release {release}"),
    }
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
                        "{}  {}  {}  owner {}  repo {}  live {}  reviews {}  prod grants {}",
                        r.app.id,
                        r.app.slug,
                        wire(&r.app.state),
                        r.app.owner_upn,
                        r.repo_full_name,
                        r.live
                            .as_ref()
                            .map(|l| l.number.to_string())
                            .unwrap_or_else(|| "-".into()),
                        r.reviews,
                        r.prod_grants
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
            ctx.change(ops::admin_resume(&app)?, |_| {
                (format!("resumed {app}"), None)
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
