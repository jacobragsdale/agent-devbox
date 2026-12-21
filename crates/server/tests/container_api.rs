//! Test-only API process for scripts/container-smoke.py. Expose no fixture
//! controls in the production HTTP surface. A private tempdir stands in for
//! delivery of the Kubernetes Secret and the directory mutation.
use agent_devbox_protocol::{sha256_prefixed, Catalog};
use agent_devbox_server::{
    api_routes::{api_router, ApiState},
    auth::{
        CachedDirectoryClient, DirectoryClient, StaticDevDirectory, DEV_BOB_PRINCIPAL_ID,
        DEV_GROUP_FI_ID,
    },
    reconciler::revocation_sweep_once,
    runtime::MemoryRuntime,
    skills::SkillCache,
    ssh_ca::SshCa,
    store::{MemoryStore, Store},
};
use std::{env, fs, path::PathBuf, sync::Arc, time::Duration};

#[tokio::test]
#[ignore = "run via scripts/container-smoke.py"]
async fn container_api() {
    let dir = PathBuf::from(env::var_os("ADB_FIXTURE_DIR").unwrap());
    let zip = fs::read(dir.join("skill.zip")).unwrap();
    let digest = sha256_prefixed(&zip);
    let mut catalog = Catalog::from_toml_str(include_str!("../../../catalog/envs.toml")).unwrap();
    let skills = &mut catalog.envs[0].skills.install;
    skills.truncate(1);
    skills[0].digest = digest.clone();
    let cache = Arc::new(SkillCache::default());
    cache
        .put_verified(&skills[0].id, &digest, zip.into())
        .await
        .unwrap();
    let runtime = Arc::new(MemoryRuntime::new());
    let directory = Arc::new(StaticDevDirectory::seeded());
    let store = Arc::new(MemoryStore::new());
    let tunnel = env::var("ADB_FIXTURE_TUNNEL").unwrap();
    let state = ApiState {
        store: store.clone(),
        catalog: Arc::new(catalog),
        runtime: runtime.clone(),
        directory: Arc::new(CachedDirectoryClient::with_default_ttl(directory.clone())),
        skills: cache,
        ssh_ca: Arc::new(SshCa::generate().unwrap()),
        jwt_secret: env::var("ADB_JWT_SECRET").unwrap(),
        internal_secret: env::var("ADB_INTERNAL_SECRET").unwrap(),
        dev_auth: true,
        tunnel_public_ws_url: format!("ws://{tunnel}/api/v1/tunnel/ws"),
        tunnel_internal_url: format!("http://{tunnel}"),
        max_running_per_user: 2,
        max_total_per_user: 5,
        heartbeat_extension_minutes: 30,
        git_upstream_base_url: None,
        git_upstream_token: None,
        http_client: reqwest::Client::new(),
        in_process_tunnel: None,
        apps: Arc::new(agent_devbox_server::apps::MemoryAppStore::new()),
        source: Arc::new(agent_devbox_source::MemoryHost::new()),
        templates: Arc::new(agent_devbox_server::apps::templates::TemplateSet::default()),
        app_settings: agent_devbox_server::apps::AppSettings::default(),
    };
    let listener = tokio::net::TcpListener::bind(env::var("ADB_FIXTURE_LISTEN").unwrap())
        .await
        .unwrap();
    let app = api_router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let pause = Duration::from_millis(25);
    let ws = loop {
        if let Some(ws) = store
            .get_workspace_for_owner(DEV_BOB_PRINCIPAL_ID, "demo")
            .await
            .unwrap()
        {
            if runtime.get_state(&ws.id).await.is_some() {
                break ws;
            }
        }
        tokio::time::sleep(pause).await;
    };
    let pod = runtime.get_state(&ws.id).await.unwrap();
    runtime
        .set_pod_addr(
            &ws.id,
            env::var("ADB_FIXTURE_SSH").unwrap().parse().unwrap(),
        )
        .await;
    fs::write(dir.join("ssh/host_key"), pod.host_private_key).unwrap();
    fs::write(
        dir.join("ssh/user_ca.pub"),
        format!("{}\n", pod.ssh_user_ca_pubkey),
    )
    .unwrap();
    fs::write(dir.join("ssh/workspace_token"), pod.workspace_token).unwrap();
    fs::write(dir.join("ready"), digest).unwrap();
    while !dir.join("revoke").exists() {
        tokio::time::sleep(pause).await;
    }
    let original = directory
        .lookup_by_principal_id(DEV_BOB_PRINCIPAL_ID)
        .await
        .unwrap();
    directory
        .remove_group(DEV_BOB_PRINCIPAL_ID, DEV_GROUP_FI_ID)
        .await;
    assert_eq!(revocation_sweep_once(&state).await.revoked, 1);
    fs::write(dir.join("revoked"), "").unwrap();
    while !dir.join("restore").exists() {
        tokio::time::sleep(pause).await;
    }
    directory.upsert_user(original).await;
    state
        .directory
        .lookup_by_principal_id_fresh(DEV_BOB_PRINCIPAL_ID)
        .await
        .unwrap();
    fs::write(dir.join("restored"), "").unwrap();
    while !dir.join("done").exists() {
        tokio::time::sleep(pause).await;
    }
}
