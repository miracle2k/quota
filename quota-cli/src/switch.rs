//! Switch the active global Claude Code or Codex CLI login to a registered
//! `quota-cli` or `config.toml` account, and mirror refreshed credentials back
//! into matching vault directories.

use crate::accounts::{claude_key, claude_login_for, Source};
use crate::config::{expand_home, Config};
use crate::store::{self, ManagedAccount, Registry};
use chrono::{DateTime, Utc};
use quota_core::claude::local::{
    parse_account_info, AccountInfo, ClaudeLogin, CredentialStore, LocalCredentialError,
};
use quota_core::claude::refresh as claude_refresh;
use quota_core::codex::local::{
    credentials_from_access_token, credentials_path_in, jwt_expiry,
};
use quota_core::codex::refresh as codex_refresh;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Account-scoped keys inside Claude's `.credentials.json` / Keychain payload.
/// All other keys (such as `mcpOAuth`, `mcpOAuthClientConfig`, `mcpXaaIdp`,
/// `mcpXaaIdpConfig`, `pluginSecrets`, `keychainOverflow`) are machine-shared
/// and preserved in place during account switches and refresh mirroring.
const CLAUDE_ACCOUNT_SCOPED_KEYS: &[&str] = &[
    "claudeAiOauth",
    "trustedDeviceToken",
    "organizationUuid",
];

/// Timeout for `codex app-server daemon version`.
const DAEMON_VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for `codex app-server daemon restart`.
const DAEMON_RESTART_TIMEOUT: Duration = Duration::from_secs(15);

/// Options for `quota-cli accounts switch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchOptions {
    pub provider: String,
    pub label: String,
    pub adopt: Option<String>,
    pub force: bool,
    pub no_daemon_restart: bool,
}

/// Structured outcome for `quota-cli accounts switch` (serialized directly for
/// `--json` on both success and failure).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchOutcome {
    pub ok: bool,
    pub provider: String,
    pub target_label: String,
    pub target_email: Option<String>,
    pub previous_label: Option<String>,
    pub previous_email: Option<String>,
    pub synced_outgoing: bool,
    pub adopted_outgoing: Option<String>,
    pub already_active: bool,
    pub daemon_restarted: bool,
    pub daemon_note: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

impl SwitchOutcome {
    pub fn error(
        provider: impl Into<String>,
        target_label: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            provider: provider.into(),
            target_label: target_label.into(),
            target_email: None,
            previous_label: None,
            previous_email: None,
            synced_outgoing: false,
            adopted_outgoing: None,
            already_active: false,
            daemon_restarted: false,
            daemon_note: None,
            error: Some(message.into()),
            error_code: Some(code.into()),
        }
    }
}

/// Render a human-readable summary of a successful switch.
pub fn render_switch_text(outcome: &SwitchOutcome) -> String {
    let provider = match outcome.provider.as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        other => other,
    };
    let who = outcome
        .target_email
        .as_deref()
        .map(|email| format!(" ({})", email))
        .unwrap_or_default();

    let mut lines = Vec::new();
    if outcome.already_active {
        let suffix = if outcome.synced_outgoing {
            " (synced newer token to vault)"
        } else {
            ""
        };
        lines.push(format!(
            "{} \"{}\"{} is already active{}.",
            provider, outcome.target_label, who, suffix
        ));
    } else {
        lines.push(format!(
            "Switched {} to \"{}\"{}.",
            outcome.provider, outcome.target_label, who
        ));
        if let Some(adopted) = &outcome.adopted_outgoing {
            lines.push(format!("Adopted previous login as \"{}\".", adopted));
        } else if outcome.synced_outgoing {
            if let Some(previous) = &outcome.previous_label {
                lines.push(format!(
                    "Synced previous login back to \"{}\".",
                    previous
                ));
            }
        }
        if outcome.daemon_restarted {
            lines.push("Restarted Codex daemon.".to_string());
        }
        if let Some(note) = &outcome.daemon_note {
            lines.push(format!("Warning: {}", note));
        }
    }
    lines.join("\n")
}

/// Switch the global live login for `opts.provider` to `opts.label`.
pub async fn switch_account(
    config: &Config,
    registry: &mut Registry,
    data_dir: Option<&Path>,
    opts: &SwitchOptions,
) -> SwitchOutcome {
    match opts.provider.as_str() {
        "claude" => switch_claude(config, registry, data_dir, opts).await,
        "codex" => switch_codex(config, registry, data_dir, opts).await,
        other => SwitchOutcome::error(
            other,
            &opts.label,
            "unsupported_provider",
            format!("accounts can only be switched for claude or codex, not {}", other),
        ),
    }
}

// ---------------------------------------------------------------------------
// Shared mirroring helpers (used by both `accounts switch` and `usage` refresh)
// ---------------------------------------------------------------------------

/// Mirror refreshed Claude credentials from `source` back into matching
/// `quota-cli` / `config.toml` vault stores under each vault's native locks,
/// preserving vault-local non-auth sibling keys.
pub async fn mirror_claude_credentials(source: &ClaudeLogin, targets: &[ClaudeLogin]) {
    let Ok((_, source_raw)) = source.read_stored() else {
        return;
    };
    let Ok(source_val) = serde_json::from_str::<Value>(source_raw.trim()) else {
        return;
    };
    if !is_claude_oauth_valid(&source_val) {
        return;
    }

    let mut unique_targets: BTreeMap<PathBuf, ClaudeLogin> = BTreeMap::new();
    let source_key = canonical_or_raw(source.config_dir());
    for target in targets {
        let target_key = canonical_or_raw(target.config_dir());
        if target_key == source_key && target.keychain_service() == source.keychain_service() {
            continue;
        }
        unique_targets.entry(target_key).or_insert_with(|| target.clone());
    }

    for target in unique_targets.into_values() {
        let Ok(_locks) = claude_refresh::acquire_locks(target.config_dir()).await else {
            continue;
        };
        let existing = target
            .read_stored()
            .ok()
            .and_then(|(store, raw)| {
                serde_json::from_str::<Value>(raw.trim())
                    .ok()
                    .map(|val| (store, val))
            });
        let (store, existing_val) = match existing {
            Some((store, val)) => (Some(store), Some(val)),
            None => (None, None),
        };
        let Ok(merged) = splice_claude_credentials(existing_val.as_ref(), &source_val) else {
            continue;
        };
        let Ok(serialized) = serde_json::to_string(&merged) else {
            continue;
        };
        let _ = match store {
            Some(store) => store.write(&serialized),
            None => target.write_credentials_raw(&serialized).map(|_| ()),
        };
    }
}

/// Mirror refreshed Codex credentials from `source_home` back into matching
/// `quota-cli` / `config.toml` vault homes under each vault's native locks,
/// preserving any vault-local extra top-level fields.
pub async fn mirror_codex_credentials(source_home: &Path, target_homes: &[PathBuf]) {
    let source_path = codex_refresh::resolved_auth_path(source_home);
    let Ok(source_raw) = std::fs::read_to_string(&source_path) else {
        return;
    };
    let Ok(source_val) = serde_json::from_str::<Value>(&source_raw) else {
        return;
    };
    let source_info = inspect_codex_value(&source_val);
    if !source_info.is_valid_unwiped {
        return;
    }

    let mut unique_targets: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for target_home in target_homes {
        let target_auth = codex_refresh::resolved_auth_path(target_home);
        if target_auth == source_path {
            continue;
        }
        unique_targets
            .entry(canonical_or_raw(target_home))
            .or_insert_with(|| target_home.clone());
    }

    for target_home in unique_targets.into_values() {
        let Ok(_locks) = codex_refresh::acquire_locks(&target_home).await else {
            continue;
        };
        let target_auth = codex_refresh::resolved_auth_path(&target_home);
        let existing = std::fs::read_to_string(&target_auth)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let merged = merge_codex_auth_doc(existing.as_ref(), &source_val);
        if let Ok(text) = serde_json::to_string_pretty(&merged) {
            let _ = quota_core::fs_util::write_private_atomic(&target_auth, &text);
        }
    }
}

// ---------------------------------------------------------------------------
// Claude switching
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ClaudeTarget {
    label: String,
    #[allow(dead_code)]
    source: Source,
    login: ClaudeLogin,
}

#[derive(Debug, Clone)]
struct ClaudeSnapshot {
    store: Option<CredentialStore>,
    raw_creds: Option<String>,
    creds_val: Option<Value>,
    raw_account_file: Option<String>,
    account_val: Option<Value>,
    oauth_account: Option<Value>,
    email: Option<String>,
    identity: Option<String>,
    expires_at_ms: Option<i64>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    is_valid_unwiped: bool,
    has_any_live_login: bool,
}

struct ClaudeFullLocks {
    _dir_locks: claude_refresh::Locks,
    _account_lock: Option<claude_refresh::DirLock>,
}

async fn acquire_claude_full_locks(login: &ClaudeLogin) -> Result<ClaudeFullLocks, String> {
    store::create_private_dir(login.config_dir())?;
    let dir_locks = claude_refresh::acquire_locks(login.config_dir())
        .await
        .map_err(|err| err.to_string())?;
    let account_lock = match login.account_file_path() {
        Some(path) => {
            let lock_path = claude_refresh::lock_path_for(&path);
            Some(
                claude_refresh::acquire_dir_lock(&lock_path)
                    .await
                    .map_err(|err| err.to_string())?,
            )
        }
        None => None,
    };
    Ok(ClaudeFullLocks {
        _dir_locks: dir_locks,
        _account_lock: account_lock,
    })
}

fn claude_switchable_targets(config: &Config, registry: &Registry) -> Vec<ClaudeTarget> {
    let mut targets = Vec::new();
    for account in registry.for_provider("claude") {
        targets.push(ClaudeTarget {
            label: account.label.clone(),
            source: Source::Quota,
            login: ClaudeLogin::for_config_dir(&account.dir),
        });
    }
    for account in &config.claude {
        targets.push(ClaudeTarget {
            label: account.label.clone(),
            source: Source::Config,
            login: claude_login_for(&expand_home(&account.config_dir)),
        });
    }
    targets
}

fn find_claude_target<'a>(targets: &'a [ClaudeTarget], label: &str) -> Option<&'a ClaudeTarget> {
    targets
        .iter()
        .find(|target| target.label == label)
        .or_else(|| {
            targets
                .iter()
                .find(|target| target.label.eq_ignore_ascii_case(label))
        })
}

fn inspect_claude_login(login: &ClaudeLogin) -> Result<ClaudeSnapshot, String> {
    let (store, raw_creds) = match login.read_stored() {
        Ok((store, raw)) => (Some(store), Some(raw)),
        Err(LocalCredentialError::NotFound) => (None, None),
        Err(err) => return Err(err.to_string()),
    };

    let creds_val = raw_creds
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim()).ok());

    let raw_account_file = login
        .account_file_path()
        .and_then(|path| match std::fs::read_to_string(&path) {
            Ok(raw) => Some(Ok(raw)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => Some(Err(format!("could not read {}: {}", path.display(), err))),
        })
        .transpose()?;

    let account_val = raw_account_file
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim()).ok());
    let oauth_account = account_val
        .as_ref()
        .and_then(|val| val.get("oauthAccount"))
        .filter(|val| val.is_object())
        .cloned();
    let info: AccountInfo = raw_account_file
        .as_deref()
        .and_then(parse_account_info)
        .unwrap_or_default();

    let creds_org = creds_val
        .as_ref()
        .and_then(|val| val.get("organizationUuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let org_uuid = info.organization_uuid.as_deref().or(creds_org.as_deref());

    let identity = match (&info.email, &info.account_uuid) {
        (Some(email), _) => Some(claude_key(org_uuid, email)),
        (None, Some(uuid)) => Some(format!(
            "claude-uuid:{}:{}",
            org_uuid.unwrap_or_default(),
            uuid
        )),
        (None, None) => None,
    };

    let oauth_block = creds_val
        .as_ref()
        .and_then(|val| val.get("claudeAiOauth"))
        .and_then(Value::as_object);
    let access_token = non_empty_str(oauth_block.and_then(|o| o.get("accessToken")));
    let refresh_token = non_empty_str(oauth_block.and_then(|o| o.get("refreshToken")));
    let expires_at_ms = oauth_block
        .and_then(|o| o.get("expiresAt"))
        .and_then(Value::as_i64);

    let is_valid_unwiped = access_token.is_some() && refresh_token.is_some();
    let has_any_live_login =
        is_valid_unwiped || access_token.is_some() || refresh_token.is_some() || identity.is_some();

    Ok(ClaudeSnapshot {
        store,
        raw_creds,
        creds_val,
        raw_account_file,
        account_val,
        oauth_account,
        email: info.email,
        identity,
        expires_at_ms,
        access_token,
        refresh_token,
        is_valid_unwiped,
        has_any_live_login,
    })
}

fn is_claude_oauth_valid(creds_val: &Value) -> bool {
    let Some(oauth) = creds_val.get("claudeAiOauth").and_then(Value::as_object) else {
        return false;
    };
    non_empty_str(oauth.get("accessToken")).is_some()
        && non_empty_str(oauth.get("refreshToken")).is_some()
}

/// Splice account-scoped keys from `source` into `dest` (preserving all
/// machine-shared sibling keys in `dest` such as `mcpOAuth`, `pluginSecrets`,
/// `keychainOverflow`, etc.). Removes stale `trustedDeviceToken` /
/// `organizationUuid` when absent from `source`.
pub fn splice_claude_credentials(
    dest: Option<&Value>,
    source: &Value,
) -> Result<Value, String> {
    let source_obj = source
        .as_object()
        .ok_or_else(|| "source Claude credentials are not a JSON object".to_string())?;
    if !source_obj
        .get("claudeAiOauth")
        .is_some_and(Value::is_object)
    {
        return Err("source Claude credentials have no claudeAiOauth block".to_string());
    }

    let mut merged = match dest.and_then(Value::as_object) {
        Some(existing) => existing.clone(),
        None => Map::new(),
    };

    for &key in CLAUDE_ACCOUNT_SCOPED_KEYS {
        match source_obj.get(key) {
            Some(value) if !value.is_null() => {
                merged.insert(key.to_string(), value.clone());
            }
            _ => {
                merged.remove(key);
            }
        }
    }

    Ok(Value::Object(merged))
}

/// Build a clean vault credentials document containing only account-scoped
/// keys (used when adopting an unregistered live login into a fresh vault).
fn extract_claude_account_credentials(source: &Value) -> Result<Value, String> {
    splice_claude_credentials(None, source)
}

/// Splice ONLY `oauthAccount` into a `.claude.json` document, preserving all
/// other keys (such as `projects`, `userID`, caches, etc.).
pub fn splice_claude_account_file(
    dest: Option<&Value>,
    source_oauth_account: Option<&Value>,
) -> Result<Value, String> {
    let mut merged = match dest {
        Some(Value::Object(existing)) => existing.clone(),
        Some(_) => return Err(".claude.json is not a JSON object".to_string()),
        None => Map::new(),
    };
    match source_oauth_account {
        Some(oa) => {
            merged.insert("oauthAccount".to_string(), oa.clone());
        }
        None => {
            merged.remove("oauthAccount");
        }
    }
    Ok(Value::Object(merged))
}

fn claude_should_sync_back(live: &ClaudeSnapshot, vault: &ClaudeSnapshot, only_if_fresher: bool) -> bool {
    if !live.is_valid_unwiped {
        return false;
    }
    if !vault.is_valid_unwiped {
        return true;
    }
    if let (Some(live_exp), Some(vault_exp)) = (live.expires_at_ms, vault.expires_at_ms) {
        if live_exp < vault_exp {
            return false;
        }
        if live_exp > vault_exp {
            return true;
        }
    }
    if only_if_fresher {
        return false;
    }
    live.access_token != vault.access_token
        || live.refresh_token != vault.refresh_token
        || (live.oauth_account.is_some() && live.oauth_account != vault.oauth_account)
}

fn write_claude_account_file(login: &ClaudeLogin, value: &Value) -> Result<(), String> {
    let path = login
        .account_file_path()
        .ok_or_else(|| "could not resolve .claude.json path".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {}", parent.display(), err))?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|err| err.to_string())?;
    quota_core::fs_util::write_private_atomic(&path, &text)
}

async fn switch_claude(
    config: &Config,
    registry: &mut Registry,
    data_dir: Option<&Path>,
    opts: &SwitchOptions,
) -> SwitchOutcome {
    let targets = claude_switchable_targets(config, registry);
    let Some(target) = find_claude_target(&targets, &opts.label).cloned() else {
        return SwitchOutcome::error(
            "claude",
            &opts.label,
            "unknown_target",
            format!(
                "No switchable claude account \"{}\" found. Only quota-cli and config.toml accounts can be switched to.",
                opts.label
            ),
        );
    };

    let Some(live_login) = ClaudeLogin::current() else {
        return SwitchOutcome::error(
            "claude",
            &target.label,
            "no_home_dir",
            "Could not find the home directory for Claude Code.",
        );
    };

    let live_key = canonical_or_raw(live_login.config_dir());
    let target_key = canonical_or_raw(target.login.config_dir());
    let target_is_live_dir =
        target_key == live_key && target.login.keychain_service() == live_login.keychain_service();

    // Acquire live locks first: .oauth_refresh.lock -> <live_dir>.lock -> <live_claude_json>.lock
    let _live_locks = match acquire_claude_full_locks(&live_login).await {
        Ok(locks) => locks,
        Err(err) => {
            return SwitchOutcome::error("claude", &target.label, "lock_busy", err);
        }
    };

    // Inspect live login while holding live locks.
    let live_snap = match inspect_claude_login(&live_login) {
        Ok(snap) => snap,
        Err(err) => {
            return SwitchOutcome::error("claude", &target.label, "io_error", err);
        }
    };

    // If live .claude.json exists on disk, ensure it is valid JSON object before touching anything.
    if live_snap.raw_account_file.is_some()
        && !live_snap
            .account_val
            .as_ref()
            .is_some_and(Value::is_object)
    {
        return SwitchOutcome::error(
            "claude",
            &target.label,
            "io_error",
            "Live .claude.json exists but is not a valid JSON object; refusing to overwrite.",
        );
    }

    // Match live identity against registered switchable accounts.
    let mut matched_outgoing: Vec<ClaudeTarget> = Vec::new();
    if let Some(live_id) = live_snap.identity.as_deref() {
        for candidate in &targets {
            if let Ok(snap) = inspect_claude_login(&candidate.login) {
                if snap.identity.as_deref() == Some(live_id) {
                    matched_outgoing.push(candidate.clone());
                }
            }
        }
    }

    // Collect distinct vault dirs to lock in deterministic sorted order (excluding live dir).
    let mut vault_dirs_to_lock: BTreeMap<PathBuf, ClaudeLogin> = BTreeMap::new();
    if !target_is_live_dir {
        vault_dirs_to_lock.insert(target_key.clone(), target.login.clone());
    }
    for outgoing in &matched_outgoing {
        let key = canonical_or_raw(outgoing.login.config_dir());
        if key != live_key || outgoing.login.keychain_service() != live_login.keychain_service() {
            vault_dirs_to_lock
                .entry(key)
                .or_insert_with(|| outgoing.login.clone());
        }
    }

    let mut _vault_locks = Vec::with_capacity(vault_dirs_to_lock.len());
    for login in vault_dirs_to_lock.values() {
        match acquire_claude_full_locks(login).await {
            Ok(locks) => _vault_locks.push(locks),
            Err(err) => {
                return SwitchOutcome::error("claude", &target.label, "lock_busy", err);
            }
        }
    }

    // Re-read target under lock and validate it before mutating anything.
    let target_snap = match inspect_claude_login(&target.login) {
        Ok(snap) => snap,
        Err(err) => {
            return SwitchOutcome::error(
                "claude",
                &target.label,
                "invalid_target",
                format!("Could not read target account \"{}\": {}", target.label, err),
            );
        }
    };
    let Some(target_creds_val) = target_snap.creds_val.as_ref() else {
        return SwitchOutcome::error(
            "claude",
            &target.label,
            "invalid_target",
            format!(
                "Target claude account \"{}\" has no readable credentials.",
                target.label
            ),
        );
    };
    if target_snap.access_token.is_none() {
        return SwitchOutcome::error(
            "claude",
            &target.label,
            "invalid_target",
            format!(
                "Target claude account \"{}\" has no valid access token.",
                target.label
            ),
        );
    }

    let target_email = target_snap.email.clone();

    // Case 1: Live already matches target identity (or target dir IS live dir).
    let same_identity = target_is_live_dir
        || matches!(
            (live_snap.identity.as_deref(), target_snap.identity.as_deref()),
            (Some(a), Some(b)) if a == b
        );
    if same_identity {
        let mut synced = false;
        if !target_is_live_dir && claude_should_sync_back(&live_snap, &target_snap, true) {
            if let Some(live_creds_val) = live_snap.creds_val.as_ref() {
                if let Err(err) = sync_claude_to_vault(
                    &target.login,
                    &target_snap,
                    live_creds_val,
                    live_snap.oauth_account.as_ref(),
                ) {
                    return SwitchOutcome::error("claude", &target.label, "store_error", err);
                }
                synced = true;
            }
        }
        let resolved_email = target_email.or_else(|| live_snap.email.clone());
        return SwitchOutcome {
            ok: true,
            provider: "claude".to_string(),
            target_label: target.label.clone(),
            target_email: resolved_email.clone(),
            previous_label: Some(target.label),
            previous_email: resolved_email,
            synced_outgoing: synced,
            adopted_outgoing: None,
            already_active: true,
            daemon_restarted: false,
            daemon_note: None,
            error: None,
            error_code: None,
        };
    }

    // Case 2 & 3: Classify outgoing live login (registered, unregistered, or absent).
    let mut previous_label: Option<String> = None;
    let mut previous_email: Option<String> = live_snap.email.clone();
    let mut synced_outgoing = false;
    let mut adopted_outgoing: Option<String> = None;

    if !matched_outgoing.is_empty() {
        previous_label = Some(matched_outgoing[0].label.clone());
        if live_snap.is_valid_unwiped {
            if let Some(live_creds_val) = live_snap.creds_val.as_ref() {
                for outgoing in &matched_outgoing {
                    let out_key = canonical_or_raw(outgoing.login.config_dir());
                    if out_key == live_key
                        && outgoing.login.keychain_service() == live_login.keychain_service()
                    {
                        continue;
                    }
                    let out_snap = match inspect_claude_login(&outgoing.login) {
                        Ok(snap) => snap,
                        Err(err) => {
                            return SwitchOutcome::error(
                                "claude",
                                &target.label,
                                "store_error",
                                err,
                            );
                        }
                    };
                    if previous_email.is_none() {
                        previous_email = out_snap.email.clone();
                    }
                    if claude_should_sync_back(&live_snap, &out_snap, false) {
                        if let Err(err) = sync_claude_to_vault(
                            &outgoing.login,
                            &out_snap,
                            live_creds_val,
                            live_snap.oauth_account.as_ref(),
                        ) {
                            return SwitchOutcome::error(
                                "claude",
                                &target.label,
                                "store_error",
                                err,
                            );
                        }
                        synced_outgoing = true;
                    }
                }
            }
        }
        // If live credentials are wiped/corrupted, do NOT overwrite outgoing vault!
    } else if live_snap.has_any_live_login {
        // Unregistered live login.
        if let Some(raw_adopt) = opts.adopt.as_deref() {
            let adopt_label = raw_adopt.trim();
            if adopt_label.is_empty() {
                return SwitchOutcome::error(
                    "claude",
                    &target.label,
                    "invalid_label",
                    "The --adopt label must not be empty.",
                );
            }
            if targets
                .iter()
                .any(|existing| existing.label.eq_ignore_ascii_case(adopt_label))
            {
                return SwitchOutcome::error(
                    "claude",
                    &target.label,
                    "label_exists",
                    format!(
                        "A claude account named \"{}\" already exists.",
                        adopt_label
                    ),
                );
            }
            if !live_snap.is_valid_unwiped {
                return SwitchOutcome::error(
                    "claude",
                    &target.label,
                    "invalid_live_login",
                    "Cannot adopt the current Claude login because its OAuth tokens are missing or empty. Use --force to overwrite it instead.",
                );
            }
            let Some(data_dir) = data_dir else {
                return SwitchOutcome::error(
                    "claude",
                    &target.label,
                    "no_data_dir",
                    "Could not resolve quota-cli data directory for --adopt.",
                );
            };
            let new_dir = store::new_account_dir(data_dir, "claude", adopt_label);
            let Some(new_dir_text) = new_dir.to_str().map(str::to_string) else {
                return SwitchOutcome::error(
                    "claude",
                    &target.label,
                    "store_error",
                    format!("{} is not valid UTF-8", new_dir.display()),
                );
            };
            if let Err(err) = store::create_private_dir(&new_dir) {
                return SwitchOutcome::error("claude", &target.label, "store_error", err);
            }
            let new_login = ClaudeLogin::for_config_dir(&new_dir_text);
            let adopted_creds = match live_snap
                .creds_val
                .as_ref()
                .ok_or_else(|| "missing live credentials".to_string())
                .and_then(extract_claude_account_credentials)
                .and_then(|val| serde_json::to_string(&val).map_err(|e| e.to_string()))
            {
                Ok(text) => text,
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return SwitchOutcome::error("claude", &target.label, "store_error", err);
                }
            };
            if let Err(err) = new_login.write_credentials_raw(&adopted_creds) {
                let _ = std::fs::remove_dir_all(&new_dir);
                return SwitchOutcome::error("claude", &target.label, "store_error", err);
            }
            if let Some(oa) = live_snap.oauth_account.as_ref() {
                let account_doc = serde_json::json!({ "oauthAccount": oa });
                if let Err(err) = write_claude_account_file(&new_login, &account_doc) {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return SwitchOutcome::error("claude", &target.label, "store_error", err);
                }
            }
            registry.accounts.push(ManagedAccount {
                provider: "claude".to_string(),
                label: adopt_label.to_string(),
                dir: new_dir_text,
                created_at: Some(
                    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                ),
            });
            if let Err(err) = store::save(data_dir, registry) {
                registry.accounts.pop();
                let _ = std::fs::remove_dir_all(&new_dir);
                return SwitchOutcome::error("claude", &target.label, "store_error", err);
            }
            adopted_outgoing = Some(adopt_label.to_string());
        } else if !opts.force {
            let who = live_snap
                .email
                .as_deref()
                .map(|email| format!(" ({})", email))
                .unwrap_or_default();
            return SwitchOutcome::error(
                "claude",
                &target.label,
                "unregistered_live_login",
                format!(
                    "The active Claude login{} is not registered in quota-cli or config.toml. Pass --adopt <label> to save it first, or --force to overwrite it.",
                    who
                ),
            );
        }
    }

    // Prepare spliced live credentials and spliced live .claude.json.
    let new_live_creds_val =
        match splice_claude_credentials(live_snap.creds_val.as_ref(), target_creds_val) {
            Ok(val) => val,
            Err(err) => {
                return SwitchOutcome::error("claude", &target.label, "invalid_target", err);
            }
        };
    let new_live_creds_text = match serde_json::to_string(&new_live_creds_val) {
        Ok(text) => text,
        Err(err) => {
            return SwitchOutcome::error("claude", &target.label, "store_error", err.to_string());
        }
    };
    let new_live_account_val = match splice_claude_account_file(
        live_snap.account_val.as_ref(),
        target_snap.oauth_account.as_ref(),
    ) {
        Ok(val) => val,
        Err(err) => {
            return SwitchOutcome::error("claude", &target.label, "store_error", err);
        }
    };

    // Write live credentials, then live .claude.json; roll back live credentials on failure.
    let written_store = match live_login.write_credentials_raw(&new_live_creds_text) {
        Ok(store) => store,
        Err(err) => {
            return SwitchOutcome::error("claude", &target.label, "store_error", err);
        }
    };

    let should_write_account_file =
        target_snap.oauth_account.is_some() || live_snap.raw_account_file.is_some();
    if should_write_account_file {
        if let Err(err) = write_claude_account_file(&live_login, &new_live_account_val) {
            // Roll back live credentials to original state.
            match (&live_snap.store, &live_snap.raw_creds) {
                (Some(orig_store), Some(orig_raw)) => {
                    let _ = orig_store.write(orig_raw);
                }
                _ => {
                    let _ = written_store.remove();
                }
            }
            return SwitchOutcome::error("claude", &target.label, "store_error", err);
        }
    }

    SwitchOutcome {
        ok: true,
        provider: "claude".to_string(),
        target_label: target.label,
        target_email,
        previous_label,
        previous_email,
        synced_outgoing,
        adopted_outgoing,
        already_active: false,
        daemon_restarted: false,
        daemon_note: None,
        error: None,
        error_code: None,
    }
}

fn sync_claude_to_vault(
    vault_login: &ClaudeLogin,
    vault_snap: &ClaudeSnapshot,
    live_creds_val: &Value,
    live_oauth_account: Option<&Value>,
) -> Result<(), String> {
    let merged_creds = splice_claude_credentials(vault_snap.creds_val.as_ref(), live_creds_val)?;
    let serialized = serde_json::to_string(&merged_creds).map_err(|err| err.to_string())?;
    match &vault_snap.store {
        Some(store) => store.write(&serialized)?,
        None => {
            vault_login.write_credentials_raw(&serialized)?;
        }
    }
    if let Some(oa) = live_oauth_account {
        let merged_account = splice_claude_account_file(vault_snap.account_val.as_ref(), Some(oa))?;
        write_claude_account_file(vault_login, &merged_account)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Codex switching
// ---------------------------------------------------------------------------

/// Written to a newly adopted Codex vault so the Codex CLI keeps it in `auth.json`.
const CODEX_FILE_STORE_CONFIG: &str = "# Written by quota-cli: keep this login in auth.json.\n\
cli_auth_credentials_store = \"file\"\n";

#[derive(Debug, Clone)]
struct CodexTarget {
    label: String,
    #[allow(dead_code)]
    source: Source,
    home: PathBuf,
}

#[derive(Debug, Clone)]
struct CodexSnapshot {
    raw_text: Option<String>,
    doc: Option<Value>,
    identity: Option<String>,
    email: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    last_refresh: Option<DateTime<Utc>>,
    is_valid_unwiped: bool,
    has_api_key: bool,
    has_any_live_login: bool,
}

fn codex_switchable_targets(config: &Config, registry: &Registry) -> Vec<CodexTarget> {
    let mut targets = Vec::new();
    for account in registry.for_provider("codex") {
        targets.push(CodexTarget {
            label: account.label.clone(),
            source: Source::Quota,
            home: PathBuf::from(&account.dir),
        });
    }
    for account in &config.codex {
        targets.push(CodexTarget {
            label: account.label.clone(),
            source: Source::Config,
            home: PathBuf::from(expand_home(&account.home)),
        });
    }
    targets
}

fn find_codex_target<'a>(targets: &'a [CodexTarget], label: &str) -> Option<&'a CodexTarget> {
    targets
        .iter()
        .find(|target| target.label == label)
        .or_else(|| {
            targets
                .iter()
                .find(|target| target.label.eq_ignore_ascii_case(label))
        })
}

/// Check `<codex_home>/config.toml` for `cli_auth_credentials_store = "keyring"`.
pub fn is_codex_keyring_configured(codex_home: &Path) -> Result<bool, String> {
    let path = codex_home.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("could not read {}: {}", path.display(), err)),
    };
    let parsed: toml::Value = match toml::from_str(&text) {
        Ok(val) => val,
        Err(_) => return Ok(false),
    };
    let store = parsed
        .get("cli_auth_credentials_store")
        .and_then(toml::Value::as_str)
        .map(str::trim);
    Ok(store.is_some_and(|value| value.eq_ignore_ascii_case("keyring")))
}

fn inspect_codex_home(home: &Path) -> Result<CodexSnapshot, String> {
    let path = credentials_path_in(home);
    let raw_text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("could not read {}: {}", path.display(), err)),
    };
    let Some(raw) = raw_text else {
        return Ok(CodexSnapshot {
            raw_text: None,
            doc: None,
            identity: None,
            email: None,
            access_token: None,
            refresh_token: None,
            expires_at_ms: None,
            last_refresh: None,
            is_valid_unwiped: false,
            has_api_key: false,
            has_any_live_login: false,
        });
    };
    let doc = serde_json::from_str::<Value>(&raw).ok();
    let mut snap = match doc.as_ref() {
        Some(val) => inspect_codex_value(val),
        None => CodexSnapshot {
            raw_text: None,
            doc: None,
            identity: None,
            email: None,
            access_token: None,
            refresh_token: None,
            expires_at_ms: None,
            last_refresh: None,
            is_valid_unwiped: false,
            has_api_key: false,
            has_any_live_login: false,
        },
    };
    snap.raw_text = Some(raw);
    snap.doc = doc;
    Ok(snap)
}

fn inspect_codex_value(doc: &Value) -> CodexSnapshot {
    let tokens = doc.get("tokens").and_then(Value::as_object);
    let access_token = non_empty_str(tokens.and_then(|t| t.get("access_token")));
    let refresh_token = non_empty_str(tokens.and_then(|t| t.get("refresh_token")));
    let id_token = non_empty_str(tokens.and_then(|t| t.get("id_token")));
    let token_account_id = non_empty_str(tokens.and_then(|t| t.get("account_id")));

    let id_claims = id_token
        .as_deref()
        .map(|tok| credentials_from_access_token(tok, None));
    let access_claims = access_token
        .as_deref()
        .map(|tok| credentials_from_access_token(tok, None));

    let account_id = id_claims
        .as_ref()
        .and_then(|c| c.account_id.clone())
        .or(token_account_id)
        .or_else(|| access_claims.as_ref().and_then(|c| c.account_id.clone()));
    let email = id_claims
        .as_ref()
        .and_then(|c| c.email.clone())
        .or_else(|| access_claims.as_ref().and_then(|c| c.email.clone()));

    let identity = if account_id.is_some() || email.is_some() {
        Some(format!(
            "codex:{}:{}",
            account_id.as_deref().unwrap_or_default(),
            email.as_deref().unwrap_or_default().to_lowercase()
        ))
    } else {
        None
    };

    let expires_at_ms = access_token
        .as_deref()
        .and_then(jwt_expiry)
        .map(|dt| dt.timestamp_millis());

    let last_refresh = non_empty_str(doc.get("last_refresh"))
        .and_then(|stamp| DateTime::parse_from_rfc3339(&stamp).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let has_api_key = non_empty_str(doc.get("OPENAI_API_KEY")).is_some();
    let is_valid_unwiped = access_token.is_some() && refresh_token.is_some();
    let has_any_live_login = is_valid_unwiped
        || access_token.is_some()
        || refresh_token.is_some()
        || has_api_key
        || identity.is_some();

    CodexSnapshot {
        raw_text: None,
        doc: None,
        identity,
        email,
        access_token,
        refresh_token,
        expires_at_ms,
        last_refresh,
        is_valid_unwiped,
        has_api_key,
        has_any_live_login,
    }
}

fn merge_codex_auth_doc(dest_existing: Option<&Value>, source_doc: &Value) -> Value {
    let mut merged = match dest_existing.and_then(Value::as_object) {
        Some(existing) => existing.clone(),
        None => Map::new(),
    };
    if let Some(source_obj) = source_doc.as_object() {
        for (key, value) in source_obj {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

fn codex_is_strictly_older(live: &CodexSnapshot, vault: &CodexSnapshot) -> bool {
    if let (Some(live_exp), Some(vault_exp)) = (live.expires_at_ms, vault.expires_at_ms) {
        if live_exp != vault_exp {
            return live_exp < vault_exp;
        }
    }
    if let (Some(live_ref), Some(vault_ref)) = (live.last_refresh, vault.last_refresh) {
        if live_ref != vault_ref {
            return live_ref < vault_ref;
        }
    }
    false
}

fn codex_is_fresher(live: &CodexSnapshot, vault: &CodexSnapshot) -> bool {
    if !vault.is_valid_unwiped {
        return true;
    }
    if let (Some(live_exp), Some(vault_exp)) = (live.expires_at_ms, vault.expires_at_ms) {
        if live_exp != vault_exp {
            return live_exp > vault_exp;
        }
    }
    if let (Some(live_ref), Some(vault_ref)) = (live.last_refresh, vault.last_refresh) {
        if live_ref != vault_ref {
            return live_ref > vault_ref;
        }
    }
    false
}

fn codex_should_sync_back(
    live: &CodexSnapshot,
    vault: &CodexSnapshot,
    only_if_fresher: bool,
) -> bool {
    if !live.is_valid_unwiped {
        return false;
    }
    if codex_is_strictly_older(live, vault) {
        return false;
    }
    if codex_is_fresher(live, vault) {
        return true;
    }
    if only_if_fresher {
        return false;
    }
    live.access_token != vault.access_token
        || live.refresh_token != vault.refresh_token
        || live.last_refresh != vault.last_refresh
}

async fn switch_codex(
    config: &Config,
    registry: &mut Registry,
    data_dir: Option<&Path>,
    opts: &SwitchOptions,
) -> SwitchOutcome {
    let targets = codex_switchable_targets(config, registry);
    let Some(target) = find_codex_target(&targets, &opts.label).cloned() else {
        return SwitchOutcome::error(
            "codex",
            &opts.label,
            "unknown_target",
            format!(
                "No switchable codex account \"{}\" found. Only quota-cli and config.toml accounts can be switched to.",
                opts.label
            ),
        );
    };

    let Some(live_home) = quota_core::local_paths::provider_home("CODEX_HOME", ".codex") else {
        return SwitchOutcome::error(
            "codex",
            &target.label,
            "no_home_dir",
            "Could not find the home directory for Codex.",
        );
    };

    // Fail fast if live Codex config uses keyring storage.
    match is_codex_keyring_configured(&live_home) {
        Ok(true) => {
            return SwitchOutcome::error(
                "codex",
                &target.label,
                "keyring_unsupported",
                format!(
                    "{} sets cli_auth_credentials_store = \"keyring\", which quota-cli cannot switch. Set cli_auth_credentials_store = \"file\" in config.toml.",
                    live_home.join("config.toml").display()
                ),
            );
        }
        Ok(false) => {}
        Err(err) => {
            return SwitchOutcome::error("codex", &target.label, "io_error", err);
        }
    }

    let outcome = {
        if let Err(err) = store::create_private_dir(&live_home) {
            return SwitchOutcome::error("codex", &target.label, "store_error", err);
        }

        // Acquire live Codex locks: <live_dir>/auth.lock -> <live_dir>/auth.json.lock
        let _live_locks = match codex_refresh::acquire_locks(&live_home).await {
            Ok(locks) => locks,
            Err(err) => {
                return SwitchOutcome::error("codex", &target.label, "lock_busy", err);
            }
        };

        let live_key = canonical_or_raw(&live_home);
        let target_key = canonical_or_raw(&target.home);
        let target_is_live_dir = target_key == live_key;

        let live_snap = match inspect_codex_home(&live_home) {
            Ok(snap) => snap,
            Err(err) => {
                return SwitchOutcome::error("codex", &target.label, "io_error", err);
            }
        };

        // Match live identity against registered switchable accounts.
        let mut matched_outgoing: Vec<CodexTarget> = Vec::new();
        if let Some(live_id) = live_snap.identity.as_deref() {
            for candidate in &targets {
                if let Ok(snap) = inspect_codex_home(&candidate.home) {
                    if snap.identity.as_deref() == Some(live_id) {
                        matched_outgoing.push(candidate.clone());
                    }
                }
            }
        }

        // Collect distinct vault dirs to lock in deterministic sorted order.
        let mut vault_homes_to_lock: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        if !target_is_live_dir {
            vault_homes_to_lock.insert(target_key.clone(), target.home.clone());
        }
        for outgoing in &matched_outgoing {
            let key = canonical_or_raw(&outgoing.home);
            if key != live_key {
                vault_homes_to_lock
                    .entry(key)
                    .or_insert_with(|| outgoing.home.clone());
            }
        }

        let mut _vault_locks = Vec::with_capacity(vault_homes_to_lock.len());
        for home in vault_homes_to_lock.values() {
            match codex_refresh::acquire_locks(home).await {
                Ok(locks) => _vault_locks.push(locks),
                Err(err) => {
                    return SwitchOutcome::error("codex", &target.label, "lock_busy", err);
                }
            }
        }

        // Validate target under lock before writing anything.
        let target_snap = match inspect_codex_home(&target.home) {
            Ok(snap) => snap,
            Err(err) => {
                return SwitchOutcome::error(
                    "codex",
                    &target.label,
                    "invalid_target",
                    format!("Could not read target account \"{}\": {}", target.label, err),
                );
            }
        };
        let (Some(target_raw), Some(target_doc)) =
            (target_snap.raw_text.as_deref(), target_snap.doc.as_ref())
        else {
            return SwitchOutcome::error(
                "codex",
                &target.label,
                "invalid_target",
                format!(
                    "Target codex account \"{}\" has no readable auth.json.",
                    target.label
                ),
            );
        };
        if !target_doc.get("tokens").is_some_and(Value::is_object)
            || target_snap.access_token.is_none()
        {
            return SwitchOutcome::error(
                "codex",
                &target.label,
                "invalid_target",
                format!(
                    "Target codex account \"{}\" has no valid tokens block in auth.json.",
                    target.label
                ),
            );
        }

        let target_email = target_snap.email.clone();

        // Case 1: Live already matches target identity.
        let same_identity = target_is_live_dir
            || matches!(
                (live_snap.identity.as_deref(), target_snap.identity.as_deref()),
                (Some(a), Some(b)) if a == b
            );
        if same_identity {
            let mut synced = false;
            if !target_is_live_dir && codex_should_sync_back(&live_snap, &target_snap, true) {
                if let Some(live_doc) = live_snap.doc.as_ref() {
                    let merged = merge_codex_auth_doc(Some(target_doc), live_doc);
                    let text = match serde_json::to_string_pretty(&merged) {
                        Ok(t) => t,
                        Err(err) => {
                            return SwitchOutcome::error(
                                "codex",
                                &target.label,
                                "store_error",
                                err.to_string(),
                            );
                        }
                    };
                    let target_auth = codex_refresh::resolved_auth_path(&target.home);
                    if let Err(err) =
                        quota_core::fs_util::write_private_atomic(&target_auth, &text)
                    {
                        return SwitchOutcome::error("codex", &target.label, "store_error", err);
                    }
                    synced = true;
                }
            }
            let resolved_email = target_email.or_else(|| live_snap.email.clone());
            return SwitchOutcome {
                ok: true,
                provider: "codex".to_string(),
                target_label: target.label.clone(),
                target_email: resolved_email.clone(),
                previous_label: Some(target.label),
                previous_email: resolved_email,
                synced_outgoing: synced,
                adopted_outgoing: None,
                already_active: true,
                daemon_restarted: false,
                daemon_note: None,
                error: None,
                error_code: None,
            };
        }

        // Case 2 & 3: Outgoing sync-back or unregistered live login handling.
        let mut previous_label: Option<String> = None;
        let mut previous_email: Option<String> = live_snap.email.clone();
        let mut synced_outgoing = false;
        let mut adopted_outgoing: Option<String> = None;

        if !matched_outgoing.is_empty() {
            previous_label = Some(matched_outgoing[0].label.clone());
            if live_snap.is_valid_unwiped {
                if let Some(live_doc) = live_snap.doc.as_ref() {
                    for outgoing in &matched_outgoing {
                        if canonical_or_raw(&outgoing.home) == live_key {
                            continue;
                        }
                        let out_snap = match inspect_codex_home(&outgoing.home) {
                            Ok(snap) => snap,
                            Err(err) => {
                                return SwitchOutcome::error(
                                    "codex",
                                    &target.label,
                                    "store_error",
                                    err,
                                );
                            }
                        };
                        if previous_email.is_none() {
                            previous_email = out_snap.email.clone();
                        }
                        if codex_should_sync_back(&live_snap, &out_snap, false) {
                            let merged =
                                merge_codex_auth_doc(out_snap.doc.as_ref(), live_doc);
                            let text = match serde_json::to_string_pretty(&merged) {
                                Ok(t) => t,
                                Err(err) => {
                                    return SwitchOutcome::error(
                                        "codex",
                                        &target.label,
                                        "store_error",
                                        err.to_string(),
                                    );
                                }
                            };
                            let out_auth = codex_refresh::resolved_auth_path(&outgoing.home);
                            if let Err(err) =
                                quota_core::fs_util::write_private_atomic(&out_auth, &text)
                            {
                                return SwitchOutcome::error(
                                    "codex",
                                    &target.label,
                                    "store_error",
                                    err,
                                );
                            }
                            synced_outgoing = true;
                        }
                    }
                }
            }
            // If wiped/corrupted, do NOT overwrite outgoing vault.
        } else if live_snap.has_any_live_login {
            if let Some(raw_adopt) = opts.adopt.as_deref() {
                let adopt_label = raw_adopt.trim();
                if adopt_label.is_empty() {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "invalid_label",
                        "The --adopt label must not be empty.",
                    );
                }
                if targets
                    .iter()
                    .any(|existing| existing.label.eq_ignore_ascii_case(adopt_label))
                {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "label_exists",
                        format!(
                            "A codex account named \"{}\" already exists.",
                            adopt_label
                        ),
                    );
                }
                if !live_snap.is_valid_unwiped {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "invalid_live_login",
                        "Cannot adopt the current Codex login because it has no valid OAuth tokens. Use --force to overwrite it instead.",
                    );
                }
                let Some(data_dir) = data_dir else {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "no_data_dir",
                        "Could not resolve quota-cli data directory for --adopt.",
                    );
                };
                let Some(live_raw) = live_snap.raw_text.as_deref() else {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "store_error",
                        "Missing live auth.json contents for --adopt.",
                    );
                };
                let new_dir = store::new_account_dir(data_dir, "codex", adopt_label);
                let Some(new_dir_text) = new_dir.to_str().map(str::to_string) else {
                    return SwitchOutcome::error(
                        "codex",
                        &target.label,
                        "store_error",
                        format!("{} is not valid UTF-8", new_dir.display()),
                    );
                };
                if let Err(err) = store::create_private_dir(&new_dir) {
                    return SwitchOutcome::error("codex", &target.label, "store_error", err);
                }
                if let Err(err) = quota_core::fs_util::write_private_atomic(
                    &new_dir.join("config.toml"),
                    CODEX_FILE_STORE_CONFIG,
                ) {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return SwitchOutcome::error("codex", &target.label, "store_error", err);
                }
                if let Err(err) = quota_core::fs_util::write_private_atomic(
                    &credentials_path_in(&new_dir),
                    live_raw,
                ) {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return SwitchOutcome::error("codex", &target.label, "store_error", err);
                }
                registry.accounts.push(ManagedAccount {
                    provider: "codex".to_string(),
                    label: adopt_label.to_string(),
                    dir: new_dir_text,
                    created_at: Some(
                        Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    ),
                });
                if let Err(err) = store::save(data_dir, registry) {
                    registry.accounts.pop();
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return SwitchOutcome::error("codex", &target.label, "store_error", err);
                }
                adopted_outgoing = Some(adopt_label.to_string());
            } else if !opts.force {
                let who = live_snap
                    .email
                    .as_deref()
                    .map(|email| format!(" ({})", email))
                    .unwrap_or_default();
                let kind = if live_snap.has_api_key && !live_snap.is_valid_unwiped {
                    " (API key)"
                } else {
                    ""
                };
                return SwitchOutcome::error(
                    "codex",
                    &target.label,
                    "unregistered_live_login",
                    format!(
                        "The active Codex login{}{} is not registered in quota-cli or config.toml. Pass --adopt <label> to save it first, or --force to overwrite it.",
                        who, kind
                    ),
                );
            }
        }

        // Write target auth.json atomically to live dir, preserving all fields verbatim.
        let live_auth_path = codex_refresh::resolved_auth_path(&live_home);
        if let Err(err) = quota_core::fs_util::write_private_atomic(&live_auth_path, target_raw) {
            // Atomic write already preserves the original on failure; restore explicitly if needed.
            if let Some(orig) = live_snap.raw_text.as_deref() {
                let _ = quota_core::fs_util::write_private_atomic(&live_auth_path, orig);
            }
            return SwitchOutcome::error("codex", &target.label, "store_error", err);
        }

        SwitchOutcome {
            ok: true,
            provider: "codex".to_string(),
            target_label: target.label,
            target_email,
            previous_label,
            previous_email,
            synced_outgoing,
            adopted_outgoing,
            already_active: false,
            daemon_restarted: false,
            daemon_note: None,
            error: None,
            error_code: None,
        }
    };
    // All file locks are dropped here before interacting with the Codex daemon!

    let mut outcome = outcome;
    if outcome.ok && !outcome.already_active && !opts.no_daemon_restart {
        let (restarted, note) = restart_codex_daemon_if_running().await;
        outcome.daemon_restarted = restarted;
        outcome.daemon_note = note;
    }
    outcome
}

// ---------------------------------------------------------------------------
// Codex managed daemon restart
// ---------------------------------------------------------------------------

async fn restart_codex_daemon_if_running() -> (bool, Option<String>) {
    let mut version_cmd = tokio::process::Command::new("codex");
    version_cmd
        .args(["app-server", "daemon", "version"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    let version_out = match tokio::time::timeout(DAEMON_VERSION_TIMEOUT, version_cmd.output()).await
    {
        Ok(Ok(output)) => output,
        Ok(Err(_)) | Err(_) => return (false, None),
    };

    if !version_out.status.success() {
        return (false, None);
    }

    let stdout = String::from_utf8_lossy(&version_out.stdout);
    let stderr = String::from_utf8_lossy(&version_out.stderr);
    if !parse_daemon_is_running(&stdout, &stderr) {
        return (false, None);
    }

    let mut restart_cmd = tokio::process::Command::new("codex");
    restart_cmd
        .args(["app-server", "daemon", "restart"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    match tokio::time::timeout(DAEMON_RESTART_TIMEOUT, restart_cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => (true, None),
        Ok(Ok(output)) => {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let note = if detail.is_empty() {
                format!(
                    "codex app-server daemon restart exited with {}",
                    output.status
                )
            } else {
                format!(
                    "codex app-server daemon restart failed ({}): {}",
                    output.status, detail
                )
            };
            (false, Some(note))
        }
        Ok(Err(err)) => (
            false,
            Some(format!("could not run codex app-server daemon restart: {}", err)),
        ),
        Err(_) => (
            false,
            Some("codex app-server daemon restart timed out".to_string()),
        ),
    }
}

/// Detect whether `codex app-server daemon version` reports `status == "running"`
/// in either JSON or plain-text output.
pub fn parse_daemon_is_running(stdout: &str, stderr: &str) -> bool {
    let trimmed = stdout.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(status) = value
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| {
                value
                    .get("daemon")
                    .and_then(|d| d.get("status"))
                    .and_then(Value::as_str)
            })
        {
            return status.trim().eq_ignore_ascii_case("running");
        }
        if let Some(running) = value.get("running").and_then(Value::as_bool) {
            return running;
        }
        return false;
    }

    let combined = if trimmed.is_empty() {
        stderr.trim()
    } else {
        trimmed
    };
    for line in combined.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if lower == "running" {
            return true;
        }
        if let Some((key, val)) = lower.split_once(':').or_else(|| lower.split_once('=')) {
            if key.trim().ends_with("status") {
                return val.trim() == "running";
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
