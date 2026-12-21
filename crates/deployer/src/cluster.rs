//! The four object kinds the deployer owns, the `Cluster` trait over them and its Kubernetes
//! implementation.

use std::fmt;

use anyhow::{Context, Result};
use async_trait::async_trait;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::api::networking::v1::{Ingress, NetworkPolicy};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::NamespaceResourceScope;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::manifests::{Labels, FIELD_MANAGER};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Deployment,
    Service,
    NetworkPolicy,
    Ingress,
}

impl Kind {
    pub const ALL: [Kind; 4] = [
        Kind::Deployment,
        Kind::Service,
        Kind::NetworkPolicy,
        Kind::Ingress,
    ];
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Kind::Deployment => "Deployment",
            Kind::Service => "Service",
            Kind::NetworkPolicy => "NetworkPolicy",
            Kind::Ingress => "Ingress",
        };
        f.write_str(s)
    }
}

// A pass holds a few dozen objects at most; boxing would only add noise at every match.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Object {
    Deployment(Deployment),
    Service(Service),
    NetworkPolicy(NetworkPolicy),
    Ingress(Ingress),
}

impl Object {
    pub fn kind(&self) -> Kind {
        match self {
            Object::Deployment(_) => Kind::Deployment,
            Object::Service(_) => Kind::Service,
            Object::NetworkPolicy(_) => Kind::NetworkPolicy,
            Object::Ingress(_) => Kind::Ingress,
        }
    }

    pub fn meta(&self) -> &ObjectMeta {
        match self {
            Object::Deployment(o) => &o.metadata,
            Object::Service(o) => &o.metadata,
            Object::NetworkPolicy(o) => &o.metadata,
            Object::Ingress(o) => &o.metadata,
        }
    }

    pub fn meta_mut(&mut self) -> &mut ObjectMeta {
        match self {
            Object::Deployment(o) => &mut o.metadata,
            Object::Service(o) => &mut o.metadata,
            Object::NetworkPolicy(o) => &mut o.metadata,
            Object::Ingress(o) => &mut o.metadata,
        }
    }

    pub fn name(&self) -> &str {
        self.meta().name.as_deref().unwrap_or_default()
    }

    pub fn label(&self, key: &str) -> Option<&str> {
        self.meta()
            .labels
            .as_ref()
            .and_then(|l| l.get(key))
            .map(String::as_str)
    }

    pub fn annotation(&self, key: &str) -> Option<&str> {
        self.meta()
            .annotations
            .as_ref()
            .and_then(|a| a.get(key))
            .map(String::as_str)
    }
}

/// Kubernetes operations the deployer needs, all inside its one namespace.
#[async_trait]
pub trait Cluster: Send + Sync {
    /// Objects of `kind` whose labels contain every pair in `selector`.
    async fn list(&self, kind: Kind, selector: &Labels) -> Result<Vec<Object>>;
    async fn get(&self, kind: Kind, name: &str) -> Result<Option<Object>>;
    /// Server-side apply with the deployer's field manager, forcing conflicts: every field
    /// the manifest names returns to its value. Returns the resource version, which an apply
    /// that changes nothing leaves as it was.
    async fn apply(&self, object: &Object) -> Result<Option<String>>;
    /// Deletes by name. A missing object is not an error.
    async fn delete(&self, kind: Kind, name: &str) -> Result<()>;
    async fn pods(&self, selector: &Labels) -> Result<Vec<Pod>>;
}

pub fn selector_string(selector: &Labels) -> String {
    selector
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn labels_match(labels: Option<&Labels>, selector: &Labels) -> bool {
    selector
        .iter()
        .all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
}

/// Real cluster through `kube`, from in-cluster config or the local kubeconfig.
#[derive(Clone)]
pub struct KubeCluster {
    client: kube::Client,
    namespace: String,
}

impl KubeCluster {
    pub async fn try_default(namespace: &str) -> Result<Self> {
        let client = kube::Client::try_default()
            .await
            .context("kubernetes client (in-cluster config or kubeconfig)")?;
        Ok(Self::new(client, namespace))
    }

    pub fn new(client: kube::Client, namespace: &str) -> Self {
        Self {
            client,
            namespace: namespace.to_string(),
        }
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    async fn list_typed<K>(&self, selector: &Labels) -> Result<Vec<K>>
    where
        K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + fmt::Debug,
        <K as kube::Resource>::DynamicType: Default,
    {
        let params = ListParams::default().labels(&selector_string(selector));
        Ok(self.api::<K>().list(&params).await?.items)
    }

    async fn list_as<K>(&self, selector: &Labels, wrap: fn(K) -> Object) -> Result<Vec<Object>>
    where
        K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + fmt::Debug,
        <K as kube::Resource>::DynamicType: Default,
    {
        let items = self.list_typed::<K>(selector).await?;
        Ok(items.into_iter().map(wrap).collect())
    }

    async fn get_as<K>(&self, name: &str, wrap: fn(K) -> Object) -> Result<Option<Object>>
    where
        K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + fmt::Debug,
        <K as kube::Resource>::DynamicType: Default,
    {
        Ok(self.api::<K>().get_opt(name).await?.map(wrap))
    }

    async fn apply_typed<K>(&self, name: &str, object: &K) -> Result<Option<String>>
    where
        K: kube::Resource<Scope = NamespaceResourceScope>
            + Clone
            + DeserializeOwned
            + Serialize
            + fmt::Debug,
        <K as kube::Resource>::DynamicType: Default,
    {
        let params = PatchParams::apply(FIELD_MANAGER).force();
        let applied = self
            .api::<K>()
            .patch(name, &params, &Patch::Apply(object))
            .await?;
        Ok(applied.meta().resource_version.clone())
    }

    async fn delete_typed<K>(&self, name: &str) -> Result<()>
    where
        K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + fmt::Debug,
        <K as kube::Resource>::DynamicType: Default,
    {
        match self
            .api::<K>()
            .delete(name, &DeleteParams::background())
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[async_trait]
impl Cluster for KubeCluster {
    async fn list(&self, kind: Kind, selector: &Labels) -> Result<Vec<Object>> {
        match kind {
            Kind::Deployment => self.list_as(selector, Object::Deployment).await,
            Kind::Service => self.list_as(selector, Object::Service).await,
            Kind::NetworkPolicy => self.list_as(selector, Object::NetworkPolicy).await,
            Kind::Ingress => self.list_as(selector, Object::Ingress).await,
        }
        .with_context(|| format!("list {kind} objects"))
    }

    async fn get(&self, kind: Kind, name: &str) -> Result<Option<Object>> {
        match kind {
            Kind::Deployment => self.get_as(name, Object::Deployment).await,
            Kind::Service => self.get_as(name, Object::Service).await,
            Kind::NetworkPolicy => self.get_as(name, Object::NetworkPolicy).await,
            Kind::Ingress => self.get_as(name, Object::Ingress).await,
        }
    }

    async fn apply(&self, object: &Object) -> Result<Option<String>> {
        let name = object.name().to_string();
        match object {
            Object::Deployment(o) => self.apply_typed(&name, o).await,
            Object::Service(o) => self.apply_typed(&name, o).await,
            Object::NetworkPolicy(o) => self.apply_typed(&name, o).await,
            Object::Ingress(o) => self.apply_typed(&name, o).await,
        }
        .with_context(|| format!("apply {} {name}", object.kind()))
    }

    async fn delete(&self, kind: Kind, name: &str) -> Result<()> {
        match kind {
            Kind::Deployment => self.delete_typed::<Deployment>(name).await,
            Kind::Service => self.delete_typed::<Service>(name).await,
            Kind::NetworkPolicy => self.delete_typed::<NetworkPolicy>(name).await,
            Kind::Ingress => self.delete_typed::<Ingress>(name).await,
        }
        .with_context(|| format!("delete {kind} {name}"))
    }

    async fn pods(&self, selector: &Labels) -> Result<Vec<Pod>> {
        self.list_typed::<Pod>(selector).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_formats_and_matches() {
        let sel = Labels::from([
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        assert_eq!(selector_string(&sel), "a=1,b=2");
        let mut labels = sel.clone();
        labels.insert("c".into(), "3".into());
        assert!(labels_match(Some(&labels), &sel));
        labels.insert("b".into(), "x".into());
        assert!(!labels_match(Some(&labels), &sel));
        assert!(!labels_match(None, &sel));
    }

    #[test]
    fn objects_serialize_with_api_version_and_kind() {
        let obj = Object::Service(Service {
            metadata: ObjectMeta {
                name: Some("x".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let v = serde_json::to_value(&obj).unwrap();
        assert_eq!(v["kind"], "Service");
        assert_eq!(v["apiVersion"], "v1");
    }
}
