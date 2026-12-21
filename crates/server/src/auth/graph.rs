use super::{
    CallerIdentity, DirectoryClient, DirectoryError, DirectoryKind, GroupRef, PrincipalKind,
    ResolvedPrincipal,
};
use crate::config::DirectoryConfig;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{Client, Url};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use uuid::Uuid;

const GRAPH: &str = "https://graph.microsoft.com/v1.0/";
enum Credential {
    Secret(String),
    Federated(PathBuf),
}
pub struct EntraGraphDirectoryClient {
    http: Client,
    root: Url,
    token_url: String,
    client_id: String,
    credential: Credential,
    // PORT: hybrid deployments must sync AD objectGUID as the immutable source anchor.
    hybrid: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    id: Uuid,
    display_name: String,
    user_principal_name: String,
    account_enabled: bool,
    on_premises_immutable_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    id: Uuid,
    display_name: String,
    security_enabled: bool,
}
#[derive(Deserialize)]
struct Page<T> {
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}
#[derive(Deserialize)]
struct Token {
    access_token: String,
}

fn unavailable() -> DirectoryError {
    DirectoryError::Unavailable("Graph request failed".into())
}
fn missing() -> DirectoryError {
    DirectoryError::NotFound("account unavailable".into())
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NamedUser {
    id: Uuid,
    display_name: String,
    user_principal_name: String,
}

/// OData string literal: a quote is doubled, so a name cannot end the literal.
fn odata_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The one Graph request that resolves a name. `true` when the answer is a single object
/// rather than a filtered page.
fn resolve_url(
    root: &Url,
    kind: PrincipalKind,
    query: &str,
) -> Result<(Url, bool), DirectoryError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(missing());
    }
    match kind {
        PrincipalKind::User if query.contains('@') => {
            let mut url = root.join("users").map_err(|_| unavailable())?;
            url.path_segments_mut()
                .map_err(|_| unavailable())?
                .push(query);
            url.query_pairs_mut()
                .append_pair("$select", "id,displayName,userPrincipalName");
            Ok((url, true))
        }
        PrincipalKind::User => {
            let account = query.rsplit_once('\\').map_or(query, |(_, a)| a);
            let mut url = root.join("users").map_err(|_| unavailable())?;
            url.query_pairs_mut()
                .append_pair(
                    "$filter",
                    &format!("onPremisesSamAccountName eq {}", odata_quote(account)),
                )
                .append_pair("$select", "id,displayName,userPrincipalName")
                .append_pair("$count", "true");
            Ok((url, false))
        }
        PrincipalKind::Group => {
            let mut url = root.join("groups").map_err(|_| unavailable())?;
            url.query_pairs_mut()
                .append_pair(
                    "$filter",
                    &format!(
                        "displayName eq {} and securityEnabled eq true",
                        odata_quote(query)
                    ),
                )
                .append_pair("$select", "id,displayName,securityEnabled")
                .append_pair("$count", "true");
            Ok((url, false))
        }
    }
}

fn safe_graph(root: &Url, url: &Url) -> bool {
    url.origin() == root.origin()
        && url.path().starts_with(root.path())
        && url.username().is_empty()
        && url.password().is_none()
}

impl EntraGraphDirectoryClient {
    pub fn new(cfg: &DirectoryConfig) -> anyhow::Result<Self> {
        let tenant = cfg
            .entra_tenant_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing tenant"))?
            .parse::<Uuid>()?;
        let client_id = cfg
            .entra_client_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing client ID"))?
            .parse::<Uuid>()?
            .to_string();
        let credential = match (&cfg.entra_client_secret, &cfg.entra_token_file) {
            (Some(s), None) if !s.trim().is_empty() => Credential::Secret(s.clone()),
            (None, Some(p)) => Credential::Federated(p.clone()),
            _ => anyhow::bail!("configure one Entra secret or projected assertion"),
        };
        Ok(Self {
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            root: Url::parse(GRAPH)?,
            token_url: format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"),
            client_id,
            credential,
            hybrid: cfg.ldap_url.is_some(),
        })
    }

    async fn token(&self) -> Result<String, DirectoryError> {
        let mut form = vec![
            ("client_id", self.client_id.as_str()),
            ("grant_type", "client_credentials"),
            ("scope", "https://graph.microsoft.com/.default"),
        ];
        let assertion;
        match &self.credential {
            Credential::Secret(s) => form.push(("client_secret", s)),
            Credential::Federated(path) => {
                assertion = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|_| unavailable())?;
                form.push((
                    "client_assertion_type",
                    "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                ));
                form.push(("client_assertion", assertion.trim()));
            }
        }
        Ok(self
            .http
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| unavailable())?
            .json::<Token>()
            .await
            .map_err(|_| unavailable())?
            .access_token)
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: &str,
        user_lookup: bool,
    ) -> Result<T, DirectoryError> {
        if !safe_graph(&self.root, &url) {
            return Err(unavailable());
        }
        let response = self
            .http
            .get(url)
            .bearer_auth(token)
            .header("ConsistencyLevel", "eventual")
            .send()
            .await
            .map_err(|_| unavailable())?;
        if user_lookup && response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(missing());
        }
        if !response.status().is_success() {
            return Err(unavailable());
        }
        response.json().await.map_err(|_| unavailable())
    }

    /// Exactly one match, or `NotFound`: an ambiguous name never picks one of several.
    async fn resolve(
        &self,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        let (url, single) = resolve_url(&self.root, kind, query)?;
        let token = self.token().await?;
        let not_found = || DirectoryError::NotFound(query.to_string());
        match kind {
            PrincipalKind::User => {
                let user: NamedUser = if single {
                    self.get(url, &token, true).await?
                } else {
                    let mut page: Page<NamedUser> = self.get(url, &token, false).await?;
                    if page.value.len() != 1 || page.next.is_some() {
                        return Err(not_found());
                    }
                    page.value.remove(0)
                };
                Ok(ResolvedPrincipal {
                    kind,
                    id: user.id.to_string(),
                    display_name: user.display_name,
                    upn: Some(user.user_principal_name),
                })
            }
            PrincipalKind::Group => {
                let page: Page<Group> = self.get(url, &token, false).await?;
                let mut groups: Vec<Group> = page
                    .value
                    .into_iter()
                    .filter(|g| g.security_enabled)
                    .collect();
                if groups.len() != 1 || page.next.is_some() {
                    return Err(not_found());
                }
                let group = groups.remove(0);
                Ok(ResolvedPrincipal {
                    kind,
                    id: group.id.to_string(),
                    display_name: group.display_name,
                    upn: None,
                })
            }
        }
    }

    async fn lookup(
        &self,
        key: &str,
        anchor: Option<Uuid>,
    ) -> Result<CallerIdentity, DirectoryError> {
        tokio::time::timeout(Duration::from_secs(8), self.search(key, anchor))
            .await
            .map_err(|_| unavailable())?
    }
    async fn search(
        &self,
        key: &str,
        anchor: Option<Uuid>,
    ) -> Result<CallerIdentity, DirectoryError> {
        let token = self.token().await?;
        let mut url = self.root.join("users").map_err(|_| unavailable())?;
        let select = "id,userPrincipalName,displayName,accountEnabled,onPremisesImmutableId";
        let user: User = if let Some(guid) = anchor {
            let value = STANDARD.encode(guid.to_bytes_le());
            url.query_pairs_mut()
                .append_pair("$select", select)
                .append_pair("$filter", &format!("onPremisesImmutableId eq '{value}'"));
            let mut page: Page<User> = self.get(url, &token, false).await?;
            if page.value.len() != 1 || page.next.is_some() {
                return Err(missing());
            }
            let user = page.value.remove(0);
            if user.on_premises_immutable_id.as_ref() != Some(&value) {
                return Err(missing());
            }
            user
        } else {
            url.path_segments_mut()
                .map_err(|_| unavailable())?
                .push(key);
            url.query_pairs_mut().append_pair("$select", select);
            self.get(url, &token, true).await?
        };
        if !user.account_enabled {
            return Err(missing());
        }
        let mut url = self
            .root
            .join(&format!(
                "users/{}/transitiveMemberOf/microsoft.graph.group",
                user.id
            ))
            .map_err(|_| unavailable())?;
        url.query_pairs_mut()
            .append_pair("$select", "id,displayName,securityEnabled")
            .append_pair("$filter", "securityEnabled eq true")
            .append_pair("$count", "true");
        let mut groups = Vec::new();
        loop {
            let page: Page<Group> = self.get(url, &token, false).await?;
            groups.extend(
                page.value
                    .into_iter()
                    .filter(|g| g.security_enabled)
                    .map(|g| GroupRef {
                        id: g.id.to_string(),
                        name: g.display_name,
                    }),
            );
            match page.next {
                Some(next) => url = Url::parse(&next).map_err(|_| unavailable())?,
                None => break,
            }
        }
        Ok(CallerIdentity {
            principal_id: user.id.to_string(),
            upn: user.user_principal_name,
            display_name: user.display_name,
            directory: DirectoryKind::Entra,
            enabled: true,
            groups,
        })
    }
}
#[async_trait]
impl DirectoryClient for EntraGraphDirectoryClient {
    async fn lookup_by_principal_id(&self, id: &str) -> Result<CallerIdentity, DirectoryError> {
        let uuid = Uuid::parse_str(id).map_err(|_| missing())?;
        self.lookup(id, self.hybrid.then_some(uuid)).await
    }
    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError> {
        self.lookup(upn, None).await
    }
    async fn resolve_principal(
        &self,
        _directory: DirectoryKind,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        tokio::time::timeout(Duration::from_secs(8), self.resolve(kind, query))
            .await
            .map_err(|_| unavailable())?
    }
}

#[test]
fn graph_resolution_requests_quote_names() {
    let root = Url::parse(GRAPH).unwrap();
    let (url, single) = resolve_url(&root, PrincipalKind::User, "carol@contoso.com").unwrap();
    assert!(single);
    assert_eq!(url.path(), "/v1.0/users/carol@contoso.com");
    let (url, single) = resolve_url(&root, PrincipalKind::User, "CONTOSO\\o'brien").unwrap();
    assert!(!single);
    let pairs: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(pairs["$filter"], "onPremisesSamAccountName eq 'o''brien'");
    let (url, _) = resolve_url(&root, PrincipalKind::Group, "sg' or 1 eq 1").unwrap();
    let pairs: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(
        pairs["$filter"],
        "displayName eq 'sg'' or 1 eq 1' and securityEnabled eq true"
    );
    assert_eq!(url.path(), "/v1.0/groups");
    let (url, _) = resolve_url(&root, PrincipalKind::User, "a/../groups@x").unwrap();
    assert!(safe_graph(&root, &url));
    assert!(url.path().starts_with("/v1.0/users/"));
    assert!(resolve_url(&root, PrincipalKind::Group, " ").is_err());
}

#[tokio::test]
async fn graph_resolves_users_and_groups_to_one_object() {
    use axum::{extract::Query, routing::get, routing::post, Json, Router};
    use serde_json::json;
    use std::collections::HashMap;
    const USER: &str = "11111111-1111-1111-1111-111111111111";
    const GROUP: &str = "22222222-2222-2222-2222-222222222222";
    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token":"fixture"})) }),
        )
        .route(
            "/v1.0/users/{upn}",
            get(
                |axum::extract::Path(upn): axum::extract::Path<String>| async move {
                    if upn == "carol@contoso.com" {
                        Ok(Json(json!({
                            "id": USER, "displayName": "Carol", "userPrincipalName": upn
                        })))
                    } else {
                        Err(axum::http::StatusCode::NOT_FOUND)
                    }
                },
            ),
        )
        .route(
            "/v1.0/groups",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let value = if q["$filter"].starts_with("displayName eq 'sg-viewers'") {
                    json!([{"id": GROUP, "displayName": "sg-viewers", "securityEnabled": true}])
                } else {
                    json!([
                        {"id": GROUP, "displayName": "twin", "securityEnabled": true},
                        {"id": USER, "displayName": "twin", "securityEnabled": true}
                    ])
                };
                Json(json!({ "value": value }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = Url::parse(&format!("http://{}/v1.0/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = EntraGraphDirectoryClient {
        http: Client::builder().no_proxy().build().unwrap(),
        token_url: root.join("/token").unwrap().into(),
        root,
        client_id: USER.into(),
        credential: Credential::Secret("fixture".into()),
        hybrid: false,
    };
    let user = client
        .resolve_principal(
            DirectoryKind::Entra,
            PrincipalKind::User,
            "carol@contoso.com",
        )
        .await
        .unwrap();
    assert_eq!(
        (user.id.as_str(), user.upn.as_deref()),
        (USER, Some("carol@contoso.com"))
    );
    assert!(matches!(
        client
            .resolve_principal(
                DirectoryKind::Entra,
                PrincipalKind::User,
                "nobody@contoso.com"
            )
            .await,
        Err(DirectoryError::NotFound(_))
    ));
    let group = client
        .resolve_principal(DirectoryKind::Entra, PrincipalKind::Group, "sg-viewers")
        .await
        .unwrap();
    assert_eq!(group.id, GROUP);
    assert!(matches!(
        client
            .resolve_principal(DirectoryKind::Entra, PrincipalKind::Group, "twin")
            .await,
        Err(DirectoryError::NotFound(_))
    ));
    server.abort();
}

#[test]
fn graph_paging_cannot_redirect_bearer() {
    let root = Url::parse(GRAPH).unwrap();
    assert!(safe_graph(&root, &root.join("users").unwrap()));
    for url in [
        "https://graph.microsoft.com.example.com/v1.0/",
        "http://graph.microsoft.com/v1.0/",
        "https://graph.microsoft.com:9000/v1.0/",
    ] {
        assert!(!safe_graph(&root, &Url::parse(url).unwrap()));
    }
}

#[tokio::test]
async fn graph_lookup_checks_identity_memberships_and_throttling() {
    use axum::{
        extract::Query,
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicU8, Ordering},
        sync::Arc,
    };
    const USER: &str = "11111111-1111-1111-1111-111111111111";
    const GROUP: &str = "22222222-2222-2222-2222-222222222222";
    let mode = Arc::new(AtomicU8::new(0));
    let flags = mode.clone();
    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token":"fixture"})) }),
        )
        .route(
            &format!("/v1.0/users/{USER}"),
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture");
                match flags.load(Ordering::SeqCst) {
                    2 => Err(axum::http::StatusCode::TOO_MANY_REQUESTS),
                    value => Ok(Json(json!({
                        "id": USER, "userPrincipalName":"user@example.com",
                        "displayName":"Example", "accountEnabled": value == 0
                    }))),
                }
            }),
        )
        .route(
            &format!("/v1.0/users/{USER}/transitiveMemberOf/microsoft.graph.group"),
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q["$filter"], "securityEnabled eq true");
                Json(json!({"value":[
                    {"id":USER,"displayName":"same","securityEnabled":false},
                    {"id":GROUP,"displayName":"same","securityEnabled":true}
                ]}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = Url::parse(&format!("http://{}/v1.0/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = EntraGraphDirectoryClient {
        http: Client::builder().no_proxy().build().unwrap(),
        token_url: root.join("/token").unwrap().into(),
        root,
        client_id: USER.into(),
        credential: Credential::Secret("fixture".into()),
        hybrid: false,
    };
    let identity = client.lookup_by_principal_id(USER).await.unwrap();
    assert_eq!(identity.principal_id, USER);
    assert_eq!(identity.groups.len(), 1);
    assert_eq!(identity.groups[0].id, GROUP);
    mode.store(1, Ordering::SeqCst);
    assert!(matches!(
        client.lookup_by_principal_id(USER).await,
        Err(DirectoryError::NotFound(_))
    ));
    mode.store(2, Ordering::SeqCst);
    assert!(matches!(
        client.lookup_by_principal_id(USER).await,
        Err(DirectoryError::Unavailable(_))
    ));
    server.abort();
}
