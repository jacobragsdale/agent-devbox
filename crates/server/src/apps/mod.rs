//! Managed applications (`docs/apps.md`): the app record, saves and restores on the
//! source host, and the release, access and confirmation rules that decide what runs where
//! and who may see it.
//!
//! PostgreSQL is the enforcement point. The source host stores source; nothing here
//! trusts it for a decision beyond "which commit does `draft` point at". The deployers
//! and the gateway hold their own credentials; the API gives them decisions, never
//! cluster or registry credentials.

pub mod access;
pub mod admin;
pub mod confirm;
pub mod deployer_api;
pub mod gateway;
pub mod io_lock;
pub mod maintenance;
pub mod overview;
pub mod portal;
pub mod preview;
pub mod recover;
pub mod release_store;
mod release_store_pg;
pub mod releases;
pub mod routes;
pub mod save;
pub mod secrets;
pub mod store;
pub mod templates;
pub mod web;

use agent_devbox_protocol::{reasons, AppState, DirectoryKind, ErrorCode};
use agent_devbox_source::SourceError;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::api_routes::{check_env_access_or_err, ApiState};
use crate::auth::{CallerIdentity, DirectoryError};
use crate::error::ApiError;
use crate::store::StoreError;

pub use store::{AppRecord, AppStore, DraftPointer, NewOperation, OperationRecord, OperationState};

/// App settings that are not part of the store or the source host.
#[derive(Debug, Clone)]
pub struct AppSettings {
    /// Public base URL of the management site (API and portal), used for confirmation
    /// links. PORT: the work management origin.
    pub portal_url: String,
    /// Directory group whose members administer apps (pause, reconcile).
    pub admin_group: Option<String>,
    /// Directory group whose members approve new production audiences.
    pub approver_group: Option<String>,
    /// Directory in which audiences, approvers and administrators are resolved.
    pub audience_directory: DirectoryKind,
    /// Production origins are `<slug>.<domain>`. PORT: a registrable domain other than
    /// the portal's, so app pages never share cookies with the management site.
    pub apps_prod_domain: Option<String>,
    /// Review origins are `<slug>-r<number>-<6 random>.<domain>`. PORT: as above.
    pub apps_dev_domain: Option<String>,
    /// Bearer token of the dev deployer. `None`: every dev deployer call is refused.
    pub deployer_token_dev: Option<secrets::SecretSource>,
    /// Bearer token of the prod deployer. `None`: every prod deployer call is refused.
    pub deployer_token_prod: Option<secrets::SecretSource>,
    /// Secret the gateway proxy sends on every authorization request. `None`: refused
    /// unless `--dev-auth`.
    pub gateway_secret: Option<secrets::SecretSource>,
    /// Who builds a release.
    pub builds: Builds,
}

/// Who turns a release's commit into checked output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Builds {
    /// The source host's pipeline: one GitHub Actions run, or the lab's build command.
    #[default]
    Pipeline,
    /// The dev deployer, in a new sandboxed pod for each release.
    Deployer,
}

/// Stands in for the pipeline commit in the evidence of a release the deployer built.
pub const DEPLOYER_BUILD: &str = "deployer";

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            portal_url: "http://127.0.0.1:8080".into(),
            admin_group: None,
            approver_group: None,
            audience_directory: DirectoryKind::Ad,
            apps_prod_domain: None,
            apps_dev_domain: None,
            deployer_token_dev: None,
            deployer_token_prod: None,
            gateway_secret: None,
            builds: Builds::default(),
        }
    }
}

impl AppSettings {
    /// The production host of an app, when production is configured.
    pub fn prod_host(&self, slug: &str) -> Option<String> {
        self.apps_prod_domain
            .as_deref()
            .map(|domain| format!("{slug}.{domain}"))
    }

    /// The private preview host of an app, when the review domain is configured.
    pub fn preview_host(&self, slug: &str) -> Option<String> {
        let label = agent_devbox_protocol::preview_label(slug);
        self.apps_dev_domain
            .as_deref()
            .map(|domain| format!("{label}.{domain}"))
    }
}

/// Error `details.reason` for a request ID that was already used for a different save.
/// Local to the server: the protocol has no reason for it.
pub const REASON_REQUEST_ID_REUSED: &str = "request_id_reused";

pub(crate) fn app_store_err(err: StoreError) -> ApiError {
    match err {
        StoreError::Missing(what) => ApiError::not_found(format!("{what} not found")),
        StoreError::Conflict(msg) => ApiError::conflict(msg),
        other => ApiError::internal(other.to_string()),
    }
}

pub(crate) fn source_err(err: SourceError) -> ApiError {
    let kind = match &err {
        SourceError::NotFound(_) => "not_found",
        SourceError::Denied(_) => "denied",
        SourceError::Invalid(_) => "invalid",
        SourceError::Unavailable(_) => "unavailable",
    };
    let retry = matches!(err, SourceError::Unavailable(_));
    let mut api = ApiError::runtime(err.to_string()).with_details(json!({
        "source_error": kind,
        "retryable": retry,
    }));
    if retry {
        api = api.with_hint("Retry with the same request_id; nothing is done twice.");
    }
    api
}

/// The JSON stored on a failed operation, so a retry answers with the same error.
pub(crate) fn error_to_json(err: &ApiError) -> Value {
    json!({
        "code": err.code,
        "message": err.message,
        "hint": err.hint,
        "details": err.details,
    })
}

pub(crate) fn error_from_json(raw: Option<&Value>) -> ApiError {
    let Some(raw) = raw else {
        return ApiError::internal("operation failed");
    };
    let code: ErrorCode =
        serde_json::from_value(raw["code"].clone()).unwrap_or(ErrorCode::Internal);
    let mut err = ApiError::new(
        code,
        raw["message"]
            .as_str()
            .unwrap_or("operation failed")
            .to_string(),
    );
    if let Some(hint) = raw["hint"].as_str() {
        err = err.with_hint(hint);
    }
    if !raw["details"].is_null() {
        err = err.with_details(raw["details"].clone());
    }
    err
}

/// Refuses a change that a paused app may not make. Opening and saving still work.
pub(crate) fn ensure_active(app: &AppRecord) -> Result<(), ApiError> {
    if app.state == AppState::Paused {
        return Err(
            ApiError::conflict(format!("`{}` is paused by an administrator", app.slug))
                .with_hint("Ask an administrator why the app was paused before changing it.")
                .with_details(json!({
                    "reason": reasons::APP_PAUSED,
                    "pause_reason": app.pause_reason,
                })),
        );
    }
    Ok(())
}

/// `details.reason` while a restored database waits for `admin reconcile`. Not in the
/// protocol's `reasons` yet.
pub const RESTORE_PENDING_REASON: &str = agent_devbox_protocol::reasons::RESTORE_PENDING;

/// Refuses while a restored database waits for `admin reconcile`: until then the grants
/// and confirmations in it may predate revocations made after the backup.
pub(crate) async fn ensure_no_restore_pending(state: &ApiState) -> Result<(), ApiError> {
    let since = state
        .apps
        .get_control_flag(release_store::RESTORE_PENDING)
        .await
        .map_err(app_store_err)?;
    match since {
        None => Ok(()),
        Some(since) => Err(ApiError::new(
            ErrorCode::Conflict,
            "the database was restored from a backup and is not reconciled yet",
        )
        .with_hint("An administrator must run `admin reconcile` before access can change.")
        .with_details(json!({
            "reason": RESTORE_PENDING_REASON,
            "restore_pending_since": since,
        }))),
    }
}

/// The owner still passes the access check of the app's environment. Changes that widen
/// what the app does or who sees it need this; revoking, reading status and stopping never
/// do.
pub(crate) async fn ensure_owner_env_access(
    state: &ApiState,
    caller: &CallerIdentity,
    app: &AppRecord,
) -> Result<(), ApiError> {
    let env = state.catalog.get(&app.env_id).ok_or_else(|| {
        ApiError::new(
            ErrorCode::SetupRequired,
            format!(
                "the environment of `{}` is not in the catalog; an administrator must set it",
                app.slug
            ),
        )
    })?;
    if caller.principal_id == app.owner_id {
        return check_env_access_or_err(state, caller, env).await;
    }
    let owner = state
        .directory
        .lookup_by_principal_id(&app.owner_id)
        .await
        .map_err(|err| match err {
            DirectoryError::NotFound(_) => ApiError::access_denied(format!(
                "the owner of `{}` is no longer in the directory",
                app.slug
            )),
            other => other.into(),
        })?;
    check_env_access_or_err(state, &owner, env)
        .await
        .map_err(|err| {
            ApiError::access_denied(format!(
                "the owner of `{}` no longer has access to its environment: {}",
                app.slug, err.message
            ))
        })
}

/// An error whose `details.reason` names a protocol reason.
pub(crate) fn refused(code: ErrorCode, reason: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(code, message).with_details(json!({ "reason": reason }))
}

/// Client-chosen idempotency keys: 1-128 printable ASCII characters.
pub(crate) fn validate_request_id(raw: &str) -> Result<(), ApiError> {
    if raw.is_empty() || raw.len() > 128 || !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::invalid_input(
            "request_id must be 1-128 printable characters without spaces",
        ));
    }
    Ok(())
}

/// Commit timestamps have second precision: persisted once, reused on every retry.
pub(crate) fn now_seconds() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp(now.timestamp(), 0).unwrap_or(now)
}

pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(
    raw: &Value,
    what: &str,
) -> Result<T, ApiError> {
    serde_json::from_value(raw.clone())
        .map_err(|e| ApiError::internal(format!("stored {what} is unreadable: {e}")))
}
