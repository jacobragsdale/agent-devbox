use agent_devbox_cli::config::parse_env_id;
use agent_devbox_cli::output::format_bounded_json;
use agent_devbox_protocol::{Envelope, ErrorCode, ExitCode, MAX_STDOUT_BYTES};
use serde_json::json;
use tempfile::TempDir;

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
    assert_eq!(ErrorCode::NotFound.exit_code(), ExitCode::NotFound);
    assert_eq!(ErrorCode::Conflict.exit_code(), ExitCode::Conflict);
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
fn environment_ids_are_two_slugs() {
    assert_eq!(parse_env_id("fi/web-apps").unwrap(), ("fi", "web-apps"));
    assert!(parse_env_id("../etc/passwd").is_err());
    assert!(parse_env_id("no-slash").is_err());
}
