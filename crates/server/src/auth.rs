use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_devbox_protocol::{AccessSpec, DirectoryKind, GroupRef, PrincipalKind};
use async_trait::async_trait;
use axum::http::HeaderMap;
use chrono::Utc;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::error::ApiError;

pub const DEFAULT_DIRECTORY_CACHE_TTL_SECS: u64 = 60;
const MAX_DIRECTORY_CACHE_ENTRIES: usize = 4096;

/// Seeded dev-directory identities matching plan §8 / Winbox test personas.
pub const DEV_BOB_PRINCIPAL_ID: &str = "00000000-0000-0000-0000-00000000b0b1";
pub const DEV_BOB_UPN: &str = "bob@contoso.com";
pub const DEV_CAROL_PRINCIPAL_ID: &str = "00000000-0000-0000-0000-00000000c0c1";
pub const DEV_CAROL_UPN: &str = "carol@contoso.com";
pub const DEV_GROUP_FI_ID: &str = "11111111-1111-1111-1111-111111111111";
pub const DEV_GROUP_FI_NAME: &str = "sg-fi-dev-data";
pub const DEV_GROUP_RISK_ID: &str = "22222222-2222-2222-2222-222222222222";
pub const DEV_GROUP_RISK_NAME: &str = "sg-risk-dev-ro";
/// Seeded app administrator (`--admin-group` defaults to this group under `--dev-auth`).
pub const DEV_DANA_PRINCIPAL_ID: &str = "00000000-0000-0000-0000-00000000da1a";
pub const DEV_DANA_UPN: &str = "dana@contoso.com";
pub const DEV_GROUP_ADMIN_ID: &str = "33333333-3333-3333-3333-333333333333";
pub const DEV_GROUP_ADMIN_NAME: &str = "sg-adb-app-admins";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub principal_id: String,
    pub upn: String,
    pub display_name: String,
    pub directory: DirectoryKind,
    pub enabled: bool,
    pub groups: Vec<GroupRef>,
}

#[derive(Debug, Error, Clone)]
pub enum DirectoryError {
    #[error("directory unavailable: {0}")]
    Unavailable(String),
    #[error("user not found: {0}")]
    NotFound(String),
}

/// A user or security group found by name, for an app access grant. Grants store `id`,
/// never the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPrincipal {
    pub kind: PrincipalKind,
    /// AD objectGUID or Entra object ID.
    pub id: String,
    pub display_name: String,
    /// Users only.
    pub upn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessEvaluation {
    pub allowed: bool,
    pub matched_groups: Vec<GroupRef>,
    pub missing_groups: Vec<GroupRef>,
}

/// Evaluates access strictly by stable group object `id` (objectGUID / Entra OID),
/// NEVER by bare CN / display name.
pub fn evaluate_access(identity: &CallerIdentity, access: &AccessSpec) -> AccessEvaluation {
    if !identity.enabled || identity.directory != access.directory {
        return AccessEvaluation {
            allowed: false,
            matched_groups: Vec::new(),
            missing_groups: access.required_groups.clone(),
        };
    }

    let mut matched = Vec::new();
    let mut missing = Vec::new();

    for req in &access.required_groups {
        if identity.groups.iter().any(|g| g.id == req.id) {
            matched.push(req.clone());
        } else {
            missing.push(req.clone());
        }
    }

    AccessEvaluation {
        allowed: missing.is_empty(),
        matched_groups: matched,
        missing_groups: missing,
    }
}

#[cfg(all(feature = "kerberos", target_os = "linux"))]
mod ad;
#[cfg(all(feature = "kerberos", target_os = "linux"))]
pub use ad::AdLdapDirectoryClient;
mod graph;
pub use graph::EntraGraphDirectoryClient;
pub mod ldap_filter;

impl From<DirectoryError> for ApiError {
    fn from(err: DirectoryError) -> Self {
        match err {
            DirectoryError::Unavailable(msg) => Self::directory_unavailable(msg),
            DirectoryError::NotFound(_) => Self::unauthorized("account unavailable"),
        }
    }
}

pub fn configured(
    cfg: &crate::config::DirectoryConfig,
) -> anyhow::Result<Arc<dyn DirectoryClient>> {
    let graph = if cfg.entra_tenant_id.is_some() {
        Some(Arc::new(CachedDirectoryClient::with_default_ttl(Arc::new(
            EntraGraphDirectoryClient::new(cfg)?,
        ))) as Arc<dyn DirectoryClient>)
    } else {
        None
    };
    if cfg.ldap_url.is_some() {
        #[cfg(all(feature = "kerberos", target_os = "linux"))]
        return Ok(Arc::new(HybridDirectory {
            ad: Arc::new(CachedDirectoryClient::with_default_ttl(Arc::new(
                AdLdapDirectoryClient::new(cfg)?,
            ))),
            graph,
        }));
        #[cfg(not(all(feature = "kerberos", target_os = "linux")))]
        anyhow::bail!("LDAP requires the Linux kerberos feature");
    }
    graph.ok_or_else(|| anyhow::anyhow!("configure LDAP or Entra for API authentication"))
}

#[cfg(any(test, all(feature = "kerberos", target_os = "linux")))]
struct HybridDirectory {
    ad: Arc<dyn DirectoryClient>,
    graph: Option<Arc<dyn DirectoryClient>>,
}
#[cfg(any(test, all(feature = "kerberos", target_os = "linux")))]
#[async_trait]
impl DirectoryClient for HybridDirectory {
    fn accepts_kerberos(&self) -> bool {
        true
    }
    async fn lookup_by_principal_id(&self, id: &str) -> Result<CallerIdentity, DirectoryError> {
        self.ad.lookup_by_principal_id(id).await
    }
    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError> {
        self.ad.lookup_by_upn(upn).await
    }
    async fn lookup_by_principal_id_fresh(
        &self,
        id: &str,
    ) -> Result<CallerIdentity, DirectoryError> {
        self.ad.lookup_by_principal_id_fresh(id).await
    }
    async fn resolve_principal(
        &self,
        directory: DirectoryKind,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        match directory {
            DirectoryKind::Ad => self.ad.resolve_principal(directory, kind, query).await,
            DirectoryKind::Entra => {
                self.graph
                    .as_ref()
                    .ok_or_else(|| DirectoryError::Unavailable("Entra not configured".into()))?
                    .resolve_principal(directory, kind, query)
                    .await
            }
        }
    }
    async fn for_access(
        &self,
        identity: &CallerIdentity,
        kind: DirectoryKind,
        fresh: bool,
    ) -> Result<CallerIdentity, DirectoryError> {
        if kind == DirectoryKind::Ad {
            return Ok(identity.clone());
        }
        let graph = self
            .graph
            .as_ref()
            .ok_or_else(|| DirectoryError::Unavailable("Entra not configured".into()))?;
        if fresh {
            graph
                .lookup_by_principal_id_fresh(&identity.principal_id)
                .await
        } else {
            graph.lookup_by_principal_id(&identity.principal_id).await
        }
    }
}

#[async_trait]
pub trait DirectoryClient: Send + Sync {
    fn accepts_kerberos(&self) -> bool {
        false
    }
    async fn for_access(
        &self,
        identity: &CallerIdentity,
        kind: DirectoryKind,
        _fresh: bool,
    ) -> Result<CallerIdentity, DirectoryError> {
        if identity.directory != kind {
            return Err(DirectoryError::Unavailable(
                "directory not configured".into(),
            ));
        }
        Ok(identity.clone())
    }
    async fn lookup_by_principal_id(
        &self,
        principal_id: &str,
    ) -> Result<CallerIdentity, DirectoryError>;

    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError>;

    /// Uncached live lookup used by the background revocation sweep.
    async fn lookup_by_principal_id_fresh(
        &self,
        principal_id: &str,
    ) -> Result<CallerIdentity, DirectoryError> {
        self.lookup_by_principal_id(principal_id).await
    }

    /// Finds a user by UPN or sAMAccountName, or a security group by name, in `directory`.
    /// Never cached: a grant is bound to what the directory says at the time of the request.
    async fn resolve_principal(
        &self,
        directory: DirectoryKind,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        let _ = (directory, kind, query);
        Err(DirectoryError::Unavailable(
            "this directory cannot resolve names".into(),
        ))
    }
}

struct CacheEntry {
    identity: CallerIdentity,
    expires_at: Instant,
}

/// Bounded TTL cache (default 60s) wrapping any `DirectoryClient`.
/// **Fails closed**: on any directory error, returns `DirectoryError::Unavailable`
/// rather than serving stale cached membership.
pub struct CachedDirectoryClient<D> {
    inner: Arc<D>,
    ttl: Duration,
    by_id: RwLock<HashMap<String, CacheEntry>>,
    by_upn: RwLock<HashMap<String, CacheEntry>>,
}

impl<D: DirectoryClient> CachedDirectoryClient<D> {
    pub fn new(inner: Arc<D>, ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            by_id: RwLock::new(HashMap::new()),
            by_upn: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_default_ttl(inner: Arc<D>) -> Self {
        Self::new(inner, Duration::from_secs(DEFAULT_DIRECTORY_CACHE_TTL_SECS))
    }

    pub fn inner(&self) -> &Arc<D> {
        &self.inner
    }

    pub async fn invalidate_principal(&self, principal_id: &str) {
        self.by_id.write().await.remove(principal_id);
        self.by_upn
            .write()
            .await
            .retain(|_, entry| entry.identity.principal_id != principal_id);
    }

    async fn cache(
        &self,
        index: &RwLock<HashMap<String, CacheEntry>>,
        key: &str,
        identity: &CallerIdentity,
    ) {
        let mut entries = index.write().await;
        let now = Instant::now();
        if entries.len() >= MAX_DIRECTORY_CACHE_ENTRIES {
            entries.retain(|_, v| v.expires_at > now);
            if entries.len() >= MAX_DIRECTORY_CACHE_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            key.to_owned(),
            CacheEntry {
                identity: identity.clone(),
                expires_at: now + self.ttl,
            },
        );
    }
}

#[async_trait]
impl<D: DirectoryClient> DirectoryClient for CachedDirectoryClient<D> {
    async fn lookup_by_principal_id(
        &self,
        principal_id: &str,
    ) -> Result<CallerIdentity, DirectoryError> {
        {
            let cache = self.by_id.read().await;
            if let Some(entry) = cache.get(principal_id) {
                if entry.expires_at > Instant::now() {
                    return Ok(entry.identity.clone());
                }
            }
        }
        // Fail closed on any error — never return stale membership.
        match self.inner.lookup_by_principal_id(principal_id).await {
            Ok(identity) => {
                self.cache(&self.by_id, principal_id, &identity).await;
                Ok(identity)
            }
            Err(err) => {
                self.invalidate_principal(principal_id).await;
                Err(err)
            }
        }
    }

    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError> {
        let key = upn.to_ascii_lowercase();
        {
            let cache = self.by_upn.read().await;
            if let Some(entry) = cache.get(&key) {
                if entry.expires_at > Instant::now() {
                    return Ok(entry.identity.clone());
                }
            }
        }
        match self.inner.lookup_by_upn(upn).await {
            Ok(identity) => {
                // The returned display UPN need not be the Kerberos logon name.
                self.cache(&self.by_upn, &key, &identity).await;
                Ok(identity)
            }
            Err(err) => {
                let mut by_upn = self.by_upn.write().await;
                by_upn.remove(&key);
                Err(err)
            }
        }
    }

    async fn resolve_principal(
        &self,
        directory: DirectoryKind,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        self.inner.resolve_principal(directory, kind, query).await
    }

    async fn lookup_by_principal_id_fresh(
        &self,
        principal_id: &str,
    ) -> Result<CallerIdentity, DirectoryError> {
        match self.inner.lookup_by_principal_id_fresh(principal_id).await {
            Ok(identity) => {
                self.invalidate_principal(principal_id).await;
                self.cache(&self.by_id, principal_id, &identity).await;
                Ok(identity)
            }
            Err(err) => {
                self.invalidate_principal(principal_id).await;
                Err(err)
            }
        }
    }
}

struct DevDirectoryData {
    users: HashMap<String, CallerIdentity>,
    unavailable_reason: Option<String>,
}

/// Seeded development directory with Bob (`sg-fi-dev-data`, `sg-risk-dev-ro`),
/// Carol (no SBU groups) and Dana (app administrators), plus dynamic mutators for
/// revocation and outage tests.
#[derive(Clone)]
pub struct StaticDevDirectory {
    inner: Arc<RwLock<DevDirectoryData>>,
}

impl StaticDevDirectory {
    pub fn seeded() -> Self {
        let mut users = HashMap::new();
        let bob = CallerIdentity {
            principal_id: DEV_BOB_PRINCIPAL_ID.to_string(),
            upn: DEV_BOB_UPN.to_string(),
            display_name: "Bob Builder".to_string(),
            directory: DirectoryKind::Ad,
            enabled: true,
            groups: vec![
                GroupRef {
                    id: DEV_GROUP_FI_ID.to_string(),
                    name: DEV_GROUP_FI_NAME.to_string(),
                },
                GroupRef {
                    id: DEV_GROUP_RISK_ID.to_string(),
                    name: DEV_GROUP_RISK_NAME.to_string(),
                },
            ],
        };
        let carol = CallerIdentity {
            principal_id: DEV_CAROL_PRINCIPAL_ID.to_string(),
            upn: DEV_CAROL_UPN.to_string(),
            display_name: "Carol Analyst".to_string(),
            directory: DirectoryKind::Ad,
            enabled: true,
            groups: Vec::new(),
        };
        let dana = CallerIdentity {
            principal_id: DEV_DANA_PRINCIPAL_ID.to_string(),
            upn: DEV_DANA_UPN.to_string(),
            display_name: "Dana Admin".to_string(),
            directory: DirectoryKind::Ad,
            enabled: true,
            groups: vec![GroupRef {
                id: DEV_GROUP_ADMIN_ID.to_string(),
                name: DEV_GROUP_ADMIN_NAME.to_string(),
            }],
        };
        users.insert(bob.principal_id.clone(), bob);
        users.insert(carol.principal_id.clone(), carol);
        users.insert(dana.principal_id.clone(), dana);
        Self {
            inner: Arc::new(RwLock::new(DevDirectoryData {
                users,
                unavailable_reason: None,
            })),
        }
    }

    pub async fn upsert_user(&self, identity: CallerIdentity) {
        let mut data = self.inner.write().await;
        data.users.insert(identity.principal_id.clone(), identity);
    }

    pub async fn set_groups(&self, principal_id: &str, groups: Vec<GroupRef>) {
        let mut data = self.inner.write().await;
        if let Some(user) = data.users.get_mut(principal_id) {
            user.groups = groups;
        }
    }

    pub async fn remove_group(&self, principal_id: &str, group_id: &str) {
        let mut data = self.inner.write().await;
        if let Some(user) = data.users.get_mut(principal_id) {
            user.groups.retain(|g| g.id != group_id);
        }
    }

    pub async fn set_enabled(&self, principal_id: &str, enabled: bool) {
        let mut data = self.inner.write().await;
        if let Some(user) = data.users.get_mut(principal_id) {
            user.enabled = enabled;
        }
    }

    pub async fn set_unavailable(&self, reason: Option<String>) {
        let mut data = self.inner.write().await;
        data.unavailable_reason = reason;
    }
}

#[async_trait]
impl DirectoryClient for StaticDevDirectory {
    async fn lookup_by_principal_id(
        &self,
        principal_id: &str,
    ) -> Result<CallerIdentity, DirectoryError> {
        let data = self.inner.read().await;
        if let Some(reason) = &data.unavailable_reason {
            return Err(DirectoryError::Unavailable(reason.clone()));
        }
        data.users
            .get(principal_id)
            .cloned()
            .ok_or_else(|| DirectoryError::NotFound(principal_id.to_string()))
    }

    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError> {
        let data = self.inner.read().await;
        if let Some(reason) = &data.unavailable_reason {
            return Err(DirectoryError::Unavailable(reason.clone()));
        }
        let target = upn.to_ascii_lowercase();
        data.users
            .values()
            .find(|u| u.upn.to_ascii_lowercase() == target)
            .cloned()
            .ok_or_else(|| DirectoryError::NotFound(upn.to_string()))
    }

    /// Users by UPN or by the UPN's local part (the dev stand-in for sAMAccountName, with
    /// or without a `DOMAIN\` prefix); groups by name, from the groups users belong to.
    async fn resolve_principal(
        &self,
        _directory: DirectoryKind,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        let data = self.inner.read().await;
        if let Some(reason) = &data.unavailable_reason {
            return Err(DirectoryError::Unavailable(reason.clone()));
        }
        let query = query.trim();
        let not_found = || DirectoryError::NotFound(query.to_string());
        match kind {
            PrincipalKind::User => {
                let account = query.rsplit_once('\\').map_or(query, |(_, a)| a);
                let mut matches: Vec<&CallerIdentity> = data
                    .users
                    .values()
                    .filter(|u| {
                        if account.contains('@') {
                            u.upn.eq_ignore_ascii_case(account)
                        } else {
                            u.upn
                                .split_once('@')
                                .is_some_and(|(local, _)| local.eq_ignore_ascii_case(account))
                        }
                    })
                    .collect();
                if matches.len() != 1 {
                    return Err(not_found());
                }
                let user = matches.remove(0);
                Ok(ResolvedPrincipal {
                    kind: PrincipalKind::User,
                    id: user.principal_id.clone(),
                    display_name: user.display_name.clone(),
                    upn: Some(user.upn.clone()),
                })
            }
            PrincipalKind::Group => {
                let group = data
                    .users
                    .values()
                    .flat_map(|u| u.groups.iter())
                    .find(|g| g.name.eq_ignore_ascii_case(query))
                    .ok_or_else(not_found)?;
                Ok(ResolvedPrincipal {
                    kind: PrincipalKind::Group,
                    id: group.id.clone(),
                    display_name: group.name.clone(),
                    upn: None,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// JWT Claims & Signing Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserJwtClaims {
    pub kind: String, // "user"
    pub sub: String,  // principal_id
    pub upn: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodTokenClaims {
    pub kind: String, // "pod"
    pub ws_id: String,
    pub generation: u64,
    pub owner_id: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelTicketClaims {
    pub kind: String, // "tunnel"
    pub jti: String,
    pub ws_id: String,
    pub generation: u64,
    pub owner_id: String,
    pub pod_addr: String,
    pub iat: i64,
    pub exp: i64,
    /// An app workspace's writer session when the ticket was issued; the relay checks it
    /// is still the live one before connecting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_session: Option<String>,
}

pub fn sign_user_jwt(
    secret: &str,
    principal_id: &str,
    upn: &str,
    ttl_secs: i64,
) -> anyhow::Result<String> {
    let now = Utc::now().timestamp();
    let claims = UserJwtClaims {
        kind: "user".to_string(),
        sub: principal_id.to_string(),
        upn: upn.to_string(),
        iat: now,
        exp: now + ttl_secs,
        jti: Uuid::new_v4().to_string(),
    };
    Ok(encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )?)
}

pub fn verify_user_jwt(secret: &str, token: &str) -> Result<UserJwtClaims, ApiError> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = true;
    validation.leeway = 5;
    let data = decode::<UserJwtClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|_| ApiError::unauthorized("invalid or expired bearer token"))?;
    if data.claims.kind != "user" {
        return Err(ApiError::unauthorized("unexpected token kind"));
    }
    Ok(data.claims)
}

pub fn sign_pod_token(
    secret: &str,
    ws_id: &str,
    generation: u64,
    owner_id: &str,
    ttl_secs: i64,
) -> anyhow::Result<String> {
    let now = Utc::now().timestamp();
    let claims = PodTokenClaims {
        kind: "pod".to_string(),
        ws_id: ws_id.to_string(),
        generation,
        owner_id: owner_id.to_string(),
        iat: now,
        exp: now + ttl_secs,
        jti: Uuid::new_v4().to_string(),
    };
    Ok(encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )?)
}

pub fn verify_pod_token(secret: &str, token: &str) -> Result<PodTokenClaims, ApiError> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = true;
    validation.leeway = 5;
    let data = decode::<PodTokenClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|_| ApiError::unauthorized("invalid or expired pod workspace token"))?;
    if data.claims.kind != "pod" {
        return Err(ApiError::unauthorized("unexpected token kind"));
    }
    Ok(data.claims)
}

pub fn sign_tunnel_ticket(
    secret: &str,
    ws_id: &str,
    generation: u64,
    owner_id: &str,
    pod_addr: &str,
    ttl_secs: i64,
    editor_session: Option<&str>,
) -> anyhow::Result<(String, chrono::DateTime<Utc>)> {
    let now = Utc::now();
    let exp_dt = now + chrono::Duration::seconds(ttl_secs);
    let claims = TunnelTicketClaims {
        kind: "tunnel".to_string(),
        jti: Uuid::new_v4().to_string(),
        ws_id: ws_id.to_string(),
        generation,
        owner_id: owner_id.to_string(),
        pod_addr: pod_addr.to_string(),
        iat: now.timestamp(),
        exp: exp_dt.timestamp(),
        editor_session: editor_session.map(str::to_string),
    };
    let token = encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )?;
    Ok((token, exp_dt))
}

pub fn verify_tunnel_ticket(secret: &str, ticket: &str) -> Result<TunnelTicketClaims, ApiError> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = true;
    validation.leeway = 2;
    let data = decode::<TunnelTicketClaims>(
        ticket,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|_| ApiError::unauthorized("invalid or expired tunnel ticket"))?;
    if data.claims.kind != "tunnel" {
        return Err(ApiError::unauthorized("unexpected ticket kind"));
    }
    Ok(data.claims)
}

/// Parses `X-Dev-Groups` header entries (`id:name` or `id=name` or bare `id`, comma-separated).
fn parse_dev_groups(raw: &str) -> Vec<GroupRef> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            if let Some((id, name)) = entry.split_once(':').or_else(|| entry.split_once('=')) {
                GroupRef {
                    id: id.trim().to_string(),
                    name: name.trim().to_string(),
                }
            } else {
                GroupRef {
                    id: entry.to_string(),
                    name: entry.to_string(),
                }
            }
        })
        .collect()
}

pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let val = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, token) = val.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() {
        Some(token.trim())
    } else {
        None
    }
}

/// Authenticate each request independently, never the proxy connection.
pub async fn authenticate_request(
    headers: &HeaderMap,
    directory: &dyn DirectoryClient,
    jwt_secret: &str,
    dev_auth: bool,
) -> Result<(CallerIdentity, Option<String>), ApiError> {
    if let Some((scheme, token)) = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split_once(' '))
    {
        if scheme.eq_ignore_ascii_case("negotiate") {
            #[cfg(all(feature = "kerberos", target_os = "linux"))]
            {
                if dev_auth || !directory.accepts_kerberos() {
                    return Err(ApiError::unauthorized("Kerberos requires AD"));
                }
                let (principal, answer) = ad::accept(token).await?;
                let identity = directory.lookup_by_upn(&principal).await?;
                if !identity.enabled {
                    return Err(ApiError::unauthorized("account disabled"));
                }
                return Ok((identity, answer));
            }
            #[cfg(not(all(feature = "kerberos", target_os = "linux")))]
            {
                let _ = token;
                return Err(ApiError::unauthorized("Kerberos unavailable"));
            }
        }
    }
    authenticate_user(headers, directory, jwt_secret, dev_auth)
        .await
        .map(|caller| (caller, None))
}

pub async fn authenticate_user(
    headers: &HeaderMap,
    directory: &dyn DirectoryClient,
    jwt_secret: &str,
    dev_auth: bool,
) -> Result<CallerIdentity, ApiError> {
    // 1. Bearer JWT (machine/dev token)
    if let Some(bearer) = extract_bearer_token(headers) {
        let claims = verify_user_jwt(jwt_secret, bearer)?;
        let identity = directory
            .lookup_by_principal_id(&claims.sub)
            .await
            .map_err(|e| match e {
                DirectoryError::Unavailable(msg) => ApiError::directory_unavailable(msg),
                DirectoryError::NotFound(_) => {
                    ApiError::unauthorized("user not found in directory")
                }
            })?;
        if !identity.enabled {
            return Err(ApiError::unauthorized("account is disabled"));
        }
        return Ok(identity);
    }

    // 3. Explicit dev-auth header opt-in (NEVER enabled unless --dev-auth is passed).
    if dev_auth {
        if let Some(dev_user) = headers
            .get("x-dev-user")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let dev_groups = headers
                .get("x-dev-groups")
                .and_then(|v| v.to_str().ok())
                .map(parse_dev_groups);

            let lookup = if dev_user.contains('@') {
                directory.lookup_by_upn(dev_user).await
            } else {
                directory.lookup_by_principal_id(dev_user).await
            };

            match lookup {
                Ok(mut identity) => {
                    if !identity.enabled {
                        return Err(ApiError::unauthorized("account is disabled"));
                    }
                    if let Some(groups) = dev_groups {
                        identity.groups = groups;
                    }
                    return Ok(identity);
                }
                Err(DirectoryError::Unavailable(msg)) => {
                    return Err(ApiError::directory_unavailable(msg));
                }
                Err(DirectoryError::NotFound(_)) => {
                    if let Some(groups) = dev_groups {
                        let upn = if dev_user.contains('@') {
                            dev_user.to_string()
                        } else {
                            format!("{dev_user}@contoso.com")
                        };
                        return Ok(CallerIdentity {
                            principal_id: dev_user.to_string(),
                            upn,
                            display_name: dev_user.to_string(),
                            directory: DirectoryKind::Ad,
                            enabled: true,
                            groups,
                        });
                    }
                    return Err(ApiError::unauthorized("dev user not found in directory"));
                }
            }
        }
    }

    Err(ApiError::unauthorized("missing authentication credentials"))
}

/// Validates the internal service secret (`X-Internal-Secret`) used between `api` and `tunnel`.
pub fn verify_internal_secret(headers: &HeaderMap, expected: &str) -> Result<(), ApiError> {
    let provided = headers
        .get("x-internal-secret")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("missing X-Internal-Secret header"))?;
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err(ApiError::unauthorized("invalid X-Internal-Secret header"));
    }
    Ok(())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn environment_authority_is_explicit_and_sweep_bypasses_cache() {
        let ad = Arc::new(StaticDevDirectory::seeded());
        let graph = Arc::new(StaticDevDirectory::seeded());
        let bob = ad.lookup_by_upn(DEV_BOB_UPN).await.unwrap();
        graph
            .upsert_user(CallerIdentity {
                directory: DirectoryKind::Entra,
                ..bob.clone()
            })
            .await;
        let client = HybridDirectory {
            ad,
            graph: Some(Arc::new(CachedDirectoryClient::with_default_ttl(
                graph.clone(),
            ))),
        };
        let check = client
            .for_access(&bob, DirectoryKind::Entra, false)
            .await
            .unwrap();
        assert_eq!(check.directory, DirectoryKind::Entra);
        graph.set_groups(&bob.principal_id, vec![]).await;
        assert!(client
            .for_access(&bob, DirectoryKind::Entra, true)
            .await
            .unwrap()
            .groups
            .is_empty());
        assert!(!client
            .for_access(&bob, DirectoryKind::Ad, false)
            .await
            .unwrap()
            .groups
            .is_empty());
    }

    #[test]
    fn matches_strictly_by_stable_group_id_never_cn() {
        let identity = CallerIdentity {
            principal_id: "user-1".to_string(),
            upn: "user@contoso.com".to_string(),
            display_name: "User".to_string(),
            directory: DirectoryKind::Ad,
            enabled: true,
            groups: vec![GroupRef {
                // Same display name, WRONG stable object ID -> must be denied!
                id: "99999999-9999-9999-9999-999999999999".to_string(),
                name: DEV_GROUP_FI_NAME.to_string(),
            }],
        };
        let access = AccessSpec {
            directory: DirectoryKind::Ad,
            required_groups: vec![GroupRef {
                id: DEV_GROUP_FI_ID.to_string(),
                name: DEV_GROUP_FI_NAME.to_string(),
            }],
            request_url: "https://access.contoso.internal/request/sg-fi-dev-data".to_string(),
            request_instructions: "Request access".to_string(),
        };
        let eval = evaluate_access(&identity, &access);
        assert!(!eval.allowed);
        assert!(eval.matched_groups.is_empty());
        assert_eq!(eval.missing_groups.len(), 1);
    }

    #[tokio::test]
    async fn cache_fails_closed_on_directory_error() {
        let dev = Arc::new(StaticDevDirectory::seeded());
        let cached = CachedDirectoryClient::new(dev.clone(), Duration::from_secs(60));

        // Warm cache
        let bob = cached.lookup_by_upn(DEV_BOB_UPN).await.unwrap();
        assert_eq!(bob.principal_id, DEV_BOB_PRINCIPAL_ID);

        // Fresh lookup bypasses cache after mutation
        dev.remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
            .await;
        let fresh = cached
            .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
            .await
            .unwrap();
        assert!(!fresh.groups.iter().any(|g| g.id == DEV_GROUP_FI_ID));

        let login = cached.lookup_by_upn(DEV_BOB_UPN).await.unwrap();
        assert!(!login.groups.iter().any(|g| g.id == DEV_GROUP_FI_ID));

        // Outage fails closed even if cached earlier
        dev.set_unavailable(Some("ldap timeout".to_string())).await;
        let err = cached
            .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
            .await
            .unwrap_err();
        assert!(matches!(err, DirectoryError::Unavailable(_)));
        let err2 = cached
            .lookup_by_principal_id(DEV_BOB_PRINCIPAL_ID)
            .await
            .unwrap_err();
        assert!(matches!(err2, DirectoryError::Unavailable(_)));
        assert!(matches!(
            cached.lookup_by_upn(DEV_BOB_UPN).await,
            Err(DirectoryError::Unavailable(_))
        ));
    }
}
