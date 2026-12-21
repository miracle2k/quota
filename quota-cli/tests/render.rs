//! Covers the text report's window rendering, including the reset durations
//! the Herdr sidebar token deliberately leaves out.

use quota_cli::accounts::{AccountReport, Source};
use quota_cli::render::{account_name, shown_in_text, usage_detail, usage_record, usage_report};
use quota_core::providers::ProviderError;
use quota_core::usage::{LimitResets, ProviderUsage, UsageWindow};

const NOW: i64 = 1_757_500_000;

fn window(label: &str, percent: Option<i32>, reset_at: Option<i64>) -> UsageWindow {
    UsageWindow {
        label: label.to_string(),
        remaining_percent: percent,
        reset_at,
    }
}

fn usage(windows: Vec<UsageWindow>, note: Option<&str>) -> ProviderUsage {
    ProviderUsage {
        provider: "claude".to_string(),
        account_label: None,
        windows,
        note: note.map(str::to_string),
        resets: None,
        balance: None,
    }
}

#[test]
fn a_window_with_a_reset_shows_how_long_is_left() {
    let report = usage(
        vec![window("5h", Some(47), Some(NOW + 2 * 3600 + 14 * 60))],
        None,
    );
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 47% left (resets in 2h 14m)")
    );
}

#[test]
fn a_window_without_a_reset_shows_only_the_percent() {
    let report = usage(vec![window("Credits", Some(100), None)], None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("Credits 100% left")
    );
}

#[test]
fn every_window_is_rendered_not_just_the_first_two() {
    let report = usage(
        vec![
            window("5h", Some(47), None),
            window("Wk", Some(36), None),
            window("Mo", Some(80), None),
        ],
        None,
    );
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 47% left · Wk 36% left · Mo 80% left")
    );
}

#[test]
fn a_reset_further_out_than_a_day_reads_in_days_and_hours() {
    let report = usage(
        vec![window("Wk", Some(36), Some(NOW + 6 * 86_400 + 3 * 3600))],
        None,
    );
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("Wk 36% left (resets in 6d 3h)")
    );
}

#[test]
fn a_whole_number_of_hours_drops_the_minutes() {
    let report = usage(vec![window("5h", Some(10), Some(NOW + 3 * 3600))], None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 10% left (resets in 3h)")
    );
}

#[test]
fn a_whole_number_of_days_drops_the_hours() {
    let report = usage(vec![window("Wk", Some(10), Some(NOW + 2 * 86_400))], None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("Wk 10% left (resets in 2d)")
    );
}

#[test]
fn less_than_a_minute_left_still_reads_as_a_minute_not_zero() {
    let report = usage(vec![window("5h", Some(3), Some(NOW + 20))], None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 3% left (resets in 1m)")
    );
}

#[test]
fn a_reset_already_passed_reads_as_due_rather_than_negative() {
    let report = usage(vec![window("5h", Some(0), Some(NOW - 600))], None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 0% left (resets now)")
    );
}

#[test]
fn a_window_with_no_percent_is_skipped_entirely() {
    let report = usage(
        vec![
            window("Credit", None, Some(NOW + 3600)),
            window("Wk", Some(50), None),
        ],
        None,
    );
    assert_eq!(usage_detail(&report, NOW).as_deref(), Some("Wk 50% left"));
}

#[test]
fn an_account_with_nothing_to_measure_falls_back_to_its_note() {
    let report = usage(
        vec![window("Credit", None, None)],
        Some("no credit allocation"),
    );
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("no credit allocation")
    );
}

#[test]
fn nothing_to_report_and_no_note_renders_nothing() {
    let report = usage(vec![window("Credit", None, None)], None);
    assert_eq!(usage_detail(&report, NOW), None);
}

fn with_resets(usage: ProviderUsage, available: u32, expires_at: Option<i64>) -> ProviderUsage {
    ProviderUsage {
        resets: Some(LimitResets {
            available,
            expires_at,
            groups: Vec::new(),
        }),
        ..usage
    }
}

#[test]
fn banked_resets_follow_the_windows() {
    let report = with_resets(
        usage(
            vec![window("5h", Some(0), Some(NOW + 2 * 3600 + 14 * 60))],
            None,
        ),
        2,
        Some(NOW + 6 * 86_400 + 4 * 3600),
    );
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("5h 0% left (resets in 2h 14m) · 2 resets available (next expires in 6d 4h)")
    );
}

#[test]
fn a_single_reset_without_a_date_reads_in_the_singular() {
    let report = with_resets(usage(vec![window("Wk", Some(40), None)], None), 1, None);
    assert_eq!(
        usage_detail(&report, NOW).as_deref(),
        Some("Wk 40% left · 1 reset available")
    );
}

#[test]
fn zero_resets_add_nothing_to_the_line() {
    let report = with_resets(usage(vec![window("Wk", Some(40), None)], None), 0, None);
    assert_eq!(usage_detail(&report, NOW).as_deref(), Some("Wk 40% left"));
}

#[test]
fn claude_fable_usage_and_resets_are_separate_in_text_and_json() {
    use quota_core::claude::local_usage::normalize_usage_response;
    use serde_json::json;

    let weekly_at = NOW + 3 * 86_400;
    let general_at = NOW + 6 * 86_400;
    let fable_at = NOW + 30 * 86_400;
    let stamp = |at| {
        chrono::DateTime::from_timestamp(at, 0)
            .unwrap()
            .to_rfc3339()
    };
    let raw = json!({
        "seven_day": { "utilization": 60, "resets_at": stamp(weekly_at) },
        "limits": [{
            "kind": "weekly_scoped", "percent": 80,
            "scope": { "model": { "display_name": "Fable" } },
            "resets_at": stamp(weekly_at)
        }],
        "cedar_ember": { "grants": [
            { "resets_left": 1, "clears": ["seven_day", "seven_day_overage_included"], "ends_at": stamp(general_at) },
            { "resets_left": 2, "type": "full", "clears": ["seven_day_overage_included"], "ends_at": stamp(fable_at) }
        ] }
    });
    let usage = normalize_usage_response(&raw, None);
    assert_eq!(
        usage_detail(&usage, NOW).as_deref(),
        Some("Wk 40% left (resets in 3d) · Wk Fable 20% left (resets in 3d) · 1 reset available (expires in 6d) · 2 Fable resets available (next expires in 30d)")
    );
    let account = AccountReport {
        provider: "claude",
        label: None,
        email: Some("me@example.com".to_string()),
        sources: vec![Source::Current],
        result: Ok(usage),
    };

    assert_eq!(
        usage_report(&[&account], NOW, false),
        "Claude  default  me@example.com\n\
         \x20       Wk 40% left · resets in 3d\n\
         \x20       Wk Fable 20% left · resets in 3d\n\
         \x20       1 reset available · expires in 6d\n\
         \x20       2 Fable resets available · next expires in 30d\n"
    );
    let value = serde_json::to_value(usage_record(&account)).expect("json");
    assert_eq!(
        value["windows"][2],
        json!({
            "label": "Wk Fable", "remainingPercent": 20, "resetAt": weekly_at
        })
    );
    assert_eq!(
        value["resets"],
        json!({
            "available": 3,
            "expiresAt": general_at,
            "groups": [
                { "label": null, "available": 1, "expiresAt": general_at },
                { "label": "Fable", "available": 2, "expiresAt": fable_at }
            ]
        })
    );
    let colored = usage_report(&[&account], NOW, true);
    assert!(colored.contains("\x1b[1mWk Fable\x1b[0m"));
    assert!(colored.contains("\x1b[1;36m2 Fable resets available\x1b[0m"));
}

#[test]
fn fable_resets_alone_keep_an_account_visible_without_a_general_reset_line() {
    use quota_core::claude::local_usage::normalize_usage_response;
    use serde_json::json;

    for count in [0, 1, 2] {
        let raw = json!({ "cedar_ember": { "grants": [{
            "resets_left": count, "clears": ["seven_day_overage_included"]
        }] } });
        let account = AccountReport {
            provider: "claude",
            ..report(None, Ok(normalize_usage_response(&raw, None)))
        };
        assert_eq!(shown_in_text(&account, NOW, false, false), count > 0);
        let rendered = usage_report(&[&account], NOW, false);
        assert!(!rendered.contains("1 reset available"));
        assert!(!rendered.contains("2 resets available"));
        match count {
            0 => assert!(!rendered.contains("Fable reset")),
            1 => assert!(rendered.contains("1 Fable reset available")),
            _ => assert!(rendered.contains("2 Fable resets available")),
        }
    }
}

#[test]
fn a_label_from_the_config_file_follows_the_provider_name() {
    assert_eq!(account_name("codex", Some("work")), "codex (work)");
    assert_eq!(account_name("codex", None), "codex");
}

#[test]
fn compact_rows_show_the_label_and_email_then_indented_usage() {
    let codex = AccountReport {
        provider: "codex",
        label: Some("client".to_string()),
        email: Some("client@example.com".to_string()),
        sources: vec![Source::Config],
        result: Ok(with_resets(
            usage(
                vec![window("5h", Some(0), Some(NOW + 2 * 3600 + 14 * 60))],
                None,
            ),
            2,
            Some(NOW + 6 * 86_400 + 4 * 3600),
        )),
    };
    let claude = AccountReport {
        provider: "claude",
        label: Some("me@example.com".to_string()),
        email: Some("me@example.com".to_string()),
        sources: vec![Source::Pi],
        result: Ok(usage(vec![window("Wk", Some(40), None)], None)),
    };

    assert_eq!(
        usage_report(&[&codex, &claude], NOW, false),
        "Codex   client   client@example.com\n\
         \x20       5h 0% left · resets in 2h 14m\n\
         \x20       2 resets available · next expires in 6d 4h\n\
         \n\
         Claude  default  me@example.com\n\
         \x20       Wk 40% left\n"
    );
}

#[test]
fn compact_rows_keep_each_window_on_its_own_line() {
    let report = AccountReport {
        provider: "antigravity",
        label: None,
        email: Some("me@example.com".to_string()),
        sources: vec![Source::Current],
        result: Ok(usage(
            vec![
                window("5h", Some(80), Some(NOW + 2 * 3600)),
                window("Wk", Some(60), Some(NOW + 6 * 86_400)),
            ],
            None,
        )),
    };

    assert_eq!(
        usage_report(&[&report], NOW, false),
        "Antigravity  default  me@example.com\n\
         \x20            5h 80% left · resets in 2h\n\
         \x20            Wk 60% left · resets in 6d\n"
    );
}

#[test]
fn compact_rows_color_the_quota_and_dim_the_email() {
    let report = AccountReport {
        provider: "codex",
        label: Some("client".to_string()),
        email: Some("client@example.com".to_string()),
        sources: vec![Source::Config],
        result: Ok(usage(vec![window("Wk", Some(0), None)], None)),
    };

    let rendered = usage_report(&[&report], NOW, true);
    assert!(rendered.starts_with("\x1b[1;36mCodex\x1b[0m"));
    assert!(rendered.contains("\x1b[2mclient@example.com\x1b[0m"));
    assert!(rendered.contains("\x1b[1;31m0%\x1b[0m"));
}

/// A report for the current login, or for a config file entry when it has a
/// label.
fn report(label: Option<&str>, result: Result<ProviderUsage, ProviderError>) -> AccountReport {
    AccountReport {
        provider: "cursor",
        label: label.map(str::to_string),
        email: None,
        sources: vec![if label.is_some() {
            Source::Config
        } else {
            Source::Current
        }],
        result,
    }
}

#[test]
fn the_text_report_leaves_out_providers_that_are_not_set_up_unless_asked() {
    let missing = report(
        None,
        Err(ProviderError::new("No Cursor credentials found.", true)),
    );
    assert!(!shown_in_text(&missing, NOW, false, false));
    assert!(shown_in_text(&missing, NOW, true, false));

    let blank = report(None, Ok(usage(vec![window("Plan", None, None)], None)));
    assert!(!shown_in_text(&blank, NOW, false, false));

    // A real failure is worth seeing, and so is anything the file asked for.
    let failed = report(
        None,
        Err(ProviderError::new("Cursor rejected the token.", false)),
    );
    assert!(shown_in_text(&failed, NOW, false, false));

    let configured = report(
        Some("work"),
        Err(ProviderError::new("No login in ~/x.", true)),
    );
    assert!(shown_in_text(&configured, NOW, false, false));
}

#[test]
fn json_records_keep_every_field_and_say_why_a_login_has_no_numbers() {
    let missing = report(
        None,
        Err(ProviderError::new("No Cursor credentials found.", true)),
    );
    let value = serde_json::to_value(usage_record(&missing)).expect("json");
    assert_eq!(
        value,
        serde_json::json!({
            "provider": "cursor",
            "label": null,
            "email": null,
            "sources": ["current"],
            "status": "not_configured",
            "accountLabel": null,
            "windows": [],
            "note": null,
            "resets": null,
            "balance": null,
            "error": "No Cursor credentials found."
        })
    );

    let working = report(
        Some("work"),
        Ok(with_resets(
            usage(vec![window("5h", Some(80), Some(NOW))], None),
            2,
            None,
        )),
    );
    let value = serde_json::to_value(usage_record(&working)).expect("json");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["label"], "work");
    assert_eq!(value["sources"], serde_json::json!(["config"]));
    assert_eq!(value["windows"][0]["remainingPercent"], 80);
    assert_eq!(
        value["resets"],
        serde_json::json!({ "available": 2, "expiresAt": null })
    );
    assert_eq!(value["error"], serde_json::Value::Null);
}

#[test]
fn json_reports_a_single_codex_weekly_limit_without_a_placeholder() {
    use quota_core::codex::local_usage::normalize_usage_response;
    use serde_json::json;

    let raw = json!({"rate_limit": {
        "primary_window": {"used_percent": 60, "limit_window_seconds": 604800, "reset_at": NOW + 3600},
        "secondary_window": null
    }});
    let account = AccountReport {
        provider: "codex",
        ..report(None, Ok(normalize_usage_response(&raw, None)))
    };
    let value = serde_json::to_value(usage_record(&account)).expect("json");
    assert_eq!(
        value["windows"],
        json!([{"label": "Wk", "remainingPercent": 40, "resetAt": NOW + 3600}])
    );
}

#[test]
fn json_keeps_both_codex_weekly_limits_with_distinct_labels() {
    use quota_core::codex::local_usage::normalize_usage_response;
    use serde_json::json;

    let raw = json!({"rate_limit": {
        "primary_window": {"used_percent": 60, "limit_window_seconds": 604800, "reset_at": NOW + 3600},
        "secondary_window": {"used_percent": 40, "limit_window_seconds": 604800, "reset_at": NOW + 7200}
    }});
    let account = AccountReport {
        provider: "codex",
        ..report(None, Ok(normalize_usage_response(&raw, None)))
    };
    let value = serde_json::to_value(usage_record(&account)).expect("json");
    assert_eq!(
        value["windows"],
        json!([
            {"label": "Wk", "remainingPercent": 40, "resetAt": NOW + 3600},
            {"label": "Wk (2)", "remainingPercent": 60, "resetAt": NOW + 7200}
        ])
    );
}

#[test]
fn json_window_suffixes_reserve_existing_labels_and_keep_unknown_values() {
    for (labels, expected) in [
        (vec!["Wk", "Wk", "Wk (2)"], vec!["Wk", "Wk (3)", "Wk (2)"]),
        (
            vec!["Wk", "Wk (2)", "Wk", "Wk", "Wk (3)"],
            vec!["Wk", "Wk (2)", "Wk (4)", "Wk (5)", "Wk (3)"],
        ),
    ] {
        let account = report(
            None,
            Ok(usage(
                labels
                    .iter()
                    .map(|label| window(label, None, None))
                    .collect(),
                None,
            )),
        );
        let value = serde_json::to_value(usage_record(&account)).expect("json");
        for (index, label) in expected.iter().enumerate() {
            assert_eq!(value["windows"][index]["label"], *label);
            assert_eq!(
                value["windows"][index]["remainingPercent"],
                serde_json::Value::Null
            );
            assert_eq!(value["windows"][index]["resetAt"], serde_json::Value::Null);
        }
        let original = account.result.as_ref().expect("usage");
        assert_eq!(
            original
                .windows
                .iter()
                .map(|window| window.label.as_str())
                .collect::<Vec<_>>(),
            labels
        );
    }
}

#[test]
fn json_window_labels_are_scoped_to_each_account() {
    let account = report(
        None,
        Ok(usage(
            vec![
                window("Wk", Some(40), Some(NOW)),
                window("Wk", Some(60), Some(NOW)),
            ],
            None,
        )),
    );
    let records = [usage_record(&account), usage_record(&account)];
    let value = serde_json::to_value(records).expect("json");
    for index in 0..2 {
        assert_eq!(value[index]["windows"][0]["label"], "Wk");
        assert_eq!(value[index]["windows"][1]["label"], "Wk (2)");
    }
}

#[test]
fn the_account_list_shows_each_login_under_its_account() {
    use quota_cli::accounts::{ListedAccount, Login, Store};
    use quota_cli::render::account_list;

    let login =
        |source, email: Option<&str>, location: &str, problem: Option<ProviderError>| Login {
            provider: "codex",
            source,
            label: None,
            location: Some(location.to_string()),
            store: Store::Codex(std::path::PathBuf::from(location)),
            email: email.map(str::to_string),
            key: None,
            expires_at_ms: None,
            problem,
        };
    let accounts = vec![
        ListedAccount {
            provider: "codex",
            label: None,
            email: Some("me@example.com".to_string()),
            logins: vec![
                login(Source::Current, Some("me@example.com"), "/srv/codex", None),
                login(
                    Source::CodexBar,
                    Some("me@example.com"),
                    "/srv/codexbar/A",
                    None,
                ),
            ],
        },
        ListedAccount {
            provider: "codex",
            label: Some("work".to_string()),
            email: None,
            logins: vec![login(
                Source::Config,
                None,
                "/srv/codex-work",
                Some(ProviderError::new(
                    "No Codex login in /srv/codex-work.",
                    true,
                )),
            )],
        },
    ];

    assert_eq!(
        account_list(&accounts),
        "codex\n\
         \x20 current   me@example.com  /srv/codex\n\
         \x20 codexbar  me@example.com  /srv/codexbar/A\n\
         codex (work)\n\
         \x20 config    not signed in   /srv/codex-work\n"
    );
}

#[test]
fn a_provider_whose_errors_are_hidden_shows_only_when_it_works() {
    let failed = report(
        None,
        Err(ProviderError::new(
            "The stored Kiro token has lapsed.",
            false,
        )),
    );
    assert!(!shown_in_text(&failed, NOW, false, true));
    // `--all` is for finding out why, so it still shows.
    assert!(shown_in_text(&failed, NOW, true, true));
    // Even an account set up on purpose stays quiet once its provider is.
    let configured = report(Some("work"), Err(ProviderError::new("refused", false)));
    assert!(!shown_in_text(&configured, NOW, false, true));

    let working = report(
        None,
        Ok(usage(vec![window("Credits", Some(100), None)], None)),
    );
    assert!(shown_in_text(&working, NOW, false, true));
}

#[test]
fn a_prepaid_balance_shows_with_or_without_windows() {
    use quota_core::usage::Balance;

    let balance = Some(Balance {
        amount: 7.949,
        currency: "USD".to_string(),
    });
    let no_plan = ProviderUsage {
        balance: balance.clone(),
        ..usage(vec![], Some("No GLM Coding Plan"))
    };
    assert_eq!(
        usage_detail(&no_plan, NOW).as_deref(),
        Some("$7.95 balance · No GLM Coding Plan")
    );

    let plan = ProviderUsage {
        balance,
        ..usage(vec![window("5h", Some(80), None)], Some("ignored"))
    };
    assert_eq!(
        usage_detail(&plan, NOW).as_deref(),
        Some("5h 80% left · $7.95 balance")
    );
    let record = report(None, Ok(plan));
    let value = serde_json::to_value(usage_record(&record)).expect("json");
    assert_eq!(
        value["balance"],
        serde_json::json!({ "amount": 7.949, "currency": "USD" })
    );
}
