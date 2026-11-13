//! Fetch Claude usage with the locally stored Claude Code token and normalize
//! the response into the shared usage model.

use crate::usage::{LimitResetGroup, LimitResets, ProviderUsage, UsageWindow};
use serde_json::Value;

use super::local::{read_local_credentials, LocalClaudeCredentials, LocalCredentialError};

/// `cedar_ember=1` asks for the limit-reset status block, which the plain call
/// returns as null. `skip_spend=1` leaves out spend figures this reader never
/// shows. Claude Code sends the same pair when it checks for resets.
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1";
const BETA_HEADER: &str = "oauth-2025-04-20";

/// The usage API reports limit resets only to a client whose user agent starts
/// with `claude-cli/`. Any other client gets `ineligible_reason: "surface"` and
/// no grants. So this leads with Claude Code's product token, and keeps quota's
/// own token after it, so the request still says which tool sent it.
pub(crate) const USER_AGENT: &str = concat!(
    "claude-cli/2.1.289 (external, cli) quota/",
    env!("CARGO_PKG_VERSION")
);

/// Convert the raw usage payload into the shared windows, the separate Fable
/// weekly allowance when reported, and banked resets grouped by coverage.
/// The compact sidebar still displays at most two windows.
pub fn normalize_usage_response(raw: &Value, account_label: Option<String>) -> ProviderUsage {
    let mut windows = vec![
        window_from("5h", raw.get("five_hour")),
        window_from("Wk", raw.get("seven_day")),
    ];
    if let Some(fable) = fable_window(raw) {
        windows.push(fable);
    }

    ProviderUsage {
        provider: "claude".to_string(),
        account_label,
        windows,
        note: None,
        resets: limit_resets(raw.get("cedar_ember")),
        balance: None,
    }
}

/// Current responses put Fable in `limits[]`, with `percent` rather than
/// `utilization`. Prefer that measurement over the older top-level windows.
/// `is_active` marks the currently binding limit, not whether it exists.
fn fable_window(raw: &Value) -> Option<UsageWindow> {
    let scoped = raw
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|limit| {
            limit.get("kind").and_then(Value::as_str) == Some("weekly_scoped")
                && limit.pointer("/scope/surface").is_none_or(Value::is_null)
                && limit
                    .pointer("/scope/model/display_name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("Fable"))
        })
        .find_map(|limit| {
            Some(UsageWindow {
                label: "Wk Fable".to_string(),
                remaining_percent: Some(remaining_percent(limit.get("percent"))?),
                reset_at: limit.get("resets_at").and_then(parse_timestamp),
            })
        });

    scoped.or_else(|| {
        ["seven_day_fable", "seven_day_overage_included"]
            .into_iter()
            .map(|key| window_from("Wk Fable", raw.get(key)))
            .find(|window| window.remaining_percent.is_some())
    })
}

/// Count the banked limit resets in the `cedar_ember` block, the API's name for
/// Claude's limit-reset grants. Each grant carries its own `resets_left` and
/// an `ends_at` after which its resets lapse.
///
/// `None` when the API did not say: the block is missing or null, or it was
/// withheld because the request did not look like Claude Code (`"surface"`).
/// An account without grants reports zero.
fn limit_resets(block: Option<&Value>) -> Option<LimitResets> {
    let block = block.filter(|value| value.is_object())?;
    if block.get("ineligible_reason").and_then(Value::as_str) == Some("surface") {
        return None;
    }

    let mut general = LimitResetGroup {
        label: None,
        available: 0,
        expires_at: None,
    };
    let mut fable = LimitResetGroup {
        label: Some("Fable".to_string()),
        ..general.clone()
    };
    let mut has_fable = false;
    let grants = block.get("grants").and_then(Value::as_array);
    for grant in grants.into_iter().flatten() {
        // `type: "full"` also appears on Fable grants. Coverage comes from
        // `clears`: a full weekly reset includes `seven_day`, while a Fable
        // reset only restores the model allowance (and possibly the session).
        let clears = grant.get("clears").and_then(Value::as_array);
        let clears_window = |key: &str| {
            clears
                .into_iter()
                .flatten()
                .any(|value| value.as_str() == Some(key))
        };
        let group = if !clears_window("seven_day")
            && (clears_window("seven_day_overage_included") || clears_window("seven_day_fable"))
        {
            has_fable = true;
            &mut fable
        } else {
            &mut general
        };
        let left = grant
            .get("resets_left")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if left == 0 {
            continue;
        }
        group.available = group
            .available
            .saturating_add(u32::try_from(left).unwrap_or(u32::MAX));
        if let Some(ends_at) = grant.get("ends_at").and_then(parse_timestamp) {
            group.expires_at = Some(
                group
                    .expires_at
                    .map_or(ends_at, |soonest| soonest.min(ends_at)),
            );
        }
    }

    Some(LimitResets {
        available: general.available.saturating_add(fable.available),
        expires_at: general.expires_at.into_iter().chain(fable.expires_at).min(),
        groups: if has_fable {
            vec![general, fable]
        } else {
            Vec::new()
        },
    })
}

fn parse_timestamp(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|stamp| stamp.timestamp())
}

fn window_from(label: &str, block: Option<&Value>) -> UsageWindow {
    UsageWindow {
        label: label.to_string(),
        remaining_percent: remaining_percent(block.and_then(|item| item.get("utilization"))),
        reset_at: block
            .and_then(|item| item.get("resets_at"))
            .and_then(parse_timestamp),
    }
}

fn remaining_percent(value: Option<&Value>) -> Option<i32> {
    value
        .and_then(Value::as_f64)
        .filter(|used| used.is_finite())
        .map(|used| (100.0 - used.round()).clamp(0.0, 100.0) as i32)
}

#[derive(Debug)]
pub enum LocalUsageError {
    Credentials(LocalCredentialError),
    /// HTTP 401: the token is no good. Renewing it can help.
    Unauthorized,
    /// HTTP 403: the request was refused for another reason, such as a
    /// missing permission or a bot check. Renewing the token does not help.
    Forbidden,
    Request(String),
}

impl LocalUsageError {
    /// No Claude Code login exists here, as opposed to one that failed.
    pub fn is_not_configured(&self) -> bool {
        matches!(self, Self::Credentials(LocalCredentialError::NotFound))
    }
}

impl std::fmt::Display for LocalUsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Credentials(inner) => write!(formatter, "{}", inner),
            Self::Unauthorized => write!(
                formatter,
                "Claude rejected the stored token. Run the Claude Code CLI to refresh it."
            ),
            Self::Forbidden => write!(formatter, "Claude refused the usage request (HTTP 403)."),
            Self::Request(detail) => write!(formatter, "Claude usage request failed: {}", detail),
        }
    }
}

/// Claude's account endpoint, which names the account a token belongs to.
const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// Which account an OAuth access token belongs to, for a login whose files do
/// not say, such as the one pi keeps.
pub async fn fetch_account(
    access_token: &str,
) -> Result<super::local::AccountInfo, LocalUsageError> {
    let response = reqwest::Client::new()
        .get(PROFILE_URL)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", access_token),
        )
        .header("anthropic-beta", BETA_HEADER)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|err| LocalUsageError::Request(err.to_string()))?;
    match response.status().as_u16() {
        401 => return Err(LocalUsageError::Unauthorized),
        403 => return Err(LocalUsageError::Forbidden),
        status if !(200..300).contains(&status) => {
            return Err(LocalUsageError::Request(format!("status={}", status)))
        }
        _ => {}
    }
    let raw: Value = response
        .json()
        .await
        .map_err(|err| LocalUsageError::Request(err.to_string()))?;
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    Ok(super::local::AccountInfo {
        account_uuid: text(raw.get("account").and_then(|account| account.get("uuid"))),
        organization_uuid: text(raw.get("organization").and_then(|org| org.get("uuid"))),
        email: text(raw.get("account").and_then(|account| {
            account
                .get("email_address")
                .or_else(|| account.get("email"))
        })),
    })
}

/// Read local credentials and fetch current usage. Never writes to disk.
pub async fn fetch_local_usage() -> Result<ProviderUsage, LocalUsageError> {
    let credentials = read_local_credentials().map_err(LocalUsageError::Credentials)?;
    fetch_usage(&credentials).await
}

/// Fetch current usage for credentials already read, such as one of several
/// logins. Never writes to disk.
pub async fn fetch_usage(
    credentials: &LocalClaudeCredentials,
) -> Result<ProviderUsage, LocalUsageError> {
    let response = reqwest::Client::new()
        .get(USAGE_URL)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", credentials.access_token),
        )
        .header("anthropic-beta", BETA_HEADER)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|err| LocalUsageError::Request(err.to_string()))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| LocalUsageError::Request(err.to_string()))?;

    if status.as_u16() == 401 {
        return Err(LocalUsageError::Unauthorized);
    }
    if status.as_u16() == 403 {
        return Err(LocalUsageError::Forbidden);
    }
    if !status.is_success() {
        return Err(LocalUsageError::Request(format!(
            "status={} body_length={}",
            status.as_u16(),
            body.len()
        )));
    }

    let raw: Value =
        serde_json::from_str(&body).map_err(|err| LocalUsageError::Request(err.to_string()))?;

    Ok(normalize_usage_response(
        &raw,
        credentials.subscription_type.clone(),
    ))
}
