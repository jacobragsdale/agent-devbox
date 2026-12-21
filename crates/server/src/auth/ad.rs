use super::{
    ldap_filter, CallerIdentity, DirectoryClient, DirectoryError, DirectoryKind, GroupRef,
    PrincipalKind, ResolvedPrincipal,
};
use crate::{config::DirectoryConfig, error::ApiError};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use ldap3::{ldap_escape, LdapConnAsync, Scope, SearchEntry};
use libgssapi::{
    context::{SecurityContext, ServerCtx},
    oid::GSS_MECH_KRB5,
};
use std::time::Duration;
use uuid::Uuid;

pub(super) async fn accept(token: &str) -> Result<(String, Option<String>), ApiError> {
    let invalid = || ApiError::unauthorized("invalid Kerberos service ticket");
    if std::env::var_os("KRB5_KTNAME").is_none() {
        return Err(ApiError::directory_unavailable(
            "Kerberos keytab not configured",
        ));
    }
    let bytes = STANDARD.decode(token).map_err(|_| invalid())?;
    tokio::task::spawn_blocking(move || {
        let mut ctx = ServerCtx::new(None);
        let reply = ctx.step(&bytes).map_err(|_| invalid())?;
        if !ctx.is_complete() {
            return Err(invalid());
        }
        let info = ctx.info().map_err(|_| invalid())?;
        if info.mechanism != &GSS_MECH_KRB5 {
            return Err(invalid());
        }
        Ok((
            info.source_name.to_string(),
            reply.map(|b| format!("Negotiate {}", STANDARD.encode(&*b))),
        ))
    })
    .await
    .map_err(|_| ApiError::directory_unavailable("Kerberos worker failed"))?
}

pub struct AdLdapDirectoryClient {
    url: url::Url,
    domain: String,
    base: String,
    bind: Option<(String, String)>,
}
fn unavailable() -> DirectoryError {
    DirectoryError::Unavailable("LDAP lookup failed".into())
}
fn invalid() -> DirectoryError {
    DirectoryError::NotFound("account unavailable".into())
}
fn attr<'a>(row: &'a SearchEntry, name: &str) -> Option<&'a str> {
    row.attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))?
        .1
        .first()
        .map(String::as_str)
}
fn guid(row: &SearchEntry) -> Result<Uuid, DirectoryError> {
    // ldap3 places binary values that happen to be valid UTF-8 in attrs.
    let bytes = row
        .bin_attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("objectGUID"))
        .and_then(|(_, v)| v.first())
        .map(Vec::as_slice)
        .or_else(|| attr(row, "objectGUID").map(str::as_bytes))
        .ok_or_else(unavailable)?;
    Uuid::from_slice_le(bytes).map_err(|_| unavailable())
}
fn enabled(row: &SearchEntry) -> Result<(), DirectoryError> {
    let flags = attr(row, "userAccountControl")
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(unavailable)?;
    if flags & 2 != 0 {
        return Err(invalid());
    }
    Ok(())
}
fn security_groups(dn: &str) -> String {
    format!("(&(objectClass=group)(groupType:1.2.840.113556.1.4.803:=2147483648)(member:1.2.840.113556.1.4.1941:={}))",ldap_escape(dn))
}

impl AdLdapDirectoryClient {
    pub fn new(cfg: &DirectoryConfig) -> anyhow::Result<Self> {
        let url = url::Url::parse(
            cfg.ldap_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing LDAP URL"))?,
        )?;
        anyhow::ensure!(
            matches!(url.scheme(), "ldap" | "ldaps") && url.host_str().is_some(),
            "invalid LDAP endpoint"
        );
        let domain = cfg
            .ldap_domain
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing LDAP domain"))?;
        let base = cfg.ldap_base_dn.clone().unwrap_or_else(|| {
            domain
                .split('.')
                .map(|d| format!("DC={d}"))
                .collect::<Vec<_>>()
                .join(",")
        });
        let bind = match (&cfg.ldap_bind_dn, &cfg.ldap_bind_password) {
            (Some(dn), Some(password))
                if url.scheme() == "ldaps" && !password.is_empty() && !dn.is_empty() =>
            {
                Some((dn.clone(), password.clone()))
            }
            (None, None) => None,
            _ => anyhow::bail!("simple bind requires LDAPS, bind DN and password"),
        };
        Ok(Self {
            url,
            domain,
            base,
            bind,
        })
    }

    async fn lookup(&self, selector: String) -> Result<CallerIdentity, DirectoryError> {
        tokio::time::timeout(Duration::from_secs(8), self.search(selector))
            .await
            .map_err(|_| unavailable())?
    }

    async fn connect(&self) -> Result<ldap3::Ldap, DirectoryError> {
        let (conn, mut ldap) = LdapConnAsync::new(self.url.as_str())
            .await
            .map_err(|_| unavailable())?;
        ldap3::drive!(conn);
        let bind = match &self.bind {
            Some((dn, password)) => ldap.simple_bind(dn, password).await,
            None => {
                ldap.sasl_gssapi_bind(self.url.host_str().ok_or_else(unavailable)?)
                    .await
            }
        };
        bind.and_then(|r| r.success()).map_err(|_| unavailable())?;
        Ok(ldap)
    }

    /// Exactly one match, or `NotFound`: an ambiguous name never picks one of several.
    async fn resolve(
        &self,
        kind: PrincipalKind,
        query: &str,
    ) -> Result<ResolvedPrincipal, DirectoryError> {
        let not_found = || DirectoryError::NotFound(query.to_string());
        let filter = match kind {
            PrincipalKind::User => ldap_filter::user_filter(query),
            PrincipalKind::Group => ldap_filter::group_filter(query),
        }
        .ok_or_else(not_found)?;
        let mut ldap = self.connect().await?;
        let (mut rows, _) = ldap
            .search(
                &self.base,
                Scope::Subtree,
                &filter,
                vec![
                    "objectGUID",
                    "displayName",
                    "userPrincipalName",
                    "sAMAccountName",
                    "cn",
                ],
            )
            .await
            .and_then(|r| r.success())
            .map_err(|_| unavailable())?;
        let _ = ldap.unbind().await;
        if rows.len() != 1 {
            return Err(not_found());
        }
        let row = SearchEntry::construct(rows.remove(0));
        let id = guid(&row)?.to_string();
        Ok(match kind {
            PrincipalKind::User => {
                let account = attr(&row, "sAMAccountName").ok_or_else(unavailable)?;
                let upn = attr(&row, "userPrincipalName")
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{account}@{}", self.domain));
                ResolvedPrincipal {
                    kind,
                    id,
                    display_name: attr(&row, "displayName").unwrap_or(account).to_owned(),
                    upn: Some(upn),
                }
            }
            PrincipalKind::Group => ResolvedPrincipal {
                kind,
                id,
                display_name: attr(&row, "cn").ok_or_else(unavailable)?.to_owned(),
                upn: None,
            },
        })
    }

    async fn search(&self, selector: String) -> Result<CallerIdentity, DirectoryError> {
        let mut ldap = self.connect().await?;
        let filter=format!("(&(objectCategory=person)(objectClass=user)({selector})(!(userAccountControl:1.2.840.113556.1.4.803:=2)))");
        let (mut rows, _) = ldap
            .search(
                &self.base,
                Scope::Subtree,
                &filter,
                vec![
                    "objectGUID",
                    "userAccountControl",
                    "displayName",
                    "userPrincipalName",
                    "sAMAccountName",
                ],
            )
            .await
            .and_then(|r| r.success())
            .map_err(|_| unavailable())?;
        if rows.len() != 1 {
            return Err(invalid());
        }
        let user = SearchEntry::construct(rows.remove(0));
        enabled(&user)?;
        let id = guid(&user)?;
        let account = attr(&user, "sAMAccountName").ok_or_else(unavailable)?;
        let upn = attr(&user, "userPrincipalName")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{account}@{}", self.domain));
        let (groups, _) = ldap
            .search(
                &self.base,
                Scope::Subtree,
                &security_groups(&user.dn),
                vec!["cn", "objectGUID"],
            )
            .await
            .and_then(|r| r.success())
            .map_err(|_| unavailable())?;
        let _ = ldap.unbind().await;
        let groups = groups
            .into_iter()
            .map(|row| {
                let group = SearchEntry::construct(row);
                Ok(GroupRef {
                    id: guid(&group)?.to_string(),
                    name: attr(&group, "cn").ok_or_else(unavailable)?.to_owned(),
                })
            })
            .collect::<Result<Vec<_>, DirectoryError>>()?;
        Ok(CallerIdentity {
            principal_id: id.to_string(),
            upn,
            display_name: attr(&user, "displayName").unwrap_or(account).into(),
            enabled: true,
            directory: DirectoryKind::Ad,
            groups,
        })
    }
}
#[async_trait]
impl DirectoryClient for AdLdapDirectoryClient {
    async fn lookup_by_principal_id(&self, id: &str) -> Result<CallerIdentity, DirectoryError> {
        let bytes = Uuid::parse_str(id).map_err(|_| invalid())?.to_bytes_le();
        let escaped = bytes
            .iter()
            .map(|b| format!("\\{b:02x}"))
            .collect::<String>();
        self.lookup(format!("objectGUID={escaped}")).await
    }
    async fn lookup_by_upn(&self, upn: &str) -> Result<CallerIdentity, DirectoryError> {
        let (account, realm) = upn.rsplit_once('@').ok_or_else(invalid)?;
        if !realm.eq_ignore_ascii_case(&self.domain) || account.contains(['/', '@', '\\']) {
            return Err(invalid());
        }
        self.lookup(format!("sAMAccountName={}", ldap_escape(account)))
            .await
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ad_binary_guid_and_account_control() {
        let mut row = SearchEntry {
            dn: String::new(),
            attrs: Default::default(),
            bin_attrs: Default::default(),
        };
        row.bin_attrs.insert(
            "objectGUID".into(),
            vec![hex::decode("33221100554477668899aabbccddeeff").unwrap()],
        );
        assert_eq!(
            guid(&row).unwrap().to_string(),
            "00112233-4455-6677-8899-aabbccddeeff"
        );
        row.attrs
            .insert("userAccountControl".into(), vec!["512".into()]);
        enabled(&row).unwrap();
        row.attrs
            .insert("userAccountControl".into(), vec!["514".into()]);
        assert!(matches!(enabled(&row), Err(DirectoryError::NotFound(_))));
    }
    #[test]
    fn transitive_security_only() {
        let filter = security_groups("CN=a*(x)");
        assert!(filter.contains("(groupType:1.2.840.113556.1.4.803:=2147483648)"));
        assert!(filter.contains("(member:1.2.840.113556.1.4.1941:="));
        assert!(!filter.contains("a*(x)"));
    }
}
