use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_devbox_cli::config::{
    matches_no_proxy, parse_env_id, parse_host_alias, ssh_cert_path, ssh_private_key_path,
    ssh_public_key_path, ProxyEnv,
};
use agent_devbox_cli::output::format_bounded_json;
use agent_devbox_cli::proxy::build_tunnel_ws_request;
use agent_devbox_cli::ssh::{
    ensure_keypair, is_cert_fresh_at, render_ssh_config_stanza, upsert_known_hosts,
    upsert_ssh_config, write_cert_atomic,
};
use agent_devbox_protocol::{Envelope, ErrorCode, ExitCode, MAX_STDOUT_BYTES};
use serde_json::json;
use ssh_key::certificate::Builder as CertBuilder;
use ssh_key::{Algorithm, PrivateKey};
use tempfile::TempDir;
use url::Url;

fn sign_test_cert(valid_after: u64, valid_before: u64) -> String {
    let ca = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap();
    let user_key = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap();
    let mut builder = CertBuilder::new_with_random_nonce(
        &mut rand::rngs::OsRng,
        user_key.public_key(),
        valid_after,
        valid_before,
    )
    .unwrap();
    builder.valid_principal("ws-01j9x7k2ab-g1").unwrap();
    builder.key_id("test-cert").unwrap();
    let cert = builder.sign(&ca).unwrap();
    cert.to_openssh().unwrap()
}

fn url(raw: &str) -> Url {
    Url::parse(raw).unwrap()
}

#[test]
fn ssh_config_stanza_has_required_hardening_and_no_percent_n() {
    let stanza = render_ssh_config_stanza(
        "adb-01j9x7k2ab",
        Path::new(r"C:\ProgramData\agent-devbox\agent-devbox.exe"),
        &url("https://lab.contoso.internal:8443/"),
        Path::new(r"C:\Users\alice\AppData\Local\agent-devbox\ssh\id_ed25519"),
        Path::new(r"C:\Users\alice\AppData\Local\agent-devbox\ssh\certs\adb-01j9x7k2ab-cert.pub"),
        Path::new(r"C:\Users\alice\AppData\Local\agent-devbox\ssh\known_hosts"),
    )
    .unwrap();

    assert!(stanza.contains(
        r#"Match host adb-01j9x7k2ab exec "C:/ProgramData/agent-devbox/agent-devbox.exe --url https://lab.contoso.internal:8443 ssh-cert adb-01j9x7k2ab""#
    ));
    assert!(stanza.contains("Host adb-01j9x7k2ab"));
    assert!(stanza.contains("User dev"));
    assert!(stanza.contains("IdentitiesOnly yes"));
    assert!(stanza.contains("StrictHostKeyChecking yes"));
    assert!(stanza.contains("ServerAliveInterval 30"));
    assert!(stanza.contains("ServerAliveCountMax 3"));
    assert!(stanza.contains(
        r#"ProxyCommand "C:/ProgramData/agent-devbox/agent-devbox.exe" --url https://lab.contoso.internal:8443 ssh-proxy adb-01j9x7k2ab"#
    ));
    assert!(!stanza.contains("%n"), "must never interpolate raw %n");
    assert!(!stanza.contains('\\') || stanza.contains(r#"\""#));
}

#[test]
fn ssh_config_upsert_replaces_single_stanza_preserving_others() {
    let dir = TempDir::new().unwrap();
    let exe = Path::new("/usr/local/bin/agent-devbox");
    let base = url("https://devbox.example.com");
    let upsert = |alias, exe| upsert_ssh_config(dir.path(), alias, exe, &base).unwrap();

    let cfg = upsert("adb-01j9x7k2aa", exe);
    upsert("adb-01j9x7k2bb", exe);
    upsert("adb-01j9x7k2aa", Path::new("/opt/bin/agent-devbox"));

    let text = std::fs::read_to_string(&cfg).unwrap();
    assert_eq!(text.matches("Host adb-01j9x7k2aa").count(), 1);
    assert_eq!(text.matches("Host adb-01j9x7k2bb").count(), 1);
    assert!(text.contains("/opt/bin/agent-devbox"));
    assert!(text.contains("/usr/local/bin/agent-devbox"));

    // The URL goes into a command line that SSH hands to a shell.
    let odd = url("https://devbox.example.com/$(id)");
    assert!(upsert_ssh_config(dir.path(), "adb-01j9x7k2aa", exe, &odd).is_err());
}

#[test]
fn chats_opening_workspaces_at_once_keep_each_others_ssh_entries() {
    let dir = TempDir::new().unwrap();
    let base = url("https://devbox.example.com");
    let exe = Path::new("/usr/local/bin/agent-devbox");
    let aliases: Vec<String> = (0..24).map(|i| format!("adb-01j9x7k2{i:02}")).collect();
    let keys: Vec<String> = std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for alias in &aliases {
            threads.push(scope.spawn(|| {
                upsert_known_hosts(dir.path(), alias, "ssh-ed25519 AAAAkey").unwrap();
                upsert_ssh_config(dir.path(), alias, exe, &base).unwrap();
                ensure_keypair(dir.path()).unwrap()
            }));
        }
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(keys.iter().all(|key| key == &keys[0]), "one key pair");
    let read = |name| std::fs::read_to_string(dir.path().join("ssh").join(name)).unwrap();
    let (config, hosts) = (read("config"), read("known_hosts"));
    for alias in &aliases {
        assert!(config.contains(&format!("Host {alias}\n")), "{alias}");
        assert!(hosts.contains(&format!("{alias} ssh-ed25519")), "{alias}");
    }
}

#[test]
fn keypair_and_atomic_cert_write_and_freshness_check() {
    let dir = TempDir::new().unwrap();
    let pub1 = ensure_keypair(dir.path()).unwrap();
    assert!(pub1.starts_with("ssh-ed25519 "));
    let pub2 = ensure_keypair(dir.path()).unwrap();
    assert_eq!(pub1, pub2);

    // Deleting .pub recovers it from private key without rotating.
    std::fs::remove_file(ssh_public_key_path(dir.path())).unwrap();
    let pub3 = ensure_keypair(dir.path()).unwrap();
    assert_eq!(pub1, pub3);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let priv_mode = std::fs::metadata(ssh_private_key_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(priv_mode, 0o600);
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let fresh = sign_test_cert(now - 10, now + 300);
    let expiring = sign_test_cert(now - 10, now + 45);
    let expired = sign_test_cert(now - 600, now - 10);

    assert!(is_cert_fresh_at(&fresh, now, 60));
    assert!(!is_cert_fresh_at(&expiring, now, 60));
    assert!(!is_cert_fresh_at(&expired, now, 60));
    assert!(!is_cert_fresh_at("not a cert", now, 60));

    let cert_path = write_cert_atomic(dir.path(), "adb-01j9x7k2ab", &fresh).unwrap();
    assert_eq!(cert_path, ssh_cert_path(dir.path(), "adb-01j9x7k2ab"));
    assert_eq!(
        std::fs::read_to_string(&cert_path).unwrap().trim(),
        fresh.trim()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cert_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn known_hosts_upsert_replaces_without_clobbering() {
    let dir = TempDir::new().unwrap();
    let p = upsert_known_hosts(dir.path(), "adb-01j9x7k2aa", "ssh-ed25519 AAAAkey1").unwrap();
    upsert_known_hosts(dir.path(), "adb-01j9x7k2bb", "ssh-ed25519 AAAAkey2").unwrap();
    upsert_known_hosts(dir.path(), "adb-01j9x7k2aa", "ssh-ed25519 AAAAkey3").unwrap();

    let content = std::fs::read_to_string(p).unwrap();
    assert!(content.contains("adb-01j9x7k2aa ssh-ed25519 AAAAkey3"));
    assert!(content.contains("adb-01j9x7k2bb ssh-ed25519 AAAAkey2"));
    assert!(!content.contains("AAAAkey1"));
}

#[test]
fn json_spill_over_12kb_redacts_secrets_and_sets_0600() {
    let dir = TempDir::new().unwrap();
    let big_items: Vec<_> = (0..400)
        .map(|i| json!({ "idx": i, "text": "x".repeat(40), "api_token": "tok_secret_value_123" }))
        .collect();
    let env = Envelope::ok(json!({ "items": big_items }));

    let out = format_bounded_json(&env, dir.path()).unwrap();
    assert!(out.len() <= MAX_STDOUT_BYTES, "stdout JSON exceeded 12 KB");

    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["truncated"], true);
    let spill_path = parsed["data"]["spill_path"].as_str().unwrap();
    let spilled = std::fs::read_to_string(spill_path).unwrap();
    assert!(spilled.len() > MAX_STDOUT_BYTES);
    assert!(!spilled.contains("tok_secret_value_123"));
    assert!(spilled.contains("[REDACTED]"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(spill_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn exit_code_mapping_matches_protocol_contract() {
    assert_eq!(ErrorCode::InvalidInput.exit_code(), ExitCode::Usage);
    assert_eq!(ErrorCode::InvalidInput.exit_code().as_i32(), 2);
    assert_eq!(
        ErrorCode::SetupRequired.exit_code(),
        ExitCode::SetupOrAccess
    );
    assert_eq!(ErrorCode::AccessDenied.exit_code(), ExitCode::SetupOrAccess);
    assert_eq!(
        ErrorCode::WorkspaceStopped.exit_code(),
        ExitCode::SetupOrAccess
    );
    assert_eq!(ErrorCode::NotFound.exit_code(), ExitCode::NotFound);
    assert_eq!(ErrorCode::Conflict.exit_code(), ExitCode::ConflictOrQuota);
    assert_eq!(
        ErrorCode::QuotaExceeded.exit_code(),
        ExitCode::ConflictOrQuota
    );
    assert_eq!(ErrorCode::Unauthorized.exit_code(), ExitCode::Auth);
    assert_eq!(ErrorCode::Timeout.exit_code(), ExitCode::Timeout);
    assert_eq!(ErrorCode::Timeout.exit_code().as_i32(), 124);
    assert_eq!(ErrorCode::Internal.exit_code(), ExitCode::Internal);
    assert_eq!(ErrorCode::RuntimeError.exit_code(), ExitCode::Internal);
    assert_eq!(
        ErrorCode::DirectoryUnavailable.exit_code(),
        ExitCode::Internal
    );
}

#[test]
fn tunnel_ws_request_keeps_ticket_out_of_urls_and_debug_output() {
    let (url, req) = build_tunnel_ws_request(
        "wss://devbox.contoso.internal/api/v1/tunnel/ws",
        "tok+a/b=c",
    )
    .unwrap();
    assert!(req.headers().get(http::header::ORIGIN).is_none());
    assert_eq!(url.query(), None);
    assert_eq!(req.uri().query(), None);
    let auth = &req.headers()[http::header::AUTHORIZATION];
    assert_eq!(auth, "Bearer tok+a/b=c");
    assert!(auth.is_sensitive());
    assert!(!format!("{req:?}").contains("tok+a/b=c"));
    for bad_url in [
        "wss://devbox.contoso.internal/ws?ticket=unexpected",
        "wss://user:unexpected@devbox.contoso.internal/ws",
    ] {
        let err = build_tunnel_ws_request(bad_url, "ok").unwrap_err();
        assert!(!err.message.contains("unexpected"));
        assert!(err.message.contains("credentials"));
    }
}

#[test]
fn proxy_env_respects_no_proxy() {
    assert!(matches_no_proxy(
        "localhost",
        Some(8080),
        "localhost,127.0.0.1"
    ));
    assert!(matches_no_proxy("api.internal", Some(443), ".internal"));
    assert!(matches_no_proxy(
        "a.example.com",
        Some(443),
        "*.example.com"
    ));
    assert!(!matches_no_proxy(
        "other.com",
        Some(443),
        "localhost,.internal"
    ));

    let env = ProxyEnv {
        http_proxy: Some("http://proxy.contoso.internal:8080".into()),
        https_proxy: Some("http://proxy.contoso.internal:8443".into()),
        no_proxy: Some("localhost,.local".into()),
    };
    assert_eq!(
        env.proxy_for(&Url::parse("wss://devbox.contoso.internal/ws").unwrap()),
        Some("http://proxy.contoso.internal:8443")
    );
    assert_eq!(
        env.proxy_for(&Url::parse("ws://localhost:8080/ws").unwrap()),
        None
    );
}

#[test]
fn doctor_never_prints_proxy_credentials() {
    let dir = TempDir::new().unwrap();
    for json in [true, false] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_agent-devbox"));
        cmd.env("AGENT_DEVBOX_STATE_DIR", dir.path())
            .env("HOME", dir.path())
            .env("HTTPS_PROXY", "http://bob:s3cr%40t@127.0.0.1:1")
            .env("HTTP_PROXY", "bob:s3cr%40t@127.0.0.1:1")
            .env("NO_PROXY", "none.example.com")
            .args([
                "--url",
                "https://devbox.example.com",
                "--timeout",
                "2",
                "doctor",
            ])
            .args(json.then_some("--json"));
        let out = cmd.output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!text.contains("s3cr") && !text.contains("bob"), "{text}");
        assert!(text.contains("http://***@127.0.0.1:1"), "{text}");
    }
}

#[test]
fn validators_reject_traversal_and_bad_aliases() {
    assert_eq!(
        parse_env_id("fi/python-data").unwrap(),
        ("fi", "python-data")
    );
    assert!(parse_env_id("../etc/passwd").is_err());
    assert!(parse_env_id("no-slash").is_err());

    assert_eq!(parse_host_alias("adb-01j9x7k2ab").unwrap(), "01j9x7k2ab");
    assert!(parse_host_alias("01j9x7k2ab").is_err());
    assert!(parse_host_alias("adb-../bad").is_err());
}

#[tokio::test]
async fn cli_ws_rm_without_yes_returns_usage_exit_code() {
    let dir = TempDir::new().unwrap();
    let code = std::process::Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
        .env("AGENT_DEVBOX_STATE_DIR", dir.path())
        .args(["--json", "ws", "rm", "my-ws"])
        .output()
        .unwrap();
    assert_eq!(code.status.code(), Some(ExitCode::Usage.as_i32()));
    let v: serde_json::Value = serde_json::from_slice(&code.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "invalid_input");
}

#[tokio::test]
async fn cli_dry_run_commands_do_not_touch_server_or_disk() {
    let dir = TempDir::new().unwrap();
    for args in [
        vec!["--json", "--dry-run", "ws", "upgrade", "demo"],
        vec![
            "--json",
            "--url",
            "http://127.0.0.1:1",
            "--dry-run",
            "ws",
            "up",
            "--env",
            "fi/python-data",
            "--name",
            "demo",
        ],
        vec![
            "--json",
            "--url",
            "http://127.0.0.1:1",
            "--dry-run",
            "ws",
            "extend",
            "demo",
            "--minutes",
            "60",
        ],
        vec![
            "--json",
            "--url",
            "http://127.0.0.1:1",
            "--dry-run",
            "ws",
            "stop",
            "demo",
        ],
        vec![
            "--json",
            "--url",
            "http://127.0.0.1:1",
            "--dry-run",
            "ws",
            "rm",
            "demo",
            "--yes",
        ],
        vec![
            "--json",
            "--url",
            "http://127.0.0.1:1",
            "--dry-run",
            "open",
            "demo",
            "--no-launch",
        ],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_agent-devbox"))
            .env("AGENT_DEVBOX_STATE_DIR", dir.path())
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "dry-run failed for {:?}: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["data"]["dry_run"], true);
    }
    assert!(!ssh_private_key_path(dir.path()).exists());
}
