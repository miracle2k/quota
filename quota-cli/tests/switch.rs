//! Integration and unit tests for `quota-cli accounts switch` and
//! live-authoritative `usage` refresh mirroring.
//!
//! Every test runs inside an isolated `tempfile::TempDir` with `HOME`,
//! `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `QUOTA_CLI_CONFIG`,
//! `QUOTA_CLI_DATA_DIR`, and `PATH` overridden so real user files are never
//! touched.

use quota_cli::accounts::{renew_claude_and_mirror_with, renew_codex_and_mirror_with};
use quota_cli::store::{self, ManagedAccount, Registry};
use quota_cli::switch::parse_daemon_is_running;
use quota_core::claude::local::ClaudeLogin;
use quota_core::claude::refresh::RenewOutcome as ClaudeRenewOutcome;
use quota_core::codex::refresh::RenewOutcome as CodexRenewOutcome;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const NOW_MS: i64 = 1_800_000_000_000;

fn now_ms() -> i64 {
    NOW_MS
}

fn now_utc() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(NOW_MS).expect("valid timestamp")
}

struct IsolatedEnv {
    _tmp: TempDir,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    config_file: PathBuf,
    data_dir: PathBuf,
    bin_dir: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let home = root.join("home");
        let xdg_config = root.join("xdg-config");
        let xdg_data = root.join("xdg-data");
        let config_dir = xdg_config.join("quota-cli");
        let config_file = config_dir.join("config.toml");
        let data_dir = xdg_data.join("quota-cli");
        let bin_dir = root.join("bin");

        for dir in [&home, &config_dir, &data_dir, &bin_dir] {
            std::fs::create_dir_all(dir).expect("create dir");
        }
        std::fs::write(
            &config_file,
            "[sources]\ncodexbar = false\nclaude_swap = false\npi = false\n",
        )
        .expect("write default config");

        Self {
            _tmp: tmp,
            home,
            xdg_config,
            xdg_data,
            config_file,
            data_dir,
            bin_dir,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quota-cli"));
        cmd.env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", &self.xdg_config)
            .env("LOCALAPPDATA", &self.xdg_data)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("QUOTA_CLI_CONFIG", &self.config_file)
            .env("QUOTA_CLI_DATA_DIR", &self.data_dir)
            .env("PATH", &self.bin_dir)
            .env_remove("PI_CODING_AGENT_DIR");
        #[cfg(windows)]
        {
            // On Windows, `dirs::home_dir()` reads Win32 KnownFolders and ignores
            // HOME/USERPROFILE, so point Claude and Codex directly at the temp dir.
            cmd.env("CLAUDE_CONFIG_DIR", self.live_claude_dir())
                .env("CODEX_HOME", self.live_codex_dir());
        }
        #[cfg(not(windows))]
        {
            cmd.env_remove("CLAUDE_CONFIG_DIR")
                .env_remove("CODEX_HOME");
        }
        cmd
    }

    fn run_switch(&self, args: &[&str]) -> Output {
        let mut full = vec!["accounts", "switch"];
        full.extend_from_slice(args);
        self.cmd().args(&full).output().expect("run quota-cli")
    }

    fn live_codex_dir(&self) -> PathBuf {
        self.home.join(".codex")
    }

    fn live_claude_dir(&self) -> PathBuf {
        self.home.join(".claude")
    }

    fn live_claude_json(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.live_claude_dir().join(".claude.json")
        }
        #[cfg(not(windows))]
        {
            self.home.join(".claude.json")
        }
    }

    fn register_account(&self, provider: &str, label: &str) -> PathBuf {
        let dir = store::new_account_dir(&self.data_dir, provider, label);
        std::fs::create_dir_all(&dir).expect("create vault dir");
        let mut registry = store::load(&self.data_dir).expect("load registry");
        registry.accounts.push(ManagedAccount {
            provider: provider.to_string(),
            label: label.to_string(),
            dir: dir.to_string_lossy().into_owned(),
            created_at: Some("2026-01-01T00:00:00Z".to_string()),
        });
        store::save(&self.data_dir, &registry).expect("save registry");
        dir
    }

    #[cfg(unix)]
    fn install_fake_codex(&self, script_body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin_dir.join("codex");
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", script_body)).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        path
    }
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |n, byte| (n << 8) | *byte as u32) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn jwt(claims: Value) -> String {
    format!(
        "{}.{}.sig",
        base64url(br#"{"alg":"none"}"#),
        base64url(claims.to_string().as_bytes())
    )
}

fn write_codex_auth(
    dir: &Path,
    email: &str,
    account_id: &str,
    exp_secs: i64,
    refresh_token: &str,
    owner_id: &str,
    last_refresh: &str,
) {
    std::fs::create_dir_all(dir).expect("mkdir codex");
    let doc = json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": jwt(json!({
                "email": email,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": account_id,
                    "chatgpt_plan_type": "plus"
                }
            })),
            "access_token": jwt(json!({
                "exp": exp_secs,
                "email": email
            })),
            "refresh_token": refresh_token,
            "account_id": account_id,
            "login_owner_id": owner_id,
            "oauth_provenance": {
                "issuer": "https://auth.openai.com",
                "client_id": "app_EMoamEEZ73f0CkXaXp7hrann"
            }
        },
        "last_refresh": last_refresh
    });
    std::fs::write(
        dir.join("auth.json"),
        serde_json::to_string_pretty(&doc).expect("json"),
    )
    .expect("write auth.json");
}

#[allow(clippy::too_many_arguments)]
fn write_claude_vault(
    dir: &Path,
    email: &str,
    org_uuid: &str,
    account_uuid: &str,
    access_token: &str,
    refresh_token: &str,
    expires_at_ms: i64,
    extra_creds: Option<Value>,
) {
    std::fs::create_dir_all(dir).expect("mkdir claude");
    let mut creds = json!({
        "claudeAiOauth": {
            "accessToken": access_token,
            "refreshToken": refresh_token,
            "expiresAt": expires_at_ms,
            "scopes": ["user:inference", "user:profile"],
            "subscriptionType": "max"
        }
    });
    if let Some(Value::Object(extra)) = extra_creds {
        let obj = creds.as_object_mut().expect("obj");
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    std::fs::write(
        dir.join(".credentials.json"),
        serde_json::to_string_pretty(&creds).expect("json"),
    )
    .expect("write .credentials.json");
    let account_file = json!({
        "oauthAccount": {
            "accountUuid": account_uuid,
            "organizationUuid": org_uuid,
            "emailAddress": email
        }
    });
    std::fs::write(
        dir.join(".claude.json"),
        serde_json::to_string_pretty(&account_file).expect("json"),
    )
    .expect("write .claude.json");
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("read")).expect("parse json")
}

fn parse_stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout was not valid JSON ({}):\nstdout: {}\nstderr: {}",
            err,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

fn serve_once(status: u16, body: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/token", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read line");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(val) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = val.trim().parse().expect("length");
            }
        }
        let mut request = vec![0u8; length];
        reader.read_exact(&mut request).expect("read body");
        let text = body.to_string();
        write!(
            stream,
            "HTTP/1.1 {} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            status,
            text.len(),
            text
        )
        .expect("write response");
    });
    url
}

// ---------------------------------------------------------------------------
// Codex switching tests
// ---------------------------------------------------------------------------

#[test]
fn codex_switch_syncs_newer_outgoing_preserves_all_fields_and_sets_0600() {
    let env = IsolatedEnv::new();
    let personal_dir = env.register_account("codex", "personal");
    let work_dir = env.register_account("codex", "work");

    // Vault `personal` has an older token.
    write_codex_auth(
        &personal_dir,
        "personal@example.test",
        "acct-personal",
        1_799_000_000,
        "refresh-personal-old",
        "owner-personal",
        "2026-01-01T00:00:00Z",
    );
    // Live `~/.codex` has `personal` with a NEWER refreshed token.
    write_codex_auth(
        &env.live_codex_dir(),
        "personal@example.test",
        "acct-personal",
        1_805_000_000,
        "refresh-personal-newer",
        "owner-personal",
        "2026-06-01T12:00:00Z",
    );
    // Vault `work` is the target account.
    write_codex_auth(
        &work_dir,
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-work",
        "owner-work",
        "2026-06-02T00:00:00Z",
    );

    let out = env.run_switch(&["codex", "work", "--json", "--no-daemon-restart"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let payload = parse_stdout_json(&out);

    assert_eq!(payload["ok"], true);
    assert_eq!(payload["provider"], "codex");
    assert_eq!(payload["targetLabel"], "work");
    assert_eq!(payload["targetEmail"], "work@example.test");
    assert_eq!(payload["previousLabel"], "personal");
    assert_eq!(payload["previousEmail"], "personal@example.test");
    assert_eq!(payload["syncedOutgoing"], true);
    assert_eq!(payload["adoptedOutgoing"], Value::Null);
    assert_eq!(payload["alreadyActive"], false);
    assert_eq!(payload["daemonRestarted"], false);
    assert_eq!(payload["daemonNote"], Value::Null);
    assert_eq!(payload["error"], Value::Null);
    assert_eq!(payload["errorCode"], Value::Null);

    // Outgoing vault received the newer live token and preserves all fields.
    let synced_personal = read_json(&personal_dir.join("auth.json"));
    assert_eq!(
        synced_personal["tokens"]["refresh_token"],
        "refresh-personal-newer"
    );
    assert_eq!(synced_personal["tokens"]["login_owner_id"], "owner-personal");
    assert_eq!(synced_personal["auth_mode"], "chatgpt");
    assert_eq!(synced_personal["last_refresh"], "2026-06-01T12:00:00Z");

    // Live auth.json now holds `work` with every field preserved verbatim.
    let live_auth = read_json(&env.live_codex_dir().join("auth.json"));
    assert_eq!(live_auth["auth_mode"], "chatgpt");
    assert_eq!(live_auth["OPENAI_API_KEY"], Value::Null);
    assert_eq!(live_auth["last_refresh"], "2026-06-02T00:00:00Z");
    assert_eq!(live_auth["tokens"]["refresh_token"], "refresh-work");
    assert_eq!(live_auth["tokens"]["account_id"], "acct-work");
    assert_eq!(live_auth["tokens"]["login_owner_id"], "owner-work");
    assert_eq!(
        live_auth["tokens"]["oauth_provenance"]["issuer"],
        "https://auth.openai.com"
    );
    assert_eq!(
        live_auth["tokens"]["oauth_provenance"]["client_id"],
        "app_EMoamEEZ73f0CkXaXp7hrann"
    );

    #[cfg(unix)]
    {
        assert_eq!(file_mode(&env.live_codex_dir().join("auth.json")), 0o600);
        assert_eq!(file_mode(&personal_dir.join("auth.json")), 0o600);
    }
}

#[test]
fn codex_switch_rejects_keyring_config() {
    let env = IsolatedEnv::new();
    let work_dir = env.register_account("codex", "work");
    write_codex_auth(
        &work_dir,
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-work",
        "owner-work",
        "2026-06-02T00:00:00Z",
    );

    std::fs::create_dir_all(env.live_codex_dir()).expect("mkdir");
    std::fs::write(
        env.live_codex_dir().join("config.toml"),
        "model = \"o3\"\ncli_auth_credentials_store = \"keyring\"\n",
    )
    .expect("write config.toml");

    let out = env.run_switch(&["codex", "work", "--json"]);
    assert!(!out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["errorCode"], "keyring_unsupported");
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("cli_auth_credentials_store = \"file\""),
        "unexpected error: {}",
        payload
    );
    assert!(!env.live_codex_dir().join("auth.json").exists());
}

#[cfg(unix)]
#[test]
fn codex_daemon_restart_when_running_skipped_with_flag_and_when_stopped() {
    let env = IsolatedEnv::new();
    let a_dir = env.register_account("codex", "alpha");
    let b_dir = env.register_account("codex", "beta");

    write_codex_auth(
        &a_dir,
        "alpha@example.test",
        "acct-a",
        1_810_000_000,
        "refresh-a",
        "owner-a",
        "2026-06-01T00:00:00Z",
    );
    write_codex_auth(
        &b_dir,
        "beta@example.test",
        "acct-b",
        1_810_000_000,
        "refresh-b",
        "owner-b",
        "2026-06-01T00:00:00Z",
    );
    write_codex_auth(
        &env.live_codex_dir(),
        "alpha@example.test",
        "acct-a",
        1_810_000_000,
        "refresh-a",
        "owner-a",
        "2026-06-01T00:00:00Z",
    );

    let log_file = env._tmp.path().join("codex-calls.log");

    // 1. Daemon running -> version + restart called, daemonRestarted = true.
    env.install_fake_codex(&format!(
        "echo \"$*\" >> \"{}\"\n\
         if [ \"$*\" = \"app-server daemon version\" ]; then\n\
           echo '{{\"status\":\"running\",\"version\":\"1.0.0\"}}'\n\
           exit 0\n\
         fi\n\
         if [ \"$*\" = \"app-server daemon restart\" ]; then\n\
           exit 0\n\
         fi\n\
         exit 1",
        log_file.display()
    ));

    let out = env.run_switch(&["codex", "beta", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["daemonRestarted"], true);
    assert_eq!(payload["daemonNote"], Value::Null);
    let log = std::fs::read_to_string(&log_file).expect("read log");
    assert!(log.contains("app-server daemon version"));
    assert!(log.contains("app-server daemon restart"));

    // 2. --no-daemon-restart -> codex binary is never called.
    let _ = std::fs::remove_file(&log_file);
    let out = env.run_switch(&["codex", "alpha", "--json", "--no-daemon-restart"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["daemonRestarted"], false);
    assert_eq!(payload["daemonNote"], Value::Null);
    assert!(!log_file.exists());

    // 3. Daemon stopped -> restart is NOT called, daemonRestarted = false, no error.
    env.install_fake_codex(&format!(
        "echo \"$*\" >> \"{}\"\n\
         if [ \"$*\" = \"app-server daemon version\" ]; then\n\
           echo '{{\"status\":\"stopped\"}}'\n\
           exit 0\n\
         fi\n\
         exit 1",
        log_file.display()
    ));
    let out = env.run_switch(&["codex", "beta", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["daemonRestarted"], false);
    assert_eq!(payload["daemonNote"], Value::Null);
    let log = std::fs::read_to_string(&log_file).expect("read log");
    assert!(log.contains("app-server daemon version"));
    assert!(!log.contains("app-server daemon restart"));

    // 4. Daemon restart fails -> auth swap is kept (NOT rolled back), daemonNote records warning.
    let _ = std::fs::remove_file(&log_file);
    env.install_fake_codex(
        "if [ \"$*\" = \"app-server daemon version\" ]; then\n\
           echo 'status: running'\n\
           exit 0\n\
         fi\n\
         echo 'restart boom' >&2\n\
         exit 1",
    );
    let out = env.run_switch(&["codex", "alpha", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["daemonRestarted"], false);
    assert!(
        payload["daemonNote"]
            .as_str()
            .unwrap_or_default()
            .contains("restart boom"),
        "expected daemonNote warning, got: {}",
        payload
    );
    // Live auth.json MUST still be switched to alpha!
    let live = read_json(&env.live_codex_dir().join("auth.json"));
    assert_eq!(live["tokens"]["refresh_token"], "refresh-a");
}

// ---------------------------------------------------------------------------
// Claude switching tests
// ---------------------------------------------------------------------------

#[test]
fn claude_switch_preserves_sibling_keys_and_claude_json_projects_and_syncs_outgoing() {
    let env = IsolatedEnv::new();
    let personal_dir = env.register_account("claude", "personal");
    let work_dir = env.register_account("claude", "work");

    // Outgoing vault `personal` has an older token and its own vault sibling key.
    write_claude_vault(
        &personal_dir,
        "personal@example.test",
        "org-personal",
        "acc-personal",
        "old-personal-access",
        "old-personal-refresh",
        NOW_MS + 10_000,
        Some(json!({ "mcpOAuth": { "vault-srv": { "accessToken": "keep-vault-mcp" } } })),
    );

    // Target vault `work` (no trustedDeviceToken).
    write_claude_vault(
        &work_dir,
        "work@example.test",
        "org-work",
        "acc-work",
        "work-access",
        "work-refresh",
        NOW_MS + 50_000,
        None,
    );

    // Live `~/.claude/.credentials.json` has newer `personal`, stale `trustedDeviceToken`,
    // and all machine-shared sibling keys.
    std::fs::create_dir_all(env.live_claude_dir()).expect("mkdir live claude");
    std::fs::write(
        env.live_claude_dir().join(".credentials.json"),
        serde_json::to_string_pretty(&json!({
            "claudeAiOauth": {
                "accessToken": "newer-personal-access",
                "refreshToken": "newer-personal-refresh",
                "expiresAt": NOW_MS + 90_000,
                "scopes": ["user:inference", "user:profile"],
                "subscriptionType": "max"
            },
            "trustedDeviceToken": "stale-device-token",
            "mcpOAuth": { "srv": { "accessToken": "mcp-tok" } },
            "mcpOAuthClientConfig": { "client": "cfg" },
            "mcpXaaIdp": { "idp": "x" },
            "mcpXaaIdpConfig": { "idpCfg": "y" },
            "pluginSecrets": { "plug": "secret" },
            "keychainOverflow": { "chunk": 1 }
        }))
        .expect("json"),
    )
    .expect("write live creds");

    // Live `~/.claude.json` has `projects`, `userID`, and `personal` oauthAccount.
    std::fs::write(
        env.live_claude_json(),
        serde_json::to_string_pretty(&json!({
            "userID": "user-keep-me",
            "numStartups": 42,
            "projects": {
                "/repo/demo": { "allowedTools": ["Read", "Edit"] }
            },
            "oauthAccount": {
                "accountUuid": "acc-personal",
                "organizationUuid": "org-personal",
                "emailAddress": "personal@example.test"
            }
        }))
        .expect("json"),
    )
    .expect("write live .claude.json");

    let out = env.run_switch(&["claude", "work", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let payload = parse_stdout_json(&out);

    assert_eq!(payload["ok"], true);
    assert_eq!(payload["provider"], "claude");
    assert_eq!(payload["targetLabel"], "work");
    assert_eq!(payload["targetEmail"], "work@example.test");
    assert_eq!(payload["previousLabel"], "personal");
    assert_eq!(payload["previousEmail"], "personal@example.test");
    assert_eq!(payload["syncedOutgoing"], true);
    assert_eq!(payload["adoptedOutgoing"], Value::Null);
    assert_eq!(payload["alreadyActive"], false);
    assert_eq!(payload["daemonRestarted"], false);

    // Live `.credentials.json` has `work`'s OAuth, removed stale `trustedDeviceToken`,
    // and preserved ALL machine-shared sibling keys.
    let live_creds = read_json(&env.live_claude_dir().join(".credentials.json"));
    assert_eq!(live_creds["claudeAiOauth"]["accessToken"], "work-access");
    assert_eq!(live_creds["claudeAiOauth"]["refreshToken"], "work-refresh");
    assert!(live_creds.get("trustedDeviceToken").is_none());
    assert_eq!(live_creds["mcpOAuth"]["srv"]["accessToken"], "mcp-tok");
    assert_eq!(live_creds["mcpOAuthClientConfig"]["client"], "cfg");
    assert_eq!(live_creds["mcpXaaIdp"]["idp"], "x");
    assert_eq!(live_creds["mcpXaaIdpConfig"]["idpCfg"], "y");
    assert_eq!(live_creds["pluginSecrets"]["plug"], "secret");
    assert_eq!(live_creds["keychainOverflow"]["chunk"], 1);

    // Live `~/.claude.json` spliced ONLY `oauthAccount` while preserving `projects` and `userID`.
    let live_account = read_json(&env.live_claude_json());
    assert_eq!(live_account["userID"], "user-keep-me");
    assert_eq!(live_account["numStartups"], 42);
    assert_eq!(
        live_account["projects"]["/repo/demo"]["allowedTools"],
        json!(["Read", "Edit"])
    );
    assert_eq!(
        live_account["oauthAccount"]["emailAddress"],
        "work@example.test"
    );
    assert_eq!(live_account["oauthAccount"]["organizationUuid"], "org-work");

    // Outgoing `personal` vault received the newer live tokens and kept its own vault sibling key.
    let vault_personal = read_json(&personal_dir.join(".credentials.json"));
    assert_eq!(
        vault_personal["claudeAiOauth"]["accessToken"],
        "newer-personal-access"
    );
    assert_eq!(
        vault_personal["claudeAiOauth"]["refreshToken"],
        "newer-personal-refresh"
    );
    assert_eq!(
        vault_personal["mcpOAuth"]["vault-srv"]["accessToken"],
        "keep-vault-mcp"
    );

    // No lock directories left behind.
    assert!(!env.live_claude_dir().join(".oauth_refresh.lock").exists());
    assert!(!env.home.join(".claude.lock").exists());
    assert!(!env.home.join(".claude.json.lock").exists());

    #[cfg(unix)]
    {
        assert_eq!(
            file_mode(&env.live_claude_dir().join(".credentials.json")),
            0o600
        );
        assert_eq!(file_mode(&env.live_claude_json()), 0o600);
        assert_eq!(file_mode(&personal_dir.join(".credentials.json")), 0o600);
    }
}

#[test]
fn claude_wiped_outgoing_does_not_overwrite_vault_copy() {
    let env = IsolatedEnv::new();
    let personal_dir = env.register_account("claude", "personal");
    let work_dir = env.register_account("claude", "work");

    write_claude_vault(
        &personal_dir,
        "personal@example.test",
        "org-personal",
        "acc-personal",
        "good-personal-access",
        "good-personal-refresh",
        NOW_MS + 30_000,
        None,
    );
    write_claude_vault(
        &work_dir,
        "work@example.test",
        "org-work",
        "acc-work",
        "work-access",
        "work-refresh",
        NOW_MS + 50_000,
        None,
    );

    // Live has WIPED credentials (empty accessToken/refreshToken) while `~/.claude.json`
    // still identifies `personal`.
    std::fs::create_dir_all(env.live_claude_dir()).expect("mkdir");
    std::fs::write(
        env.live_claude_dir().join(".credentials.json"),
        json!({
            "claudeAiOauth": {
                "accessToken": "",
                "refreshToken": null
            },
            "mcpOAuth": { "keep": true }
        })
        .to_string(),
    )
    .expect("write wiped live creds");
    std::fs::write(
        env.live_claude_json(),
        json!({
            "projects": { "/p": {} },
            "oauthAccount": {
                "accountUuid": "acc-personal",
                "organizationUuid": "org-personal",
                "emailAddress": "personal@example.test"
            }
        })
        .to_string(),
    )
    .expect("write live .claude.json");

    let out = env.run_switch(&["claude", "work", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["previousLabel"], "personal");
    assert_eq!(payload["syncedOutgoing"], false);

    // Outgoing vault MUST retain its good tokens!
    let vault_personal = read_json(&personal_dir.join(".credentials.json"));
    assert_eq!(
        vault_personal["claudeAiOauth"]["accessToken"],
        "good-personal-access"
    );
    assert_eq!(
        vault_personal["claudeAiOauth"]["refreshToken"],
        "good-personal-refresh"
    );

    // Live is now switched to `work` and preserved `mcpOAuth`.
    let live_creds = read_json(&env.live_claude_dir().join(".credentials.json"));
    assert_eq!(live_creds["claudeAiOauth"]["accessToken"], "work-access");
    assert_eq!(live_creds["mcpOAuth"]["keep"], true);
}

// ---------------------------------------------------------------------------
// Unregistered live login: refuse, --adopt, --force
// ---------------------------------------------------------------------------

#[test]
fn unregistered_live_login_refuses_then_adopts_permanently_or_forces() {
    let env = IsolatedEnv::new();
    let work_dir = env.register_account("codex", "work");
    write_codex_auth(
        &work_dir,
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-work",
        "owner-work",
        "2026-06-02T00:00:00Z",
    );

    // Live holds an unregistered account.
    write_codex_auth(
        &env.live_codex_dir(),
        "unreg@example.test",
        "acct-unreg",
        1_809_000_000,
        "refresh-unreg",
        "owner-unreg",
        "2026-06-01T00:00:00Z",
    );

    // 1. Refuse without --adopt or --force.
    let out = env.run_switch(&["codex", "work", "--json", "--no-daemon-restart"]);
    assert!(!out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["errorCode"], "unregistered_live_login");
    assert!(payload["error"]
        .as_str()
        .unwrap_or_default()
        .contains("--adopt"));
    assert!(payload["error"]
        .as_str()
        .unwrap_or_default()
        .contains("--force"));
    // Live untouched!
    assert_eq!(
        read_json(&env.live_codex_dir().join("auth.json"))["tokens"]["refresh_token"],
        "refresh-unreg"
    );

    // 2. --adopt with an already-taken label fails with `label_exists`.
    let out = env.run_switch(&[
        "codex",
        "work",
        "--json",
        "--adopt",
        "work",
        "--no-daemon-restart",
    ]);
    assert!(!out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["errorCode"], "label_exists");

    // 3. --adopt with a fresh label permanently registers it in accounts.json and swaps!
    let out = env.run_switch(&[
        "codex",
        "work",
        "--json",
        "--adopt",
        "saved-live",
        "--no-daemon-restart",
    ]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["adoptedOutgoing"], "saved-live");
    assert_eq!(payload["syncedOutgoing"], false);
    assert_eq!(payload["targetLabel"], "work");

    let registry: Registry = store::load(&env.data_dir).expect("load registry");
    let adopted = registry
        .find("codex", "saved-live")
        .expect("adopted account in accounts.json");
    let adopted_dir = PathBuf::from(&adopted.dir);
    assert!(adopted_dir.starts_with(env.data_dir.join("accounts").join("codex")));
    assert_eq!(
        read_json(&adopted_dir.join("auth.json"))["tokens"]["refresh_token"],
        "refresh-unreg"
    );
    #[cfg(unix)]
    assert_eq!(file_mode(&adopted_dir.join("auth.json")), 0o600);
    // Live is now `work`.
    assert_eq!(
        read_json(&env.live_codex_dir().join("auth.json"))["tokens"]["refresh_token"],
        "refresh-work"
    );

    // 4. Put another unregistered login in live and test --force.
    write_codex_auth(
        &env.live_codex_dir(),
        "throwaway@example.test",
        "acct-throwaway",
        1_809_000_000,
        "refresh-throwaway",
        "owner-throwaway",
        "2026-06-01T00:00:00Z",
    );
    let out = env.run_switch(&[
        "codex",
        "saved-live",
        "--json",
        "--force",
        "--no-daemon-restart",
    ]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["adoptedOutgoing"], Value::Null);
    assert_eq!(payload["targetLabel"], "saved-live");
    // Live is back to the previously adopted login!
    assert_eq!(
        read_json(&env.live_codex_dir().join("auth.json"))["tokens"]["refresh_token"],
        "refresh-unreg"
    );
}

#[test]
fn claude_adopt_saves_credentials_and_oauth_account_permanently() {
    let env = IsolatedEnv::new();
    let work_dir = env.register_account("claude", "work");
    write_claude_vault(
        &work_dir,
        "work@example.test",
        "org-work",
        "acc-work",
        "work-access",
        "work-refresh",
        NOW_MS + 50_000,
        None,
    );

    std::fs::create_dir_all(env.live_claude_dir()).expect("mkdir");
    std::fs::write(
        env.live_claude_dir().join(".credentials.json"),
        json!({
            "claudeAiOauth": {
                "accessToken": "live-unreg-access",
                "refreshToken": "live-unreg-refresh",
                "expiresAt": NOW_MS + 40_000
            },
            "mcpOAuth": { "local": "keep-only-in-live" }
        })
        .to_string(),
    )
    .expect("write creds");
    std::fs::write(
        env.live_claude_json(),
        json!({
            "projects": { "/a": {} },
            "oauthAccount": {
                "accountUuid": "acc-unreg",
                "organizationUuid": "org-unreg",
                "emailAddress": "unreg@example.test"
            }
        })
        .to_string(),
    )
    .expect("write .claude.json");

    let out = env.run_switch(&["claude", "work", "--json", "--adopt", "original"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["adoptedOutgoing"], "original");

    let registry = store::load(&env.data_dir).expect("load registry");
    let adopted = registry.find("claude", "original").expect("adopted claude");
    let adopted_dir = PathBuf::from(&adopted.dir);
    let adopted_creds = read_json(&adopted_dir.join(".credentials.json"));
    assert_eq!(
        adopted_creds["claudeAiOauth"]["accessToken"],
        "live-unreg-access"
    );
    // Machine-shared mcpOAuth stays in live, not copied into adopted vault.
    assert!(adopted_creds.get("mcpOAuth").is_none());
    let adopted_account = read_json(&adopted_dir.join(".claude.json"));
    assert_eq!(
        adopted_account["oauthAccount"]["emailAddress"],
        "unreg@example.test"
    );
    #[cfg(unix)]
    {
        assert_eq!(file_mode(&adopted_dir.join(".credentials.json")), 0o600);
        assert_eq!(file_mode(&adopted_dir.join(".claude.json")), 0o600);
    }
}

// ---------------------------------------------------------------------------
// alreadyActive, unknown_target, config.toml targets, and text rendering
// ---------------------------------------------------------------------------

#[test]
fn already_active_is_noop_and_syncs_fresher_live_token_back() {
    let env = IsolatedEnv::new();
    let work_dir = env.register_account("codex", "work");

    // Identical token -> alreadyActive = true, syncedOutgoing = false.
    write_codex_auth(
        &work_dir,
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-v1",
        "owner-work",
        "2026-06-01T00:00:00Z",
    );
    write_codex_auth(
        &env.live_codex_dir(),
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-v1",
        "owner-work",
        "2026-06-01T00:00:00Z",
    );

    #[cfg(unix)]
    let log_file = {
        let log_file = env._tmp.path().join("daemon-should-not-run.log");
        env.install_fake_codex(&format!(
            "echo \"$*\" >> \"{}\"\necho '{{\"status\":\"running\"}}'\nexit 0",
            log_file.display()
        ));
        log_file
    };

    let out = env.run_switch(&["codex", "work", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["alreadyActive"], true);
    assert_eq!(payload["syncedOutgoing"], false);
    assert_eq!(payload["daemonRestarted"], false);
    #[cfg(unix)]
    assert!(!log_file.exists(), "daemon must not be checked on alreadyActive");

    // Now live has a NEWER token for the same active account -> alreadyActive = true AND syncedOutgoing = true!
    write_codex_auth(
        &env.live_codex_dir(),
        "work@example.test",
        "acct-work",
        1_820_000_000,
        "refresh-v2",
        "owner-work",
        "2026-06-05T00:00:00Z",
    );
    let out = env.run_switch(&["codex", "work", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["alreadyActive"], true);
    assert_eq!(payload["syncedOutgoing"], true);
    assert_eq!(
        read_json(&work_dir.join("auth.json"))["tokens"]["refresh_token"],
        "refresh-v2"
    );
}

#[test]
fn unknown_target_and_config_toml_target_and_human_text_output() {
    let env = IsolatedEnv::new();
    let cfg_dir = env._tmp.path().join("custom-codex-cfg");
    write_codex_auth(
        &cfg_dir,
        "cfg@example.test",
        "acct-cfg",
        1_810_000_000,
        "refresh-cfg",
        "owner-cfg",
        "2026-06-01T00:00:00Z",
    );
    std::fs::write(
        &env.config_file,
        format!(
            "[[codex]]\nlabel = \"Team\"\nhome = {}\n\n[sources]\ncodexbar = false\nclaude_swap = false\npi = false\n",
            serde_json::to_string(&cfg_dir.to_string_lossy().as_ref()).expect("quote path")
        ),
    )
    .expect("write config.toml");

    // Non-existent target returns unknown_target.
    let out = env.run_switch(&["codex", "does-not-exist", "--json"]);
    assert!(!out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["errorCode"], "unknown_target");

    // Case-insensitive match against config.toml target works, with human text output.
    let out = env.run_switch(&["codex", "team", "--no-daemon-restart"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Switched codex to \"Team\" (cfg@example.test)."), "got: {}", text);
    assert_eq!(
        read_json(&env.live_codex_dir().join("auth.json"))["tokens"]["refresh_token"],
        "refresh-cfg"
    );
}

#[test]
fn daemon_status_parser_handles_json_and_text_formats() {
    assert!(parse_daemon_is_running(r#"{"status":"running","version":"1.0"}"#, ""));
    assert!(parse_daemon_is_running(r#"{"daemon":{"status":"running"}}"#, ""));
    assert!(!parse_daemon_is_running(r#"{"status":"stopped"}"#, ""));
    assert!(parse_daemon_is_running("status: running\nversion: 1.0", ""));
    assert!(!parse_daemon_is_running("status: not running", ""));
    assert!(!parse_daemon_is_running("", ""));
}

// ---------------------------------------------------------------------------
// `usage` live-authoritative refresh mirroring tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_refresh_mirrors_claude_live_credentials_back_to_vaults() {
    let tmp = TempDir::new().expect("tempdir");
    let live_dir = tmp.path().join("live-claude");
    let vault_dir = tmp.path().join("vault-claude");

    write_claude_vault(
        &live_dir,
        "me@example.test",
        "org-1",
        "acc-1",
        "old-access",
        "old-refresh",
        NOW_MS - 1_000,
        Some(json!({ "mcpOAuth": { "live": "keep-live" } })),
    );
    write_claude_vault(
        &vault_dir,
        "me@example.test",
        "org-1",
        "acc-1",
        "old-access",
        "old-refresh",
        NOW_MS - 1_000,
        Some(json!({ "mcpOAuth": { "vault": "keep-vault" } })),
    );

    let live_login = ClaudeLogin::for_config_dir(&live_dir.to_string_lossy());
    let vault_login = ClaudeLogin::for_config_dir(&vault_dir.to_string_lossy());

    let url = serve_once(
        200,
        json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            "expires_in": 28_800,
            "scope": "user:inference user:profile"
        }),
    );

    let outcome = renew_claude_and_mirror_with(&live_login, None, &[vault_login], &url, now_ms)
        .await
        .expect("renew and mirror");
    assert_eq!(outcome, ClaudeRenewOutcome::Renewed);

    // Live has the new token and preserved its sibling keys.
    let live_saved = read_json(&live_dir.join(".credentials.json"));
    assert_eq!(live_saved["claudeAiOauth"]["accessToken"], "fresh-access");
    assert_eq!(live_saved["claudeAiOauth"]["refreshToken"], "fresh-refresh");
    assert_eq!(live_saved["mcpOAuth"]["live"], "keep-live");

    // Matching vault received the mirrored token AND preserved its own sibling keys!
    let vault_saved = read_json(&vault_dir.join(".credentials.json"));
    assert_eq!(vault_saved["claudeAiOauth"]["accessToken"], "fresh-access");
    assert_eq!(vault_saved["claudeAiOauth"]["refreshToken"], "fresh-refresh");
    assert_eq!(
        vault_saved["claudeAiOauth"]["expiresAt"],
        NOW_MS + 28_800_000
    );
    assert_eq!(vault_saved["mcpOAuth"]["vault"], "keep-vault");
    assert!(!vault_dir.join(".oauth_refresh.lock").exists());

    #[cfg(unix)]
    assert_eq!(file_mode(&vault_dir.join(".credentials.json")), 0o600);
}

#[tokio::test]
async fn usage_refresh_mirrors_codex_live_credentials_back_to_vaults() {
    let tmp = TempDir::new().expect("tempdir");
    let live_dir = tmp.path().join("live-codex");
    let vault_dir = tmp.path().join("vault-codex");

    write_codex_auth(
        &live_dir,
        "me@example.test",
        "acct-1",
        NOW_MS / 1000 - 60,
        "old-refresh",
        "owner-1",
        "2026-01-01T00:00:00Z",
    );
    write_codex_auth(
        &vault_dir,
        "me@example.test",
        "acct-1",
        NOW_MS / 1000 - 60,
        "old-refresh",
        "owner-1",
        "2026-01-01T00:00:00Z",
    );
    // Add an extra vault-local top-level field to verify preservation.
    let mut vault_doc = read_json(&vault_dir.join("auth.json"));
    vault_doc
        .as_object_mut()
        .expect("obj")
        .insert("vault_note".to_string(), json!("keep-me"));
    std::fs::write(
        vault_dir.join("auth.json"),
        serde_json::to_string_pretty(&vault_doc).expect("json"),
    )
    .expect("write vault");

    let new_access = jwt(json!({ "exp": NOW_MS / 1000 + 864_000, "email": "me@example.test" }));
    let url = serve_once(
        200,
        json!({
            "id_token": jwt(json!({
                "email": "me@example.test",
                "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1" }
            })),
            "access_token": new_access,
            "refresh_token": "fresh-codex-refresh"
        }),
    );

    let outcome = renew_codex_and_mirror_with(
        &live_dir,
        None,
        std::slice::from_ref(&vault_dir),
        Some(&url),
        now_utc,
    )
    .await
    .expect("renew and mirror codex");
    assert_eq!(outcome, CodexRenewOutcome::Renewed);

    let vault_saved = read_json(&vault_dir.join("auth.json"));
    assert_eq!(vault_saved["tokens"]["access_token"], new_access.as_str());
    assert_eq!(vault_saved["tokens"]["refresh_token"], "fresh-codex-refresh");
    assert_eq!(vault_saved["tokens"]["login_owner_id"], "owner-1");
    assert_eq!(
        vault_saved["tokens"]["oauth_provenance"]["issuer"],
        "https://auth.openai.com"
    );
    assert_eq!(vault_saved["auth_mode"], "chatgpt");
    assert_eq!(vault_saved["vault_note"], "keep-me");

    #[cfg(unix)]
    assert_eq!(file_mode(&vault_dir.join("auth.json")), 0o600);
}

#[test]
fn claude_already_active_and_empty_live_login_and_rollback_on_claude_json_failure() {
    let env = IsolatedEnv::new();
    let personal_dir = env.register_account("claude", "personal");
    let work_dir = env.register_account("claude", "work");

    write_claude_vault(
        &personal_dir,
        "personal@example.test",
        "org-personal",
        "acc-personal",
        "personal-access-v1",
        "personal-refresh-v1",
        NOW_MS + 10_000,
        None,
    );
    write_claude_vault(
        &work_dir,
        "work@example.test",
        "org-work",
        "acc-work",
        "work-access",
        "work-refresh",
        NOW_MS + 50_000,
        None,
    );

    // 1. Empty live login -> switches cleanly without requiring --force.
    let out = env.run_switch(&["claude", "personal", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["alreadyActive"], false);
    assert_eq!(payload["previousLabel"], Value::Null);
    assert_eq!(
        read_json(&env.live_claude_dir().join(".credentials.json"))["claudeAiOauth"]
            ["accessToken"],
        "personal-access-v1"
    );

    // 2. Switching to the already-active Claude account is a no-op; if live is newer, syncs back.
    let out = env.run_switch(&["claude", "personal", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["alreadyActive"], true);
    assert_eq!(payload["syncedOutgoing"], false);

    // Make live fresher than vault and re-run switch -> alreadyActive + syncedOutgoing = true.
    std::fs::write(
        env.live_claude_dir().join(".credentials.json"),
        json!({
            "claudeAiOauth": {
                "accessToken": "personal-access-v2",
                "refreshToken": "personal-refresh-v2",
                "expiresAt": NOW_MS + 90_000
            }
        })
        .to_string(),
    )
    .expect("write fresher live");
    let out = env.run_switch(&["claude", "personal", "--json"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["alreadyActive"], true);
    assert_eq!(payload["syncedOutgoing"], true);
    assert_eq!(
        read_json(&personal_dir.join(".credentials.json"))["claudeAiOauth"]["accessToken"],
        "personal-access-v2"
    );

    // 3. Transaction safety: if ~/.claude.json cannot be locked/written (e.g. read-only HOME),
    // the switch fails cleanly and live `.credentials.json` remains untouched.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let orig_creds = std::fs::read_to_string(env.live_claude_dir().join(".credentials.json"))
            .expect("read orig");
        let orig_claude_json =
            std::fs::read_to_string(env.live_claude_json()).expect("read orig claude.json");
        std::fs::set_permissions(&env.home, std::fs::Permissions::from_mode(0o500))
            .expect("chmod home ro");

        let out = env.run_switch(&["claude", "work", "--json"]);

        std::fs::set_permissions(&env.home, std::fs::Permissions::from_mode(0o700))
            .expect("chmod home rw");

        assert!(!out.status.success());
        let payload = parse_stdout_json(&out);
        assert_eq!(payload["ok"], false);
        assert_eq!(
            std::fs::read_to_string(env.live_claude_dir().join(".credentials.json"))
                .expect("read after"),
            orig_creds
        );
        assert_eq!(
            std::fs::read_to_string(env.live_claude_json()).expect("read after claude.json"),
            orig_claude_json
        );
    }
}

#[test]
fn codex_wiped_outgoing_does_not_overwrite_vault_copy() {
    let env = IsolatedEnv::new();
    let personal_dir = env.register_account("codex", "personal");
    let work_dir = env.register_account("codex", "work");

    write_codex_auth(
        &personal_dir,
        "personal@example.test",
        "acct-personal",
        1_810_000_000,
        "good-personal-refresh",
        "owner-personal",
        "2026-06-01T00:00:00Z",
    );
    write_codex_auth(
        &work_dir,
        "work@example.test",
        "acct-work",
        1_810_000_000,
        "refresh-work",
        "owner-work",
        "2026-06-02T00:00:00Z",
    );

    // Live has wiped access/refresh tokens while id_token still identifies `personal`.
    std::fs::create_dir_all(env.live_codex_dir()).expect("mkdir");
    std::fs::write(
        env.live_codex_dir().join("auth.json"),
        json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": jwt(json!({
                    "email": "personal@example.test",
                    "https://api.openai.com/auth": { "chatgpt_account_id": "acct-personal" }
                })),
                "access_token": "",
                "refresh_token": null,
                "account_id": "acct-personal"
            }
        })
        .to_string(),
    )
    .expect("write wiped codex auth");

    let out = env.run_switch(&["codex", "work", "--json", "--no-daemon-restart"]);
    assert!(out.status.success());
    let payload = parse_stdout_json(&out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["previousLabel"], "personal");
    assert_eq!(payload["syncedOutgoing"], false);

    // Outgoing vault MUST retain its good tokens!
    assert_eq!(
        read_json(&personal_dir.join("auth.json"))["tokens"]["refresh_token"],
        "good-personal-refresh"
    );
    assert_eq!(
        read_json(&env.live_codex_dir().join("auth.json"))["tokens"]["refresh_token"],
        "refresh-work"
    );
}
