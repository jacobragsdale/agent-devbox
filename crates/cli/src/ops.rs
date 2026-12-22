//! Every change the CLI can ask the management API for.
//!
//! Each function validates its input and returns a [`Change`]: `--dry-run` prints it, sending
//! it returns the typed answer. A change with a `request_id` can be repeated safely with the
//! same ID, so the ID is part of the answer and of every error.

use std::marker::PhantomData;

use agent_devbox_protocol::{
    app_routes, is_valid_app_slug, AccessChangeRequest, AccessChangeResponse, AccessScope,
    AdminPauseRequest, AppCreateRequest, AppCreateResponse, AppRestoreRequest, AppRestoreResponse,
    ConfirmationRequired, ErrorCode, ReconcileReport, ReleaseCreateRequest, ReleasePromoteRequest,
    RollbackRequest, MAX_APP_SLUG_LEN,
};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::client::{app_path, fill, ApiClient};
use crate::config::parse_env_id;
use crate::error::{CliError, CliResult};
use crate::ids::{request_id_or_new, validate_commit};

/// One validated request that changes something, answered with a `T`.
pub struct Change<T> {
    pub action: &'static str,
    pub method: Method,
    pub path: String,
    /// `Null` for a route without a body.
    pub body: Value,
    answer: PhantomData<fn() -> T>,
}

impl<T> Change<T> {
    fn post(action: &'static str, path: String, body: impl Serialize) -> Self {
        Self {
            action,
            method: Method::POST,
            path,
            body: json!(body),
            answer: PhantomData,
        }
    }

    fn request_id(&self) -> Option<&str> {
        self.body.get("request_id")?.as_str()
    }
}

impl<T: Serialize + DeserializeOwned> Change<T> {
    pub async fn send(&self, client: &ApiClient) -> CliResult<T> {
        let body = (!self.body.is_null()).then_some(&self.body);
        client
            .call(self.method.clone(), &self.path, body)
            .await
            .map_err(|err| match self.request_id() {
                Some(id) => err.with_request_id(id),
                None => err,
            })
    }

    /// `answer` as JSON with the request ID added.
    pub fn answer_json(&self, answer: &T) -> Value {
        let mut v = json!(answer);
        if let (Some(id), Value::Object(map)) = (self.request_id(), &mut v) {
            map.insert("request_id".into(), json!(id));
        }
        v
    }
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::new(ErrorCode::InvalidInput, message)
}

fn non_empty(field: &str, value: &str) -> CliResult<()> {
    if value.trim().is_empty() {
        return Err(invalid(format!("{field} must not be empty")));
    }
    Ok(())
}

// -- Apps -------------------------------------------------------------------------------

pub fn app_create(
    name: String,
    purpose: String,
    env_id: String,
    slug: Option<String>,
    template: Option<String>,
    request_id: Option<String>,
) -> CliResult<Change<AppCreateResponse>> {
    non_empty("name", &name)?;
    non_empty("purpose", &purpose)?;
    parse_env_id(&env_id)?;
    if let Some(slug) = slug.as_deref().filter(|s| !is_valid_app_slug(s)) {
        return Err(invalid(format!(
            "invalid slug `{slug}`: use up to {MAX_APP_SLUG_LEN} lowercase letters, digits and `-`"
        )));
    }
    let body = AppCreateRequest {
        request_id: request_id_or_new(request_id)?,
        name,
        purpose,
        env_id,
        template,
        slug,
    };
    Ok(Change::post("app_create", app_routes::APPS.into(), body))
}

pub fn app_restore(
    app: &str,
    commit: String,
    request_id: Option<String>,
) -> CliResult<Change<AppRestoreResponse>> {
    validate_commit(&commit)?;
    let body = AppRestoreRequest {
        request_id: request_id_or_new(request_id)?,
        commit,
    };
    let path = app_path(app_routes::APP_RESTORE, app)?;
    Ok(Change::post("app_restore", path, body))
}

pub fn deploy_dev(
    app: &str,
    commit: Option<String>,
    request_id: Option<String>,
) -> CliResult<Change<Value>> {
    if let Some(commit) = &commit {
        validate_commit(commit)?;
    }
    let body = ReleaseCreateRequest {
        request_id: request_id_or_new(request_id)?,
        commit,
    };
    let path = app_path(app_routes::APP_RELEASES, app)?;
    Ok(Change::post("deploy_dev", path, body))
}

/// Never promotes by itself: the answer names the browser page where the owner confirms.
pub fn release_request(
    app: &str,
    number: u32,
    request_id: Option<String>,
) -> CliResult<Change<ConfirmationRequired>> {
    let body = ReleasePromoteRequest {
        request_id: request_id_or_new(request_id)?,
    };
    let path = app_path(app_routes::APP_RELEASE_PROMOTE, app)?;
    let path = fill(&path, &[("number", &number.to_string())]);
    Ok(Change::post("release_request", path, body))
}

/// Like [`release_request`], only a browser confirmation changes production.
pub fn release_rollback(
    app: &str,
    to: Option<u32>,
    request_id: Option<String>,
) -> CliResult<Change<ConfirmationRequired>> {
    let body = RollbackRequest {
        request_id: request_id_or_new(request_id)?,
        to,
    };
    let path = app_path(app_routes::APP_ROLLBACK, app)?;
    Ok(Change::post("release_rollback", path, body))
}

/// Production, or review release `review`.
pub fn scope(review: Option<u32>) -> AccessScope {
    match review {
        Some(release) => AccessScope::Review { release },
        None => AccessScope::Prod,
    }
}

/// Grants (`grant`) or revokes viewers. Whoever is added gets in only after confirmation.
pub fn access_change(
    app: &str,
    grant: bool,
    principals: Vec<String>,
    review: Option<u32>,
    request_id: Option<String>,
) -> CliResult<Change<AccessChangeResponse>> {
    for p in &principals {
        if p.trim().is_empty() || p.len() > 256 || p.chars().any(char::is_control) {
            return Err(invalid(format!("invalid principal `{p}`")));
        }
    }
    let (action, add, remove) = if grant {
        ("access_grant", principals, Vec::new())
    } else {
        ("access_revoke", Vec::new(), principals)
    };
    let body = AccessChangeRequest {
        request_id: request_id_or_new(request_id)?,
        scope: scope(review),
        add,
        remove,
    };
    let path = app_path(app_routes::APP_ACCESS, app)?;
    Ok(Change::post(action, path, body))
}

// -- Administration ---------------------------------------------------------------------

pub fn admin_pause(app: &str, reason: String) -> CliResult<Change<Value>> {
    non_empty("--reason", &reason)?;
    let path = app_path(app_routes::ADMIN_APP_PAUSE, app)?;
    Ok(Change::post(
        "admin_pause",
        path,
        AdminPauseRequest { reason },
    ))
}

pub fn admin_resume(app: &str) -> CliResult<Change<Value>> {
    let path = app_path(app_routes::ADMIN_APP_RESUME, app)?;
    Ok(Change::post("admin_resume", path, ()))
}

/// `after_restore` also suspends every grant and invalidates outstanding confirmations.
pub fn admin_reconcile(after_restore: bool) -> Change<ReconcileReport> {
    let query = if after_restore {
        "?after_restore=true"
    } else {
        ""
    };
    let path = format!("{}{query}", app_routes::ADMIN_RECONCILE);
    Change::post("admin_reconcile", path, ())
}
