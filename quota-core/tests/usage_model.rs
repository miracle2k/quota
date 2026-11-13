use quota_core::usage::{ProviderUsage, UsageWindow};

fn window(label: &str, remaining: Option<i32>) -> UsageWindow {
    UsageWindow {
        label: label.to_string(),
        remaining_percent: remaining,
        reset_at: None,
    }
}

#[test]
fn compact_token_joins_the_first_two_windows() {
    let usage = ProviderUsage {
        provider: "claude".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        note: None,
        windows: vec![window("5h", Some(89)), window("Wk", Some(57))],
    };
    assert_eq!(usage.compact_token().as_deref(), Some("5h 89% · Wk 57%"));
}

#[test]
fn compact_token_skips_windows_with_no_number() {
    let usage = ProviderUsage {
        provider: "claude".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        note: None,
        windows: vec![window("5h", Some(89)), window("Wk", None)],
    };
    assert_eq!(usage.compact_token().as_deref(), Some("5h 89%"));
}

#[test]
fn compact_token_is_none_when_nothing_is_known() {
    let usage = ProviderUsage {
        provider: "claude".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        note: None,
        windows: vec![window("5h", None)],
    };
    assert_eq!(usage.compact_token(), None);
}

#[test]
fn compact_token_uses_at_most_two_windows() {
    let usage = ProviderUsage {
        provider: "claude".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        note: None,
        windows: vec![
            window("5h", Some(89)),
            window("Wk", Some(57)),
            window("Opus", Some(12)),
        ],
    };
    assert_eq!(usage.compact_token().as_deref(), Some("5h 89% · Wk 57%"));
}

#[test]
fn compact_token_falls_back_to_the_note_when_no_window_has_a_number() {
    // A readable account with nothing to measure must not render the same as a
    // provider that failed. Both used to produce a blank pane.
    let usage = ProviderUsage {
        provider: "grok".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        windows: vec![window("Credit", None)],
        note: Some("no credit allocation".to_string()),
    };
    assert_eq!(
        usage.compact_token().as_deref(),
        Some("no credit allocation")
    );
}

#[test]
fn a_real_number_always_wins_over_the_note() {
    let usage = ProviderUsage {
        provider: "grok".to_string(),
        account_label: None,
        resets: None,
        balance: None,
        windows: vec![window("Credit", Some(64))],
        note: Some("no credit allocation".to_string()),
    };
    assert_eq!(usage.compact_token().as_deref(), Some("Credit 64%"));
}

#[test]
fn reset_totals_without_a_scope_breakdown_still_deserialize() {
    let raw = serde_json::json!({ "available": 2, "expiresAt": null });
    let resets: quota_core::usage::LimitResets =
        serde_json::from_value(raw.clone()).expect("legacy resets");

    assert!(resets.groups.is_empty());
    assert_eq!(serde_json::to_value(resets).expect("json"), raw);
}
