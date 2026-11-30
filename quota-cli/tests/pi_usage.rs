//! An expired auxiliary login must not invent an additional quota account.

use quota_cli::accounts::{usage_reports, Login, Source, Store};
use quota_cli::render::usage_record;
use quota_core::providers::ProviderError;
use quota_core::usage::ProviderUsage;

#[test]
fn expired_codex_pi_tokens_keep_their_known_account_identity() {
    let root =
        std::env::temp_dir().join(format!("quota-pi-expired-identity-{}", std::process::id()));
    let pi_dir = root.join("pi");
    std::fs::create_dir_all(&pi_dir).unwrap();
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        "[sources]\ncodexbar = false\nclaude_swap = false\n",
    )
    .unwrap();
    let token = "header.eyJlbWFpbCI6InRoaXJkQGV4YW1wbGUudGVzdCIsImV4cCI6MSwiaHR0cHM6Ly9hcGkub3BlbmFpLmNvbS9hdXRoIjp7ImNoYXRncHRfYWNjb3VudF9pZCI6IndvcmtzcGFjZS10aGlyZCJ9fQ.signature";
    std::fs::write(
        pi_dir.join("auth.json"),
        serde_json::to_vec(&serde_json::json!({
            "openai-codex": {"type": "oauth", "access": token, "expires": 1}
        }))
        .unwrap(),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quota-cli"))
        .args(["usage", "--json", "codex"])
        .env("CODEX_HOME", root.join("empty-codex-home"))
        .env("QUOTA_CLI_DATA_DIR", root.join("empty-registry"))
        .env("QUOTA_CLI_CONFIG", &config)
        .env("PI_CODING_AGENT_DIR", &pi_dir)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    let records: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let pi = records
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["sources"] == serde_json::json!(["pi"]))
        .unwrap();
    assert_eq!(pi["email"], "third@example.test");
    assert_eq!(pi["label"], "third@example.test");
    assert_eq!(pi["status"], "not_configured");
}

fn account(provider: &'static str, name: &str, source: Source) -> Login {
    Login {
        provider,
        source,
        label: Some(name.to_string()),
        email: Some(format!("{name}@example.test")),
        location: None,
        key: Some(format!("{provider}:{name}")),
        expires_at_ms: None,
        problem: None,
        store: Store::Reported(Ok(ProviderUsage {
            provider: provider.to_string(),
            account_label: None,
            windows: Vec::new(),
            note: Some("sample quota".to_string()),
            resets: None,
            balance: None,
        })),
    }
}

fn expired_pi(provider: &'static str) -> Login {
    let mut login = account(provider, "unknown", Source::Pi);
    login.label = None;
    login.email = None;
    login.key = None;
    login.problem = Some(ProviderError::new("pi login expired", true));
    login
}

#[tokio::test]
async fn personal_and_company_quota_do_not_gain_an_unknown_expired_pi_account() {
    let logins = [
        account("claude", "personal", Source::Quota),
        account("claude", "company", Source::Config),
        expired_pi("claude"),
    ];
    let reports = usage_reports("claude", &logins).await;
    let json: Vec<_> = reports.iter().map(usage_record).collect();
    let value = serde_json::to_value(json).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 2);
    assert_eq!(value[0]["label"], "personal");
    assert_eq!(value[1]["label"], "company");
    assert_eq!(value[0]["status"], "ok");
    assert_eq!(value[1]["status"], "ok");
    // An unidentified token is not assigned to either account.
    assert_eq!(reports[0].sources, [Source::Quota]);
    assert_eq!(reports[1].sources, [Source::Config]);
}

#[tokio::test]
async fn identified_pi_accounts_merge_with_the_matching_personal_or_company_account() {
    for provider in ["claude", "codex"] {
        for name in ["personal", "company"] {
            let logins = [
                account(provider, "personal", Source::Quota),
                account(provider, "company", Source::Quota),
                account(provider, name, Source::Pi),
            ];
            let reports = usage_reports(provider, &logins).await;
            assert_eq!(reports.len(), 2);
            let matched = reports
                .iter()
                .find(|report| report.label.as_deref() == Some(name))
                .unwrap();
            assert_eq!(matched.sources, [Source::Quota, Source::Pi]);
            assert!(matched.result.is_ok());
        }
    }
}

#[tokio::test]
async fn a_distinct_identified_expired_pi_account_remains_visible() {
    let mut pi = expired_pi("claude");
    pi.key = Some("claude:third".to_string());
    pi.email = Some("third@example.test".to_string());
    let reports = usage_reports(
        "claude",
        &[account("claude", "personal", Source::Quota), pi],
    )
    .await;
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[1].email.as_deref(), Some("third@example.test"));
    assert!(reports[1].result.as_ref().unwrap_err().not_configured);
}

#[tokio::test]
async fn an_expired_pi_login_is_still_reported_when_no_primary_account_can_report() {
    let reports = usage_reports("claude", &[expired_pi("claude")]).await;
    assert_eq!(reports.len(), 1);
    assert!(reports[0].result.as_ref().unwrap_err().not_configured);

    let mut primary = account("claude", "personal", Source::Quota);
    primary.problem = Some(ProviderError::new("primary login refused", false));
    let reports = usage_reports("claude", &[primary, expired_pi("claude")]).await;
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|report| report.result.is_err()));
}

#[tokio::test]
async fn useful_pi_quota_and_other_source_errors_are_not_suppressed() {
    let primary = account("claude", "personal", Source::Quota);
    let mut pi = expired_pi("claude");
    pi.problem = None;
    let reports = usage_reports("claude", &[primary.clone(), pi]).await;
    assert_eq!(reports.len(), 2);
    assert!(reports[1].result.is_ok());

    let mut pi = expired_pi("claude");
    pi.problem = Some(ProviderError::new("pi auth file is unreadable", false));
    let reports = usage_reports("claude", &[primary.clone(), pi]).await;
    assert_eq!(reports.len(), 2);

    let mut explicit = expired_pi("claude");
    explicit.source = Source::Config;
    let reports = usage_reports("claude", &[primary, explicit]).await;
    assert_eq!(reports.len(), 2);
}
