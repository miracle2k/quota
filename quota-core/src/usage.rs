use serde::{Deserialize, Serialize};

/// One usage window as the sidebar thinks about it: a short label, how much is
/// left, and when it rolls over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub label: String,
    pub remaining_percent: Option<i32>,
    pub reset_at: Option<i64>,
}

/// Usage-limit resets the account has banked. Each one refills a usage window
/// once, at a moment the user picks, instead of waiting for it to roll over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitResets {
    /// Total across all scopes, including model-specific resets.
    pub available: u32,
    /// When the soonest-expiring reset lapses, when the provider says.
    pub expires_at: Option<i64>,
    /// A breakdown when some resets are restricted to a model. These counts
    /// are included in `available`, not additional resets. Empty when the
    /// provider reports only general resets or no breakdown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<LimitResetGroup>,
}

/// Resets with the same coverage, counted separately so a model-only reset
/// cannot be mistaken for a reset of all weekly usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitResetGroup {
    /// Model name, such as `Fable`; `None` for general resets.
    pub label: Option<String>,
    pub available: u32,
    pub expires_at: Option<i64>,
}

/// Money left on a prepaid account, for a provider that bills that way
/// instead of, or as well as, through usage windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Balance {
    pub amount: f64,
    /// ISO 4217 code, such as `USD` or `CNY`.
    pub currency: String,
}

impl Balance {
    /// "$7.95", "¥7.95", or "7.95 EUR".
    pub fn display(&self) -> String {
        match self.currency.as_str() {
            "USD" => format!("${:.2}", self.amount),
            "CNY" => format!("¥{:.2}", self.amount),
            other => format!("{:.2} {}", self.amount, other),
        }
    }
}

/// Normalized usage for one provider account. Windows are ordered shortest
/// first, so the compact token reads "5h ... then Wk ...".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsage {
    pub provider: String,
    pub account_label: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// What to show when the account is readable but has no number to report,
    /// such as a plan with no allocation to measure. Without this, "signed in,
    /// nothing to measure" and "provider is broken" both render as a blank
    /// pane, and the user cannot tell which one they are looking at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Banked limit resets. `None` when the provider has no such thing or did
    /// not say, which is different from a reported zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets: Option<LimitResets>,
    /// Prepaid money left, for a provider that reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<Balance>,
}

impl ProviderUsage {
    /// Render the compact sidebar token, falling back to the note, or `None`
    /// when there is nothing at all to say.
    pub fn compact_token(&self) -> Option<String> {
        let parts: Vec<String> = self
            .windows
            .iter()
            .filter_map(|window| {
                window
                    .remaining_percent
                    .map(|percent| format!("{} {}%", window.label, percent))
            })
            .take(2)
            .collect();

        if !parts.is_empty() {
            Some(parts.join(" · "))
        } else if let Some(balance) = &self.balance {
            Some(balance.display())
        } else {
            self.note.clone()
        }
    }
}
