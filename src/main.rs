use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::AtomicUsize;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    mpsc::{self, Receiver},
    Arc, OnceLock,
};
use std::thread;
use std::time::{Duration as StdDuration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_REFRESH_SECONDS: i64 = 180;
// Keep cold-cache refreshes responsive without letting configured accounts create an
// unbounded number of HTTP clients or collector subprocesses at once.
const MAX_CONCURRENT_COLLECTORS: usize = 4;
const AMP_USAGE_TIMEOUT: StdDuration = StdDuration::from_secs(10);
const AMP_USAGE_TEXT_VERSION: u8 = 1;

// Claude Code's OAuth token endpoint and registered CLI client id. herdr uses
// these to refresh the short-lived access token with the refresh token Claude
// Code stored alongside it, so collection no longer fails every time the
// access token expires between Claude Code sessions.
//
// The client id is the public, static value Claude Code itself sends; it is
// not a secret.
const CLAUDE_OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct CapacityLimit {
    name: String,
    kind: String,
    unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remaining_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<DateTime<Utc>>,
    status: LimitStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum LimitStatus {
    Ok,
    Unknown,
    Unavailable,
    Stale,
    /// The account is configured but its login is conclusively gone (for
    /// example a subscription that was not renewed). Not a fault: rendered as
    /// one dimmed line, and never backed by a stale cached value.
    SignedOut,
}

/// A conclusive "no usable login" collection result. `hint` says how to sign
/// back in; it never carries raw provider output.
#[derive(Debug)]
struct SignedOut {
    hint: String,
}

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "signed out · {}", self.hint)
    }
}

impl std::error::Error for SignedOut {}

fn signed_out(hint: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SignedOut { hint: hint.into() })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapacityAccount {
    provider: String,
    account_id: String,
    label: String,
    auth_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    credential_label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    capacity_scope: String,
    limits: Vec<CapacityLimit>,
    fetched_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
    /// A non-fatal parse-contract warning (e.g. unrecognized Amp usage lines).
    /// Never derived from raw provider output, so it is safe to persist to
    /// cache and probe JSON alongside successfully parsed limits.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    warning: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    collector_fingerprint: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountSpec {
    provider: String,
    account_id: String,
    label: String,
    #[serde(default = "unknown_auth")]
    auth_type: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    config_dir: Option<PathBuf>,
    #[serde(default)]
    allow_keychain: bool,
    #[serde(default)]
    secret_ref: Option<SecretRef>,
    #[serde(default)]
    codex_home: Option<PathBuf>,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    management_key_env: Option<String>,
    #[serde(default)]
    token_secret_ref: Option<SecretRef>,
    #[serde(default)]
    management_secret_ref: Option<SecretRef>,
    #[serde(default)]
    pi_auth_path: Option<PathBuf>,
    #[serde(default)]
    amp_settings_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecretRef {
    kind: String,
    service: String,
    account: String,
}

#[derive(Debug)]
struct CollectedCapacity {
    limits: Vec<CapacityLimit>,
    credential_label: String,
    capacity_scope: String,
    warning: String,
}

impl CollectedCapacity {
    fn limits(limits: Vec<CapacityLimit>) -> Self {
        Self {
            limits,
            credential_label: String::new(),
            capacity_scope: String::new(),
            warning: String::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentBinding {
    agent: String,
    provider: String,
    account_id: String,
    #[serde(default)]
    pane_id: String,
    #[allow(dead_code)]
    #[serde(default)]
    model: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default)]
    accounts: Vec<AccountSpec>,
    #[serde(default)]
    bindings: Vec<AgentBinding>,
    #[serde(default)]
    show_bindings: bool,
    #[serde(default)]
    refresh_seconds: Option<i64>,
    #[serde(default)]
    warning_percent: Option<f64>,
    #[serde(default)]
    critical_percent: Option<f64>,
    #[serde(default)]
    warning_usd: Option<f64>,
    #[serde(default)]
    critical_usd: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
struct Pane {
    #[serde(default)]
    pane_id: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    display_agent: String,
}

fn unknown_auth() -> String {
    "unknown".into()
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The inverse of `expand_home`, for short paths in sign-in hints.
fn display_home(path: &Path) -> String {
    match path.strip_prefix(home_dir()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn is_shell_safe_unquoted(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'-' | b'_' | b'@' | b'+')
        })
}

fn shell_quote_single(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Format a path as a single POSIX shell assignment value while preserving
/// leading `~` expansion (`CLAUDE_CONFIG_DIR=~/'Claude Work'`).
fn shell_assignment_path(path: &Path) -> String {
    let displayed = display_home(path);
    if displayed == "~" {
        return displayed;
    }
    if let Some(rest) = displayed.strip_prefix("~/") {
        if is_shell_safe_unquoted(rest) {
            return displayed;
        }
        return format!("~/{}", shell_quote_single(rest));
    }
    if is_shell_safe_unquoted(&displayed) {
        displayed
    } else {
        shell_quote_single(&displayed)
    }
}

fn claude_login_hint(dir: &Path) -> String {
    format!(
        "CLAUDE_CONFIG_DIR={} claude /login",
        shell_assignment_path(dir)
    )
}

fn claude_secret_ref_login_hint(reference: &SecretRef, config_dir: Option<&Path>) -> String {
    let login = match config_dir {
        Some(dir) => claude_login_hint(&expand_home(dir)),
        None => "claude /login".into(),
    };
    format!(
        "{login} then update Keychain {}/{}",
        reference.service, reference.account
    )
}

fn codex_login_hint(home: &Path) -> String {
    format!(
        "CODEX_HOME={} codex login",
        shell_assignment_path(&expand_home(home))
    )
}

fn expand_home(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let text = path.to_string_lossy();
    if text == "~" {
        home_dir()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        path.to_path_buf()
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn config_path() -> PathBuf {
    if let Some(path) = env::var_os("HERDR_CAPACITY_CONFIG") {
        return PathBuf::from(path);
    }
    env::var_os("HERDR_PLUGIN_CONFIG_DIR")
        .map(PathBuf::from)
        .map(|directory| directory.join("model-capacity.json"))
        .unwrap_or_else(|| home_dir().join(".config/herdr/model-capacity.json"))
}

fn state_dir() -> PathBuf {
    env::var_os("HERDR_PLUGIN_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state/herdr-model-capacity"))
}

fn read_json(path: impl AsRef<Path>) -> Option<Value> {
    fs::read_to_string(expand_home(path))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn load_config() -> Result<Config> {
    let path = config_path();
    if !path.exists() {
        return Ok(Config::default());
    }
    serde_json::from_str(
        &fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?,
    )
    .with_context(|| format!("parse {}", path.display()))
}

fn claude_config_dir(spec: &AccountSpec) -> PathBuf {
    if let Some(dir) = &spec.config_dir {
        return expand_home(dir);
    }
    // Honor `CLAUDE_CONFIG_DIR` so the per-account `.claude-accounts/<name>`
    // prefix workflow Claude Code uses keeps working without a per-account
    // `configDir` override. Explicit `configDir` wins; the env var is the
    // fallback before the historical `~/.claude` default.
    if let Some(dir) = env::var_os("CLAUDE_CONFIG_DIR") {
        let dir = PathBuf::from(dir);
        return if dir.is_absolute() {
            dir
        } else {
            expand_home(&dir)
        };
    }
    home_dir().join(".claude")
}

/// Confirmed absence of a macOS Keychain generic-password item
/// (`security` exit status 44 / `errSecItemNotFound`), distinct from lookup
/// errors such as a locked Keychain or denied authorization.
#[derive(Debug)]
struct KeychainItemNotFound;

impl std::fmt::Display for KeychainItemNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no macOS Keychain item for the configured service and account"
        )
    }
}

impl std::error::Error for KeychainItemNotFound {}

const MACOS_KEYCHAIN_ITEM_NOT_FOUND_EXIT: i32 = 44;

fn classify_keychain_lookup(
    status_code: Option<i32>,
    success: bool,
    stdout: Vec<u8>,
    stderr: &[u8],
) -> Result<Option<Vec<u8>>> {
    if success {
        return Ok(Some(stdout));
    }
    if status_code == Some(MACOS_KEYCHAIN_ITEM_NOT_FOUND_EXIT) {
        return Ok(None);
    }
    let detail = String::from_utf8_lossy(stderr).trim().to_string();
    if detail.is_empty() {
        Err(anyhow!(
            "macOS Keychain lookup failed (exit {})",
            status_code.map_or_else(|| "signal".into(), |code| code.to_string())
        ))
    } else {
        Err(anyhow!("macOS Keychain lookup failed: {detail}"))
    }
}

fn extract_claude_oauth_entry(root: &Value, source: &str) -> Result<Option<Value>> {
    if !root.is_object() {
        return Err(anyhow!("{source} must contain a JSON object"));
    }
    match root.get("claudeAiOauth") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) if map.is_empty() => Ok(None),
        Some(oauth @ Value::Object(_)) => match oauth.get("accessToken") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(token)) if token.trim().is_empty() => Ok(None),
            Some(Value::String(_)) => Ok(Some(oauth.clone())),
            Some(_) => Err(anyhow!("{source} has non-string accessToken")),
        },
        Some(_) => Err(anyhow!("{source} has invalid claudeAiOauth entry")),
    }
}

fn read_claude_credentials_file(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Claude credential file {}", path.display()));
        }
    };
    let root: Value = serde_json::from_str(&text)
        .with_context(|| format!("parse Claude credential file {}", path.display()))?;
    extract_claude_oauth_entry(&root, &format!("Claude credential file {}", path.display()))
}

struct ClaudeCredentials {
    /// Every credential worth trying, current access tokens first.
    candidates: Vec<(Value, ClaudeCredentialStore)>,
    /// An unreadable or malformed credential file or Keychain item. It may hold
    /// a login, so it is reported instead of "signed out" when no candidate
    /// works. The file's error wins.
    store_error: Option<anyhow::Error>,
}

/// Resolve Claude OAuth credentials from the stores Claude Code uses.
///
/// On macOS, when `CLAUDE_CONFIG_DIR` points somewhere other than the default
/// `~/.claude`, Claude Code stores the OAuth payload in a *namespaced*
/// Keychain item: `Claude Code-credentials-<sha256(abs_config_dir)[:8]>`. The
/// default config dir keeps the un-suffixed `Claude Code-credentials` service.
///
/// A current file token is used alone. Otherwise an opted-in Keychain is read
/// too, even when the file is unreadable. A Keychain lookup failure is an error,
/// while a malformed item still lets the file credential be tried.
fn claude_credentials(config_dir: &Path, allow_keychain: bool) -> Result<ClaudeCredentials> {
    claude_credentials_with(
        config_dir,
        allow_keychain,
        cfg!(target_os = "macos"),
        |service| {
            let output = Command::new("security")
                .args(["find-generic-password", "-s", service, "-w"])
                .output()
                .context("read macOS Keychain Claude credential")?;
            classify_keychain_lookup(
                output.status.code(),
                output.status.success(),
                output.stdout,
                &output.stderr,
            )
        },
    )
}

fn claude_credentials_with(
    config_dir: &Path,
    allow_keychain: bool,
    is_macos: bool,
    lookup_keychain: impl FnOnce(&str) -> Result<Option<Vec<u8>>>,
) -> Result<ClaudeCredentials> {
    let resolved = expand_home(config_dir);
    let file = resolved.join(".credentials.json");
    let (file_oauth, mut store_error) = match read_claude_credentials_file(&file) {
        Ok(oauth) => (oauth, None),
        Err(error) => (None, Some(error)),
    };
    let file_is_current = file_oauth
        .as_ref()
        .is_some_and(claude_oauth_access_token_is_current);
    let mut candidates: Vec<_> = file_oauth
        .map(|oauth| (oauth, ClaudeCredentialStore::File(file)))
        .into_iter()
        .collect();
    if !file_is_current && allow_keychain && is_macos {
        let default_dir = home_dir().join(".claude");
        let service = if resolved == default_dir {
            "Claude Code-credentials".to_string()
        } else {
            let fingerprint = claude_config_dir_fingerprint(&resolved);
            format!("Claude Code-credentials-{fingerprint}")
        };
        if let Some(bytes) = lookup_keychain(&service)? {
            let source = format!("macOS Keychain item {service}");
            match serde_json::from_slice::<Value>(&bytes)
                .with_context(|| format!("parse {source}"))
                .and_then(|root| extract_claude_oauth_entry(&root, &source))
            {
                Ok(Some(oauth)) => {
                    let store = ClaudeCredentialStore::Keychain {
                        service,
                        account: None,
                    };
                    candidates.push((oauth, store));
                }
                Ok(None) => {}
                Err(error) => store_error = store_error.or(Some(error)),
            }
        }
        // Stable: the file stays ahead of the Keychain unless only the latter
        // is current.
        candidates.sort_by_key(|(oauth, _)| !claude_oauth_access_token_is_current(oauth));
    }
    Ok(ClaudeCredentials {
        candidates,
        store_error,
    })
}

fn claude_oauth_access_token_is_current(oauth: &Value) -> bool {
    oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.trim().is_empty())
        && !parse_time(oauth.get("expiresAt")).is_some_and(|expires| expires <= Utc::now())
}

/// Match Claude Code's Keychain service suffix: the first 8 hex chars of the
/// SHA-256 of the absolute config dir. The path is made absolute against the
/// working directory but symlinks are intentionally NOT resolved, mirroring
/// Node's `path.resolve` (which Claude Code uses to derive the namespace).
fn claude_config_dir_fingerprint(dir: &Path) -> String {
    let absolute = make_absolute(dir);
    let normalized = normalize_path(&absolute);
    let display = normalized.display().to_string();
    hex_lower(&Sha256::digest(display.as_bytes()))
        .get(..8)
        .unwrap_or("")
        .to_string()
}

fn make_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Collapse `.` and `..` components without touching symlinks, so two paths
/// that Claude Code would hash identically produce the same fingerprint.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = Vec::new();
    for component in path.components() {
        use std::path::Component as C;
        match component {
            C::CurDir => {}
            C::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str().to_owned()),
        }
    }
    let mut result = PathBuf::new();
    for part in out {
        result.push(part);
    }
    if result.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        result
    }
}

fn resolve_secret_ref(reference: &SecretRef) -> Result<String> {
    resolve_secret_ref_with(reference, cfg!(target_os = "macos"), |reference| {
        let output = Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                &reference.service,
                "-a",
                &reference.account,
                "-w",
            ])
            .output()
            .context("read macOS Keychain secret")?;
        match classify_keychain_lookup(
            output.status.code(),
            output.status.success(),
            output.stdout,
            &output.stderr,
        )? {
            Some(stdout) => String::from_utf8(stdout).context("macOS Keychain secret is not UTF-8"),
            None => Err(anyhow::Error::new(KeychainItemNotFound)),
        }
    })
}

fn resolve_secret_ref_with(
    reference: &SecretRef,
    is_macos: bool,
    lookup: impl FnOnce(&SecretRef) -> Result<String>,
) -> Result<String> {
    if reference.kind != "macos-keychain" {
        return Err(anyhow!(
            "unsupported secret reference kind: {}",
            reference.kind
        ));
    }
    if !is_macos {
        return Err(anyhow!("macOS Keychain secret references require macOS"));
    }
    let secret = lookup(reference)?;
    let secret = secret.trim();
    if secret.is_empty() {
        return Err(anyhow!("configured macOS Keychain item is empty"));
    }
    Ok(secret.into())
}

fn unavailable_account(spec: &AccountSpec, detail: String) -> CapacityAccount {
    CapacityAccount {
        provider: if matches!(
            spec.provider.as_str(),
            "amp"
                | "anthropic"
                | "antigravity"
                | "commandcode"
                | "openai"
                | "openrouter"
                | "ultramarine"
                | "zen"
        ) {
            spec.provider.clone()
        } else {
            "invalid".into()
        },
        account_id: spec.account_id.clone(),
        label: if spec.label.is_empty() {
            "Invalid account".into()
        } else {
            spec.label.clone()
        },
        auth_type: spec.auth_type.clone(),
        credential_label: String::new(),
        capacity_scope: String::new(),
        limits: vec![CapacityLimit {
            name: "capacity".into(),
            kind: "quota".into(),
            unit: "percent".into(),
            remaining: None,
            total: None,
            remaining_percent: None,
            resets_at: None,
            status: LimitStatus::Unavailable,
            detail: detail.clone(),
        }],
        fetched_at: Utc::now(),
        error: detail,
        warning: String::new(),
        collector_fingerprint: String::new(),
    }
}

fn configured_accounts(config: &Config) -> (Vec<AccountSpec>, Vec<CapacityAccount>) {
    let mut seen = HashSet::new();
    let mut seen_anthropic_secret_refs = HashSet::new();
    let mut amp_configured = false;
    let mut result = Vec::new();
    let mut errors = Vec::new();
    for mut account in config.accounts.clone() {
        account.provider = account.provider.to_lowercase();
        if !matches!(
            account.provider.as_str(),
            "amp"
                | "anthropic"
                | "antigravity"
                | "commandcode"
                | "openai"
                | "openrouter"
                | "ultramarine"
                | "zen"
        ) {
            let detail = format!("unknown provider: {}", account.provider);
            errors.push(unavailable_account(&account, detail));
            continue;
        }
        if account.account_id.is_empty() || account.label.is_empty() {
            errors.push(unavailable_account(
                &account,
                "accountId and label must both be non-empty".into(),
            ));
            continue;
        }
        if !seen.insert((account.provider.clone(), account.account_id.clone())) {
            let detail = format!(
                "duplicate capacity account: {}/{}",
                account.provider, account.account_id
            );
            errors.push(unavailable_account(&account, detail));
            continue;
        }
        if account.provider == "amp" {
            if account.amp_settings_path.is_some() {
                errors.push(unavailable_account(
                    &account,
                    "ampSettingsPath cannot select an Amp identity and is not supported".into(),
                ));
                continue;
            }
            if amp_configured {
                errors.push(unavailable_account(
                    &account,
                    "only one Amp account can be configured because Amp CLI exposes one authenticated identity".into(),
                ));
                continue;
            }
            amp_configured = true;
        }
        if account.provider == "anthropic" {
            if let Some(reference) = &account.secret_ref {
                let identity = (
                    reference.kind.clone(),
                    reference.service.clone(),
                    reference.account.clone(),
                );
                if !seen_anthropic_secret_refs.insert(identity) {
                    let detail = format!(
                        "duplicate Keychain reference: {}/{} is already registered under another account and cannot become a separate subscription",
                        reference.service, reference.account
                    );
                    errors.push(unavailable_account(&account, detail));
                    continue;
                }
            }
        }
        if account.provider == "openrouter" {
            if account.secret_ref.is_some() {
                errors.push(unavailable_account(
                    &account,
                    "secretRef is not valid for OpenRouter; use tokenSecretRef or managementSecretRef".into(),
                ));
                continue;
            }
            let configured_sources = [
                account.token_env.is_some(),
                account.management_key_env.is_some(),
                account.token_secret_ref.is_some(),
                account.management_secret_ref.is_some(),
            ]
            .into_iter()
            .filter(|configured| *configured)
            .count();
            if configured_sources > 1 {
                errors.push(unavailable_account(
                    &account,
                    "configure exactly one OpenRouter environment-variable or secret-reference credential source".into(),
                ));
                continue;
            }
        }
        if account.provider == "antigravity" {
            if account.management_key_env.is_some() || account.management_secret_ref.is_some() {
                errors.push(unavailable_account(
                    &account,
                    "use configDir, tokenEnv, tokenSecretRef, or secretRef for Antigravity".into(),
                ));
                continue;
            }
            let configured_sources = [
                account.token_env.is_some(),
                account.token_secret_ref.is_some(),
                account.secret_ref.is_some(),
            ]
            .into_iter()
            .filter(|configured| *configured)
            .count();
            if configured_sources > 1 {
                errors.push(unavailable_account(
                    &account,
                    "configure at most one Antigravity environment-variable or secret-reference credential source"
                        .into(),
                ));
                continue;
            }
            let source = account.source.to_ascii_lowercase();
            if !matches!(
                source.as_str(),
                "" | "auto"
                    | "local"
                    | "antigravity"
                    | "ide"
                    | "app"
                    | "agy"
                    | "oauth"
                    | "cloudcode"
                    | "gemini-cli"
                    | "api"
            ) {
                errors.push(unavailable_account(
                    &account,
                    format!("unsupported Antigravity source: {}", account.source),
                ));
                continue;
            }
        }
        if matches!(
            account.provider.as_str(),
            "commandcode" | "ultramarine" | "zen"
        ) {
            if account.secret_ref.is_some()
                || account.management_key_env.is_some()
                || account.management_secret_ref.is_some()
            {
                errors.push(unavailable_account(
                    &account,
                    "use tokenEnv or tokenSecretRef for this provider".into(),
                ));
                continue;
            }
            if account.token_env.is_some() && account.token_secret_ref.is_some() {
                errors.push(unavailable_account(
                    &account,
                    "configure exactly one environment-variable or secret-reference credential source".into(),
                ));
                continue;
            }
        }
        result.push(account);
    }
    (result, errors)
}

fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .timeout(StdDuration::from_secs(10))
        .build()
        .context("build HTTP client")?;
    let _ = CLIENT.set(client);
    Ok(CLIENT.get().expect("HTTP client was initialized"))
}

fn get_json(url: &str, headers: HeaderMap) -> Result<Value> {
    let mut headers = headers;
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&format!("herdr-model-capacity/{VERSION}"))?,
    );
    let response = client()?
        .get(url)
        .headers(headers)
        .send()
        .with_context(|| format!("GET {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response
            .text()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect::<String>();
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), detail));
    }
    response.json().context("parse provider response")
}

/// Structured HTTP non-2xx error preserving the status code and parsed OAuth
/// `error` field before truncating the diagnostic body.
#[derive(Debug)]
struct HttpStatusError {
    status: u16,
    oauth_error: Option<String>,
    detail: String,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.detail)
    }
}

impl std::error::Error for HttpStatusError {}

fn http_status_error(status: u16, body: &str) -> anyhow::Error {
    let oauth_error = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let detail = body.chars().take(300).collect::<String>();
    anyhow::Error::new(HttpStatusError {
        status,
        oauth_error,
        detail,
    })
}

fn is_oauth_invalid_grant(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpStatusError>().is_some_and(|http| {
        matches!(http.status, 400 | 401) && http.oauth_error.as_deref() == Some("invalid_grant")
    })
}

fn post_json(url: &str, body: Value, mut headers: HeaderMap) -> Result<Value> {
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if !headers.contains_key(USER_AGENT) {
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&format!("herdr-model-capacity/{VERSION}"))?,
        );
    }
    let response = client()?
        .post(url)
        .headers(headers)
        .json(&body)
        .send()
        .with_context(|| format!("POST {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(http_status_error(status.as_u16(), &body));
    }
    response.json().context("parse provider response")
}

fn clamp_percent(value: f64) -> f64 {
    value.clamp(0.0, 100.0)
}

fn parse_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(number) = value.as_f64() {
        let seconds = if number > 10_000_000_000.0 {
            number / 1000.0
        } else {
            number
        };
        return DateTime::from_timestamp(seconds as i64, 0);
    }
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn quota_limit(
    name: impl Into<String>,
    used: Option<f64>,
    resets_at: Option<DateTime<Utc>>,
) -> CapacityLimit {
    let remaining = used.map(|value| 100.0 - clamp_percent(value));
    CapacityLimit {
        name: name.into(),
        kind: "quota".into(),
        unit: "percent".into(),
        remaining: None,
        total: None,
        remaining_percent: remaining,
        resets_at,
        status: if remaining.is_some() {
            LimitStatus::Ok
        } else {
            LimitStatus::Unknown
        },
        detail: String::new(),
    }
}

fn unknown_balance(detail: &str) -> Vec<CapacityLimit> {
    vec![CapacityLimit {
        name: "API credits".into(),
        kind: "credits".into(),
        unit: "usd".into(),
        remaining: None,
        total: None,
        remaining_percent: None,
        resets_at: None,
        status: LimitStatus::Unknown,
        detail: detail.into(),
    }]
}

fn collect_anthropic(spec: &AccountSpec) -> Result<Vec<CapacityLimit>> {
    if spec.auth_type == "api" || spec.source == "api" {
        return Ok(unknown_balance(
            "Anthropic exposes no API credit-balance endpoint for ordinary API keys",
        ));
    }
    if let Some(reference) = &spec.secret_ref {
        return collect_anthropic_secret_ref_with_refresh(
            reference,
            spec.config_dir.as_deref(),
            resolve_secret_ref,
            get_json,
            refresh_claude_oauth,
        );
    }
    let dir = claude_config_dir(spec);
    let hint = claude_login_hint(&dir);
    let credentials = claude_credentials(&dir, spec.allow_keychain)?;
    collect_claude_credentials(credentials, &hint, get_json, refresh_claude_oauth)
}

/// Try each credential in turn: a login is gone only when every store's
/// credential is. Any other failure is reported as it is.
fn collect_claude_credentials(
    credentials: ClaudeCredentials,
    hint: &str,
    mut request: impl FnMut(&str, HeaderMap) -> Result<Value>,
    mut refresh: impl FnMut(&Value) -> Result<Value>,
) -> Result<Vec<CapacityLimit>> {
    for (oauth, store) in &credentials.candidates {
        match claude_usage_with_refresh(oauth, store, &mut request, &mut refresh) {
            Err(error) if error.is::<SignedOut>() => {}
            result => return result,
        }
    }
    Err(credentials.store_error.unwrap_or_else(|| signed_out(hint)))
}

/// A named Keychain credential may hold either a copy of a Claude Code OAuth
/// payload (independently collectible, same as the standard credential) or a
/// setup-token-style secret that authenticates inference but is rejected by
/// the OAuth usage endpoint. The two are distinguished by shape, never by
/// guessing from the account/service selector.
#[cfg_attr(not(test), allow(dead_code))]
fn collect_anthropic_secret_ref_with(
    reference: &SecretRef,
    secret_lookup: impl FnOnce(&SecretRef) -> Result<String>,
    request: impl FnMut(&str, HeaderMap) -> Result<Value>,
) -> Result<Vec<CapacityLimit>> {
    collect_anthropic_secret_ref_with_refresh(
        reference,
        None,
        secret_lookup,
        request,
        refresh_claude_oauth,
    )
}

fn collect_anthropic_secret_ref_with_refresh(
    reference: &SecretRef,
    config_dir: Option<&Path>,
    secret_lookup: impl FnOnce(&SecretRef) -> Result<String>,
    request: impl FnMut(&str, HeaderMap) -> Result<Value>,
    refresh: impl FnOnce(&Value) -> Result<Value>,
) -> Result<Vec<CapacityLimit>> {
    let hint = claude_secret_ref_login_hint(reference, config_dir);
    let secret = match secret_lookup(reference) {
        Ok(secret) => secret,
        Err(error) if error.is::<KeychainItemNotFound>() => return Err(signed_out(&hint)),
        Err(error) => return Err(error),
    };
    match parse_claude_oauth_secret(&secret) {
        Some(oauth) => {
            let store = ClaudeCredentialStore::from_secret_ref(reference);
            claude_usage_with_refresh(&oauth, &store, request, refresh).map_err(|error| {
                if error.is::<SignedOut>() {
                    signed_out(&hint)
                } else {
                    error
                }
            })
        }
        None => Ok(vec![unsupported_claude_credential_limit()]),
    }
}

fn parse_claude_oauth_secret(secret: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(secret).ok()?;
    let oauth = value.get("claudeAiOauth").cloned().unwrap_or(value);
    oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .is_some()
        .then_some(oauth)
}

fn unsupported_claude_credential_limit() -> CapacityLimit {
    CapacityLimit {
        name: "subscription quota".into(),
        kind: "quota".into(),
        unit: "percent".into(),
        remaining: None,
        total: None,
        remaining_percent: None,
        resets_at: None,
        status: LimitStatus::Unknown,
        detail: "named Claude credential is not an OAuth-shaped payload; setup-token and other credential types authenticate inference but are not authorized by Claude's quota endpoint".into(),
    }
}

fn claude_oauth_usage_with(
    oauth: &Value,
    mut request: impl FnMut(&str, HeaderMap) -> Result<Value>,
) -> Result<Vec<CapacityLimit>> {
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Claude OAuth token is missing"))?;
    if parse_time(oauth.get("expiresAt")).is_some_and(|expires| expires <= Utc::now()) {
        return Err(anyhow!(
            "Claude OAuth access token expired; run Claude Code to refresh it"
        ));
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    headers.insert(
        HeaderName::from_static("anthropic-beta"),
        HeaderValue::from_static("oauth-2025-04-20"),
    );
    let data = request("https://api.anthropic.com/api/oauth/usage", headers)
        .map_err(|error| redact_claude_error(error, token))?;
    Ok(parse_claude_usage(&data))
}

/// Provider error bodies are not a trusted boundary: redact the bearer token
/// before an error can be persisted to the cache or rendered in the pane.
fn redact_claude_error(error: anyhow::Error, token: &str) -> anyhow::Error {
    anyhow!(format!("{error:#}").replace(token, "[redacted]"))
}

/// Where a Claude OAuth payload was sourced, so a refreshed access token can
/// be persisted back to the same place Claude Code keeps it. herdr refreshes
/// the short-lived access token itself using the refresh token Claude Code
/// stored alongside it, instead of failing collection every time the access
/// token expires between Claude Code sessions.
#[derive(Debug)]
enum ClaudeCredentialStore {
    /// Cannot persist (credential supplied inline for a probe, or persistence
    /// disabled). A refreshed token is still used for the current collection.
    #[allow(dead_code)]
    None,
    /// `~/.<configDir>/.credentials.json` (the file Claude Code also reads).
    File(PathBuf),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Keychain {
        service: String,
        /// Known account (e.g. a configured `secretRef`); otherwise resolved
        /// at save time from the existing item or the current user.
        account: Option<String>,
    },
}

impl ClaudeCredentialStore {
    #[cfg(target_os = "macos")]
    fn from_secret_ref(reference: &SecretRef) -> Self {
        Self::Keychain {
            service: reference.service.clone(),
            account: Some(reference.account.clone()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn from_secret_ref(_reference: &SecretRef) -> Self {
        Self::None
    }

    /// Persist a refreshed OAuth payload back to its origin. Best-effort from
    /// the caller's perspective: errors here must not void a successful
    /// refresh used for the current collection, but they are returned so the
    /// caller can surface them when refresh itself was the goal.
    fn save(&self, oauth: &Value) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::File(path) => {
                let mut root: Value = read_json(path).unwrap_or_else(|| json!({}));
                if !root.is_object() {
                    root = json!({});
                }
                root["claudeAiOauth"] = oauth.clone();
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let temporary = path.with_extension("json.tmp");
                fs::write(&temporary, serde_json::to_vec(&root).unwrap_or_default())
                    .with_context(|| format!("write {}", temporary.display()))?;
                fs::rename(&temporary, path)
                    .with_context(|| format!("rename {}", path.display()))?;
                Ok(())
            }
            #[cfg(target_os = "macos")]
            Self::Keychain { service, account } => {
                let account = account
                    .clone()
                    .or_else(|| keychain_account_for_service(service))
                    .or_else(|| env::var("USER").ok())
                    .unwrap_or_else(|| "claude-code-user".into());
                // Claude Code stores the item as hex-encoded UTF-8 JSON via
                // `security add-generic-password -U -a <acct> -s <svc> -X <hex>`;
                // mirror that exactly so the item stays readable by Claude Code.
                let wrapped = json!({ "claudeAiOauth": oauth });
                let bytes = serde_json::to_vec(&wrapped)
                    .context("serialize refreshed Claude OAuth payload")?;
                let hex = hex_lower(&bytes);
                let output = Command::new("security")
                    .args([
                        "add-generic-password",
                        "-U",
                        "-a",
                        &account,
                        "-s",
                        service,
                        "-X",
                        &hex,
                    ])
                    .output()
                    .context("update macOS Keychain Claude OAuth item")?;
                if !output.status.success() {
                    return Err(anyhow!(
                        "macOS Keychain update for {service} failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            Self::Keychain { .. } => Ok(()),
        }
    }
}

/// Discover the account name of an existing macOS Keychain generic item by
/// service, so an item Claude Code created (account = current user) can be
/// updated in place rather than duplicated under a guessed account.
#[cfg(target_os = "macos")]
fn keychain_account_for_service(service: &str) -> Option<String> {
    let output = Command::new("security")
        .args(["find-generic-password", "-s", service])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("\"acct\"")?;
            let eq = rest.find('=')?;
            let val = rest[eq + 1..].trim().trim_matches('"');
            (!val.is_empty()).then(|| val.to_string())
        })
}

/// Refresh a Claude OAuth access token using the refresh token Claude Code
/// stored, mirroring Claude Code's own `grant_type=refresh_token` call to
/// the platform token endpoint. The response fields are mapped back into the
/// same shape the keychain/file stores (`accessToken`, `refreshToken`,
/// `expiresAt`, `refreshTokenExpiresAt`, `scopes`), merging with the prior
/// payload so `subscriptionType`/`rateLimitTier` survive.
///
/// `post` is injectable so the request/parse contract is unit-testable
/// without hitting the network.
fn refresh_claude_oauth_with(
    oauth: &Value,
    post: impl FnOnce(&str, Value, HeaderMap) -> Result<Value>,
) -> Result<Value> {
    let refresh_token = oauth
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow!("no refresh token to refresh Claude OAuth access token"))?;
    if let Some(expires) = parse_time(oauth.get("refreshTokenExpiresAt")) {
        if expires <= Utc::now() {
            return Err(anyhow!(
                "Claude OAuth refresh token expired; run Claude Code to re-authenticate"
            ));
        }
    }
    let scope = oauth.get("scopes").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    });
    let mut body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
    });
    if let Some(scope) = scope {
        body["scope"] = json!(scope);
    }
    let response = post(CLAUDE_OAUTH_TOKEN_URL, body, HeaderMap::new()).map_err(|error| {
        if is_oauth_invalid_grant(&error) {
            signed_out("run Claude Code to sign in again")
        } else {
            redact_claude_error(error, refresh_token)
        }
    })?;
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Claude OAuth refresh response missing access_token"))?;
    let now_ms = Utc::now().timestamp_millis();
    let expires_in = response
        .get("expires_in")
        .and_then(Value::as_f64)
        .unwrap_or(3600.0);
    let mut merged = oauth.clone();
    merged["accessToken"] = json!(access_token);
    if let Some(new_rt) = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        merged["refreshToken"] = json!(new_rt);
    }
    merged["expiresAt"] = json!(now_ms + (expires_in * 1000.0) as i64);
    if let Some(rtei) = response
        .get("refresh_token_expires_in")
        .and_then(Value::as_f64)
    {
        merged["refreshTokenExpiresAt"] = json!(now_ms + (rtei * 1000.0) as i64);
    }
    if let Some(scope) = response.get("scope").and_then(Value::as_str) {
        let scopes: Vec<Value> = scope.split_whitespace().map(|s| json!(s)).collect();
        merged["scopes"] = Value::Array(scopes);
    }
    Ok(merged)
}

fn refresh_claude_oauth(oauth: &Value) -> Result<Value> {
    refresh_claude_oauth_with(oauth, post_json)
}

/// Collect Claude usage, refreshing the access token first if it has expired
/// and a usable refresh token is available. A successful refresh is
/// persisted back to the originating store (best-effort) so Claude Code and
/// the next herdr refresh see the rotated refresh token. When the access token
/// has expired and no usable refresh token is present, or the token endpoint
/// rejects the grant with OAuth `invalid_grant`, returns `SignedOut`.
fn claude_usage_with_refresh(
    oauth: &Value,
    store: &ClaudeCredentialStore,
    request: impl FnMut(&str, HeaderMap) -> Result<Value>,
    refresh: impl FnOnce(&Value) -> Result<Value>,
) -> Result<Vec<CapacityLimit>> {
    let now = Utc::now();
    let access_expired = parse_time(oauth.get("expiresAt")).is_some_and(|expires| expires <= now);
    let refreshable = oauth
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.trim().is_empty())
        && parse_time(oauth.get("refreshTokenExpiresAt"))
            .map(|expires| expires > now)
            .unwrap_or(true);
    if access_expired && !refreshable {
        return Err(signed_out("run Claude Code to sign in again"));
    }
    let oauth = if access_expired {
        // `invalid_grant` on a 400/401 OAuth token-endpoint response is
        // conclusive, unlike a network or 5xx server failure.
        let refreshed = refresh(oauth).map_err(|error| {
            if is_oauth_invalid_grant(&error) {
                signed_out("run Claude Code to sign in again")
            } else {
                error
            }
        })?;
        if let Err(error) = store.save(&refreshed) {
            // A persist failure must not void a successful refresh used for
            // this collection; log via stderr so it is visible without failing.
            eprintln!("herdr: failed to persist refreshed Claude OAuth: {error:#}");
        }
        refreshed
    } else {
        oauth.clone()
    };
    claude_oauth_usage_with(&oauth, request)
}

fn parse_claude_usage(data: &Value) -> Vec<CapacityLimit> {
    let mut limits = Vec::new();
    if let Some(items) = data.get("limits").and_then(Value::as_array) {
        for item in items {
            let Some(used) = item.get("percent").and_then(Value::as_f64) else {
                continue;
            };
            let model = item
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str);
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("quota");
            let name = model
                .map(|name| format!("7d · {name}"))
                .unwrap_or_else(|| match kind {
                    "session" => "5h".into(),
                    "weekly_all" => "7d".into(),
                    other => other.into(),
                });
            let reset = parse_time(item.get("resets_at")).or_else(|| {
                item.get("resets_in_seconds")
                    .and_then(Value::as_i64)
                    .map(|seconds| Utc::now() + Duration::seconds(seconds))
            });
            limits.push(quota_limit(name, Some(used), reset));
        }
    } else {
        for (key, name) in [("five_hour", "5h"), ("seven_day", "7d")] {
            let window = data.get(key).unwrap_or(&Value::Null);
            limits.push(quota_limit(
                name,
                window.get("utilization").and_then(Value::as_f64),
                parse_time(window.get("resets_at")),
            ));
        }
    }
    limits
}

fn window_name(window: &Value, fallback: &str) -> String {
    let minutes = window
        .get("windowDurationMins")
        .or_else(|| window.get("window_minutes"))
        .and_then(Value::as_f64)
        .or_else(|| {
            window
                .get("limit_window_seconds")
                .and_then(Value::as_f64)
                .map(|seconds| seconds / 60.0)
        });
    match minutes {
        Some(value) if (7.0 * 1440.0 - 60.0..=7.0 * 1440.0 + 60.0).contains(&value) => "7d".into(),
        Some(value) if value >= 60.0 => format!("{}h", (value / 60.0).round()),
        Some(value) => format!("{}m", value.round()),
        None => fallback.into(),
    }
}

fn codex_windows(limits: &Value) -> Vec<CapacityLimit> {
    let mut result = HashMap::new();
    for (key, fallback) in [
        ("primary", "5h"),
        ("primary_window", "5h"),
        ("secondary", "7d"),
        ("secondary_window", "7d"),
    ] {
        let Some(window) = limits.get(key).filter(|value| value.is_object()) else {
            continue;
        };
        let reset = parse_time(
            window
                .get("resetsAt")
                .or_else(|| window.get("resets_at"))
                .or_else(|| window.get("reset_at")),
        );
        let limit = quota_limit(
            window_name(window, fallback),
            window
                .get("usedPercent")
                .or_else(|| window.get("used_percent"))
                .and_then(Value::as_f64),
            reset,
        );
        result.insert(limit.name.clone(), limit);
    }
    let mut result: Vec<_> = result.into_values().collect();
    result.sort_by(|left, right| {
        let rank = |limit: &CapacityLimit| match limit.name.as_str() {
            "5h" => 0,
            "7d" => 1,
            _ => 2,
        };
        rank(left)
            .cmp(&rank(right))
            .then_with(|| left.name.cmp(&right.name))
    });
    result
}

struct AppServer {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Result<Value, String>>,
}

impl AppServer {
    fn spawn(home: &Path) -> Result<Self> {
        let mut child = Command::new("codex")
            .args(["app-server", "--stdio"])
            .env("CODEX_HOME", expand_home(home))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start codex app-server")?;
        let stdin = child.stdin.take().context("open codex app-server stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("open codex app-server stdout")?;
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let message = line.map_err(|error| error.to_string()).and_then(|line| {
                    serde_json::from_str(&line).map_err(|error| error.to_string())
                });
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            messages,
        })
    }

    fn send(&mut self, message: Value) -> Result<()> {
        serde_json::to_writer(&mut self.stdin, &message).context("write app-server request")?;
        self.stdin
            .write_all(b"\n")
            .and_then(|()| self.stdin.flush())
            .context("flush app-server request")
    }

    fn response(&self, id: i64) -> Result<Value> {
        let deadline = Instant::now() + StdDuration::from_secs(10);
        loop {
            let message = self.receive_until(deadline)?;
            if message.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(anyhow!("codex app-server request failed: {error}"));
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow!("codex app-server response omitted result"));
        }
    }

    fn receive_until(&self, deadline: Instant) -> Result<Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("codex app-server response timeout"));
        }
        self.messages
            .recv_timeout(remaining)
            .map_err(|error| anyhow!("codex app-server response timeout: {error}"))?
            .map_err(|error| anyhow!("invalid codex app-server output: {error}"))
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug)]
enum CodexAppServerResponse {
    SignedOut,
    Active {
        #[cfg_attr(not(test), allow(dead_code))]
        account: Value,
        rate_limits: Value,
    },
}

fn collect_codex_app_server(home: &Path) -> Result<CodexAppServerResponse> {
    let mut server = AppServer::spawn(home)?;
    server.send(serde_json::json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {"name": "herdr-model-capacity", "version": VERSION}
        }
    }))?;
    server.response(1).context("initialize codex app-server")?;
    server.send(serde_json::json!({"method": "initialized"}))?;
    server.send(serde_json::json!({
        "id": 2,
        "method": "account/read",
        "params": {"refreshToken": false}
    }))?;
    server.send(serde_json::json!({
        "id": 3,
        "method": "account/rateLimits/read"
    }))?;
    let deadline = Instant::now() + StdDuration::from_secs(10);
    collect_app_server_responses(|| server.receive_until(deadline))
}

fn collect_app_server_responses(
    mut next: impl FnMut() -> Result<Value>,
) -> Result<CodexAppServerResponse> {
    let mut account: Option<Value> = None;
    let mut limits: Option<Result<Value>> = None;
    while account.is_none() || limits.is_none() {
        let message = next()?;
        match message.get("id").and_then(Value::as_i64) {
            Some(2) => {
                let result = app_server_result(message)?;
                match result.get("account") {
                    Some(Value::Null) => return Ok(CodexAppServerResponse::SignedOut),
                    None => return Err(anyhow!("Codex account response omitted account")),
                    Some(_) => account = Some(result),
                }
            }
            Some(3) => limits = Some(app_server_result(message)),
            _ => {}
        }
    }
    Ok(CodexAppServerResponse::Active {
        account: account.expect("account response collected"),
        rate_limits: limits.expect("rate-limit response collected")?,
    })
}

fn app_server_result(message: Value) -> Result<Value> {
    if let Some(error) = message.get("error") {
        return Err(anyhow!("codex app-server request failed: {error}"));
    }
    message
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("codex app-server response omitted result"))
}

fn collect_openai(spec: &AccountSpec) -> Result<Vec<CapacityLimit>> {
    if spec.auth_type == "api" || spec.source == "api" {
        return Ok(unknown_balance("OpenAI exposes organization costs, not a reliable prepaid balance for ordinary API keys"));
    }
    let home = spec
        .codex_home
        .clone()
        .ok_or_else(|| anyhow!("codexHome is required for a ChatGPT account"))?;
    collect_openai_with(&home, || collect_codex_app_server(&home))
}

fn collect_openai_with(
    home: &Path,
    collect: impl FnOnce() -> Result<CodexAppServerResponse>,
) -> Result<Vec<CapacityLimit>> {
    let response = match collect()? {
        CodexAppServerResponse::SignedOut => return Err(signed_out(codex_login_hint(home))),
        CodexAppServerResponse::Active { rate_limits, .. } => rate_limits,
    };
    let limits = response
        .get("rateLimits")
        .ok_or_else(|| anyhow!("Codex rate-limit response omitted rateLimits"))?;
    let windows = codex_windows(limits);
    if windows.is_empty() {
        return Err(anyhow!("Codex returned no quota windows"));
    }
    Ok(windows)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum OpenRouterScope {
    Key,
    Management,
}

fn openrouter_credential(spec: &AccountSpec) -> Result<(OpenRouterScope, String)> {
    openrouter_credential_with(spec, |name| env::var(name).ok(), resolve_secret_ref)
}

fn openrouter_credential_with(
    spec: &AccountSpec,
    env_value: impl Fn(&str) -> Option<String>,
    secret_value: impl Fn(&SecretRef) -> Result<String>,
) -> Result<(OpenRouterScope, String)> {
    if spec.secret_ref.is_some() {
        return Err(anyhow!(
            "secretRef is not valid for OpenRouter; use tokenSecretRef or managementSecretRef"
        ));
    }
    let configured_sources = [
        spec.token_env.is_some(),
        spec.management_key_env.is_some(),
        spec.token_secret_ref.is_some(),
        spec.management_secret_ref.is_some(),
    ]
    .into_iter()
    .filter(|configured| *configured)
    .count();
    if configured_sources > 1 {
        return Err(anyhow!(
            "configure exactly one OpenRouter environment-variable or secret-reference credential source"
        ));
    }
    let from_env = |name: &str, scope| {
        env_value(name)
            .filter(|value| !value.trim().is_empty())
            .map(|value| (scope, value.trim().into()))
            .ok_or_else(|| anyhow!("configured OpenRouter environment variable {name} is not set"))
    };
    if let Some(name) = &spec.token_env {
        return from_env(name, OpenRouterScope::Key);
    }
    if let Some(name) = &spec.management_key_env {
        return from_env(name, OpenRouterScope::Management);
    }
    if let Some(reference) = &spec.token_secret_ref {
        return Ok((OpenRouterScope::Key, secret_value(reference)?));
    }
    if let Some(reference) = &spec.management_secret_ref {
        return Ok((OpenRouterScope::Management, secret_value(reference)?));
    }
    if let Some(token) = env_value("OPENROUTER_API_KEY").filter(|value| !value.trim().is_empty()) {
        return Ok((OpenRouterScope::Key, token.trim().into()));
    }
    if let Some(path) = &spec.pi_auth_path {
        let auth = read_json(path).ok_or_else(|| anyhow!("read configured Pi auth file"))?;
        let entry = auth
            .get("openrouter")
            .ok_or_else(|| anyhow!("Pi auth file has no OpenRouter credential"))?;
        if entry.get("type").and_then(Value::as_str) == Some("api_key") {
            if let Some(token) = entry.get("key").and_then(Value::as_str) {
                if !token.trim().is_empty() {
                    return Ok((OpenRouterScope::Key, token.trim().into()));
                }
            }
        }
        return Err(anyhow!("Pi auth file has no OpenRouter API key"));
    }
    Err(anyhow!(
        "OpenRouter credential is unavailable; configure tokenEnv or tokenSecretRef"
    ))
}

fn openrouter_headers(token: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    Ok(headers)
}

fn parse_openrouter_key(data: &Value, expected: OpenRouterScope) -> Result<CollectedCapacity> {
    let key = data
        .get("data")
        .ok_or_else(|| anyhow!("key response omitted data"))?;
    let is_management = key
        .get("is_management_key")
        .and_then(Value::as_bool)
        .or_else(|| key.get("is_provisioning_key").and_then(Value::as_bool));
    if let Some(is_management) = is_management {
        let actual = if is_management {
            OpenRouterScope::Management
        } else {
            OpenRouterScope::Key
        };
        if actual != expected {
            return Err(anyhow!(match expected {
                OpenRouterScope::Key => {
                    "configured ordinary OpenRouter credential is a management key; use managementKeyEnv or managementSecretRef"
                }
                OpenRouterScope::Management => {
                    "configured OpenRouter management credential is an ordinary API key; use tokenEnv or tokenSecretRef"
                }
            }));
        }
    }
    let credential_label = key
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if expected == OpenRouterScope::Management {
        return Ok(CollectedCapacity {
            limits: Vec::new(),
            credential_label,
            capacity_scope: "account_credits".into(),
            warning: String::new(),
        });
    }

    let remaining = key.get("limit_remaining").and_then(Value::as_f64);
    let total = key.get("limit").and_then(Value::as_f64);
    let reset_policy = key.get("limit_reset").and_then(Value::as_str);
    let reset_detail = reset_policy
        .map(|policy| format!("resets {policy}"))
        .unwrap_or_default();
    let limit = if let Some(remaining) = remaining {
        let mut limit = money_limit("key spending limit", remaining, total);
        limit.remaining_percent = total
            .filter(|total| *total > 0.0)
            .map(|total| remaining / total * 100.0);
        limit.detail = reset_detail;
        limit
    } else {
        CapacityLimit {
            name: "key spending limit".into(),
            kind: "unlimited".into(),
            unit: "usd".into(),
            remaining: None,
            total,
            remaining_percent: None,
            resets_at: None,
            status: LimitStatus::Unknown,
            detail: [
                "key is valid and unlimited at key scope; account-wide credits require a management key",
                &reset_detail,
            ]
            .into_iter()
            .filter(|detail| !detail.is_empty())
            .collect::<Vec<_>>()
            .join(" · "),
        }
    };
    Ok(CollectedCapacity {
        limits: vec![limit],
        credential_label,
        capacity_scope: "key_spending_limit".into(),
        warning: String::new(),
    })
}

fn parse_openrouter_credits(data: &Value, credential_label: String) -> Result<CollectedCapacity> {
    let total = data
        .pointer("/data/total_credits")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("credits response omitted total_credits"))?;
    let used = data
        .pointer("/data/total_usage")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("credits response omitted total_usage"))?;
    let mut limit = money_limit("account credits", (total - used).max(0.0), Some(total));
    limit.kind = "credits".into();
    Ok(CollectedCapacity {
        limits: vec![limit],
        credential_label,
        capacity_scope: "account_credits".into(),
        warning: String::new(),
    })
}

fn collect_openrouter(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let (scope, token) = openrouter_credential(spec)?;
    collect_openrouter_with(scope, &token, get_json)
}

fn redact_openrouter_error(error: anyhow::Error, token: &str) -> anyhow::Error {
    anyhow!(format!("{error:#}").replace(token, "[redacted]"))
}

fn collect_openrouter_with(
    scope: OpenRouterScope,
    token: &str,
    mut request: impl FnMut(&str, HeaderMap) -> Result<Value>,
) -> Result<CollectedCapacity> {
    let key_data = request(
        "https://openrouter.ai/api/v1/key",
        openrouter_headers(token)?,
    )
    .map_err(|error| redact_openrouter_error(error, token))?;
    let key = parse_openrouter_key(&key_data, scope)?;
    if scope == OpenRouterScope::Key {
        return Ok(key);
    }
    let credits = request(
        "https://openrouter.ai/api/v1/credits",
        openrouter_headers(token)?,
    )
    .map_err(|error| redact_openrouter_error(error, token))?;
    parse_openrouter_credits(&credits, key.credential_label)
}

fn token_credential(spec: &AccountSpec, default_env: &str, provider: &str) -> Result<String> {
    if let Some(name) = &spec.token_env {
        return env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().into())
            .ok_or_else(|| {
                anyhow!("configured {provider} environment variable {name} is not set")
            });
    }
    if let Some(reference) = &spec.token_secret_ref {
        return resolve_secret_ref(reference);
    }
    env::var(default_env)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().into())
        .ok_or_else(|| {
            anyhow!("{provider} credential is unavailable; configure tokenEnv or tokenSecretRef")
        })
}

fn bearer_headers(token: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    Ok(headers)
}

/// A subscription spend window can only be used while monthly credits remain,
/// so the usable share of the window is capped by the remaining monthly credit
/// balance when reported; otherwise a drained account with an unstarted window
/// would claim 100% capacity. Extra purchased/free credits are not subject to
/// subscription windows and stay on their own balance line. When
/// `monthly_balance` is `None`, the response did not report a monthly balance,
/// so the window is left uncapped rather than fabricating zero.
fn commandcode_window(
    name: &str,
    value: &Value,
    monthly_balance: Option<f64>,
) -> Option<CapacityLimit> {
    let used = value.get("used")?.as_f64()?;
    let cap = value.get("cap")?.as_f64()?;
    if used < 0.0 || cap <= 0.0 {
        return None;
    }
    let remaining_window = (cap - used).max(0.0);
    let usable = match monthly_balance {
        Some(balance) => remaining_window.min(balance.max(0.0)),
        None => remaining_window,
    };
    // An unstarted window reports `resetAt: 0`; that is not a reset time.
    let reset = parse_time(value.get("resetAt")).filter(|time| time.timestamp() > 0);
    let mut limit = quota_limit(
        name,
        Some(clamp_percent(100.0 - usable / cap * 100.0)),
        reset,
    );
    limit.detail = format!("${used:.2} of ${cap:.2}");
    Some(limit)
}

fn parse_commandcode_capacity(payload: &Value, subscription: &Value) -> Result<CollectedCapacity> {
    let credits = payload.get("credits").unwrap_or(payload);
    let monthly = credits.get("monthlyCredits").and_then(Value::as_f64);
    let purchased = credits.get("purchasedCredits").and_then(Value::as_f64);
    let free = credits.get("freeCredits").and_then(Value::as_f64);
    if monthly.is_some_and(|value| value < 0.0)
        || purchased.is_some_and(|value| value < 0.0)
        || free.is_some_and(|value| value < 0.0)
    {
        return Err(anyhow!("Command Code returned a negative credit balance"));
    }
    let mut limits = Vec::new();
    if let Some(monthly_credits) = monthly.filter(|&value| value > 0.0) {
        let total = subscription
            .pointer("/data/monthlyCredits")
            .and_then(Value::as_f64);
        limits.push(money_limit("monthly credits", monthly_credits, total));
    }
    let extra = purchased.unwrap_or(0.0) + free.unwrap_or(0.0);
    if extra > 0.0 {
        limits.push(money_limit("extra credits", extra, None));
    }
    if let Some(windows) = payload
        .get("windowLimits")
        .or_else(|| credits.get("windowLimits"))
    {
        if windows
            .get("limited")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(limit) = windows
                .get("fiveHour")
                .and_then(|value| commandcode_window("5h", value, monthly))
            {
                limits.push(limit);
            }
            if let Some(limit) = windows
                .get("weekly")
                .and_then(|value| commandcode_window("7d", value, monthly))
            {
                limits.push(limit);
            }
        }
    }
    if limits.is_empty() {
        return Err(anyhow!("Command Code returned no capacity data"));
    }
    Ok(CollectedCapacity {
        limits,
        credential_label: subscription
            .pointer("/data/planId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        capacity_scope: "subscription_credits".into(),
        warning: String::new(),
    })
}

fn collect_commandcode(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let token = token_credential(spec, "COMMAND_CODE_API_KEY", "Command Code")?;
    let headers = bearer_headers(&token)?;
    let whoami = get_json(
        "https://api.commandcode.ai/alpha/whoami?limits=1",
        headers.clone(),
    )
    .map_err(|error| anyhow!(format!("{error:#}").replace(&token, "[redacted]")))?;
    let org_id = whoami
        .pointer("/org/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let query = if org_id.is_empty() {
        String::new()
    } else {
        format!("?orgId={org_id}")
    };
    let credits = get_json(
        &format!("https://api.commandcode.ai/alpha/billing/credits{query}"),
        headers.clone(),
    )?;
    let subscription = get_json(
        &format!("https://api.commandcode.ai/alpha/billing/subscriptions{query}"),
        headers,
    )?;
    parse_commandcode_capacity(&credits, &subscription)
}

fn collect_zen(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let token = token_credential(spec, "OPENCODE_API_KEY", "OpenCode Zen")?;
    // Zen documents an authenticated models endpoint, but does not expose a
    // balance or spend-limit endpoint to API keys. Verify the configured key
    // without fabricating a zero balance, then make that limitation explicit.
    get_json("https://opencode.ai/zen/v1/models", bearer_headers(&token)?)
        .map_err(|error| anyhow!(format!("{error:#}").replace(&token, "[redacted]")))?;
    Ok(CollectedCapacity::limits(vec![CapacityLimit {
        name: "Zen balance".into(),
        kind: "balance".into(),
        unit: "usd".into(),
        remaining: None,
        total: None,
        remaining_percent: None,
        resets_at: None,
        status: LimitStatus::Unknown,
        detail: "Zen does not expose balance or monthly spend-limit data to API keys".into(),
    }]))
}

fn parse_ultramarine_capacity(payload: &Value) -> Result<CollectedCapacity> {
    let available = payload
        .get("available_nanodollars")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("Ultramarine returned no available balance"))?;
    let reserved = payload
        .get("reserved_nanodollars")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if available < 0.0 || reserved < 0.0 {
        return Err(anyhow!("Ultramarine returned a negative balance"));
    }

    let mut limit = money_limit("Ultramarine balance", available / 1_000_000_000.0, None);
    let billing_status = payload
        .get("billing_status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut details = Vec::new();
    if reserved > 0.0 {
        details.push(format!("${:.2} reserved", reserved / 1_000_000_000.0));
    }
    if !billing_status.is_empty() && billing_status != "active" {
        details.push(format!("billing {billing_status}"));
    }
    limit.detail = details.join("; ");

    Ok(CollectedCapacity {
        limits: vec![limit],
        credential_label: String::new(),
        capacity_scope: "prepaid_balance".into(),
        warning: String::new(),
    })
}

fn collect_ultramarine(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let token = token_credential(spec, "PAPERINSTRUMENTS_API_KEY", "Ultramarine")?;
    let payload = get_json(
        "https://api.paperinstruments.com/v1/usage",
        bearer_headers(&token)?,
    )
    .map_err(|error| anyhow!(format!("{error:#}").replace(&token, "[redacted]")))?;
    parse_ultramarine_capacity(&payload)
}

const ANTIGRAVITY_DAILY_CLOUDCODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
const ANTIGRAVITY_PROD_CLOUDCODE_BASE: &str = "https://cloudcode-pa.googleapis.com";
const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const ANTIGRAVITY_CLOUDCODE_USER_AGENT: &str = "antigravity/2.24.0";

#[derive(Clone, Debug, PartialEq, Eq)]
struct AntigravityProcess {
    pid: u32,
    csrf_token: Option<String>,
    extension_server_port: Option<u16>,
    app_data_dir: Option<String>,
    is_agy: bool,
}

fn split_command_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn extract_flag_value(tokens: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    for (index, token) in tokens.iter().enumerate() {
        if token == flag {
            if let Some(value) = tokens.get(index + 1) {
                if !value.is_empty() {
                    return Some(value.clone());
                }
            }
        } else if let Some(value) = token.strip_prefix(&prefix) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn parse_antigravity_processes(
    ps_output: &str,
    app_data_filter: Option<&str>,
) -> Vec<AntigravityProcess> {
    let filter_lower = app_data_filter.map(|value| value.to_ascii_lowercase());
    let mut seen = HashSet::new();
    let mut processes = Vec::new();
    for line in ps_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, command)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<u32>() else {
            continue;
        };
        let command = command.trim();
        let tokens = split_command_tokens(command);
        let Some(executable) = tokens.first() else {
            continue;
        };
        let lower_cmd = command.to_ascii_lowercase();
        let exe_name = Path::new(executable)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let app_data_dir = extract_flag_value(&tokens, "--app_data_dir")
            .or_else(|| extract_flag_value(&tokens, "--app-data-dir"));
        let is_desktop_ls = (exe_name.starts_with("language_server")
            || lower_cmd.contains("language_server_macos")
            || lower_cmd.contains("language_server_linux"))
            && (lower_cmd.contains("antigravity")
                || app_data_dir
                    .as_deref()
                    .is_some_and(|dir| dir.to_ascii_lowercase().contains("antigravity")));
        let is_agy = exe_name == "agy"
            && !tokens.iter().skip(1).any(|arg| {
                matches!(
                    arg.as_str(),
                    "-h" | "--help" | "help" | "version" | "--version" | "update"
                )
            });
        if !is_desktop_ls && !is_agy {
            continue;
        }
        let csrf_token = extract_flag_value(&tokens, "--csrf_token")
            .or_else(|| extract_flag_value(&tokens, "--csrf-token"));
        if is_desktop_ls && csrf_token.is_none() {
            continue;
        }
        if let Some(filter) = &filter_lower {
            let matches_filter = app_data_dir
                .as_deref()
                .is_some_and(|dir| dir.to_ascii_lowercase().contains(filter))
                || lower_cmd.contains(filter);
            if !matches_filter {
                continue;
            }
        }
        let extension_server_port = extract_flag_value(&tokens, "--extension_server_port")
            .or_else(|| extract_flag_value(&tokens, "--extension-server-port"))
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port > 0);
        if seen.insert(pid) {
            processes.push(AntigravityProcess {
                pid,
                csrf_token,
                extension_server_port,
                app_data_dir,
                is_agy,
            });
        }
    }
    // Prefer processes with an explicit CSRF token (Antigravity app language
    // servers ahead of IDE-only servers, since the app exposes
    // `RetrieveUserQuotaSummary`), and fall back to tokenless `agy` last
    // (`agy` >= 1.2.2 enforces an in-process CSRF token on loopback ports).
    processes.sort_by_key(|process| {
        let has_csrf = process.csrf_token.is_some();
        let is_cli_dir = process
            .app_data_dir
            .as_deref()
            .is_some_and(|dir| dir.to_ascii_lowercase().contains("antigravity-cli"));
        if has_csrf && (process.is_agy || is_cli_dir || process.extension_server_port.is_none()) {
            0
        } else if has_csrf {
            1
        } else {
            2
        }
    });
    processes
}

fn parse_loopback_port_from_endpoint(endpoint: &str) -> Option<u16> {
    let endpoint = endpoint.trim().trim_end_matches("(LISTEN)").trim();
    let (host, port_str) = endpoint.rsplit_once(':')?;
    let host = host.trim_matches(|ch| ch == '[' || ch == ']');
    let is_loopback_or_wildcard = matches!(
        host,
        "127.0.0.1" | "::1" | "localhost" | "*" | "0.0.0.0" | "::"
    );
    if !is_loopback_or_wildcard {
        return None;
    }
    port_str.parse::<u16>().ok().filter(|port| *port > 0)
}

fn parse_lsof_listen_ports(output: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines() {
        if !line.contains("(LISTEN)") {
            continue;
        }
        for token in line.split_whitespace() {
            if let Some(port) = parse_loopback_port_from_endpoint(token) {
                if seen.insert(port) {
                    ports.push(port);
                }
            }
        }
    }
    ports
}

fn parse_ss_listen_ports(output: &str, pid: u32) -> Vec<u16> {
    let needle = format!("pid={pid},");
    let needle_alt = format!("pid={pid})");
    let mut ports = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines() {
        if !line.contains(&needle) && !line.contains(&needle_alt) {
            continue;
        }
        // `ss -tlnp` columns: State Recv-Q Send-Q Local-Address:Port Peer-Address:Port Process
        let fields: Vec<_> = line.split_whitespace().collect();
        if let Some(local_addr) = fields.get(3) {
            if let Some(port) = parse_loopback_port_from_endpoint(local_addr) {
                if seen.insert(port) {
                    ports.push(port);
                }
            }
        }
    }
    ports
}

fn discover_listening_ports(process: &AntigravityProcess) -> Vec<(u16, bool)> {
    let mut ports = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(output) = Command::new("lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &process.pid.to_string(),
            "-iTCP",
            "-sTCP:LISTEN",
        ])
        .stdin(Stdio::null())
        .output()
    {
        if output.status.success() {
            for port in parse_lsof_listen_ports(&String::from_utf8_lossy(&output.stdout)) {
                if seen.insert(port) {
                    ports.push((port, true));
                }
            }
        }
    }
    if ports.is_empty() {
        if let Ok(output) = Command::new("ss")
            .args(["-tlnp"])
            .stdin(Stdio::null())
            .output()
        {
            if output.status.success() {
                for port in
                    parse_ss_listen_ports(&String::from_utf8_lossy(&output.stdout), process.pid)
                {
                    if seen.insert(port) {
                        ports.push((port, true));
                    }
                }
            }
        }
    }
    if let Some(ext_port) = process.extension_server_port {
        if seen.insert(ext_port) {
            ports.push((ext_port, false));
        }
    }
    ports
}

fn loopback_client() -> Result<&'static Client> {
    static LOOPBACK_CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = LOOPBACK_CLIENT.get() {
        return Ok(client);
    }
    // Antigravity's local language server serves a self-signed TLS certificate
    // on 127.0.0.1. This client is strictly restricted to loopback URLs inside
    // `post_loopback_json` and is never used for remote endpoints.
    let client = Client::builder()
        .timeout(StdDuration::from_secs(5))
        .danger_accept_invalid_certs(true)
        .build()
        .context("build loopback HTTP client")?;
    let _ = LOOPBACK_CLIENT.set(client);
    Ok(LOOPBACK_CLIENT
        .get()
        .expect("loopback HTTP client was initialized"))
}

fn post_loopback_json(url: &str, body: Value, mut headers: HeaderMap) -> Result<Value> {
    if !url.starts_with("https://127.0.0.1:") && !url.starts_with("http://127.0.0.1:") {
        return Err(anyhow!(
            "refusing loopback client request to non-loopback URL"
        ));
    }
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static("connect-protocol-version"),
        HeaderValue::from_static("1"),
    );
    let response = loopback_client()?
        .post(url)
        .headers(headers)
        .json(&body)
        .send()
        .with_context(|| format!("POST {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response
            .text()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect::<String>();
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), detail));
    }
    response
        .json()
        .context("parse Antigravity local server response")
}

fn post_form_json(url: &str, params: &[(&str, &str)]) -> Result<Value> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&format!("herdr-model-capacity/{VERSION}"))?,
    );
    let response = client()?
        .post(url)
        .headers(headers)
        .form(params)
        .send()
        .with_context(|| format!("POST {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response
            .text()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect::<String>();
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), detail));
    }
    response.json().context("parse OAuth token response")
}

fn redact_secret_error(error: anyhow::Error, secrets: &[&str]) -> anyhow::Error {
    let mut text = format!("{error:#}");
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[redacted]");
        }
    }
    anyhow!(text)
}

fn antigravity_fraction_to_percent(fraction: Option<f64>) -> Result<Option<f64>> {
    let Some(value) = fraction else {
        return Ok(None);
    };
    if !value.is_finite() || !(0.0..=1.0 + 1e-6).contains(&value) {
        return Err(anyhow!(
            "Antigravity returned an out-of-range quota fraction"
        ));
    }
    Ok(Some(clamp_percent(value * 100.0)))
}

fn antigravity_is_gemini_summary_bucket(
    group_name: &str,
    group_id: &str,
    bucket_id: &str,
    model_id: &str,
    bucket_display: &str,
) -> bool {
    [group_name, group_id, bucket_id, model_id, bucket_display]
        .into_iter()
        .any(|field| field.to_ascii_lowercase().contains("gemini"))
}

fn antigravity_group_label(
    group_name: &str,
    group_id: &str,
    bucket_id: &str,
    model_id: &str,
    bucket_display: &str,
) -> String {
    let lower = format!("{group_name} {group_id} {bucket_id} {model_id} {bucket_display}")
        .to_ascii_lowercase();
    if (lower.contains("claude") && lower.contains("gpt"))
        || lower.contains("3p")
        || lower.contains("third")
    {
        "Cl/GPT".into()
    } else if lower.contains("claude") {
        "Claude".into()
    } else if lower.contains("gpt") {
        "GPT".into()
    } else {
        let cleaned = group_name
            .trim()
            .trim_end_matches(" Models")
            .trim_end_matches(" models")
            .trim();
        if cleaned.is_empty() {
            String::new()
        } else {
            truncate_text(cleaned, 7)
        }
    }
}

fn antigravity_window_label(bucket: &Value) -> String {
    let window = bucket
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let bucket_id = bucket
        .get("bucketId")
        .or_else(|| bucket.get("bucket_id"))
        .or_else(|| bucket.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let display = bucket
        .get("displayName")
        .or_else(|| bucket.get("display_name"))
        .or_else(|| bucket.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let combined = format!("{window} {bucket_id} {display}").to_ascii_lowercase();
    if combined.contains("5h")
        || combined.contains("5-hour")
        || combined.contains("5 hour")
        || combined.contains("five_hour")
        || combined.contains("five-hour")
        || combined.contains("session")
    {
        "5h".into()
    } else if combined.contains("weekly")
        || combined.contains("7d")
        || combined.contains("7-day")
        || combined.contains("7 day")
        || combined.contains("week")
    {
        "7d".into()
    } else if combined.contains("daily")
        || combined.contains("24h")
        || combined.contains("1d")
        || combined.contains("day")
    {
        "1d".into()
    } else if !window.trim().is_empty() {
        window.trim().into()
    } else if !display.trim().is_empty() {
        truncate_text(display.trim(), 12)
    } else {
        "quota".into()
    }
}

fn antigravity_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "quota".into()
    } else {
        trimmed.into()
    }
}

struct AntigravityModelEntry {
    name: String,
    is_gemini: bool,
    percent: Option<f64>,
    reset: Option<DateTime<Utc>>,
}

struct AntigravityModelLimit {
    limit: CapacityLimit,
    is_gemini: bool,
}

struct AntigravityModelQuota {
    limits: Vec<AntigravityModelLimit>,
    credential_label: String,
    capacity_scope: String,
}

impl AntigravityModelQuota {
    fn into_collected(self) -> CollectedCapacity {
        CollectedCapacity {
            limits: self.limits.into_iter().map(|entry| entry.limit).collect(),
            credential_label: self.credential_label,
            capacity_scope: self.capacity_scope,
            warning: String::new(),
        }
    }
}

fn antigravity_entry_model_id(entry: &Value) -> &str {
    [
        entry.get("modelId"),
        entry.get("model_id"),
        entry.pointer("/modelOrAlias/model"),
        entry.pointer("/modelOrAlias/alias"),
        entry.get("alias"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|value| !value.is_empty() && !value.to_ascii_uppercase().starts_with("MODEL_PLACEHOLDER"))
    .or_else(|| {
        [
            entry.get("label"),
            entry.get("displayName"),
            entry.get("display_name"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|value| !value.is_empty())
    })
    .unwrap_or_default()
}

fn antigravity_entry_is_gemini(entry: &Value) -> bool {
    [
        entry.get("modelId"),
        entry.get("model_id"),
        entry.pointer("/modelOrAlias/model"),
        entry.pointer("/modelOrAlias/alias"),
        entry.get("alias"),
        entry.get("label"),
        entry.get("displayName"),
        entry.get("display_name"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .any(|value| value.to_ascii_lowercase().contains("gemini"))
}

fn antigravity_sort_key(name: &str, is_gemini: bool) -> (u8, u8, String) {
    let lower = name.to_ascii_lowercase();
    let group_rank = if is_gemini || lower.contains("gemini") {
        0
    } else if lower.contains("cl/gpt") || lower.contains("claude") || lower.contains("gpt") {
        1
    } else {
        2
    };
    let window_rank = if lower.starts_with("5h") {
        0
    } else if lower.starts_with("1d") {
        1
    } else if lower.starts_with("7d") {
        2
    } else {
        3
    };
    (group_rank, window_rank, lower)
}

/// Parses non-Gemini quota groups from `RetrieveUserQuotaSummary`. Gemini
/// groups in the summary are ignored so Gemini capacity always comes directly
/// from the per-model quota endpoints using Google's reported model IDs.
fn parse_antigravity_quota_summary(data: &Value) -> Result<CollectedCapacity> {
    let root = data.get("response").unwrap_or(data);
    let mut limits = Vec::new();
    let mut push_bucket =
        |group_name: &str, group_id: &str, single_unnamed: bool, bucket: &Value| -> Result<()> {
            let bucket_id = bucket
                .get("bucketId")
                .or_else(|| bucket.get("bucket_id"))
                .or_else(|| bucket.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let model_id = bucket
                .get("modelId")
                .or_else(|| bucket.get("model_id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let bucket_display = bucket
                .get("displayName")
                .or_else(|| bucket.get("display_name"))
                .or_else(|| bucket.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if antigravity_is_gemini_summary_bucket(
                group_name,
                group_id,
                bucket_id,
                model_id,
                bucket_display,
            ) {
                return Ok(());
            }
            let window = antigravity_window_label(bucket);
            let family =
                antigravity_group_label(group_name, group_id, bucket_id, model_id, bucket_display);
            let name = if family.is_empty() || single_unnamed {
                window
            } else {
                format!("{window} · {family}")
            };
            let fraction = bucket
                .get("remainingFraction")
                .or_else(|| bucket.get("remaining_fraction"))
                .and_then(Value::as_f64);
            let remaining_percent = antigravity_fraction_to_percent(fraction)?;
            let reset = parse_time(bucket.get("resetTime").or_else(|| bucket.get("reset_time")));
            limits.push(CapacityLimit {
                name,
                kind: "quota".into(),
                unit: "percent".into(),
                remaining: None,
                total: None,
                remaining_percent,
                resets_at: reset,
                status: if remaining_percent.is_some() {
                    LimitStatus::Ok
                } else {
                    LimitStatus::Unknown
                },
                detail: String::new(),
            });
            Ok(())
        };
    if let Some(groups) = root.get("groups").and_then(Value::as_array) {
        let single_group = groups.len() == 1;
        for group in groups {
            let group_name = group
                .get("displayName")
                .or_else(|| group.get("display_name"))
                .or_else(|| group.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let group_id = group
                .get("groupId")
                .or_else(|| group.get("group_id"))
                .or_else(|| group.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
                continue;
            };
            let single_unnamed = single_group && group_name.trim().is_empty();
            for bucket in buckets {
                push_bucket(group_name, group_id, single_unnamed, bucket)?;
            }
        }
    } else if let Some(buckets) = root
        .get("buckets")
        .or_else(|| root.get("quotaBuckets"))
        .and_then(Value::as_array)
    {
        for bucket in buckets {
            push_bucket("", "", false, bucket)?;
        }
    } else {
        return Err(anyhow!("Antigravity quota summary omitted groups"));
    }
    if limits.is_empty() {
        return Err(anyhow!(
            "Antigravity quota summary contained no non-Gemini quota buckets"
        ));
    }
    limits.sort_by(|left, right| {
        antigravity_sort_key(&left.name, false).cmp(&antigravity_sort_key(&right.name, false))
    });
    let plan_label = root
        .get("planName")
        .or_else(|| root.get("plan_name"))
        .or_else(|| root.pointer("/userTier/name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(CollectedCapacity {
        limits,
        credential_label: plan_label,
        capacity_scope: "subscription_quota".into(),
        warning: String::new(),
    })
}

fn antigravity_model_limits(
    entries: Vec<AntigravityModelEntry>,
    plan_label: String,
    scope: &str,
) -> Result<AntigravityModelQuota> {
    let mut models: HashMap<String, AntigravityModelEntry> = HashMap::new();
    for entry in entries {
        models
            .entry(entry.name.clone())
            .and_modify(|existing| {
                existing.is_gemini |= entry.is_gemini;
                match (existing.percent, entry.percent) {
                    (Some(cur), Some(new)) if new < cur => {
                        existing.percent = Some(new);
                        existing.reset = entry.reset.or(existing.reset);
                    }
                    (Some(cur), Some(new)) if (new - cur).abs() < f64::EPSILON => {
                        existing.reset = match (existing.reset, entry.reset) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                    }
                    (None, Some(new)) => {
                        existing.percent = Some(new);
                        existing.reset = entry.reset.or(existing.reset);
                    }
                    _ => {}
                }
            })
            .or_insert(entry);
    }
    if models.is_empty() {
        return Err(anyhow!("Antigravity returned no model quota data"));
    }
    let mut limits: Vec<AntigravityModelLimit> = models
        .into_values()
        .map(|entry| AntigravityModelLimit {
            limit: CapacityLimit {
                name: entry.name,
                kind: "quota".into(),
                unit: "percent".into(),
                remaining: None,
                total: None,
                remaining_percent: entry.percent,
                resets_at: entry.reset,
                status: if entry.percent.is_some() {
                    LimitStatus::Ok
                } else {
                    LimitStatus::Unknown
                },
                detail: String::new(),
            },
            is_gemini: entry.is_gemini,
        })
        .collect();
    limits.sort_by(|left, right| {
        antigravity_sort_key(&left.limit.name, left.is_gemini)
            .cmp(&antigravity_sort_key(&right.limit.name, right.is_gemini))
    });
    Ok(AntigravityModelQuota {
        limits,
        credential_label: plan_label,
        capacity_scope: scope.into(),
    })
}

fn parse_antigravity_model_configs(
    configs: &[Value],
    plan_label: String,
) -> Result<AntigravityModelQuota> {
    let mut entries = Vec::new();
    for config in configs {
        let Some(quota_info) = config
            .get("quotaInfo")
            .or_else(|| config.get("quota_info"))
            .filter(|value| value.is_object())
        else {
            continue;
        };
        let model_id = antigravity_entry_model_id(config);
        let is_gemini = antigravity_entry_is_gemini(config);
        let fraction = quota_info
            .get("remainingFraction")
            .or_else(|| quota_info.get("remaining_fraction"))
            .and_then(Value::as_f64);
        let percent = antigravity_fraction_to_percent(fraction)?;
        let reset = parse_time(
            quota_info
                .get("resetTime")
                .or_else(|| quota_info.get("reset_time")),
        );
        entries.push(AntigravityModelEntry {
            name: antigravity_model_name(model_id),
            is_gemini,
            percent,
            reset,
        });
    }
    antigravity_model_limits(entries, plan_label, "model_quota")
}

/// Non-Gemini quota windows come from `RetrieveUserQuotaSummary`, while Gemini
/// rows come solely from per-model quota (`retrieveUserQuota` / `GetUserStatus`
/// / `GetCommandModelConfigs`), one row per reported Gemini model.
fn combine_antigravity_summary_and_gemini(
    mut summary: CollectedCapacity,
    models: AntigravityModelQuota,
) -> CollectedCapacity {
    let mut combined: Vec<(CapacityLimit, bool)> = summary
        .limits
        .into_iter()
        .map(|limit| (limit, false))
        .collect();
    combined.extend(
        models
            .limits
            .into_iter()
            .filter(|entry| entry.is_gemini)
            .map(|entry| (entry.limit, true)),
    );
    combined.sort_by(|left, right| {
        antigravity_sort_key(&left.0.name, left.1)
            .cmp(&antigravity_sort_key(&right.0.name, right.1))
    });
    summary.limits = combined.into_iter().map(|(limit, _)| limit).collect();
    if summary.credential_label.is_empty() {
        summary.credential_label = models.credential_label;
    }
    summary
}

fn parse_antigravity_user_status(data: &Value) -> Result<AntigravityModelQuota> {
    let status = data
        .get("userStatus")
        .or_else(|| data.get("user_status"))
        .unwrap_or(data);
    let plan_label = status
        .pointer("/planStatus/planInfo/planName")
        .or_else(|| status.pointer("/userTier/name"))
        .or_else(|| status.pointer("/planStatus/planInfo/teamsTier"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let configs = status
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .or_else(|| status.get("clientModelConfigs"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Antigravity user status omitted model quota configs"))?;
    parse_antigravity_model_configs(configs, plan_label)
}

fn parse_antigravity_cloudcode_quota(
    data: &Value,
    tier_label: String,
) -> Result<AntigravityModelQuota> {
    let buckets = data
        .get("buckets")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Google Cloud Code quota response omitted buckets"))?;
    let mut entries = Vec::new();
    for bucket in buckets {
        let model_id = antigravity_entry_model_id(bucket);
        let is_gemini = antigravity_entry_is_gemini(bucket);
        let fraction = bucket
            .get("remainingFraction")
            .or_else(|| bucket.get("remaining_fraction"))
            .and_then(Value::as_f64);
        let percent = antigravity_fraction_to_percent(fraction)?;
        let reset = parse_time(bucket.get("resetTime").or_else(|| bucket.get("reset_time")));
        entries.push(AntigravityModelEntry {
            name: antigravity_model_name(model_id),
            is_gemini,
            percent,
            reset,
        });
    }
    antigravity_model_limits(entries, tier_label, "subscription_quota")
}

fn antigravity_local_headers(csrf_token: Option<&str>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    if let Some(token) = csrf_token {
        headers.insert(
            HeaderName::from_static("x-codeium-csrf-token"),
            HeaderValue::from_str(token)?,
        );
    }
    Ok(headers)
}

fn collect_antigravity_from_endpoint_with(
    base_url: &str,
    csrf_token: Option<&str>,
    mut post: impl FnMut(&str, Value, HeaderMap) -> Result<Value>,
) -> Result<(CollectedCapacity, bool)> {
    let headers = antigravity_local_headers(csrf_token)?;
    let redact = |error: anyhow::Error| {
        if let Some(token) = csrf_token {
            redact_secret_error(error, &[token])
        } else {
            error
        }
    };
    let summary_url =
        format!("{base_url}/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary");
    let summary = post(&summary_url, json!({}), headers.clone())
        .ok()
        .and_then(|payload| parse_antigravity_quota_summary(&payload).ok());
    let metadata_body = json!({
        "metadata": {
            "ideName": "antigravity",
            "extensionName": "antigravity",
            "locale": "en"
        }
    });
    let status_url =
        format!("{base_url}/exa.language_server_pb.LanguageServerService/GetUserStatus");
    let models = match post(&status_url, metadata_body.clone(), headers.clone())
        .and_then(|payload| parse_antigravity_user_status(&payload))
        .map_err(&redact)
    {
        Ok(collected) => Ok(collected),
        Err(status_err) => {
            let configs_url = format!(
                "{base_url}/exa.language_server_pb.LanguageServerService/GetCommandModelConfigs"
            );
            match post(&configs_url, metadata_body, headers) {
                Ok(payload) => payload
                    .get("clientModelConfigs")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow!("Antigravity command model configs omitted models"))
                    .and_then(|configs| parse_antigravity_model_configs(configs, String::new()))
                    .map_err(&redact),
                Err(_) => Err(status_err),
            }
        }
    };
    match (summary, models) {
        (Some(summary), Ok(models)) => Ok((
            combine_antigravity_summary_and_gemini(summary, models),
            true,
        )),
        (Some(summary), Err(_)) => Ok((summary, true)),
        (None, Ok(models)) => Ok((models.into_collected(), false)),
        (None, Err(error)) => Err(error),
    }
}

fn collect_antigravity_local(spec: &AccountSpec) -> Result<CollectedCapacity> {
    // `-ww` prevents procps on Linux from truncating long command lines at 80
    // columns, which otherwise cuts off `--csrf_token` on language server args.
    let ps = Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .stdin(Stdio::null())
        .output()
        .context("list running Antigravity processes")?;
    if !ps.status.success() {
        return Err(anyhow!("could not inspect running processes via ps"));
    }
    let filter = spec.config_dir.as_ref().map(|path| {
        expand_home(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| expand_home(path).display().to_string())
    });
    let processes =
        parse_antigravity_processes(&String::from_utf8_lossy(&ps.stdout), filter.as_deref());
    if processes.is_empty() {
        return Err(anyhow!(
            "Antigravity language server is not running; open Antigravity or agy"
        ));
    }
    let mut best_fallback: Option<CollectedCapacity> = None;
    let mut last_error: Option<anyhow::Error> = None;
    for process in &processes {
        let ports = discover_listening_ports(process);
        for (port, prefer_https) in ports {
            let schemes = if prefer_https {
                ["https", "http"]
            } else {
                ["http", "https"]
            };
            for scheme in schemes {
                let base_url = format!("{scheme}://127.0.0.1:{port}");
                match collect_antigravity_from_endpoint_with(
                    &base_url,
                    process.csrf_token.as_deref(),
                    post_loopback_json,
                ) {
                    Ok((collected, true)) => return Ok(collected),
                    Ok((collected, false)) => {
                        if best_fallback.is_none() {
                            best_fallback = Some(collected);
                        }
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                    }
                }
            }
        }
    }
    if let Some(fallback) = best_fallback {
        return Ok(fallback);
    }
    if let Some(error) = last_error {
        let detail = format!("{error:#}");
        if detail.contains("missing CSRF token") {
            return Err(anyhow!(
                "Antigravity local server rejected tokenless request (agy 1.2.2+ requires an in-process CSRF token; open Antigravity IDE/App)"
            ));
        }
        return Err(error);
    }
    Err(anyhow!(
        "could not reach Antigravity local language server on loopback"
    ))
}

enum AntigravityOAuthStore {
    None,
    File(PathBuf),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Keychain {
        service: String,
        account: String,
    },
}

impl AntigravityOAuthStore {
    #[cfg(target_os = "macos")]
    fn from_secret_ref(reference: &SecretRef) -> Self {
        Self::Keychain {
            service: reference.service.clone(),
            account: reference.account.clone(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn from_secret_ref(_reference: &SecretRef) -> Self {
        Self::None
    }

    fn save(&self, oauth: &Value) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::File(path) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let temporary = path.with_extension("json.tmp");
                fs::write(&temporary, serde_json::to_vec(oauth).unwrap_or_default())
                    .with_context(|| format!("write {}", temporary.display()))?;
                fs::rename(&temporary, path)
                    .with_context(|| format!("rename {}", path.display()))?;
                Ok(())
            }
            #[cfg(target_os = "macos")]
            Self::Keychain { service, account } => {
                let bytes = serde_json::to_vec(oauth)
                    .context("serialize refreshed Antigravity OAuth payload")?;
                let hex = hex_lower(&bytes);
                let output = Command::new("security")
                    .args([
                        "add-generic-password",
                        "-U",
                        "-a",
                        account,
                        "-s",
                        service,
                        "-X",
                        &hex,
                    ])
                    .output()
                    .context("update macOS Keychain Antigravity OAuth item")?;
                if !output.status.success() {
                    return Err(anyhow!(
                        "macOS Keychain update for {service} failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            Self::Keychain { .. } => Ok(()),
        }
    }
}

fn decode_hex_utf8(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.len() < 4
        || !trimmed.len().is_multiple_of(2)
        || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(trimmed.len() / 2);
    for chunk in trimmed.as_bytes().as_chunks::<2>().0 {
        let hex = std::str::from_utf8(chunk).ok()?;
        bytes.push(u8::from_str_radix(hex, 16).ok()?);
    }
    String::from_utf8(bytes).ok()
}

/// Minimal standard Base64 decoder used to unwrap `zalando/go-keyring`'s
/// `go-keyring-base64:` macOS Keychain encoding without adding a new crate.
fn decode_base64_utf8(text: &str) -> Option<String> {
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            values.push(0xff);
            continue;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        values.push(val);
    }
    if values.is_empty() || !values.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3);
    for chunk in values.as_chunks::<4>().0 {
        let [a, b, c, d] = *chunk;
        if a == 0xff || b == 0xff {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 0xff {
            out.push((b << 4) | (c >> 2));
            if d != 0xff {
                out.push((c << 6) | d);
            }
        } else if d != 0xff {
            return None;
        }
    }
    String::from_utf8(out).ok()
}

fn unwrap_antigravity_oauth_object(value: Value) -> Value {
    for key in ["token", "oauthToken", "oauth_token", "oauth", "credentials"] {
        if let Some(inner) = value.get(key).filter(|inner| inner.is_object()) {
            if antigravity_oauth_access_token(inner).is_some()
                || inner.get("refresh_token").is_some()
                || inner.get("refreshToken").is_some()
            {
                return inner.clone();
            }
        }
    }
    value
}

fn try_parse_antigravity_json(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if value.is_object() {
            return Some(unwrap_antigravity_oauth_object(value));
        }
    }
    if let Some(encoded) = trimmed.strip_prefix("go-keyring-base64:") {
        if let Some(decoded) = decode_base64_utf8(encoded) {
            if let Ok(value) = serde_json::from_str::<Value>(decoded.trim()) {
                if value.is_object() {
                    return Some(unwrap_antigravity_oauth_object(value));
                }
            }
        }
    }
    None
}

fn parse_antigravity_oauth_value(raw: &str) -> Value {
    let trimmed = raw.trim();
    if let Some(value) = try_parse_antigravity_json(trimmed) {
        return value;
    }
    if let Some(decoded) = decode_hex_utf8(trimmed) {
        if let Some(value) = try_parse_antigravity_json(&decoded) {
            return value;
        }
        if let Some(encoded) = decoded.trim().strip_prefix("go-keyring-base64:") {
            if let Some(plain) = decode_base64_utf8(encoded) {
                return json!({ "access_token": plain.trim() });
            }
        }
    }
    if let Some(encoded) = trimmed.strip_prefix("go-keyring-base64:") {
        if let Some(plain) = decode_base64_utf8(encoded) {
            return json!({ "access_token": plain.trim() });
        }
    }
    json!({ "access_token": trimmed })
}

fn antigravity_oauth_access_token(oauth: &Value) -> Option<&str> {
    oauth
        .get("access_token")
        .or_else(|| oauth.get("accessToken"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn antigravity_oauth_expiry(oauth: &Value) -> Option<DateTime<Utc>> {
    // Go's `oauth2.Token` serializes its timestamp as `expiry` (RFC3339) and
    // uses `0001-01-01T00:00:00Z` when unset; ignore timestamps <= Unix epoch
    // so an unset Go zero time is never mistaken for an expired token.
    parse_time(
        oauth
            .get("expiry")
            .or_else(|| oauth.get("expiry_date"))
            .or_else(|| oauth.get("expires_at"))
            .or_else(|| oauth.get("expiresAt")),
    )
    .filter(|time| time.timestamp() > 0)
}

fn refresh_antigravity_oauth_with(
    oauth: &Value,
    env_value: impl Fn(&str) -> Option<String>,
    post_form: impl FnOnce(&str, &[(&str, &str)]) -> Result<Value>,
) -> Result<Value> {
    let refresh_token = oauth
        .get("refresh_token")
        .or_else(|| oauth.get("refreshToken"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("no refresh token to refresh Google OAuth access token"))?;
    let client_id = oauth
        .get("client_id")
        .or_else(|| oauth.get("clientId"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| env_value("ANTIGRAVITY_OAUTH_CLIENT_ID"))
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Google OAuth access token expired and no client_id or ANTIGRAVITY_OAUTH_CLIENT_ID is configured to refresh it"
            )
        })?;
    let client_secret = oauth
        .get("client_secret")
        .or_else(|| oauth.get("clientSecret"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| env_value("ANTIGRAVITY_OAUTH_CLIENT_SECRET"))
        .filter(|value| !value.trim().is_empty());
    let mut params = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id.as_str()),
    ];
    if let Some(secret) = client_secret.as_deref() {
        params.push(("client_secret", secret));
    }
    let response = post_form(GOOGLE_OAUTH_TOKEN_URL, &params).map_err(|error| {
        let mut secrets = vec![refresh_token];
        if let Some(secret) = client_secret.as_deref() {
            secrets.push(secret);
        }
        redact_secret_error(error, &secrets)
    })?;
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Google OAuth refresh response missing access_token"))?;
    let expires_in = response
        .get("expires_in")
        .and_then(Value::as_f64)
        .unwrap_or(3600.0);
    let now = Utc::now();
    let expires_at = now + Duration::seconds(expires_in.round() as i64);
    let mut merged = oauth.clone();
    merged["access_token"] = json!(access_token);
    if let Some(new_rt) = response.get("refresh_token").and_then(Value::as_str) {
        merged["refresh_token"] = json!(new_rt);
    }
    if merged.get("expiry").is_some() {
        merged["expiry"] = json!(expires_at.to_rfc3339());
    }
    merged["expiry_date"] = json!(expires_at.timestamp_millis());
    Ok(merged)
}

/// Read Antigravity CLI's (`agy`) stored OAuth payload from the OS keyring.
/// `agy` persists tokens via `zalando/go-keyring` under service `"gemini"` and
/// username/account `"antigravity"`:
/// - Linux: FreeDesktop Secret Service via `secret-tool`
/// - macOS: Apple Keychain via `security` (opt-in with `allowKeychain: true`)
fn read_antigravity_keyring(allow_keychain: bool) -> Option<(Value, AntigravityOAuthStore)> {
    #[cfg(target_os = "macos")]
    {
        if !allow_keychain {
            return None;
        }
        let output = Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                "gemini",
                "-a",
                "antigravity",
                "-w",
            ])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8(output.stdout).ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        Some((
            parse_antigravity_oauth_value(&raw),
            AntigravityOAuthStore::None,
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = allow_keychain;
        for user_attr in ["username", "user"] {
            let Ok(output) = Command::new("secret-tool")
                .args(["lookup", "service", "gemini", user_attr, "antigravity"])
                .stdin(Stdio::null())
                .output()
            else {
                return None;
            };
            if output.status.success() {
                if let Ok(raw) = String::from_utf8(output.stdout) {
                    if !raw.trim().is_empty() {
                        return Some((
                            parse_antigravity_oauth_value(&raw),
                            AntigravityOAuthStore::None,
                        ));
                    }
                }
            }
        }
        None
    }
}

fn antigravity_oauth_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    [
        "antigravity-oauth-token",
        "oauth_creds.json",
        "credentials.json",
    ]
    .into_iter()
    .map(|filename| dir.join(filename))
    .collect()
}

fn antigravity_oauth_is_current(oauth: &Value, now: DateTime<Utc>) -> bool {
    antigravity_oauth_access_token(oauth).is_some()
        && !antigravity_oauth_expiry(oauth).is_some_and(|expires| expires <= now)
}

fn antigravity_oauth_can_refresh(oauth: &Value, has_env_client_id: bool) -> bool {
    let has_refresh = oauth
        .get("refresh_token")
        .or_else(|| oauth.get("refreshToken"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let has_client_id = has_env_client_id
        || oauth
            .get("client_id")
            .or_else(|| oauth.get("clientId"))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
    has_refresh && has_client_id
}

fn select_antigravity_oauth_candidate<T>(
    candidates: Vec<(Value, T)>,
    now: DateTime<Utc>,
    has_env_client_id: bool,
) -> Option<(Value, T)> {
    if let Some(index) = candidates
        .iter()
        .position(|(oauth, _)| antigravity_oauth_is_current(oauth, now))
    {
        return Some(candidates.into_iter().nth(index).unwrap());
    }
    if let Some(index) = candidates
        .iter()
        .position(|(oauth, _)| antigravity_oauth_can_refresh(oauth, has_env_client_id))
    {
        return Some(candidates.into_iter().nth(index).unwrap());
    }
    candidates.into_iter().next()
}

fn read_antigravity_oauth_files(dirs: &[PathBuf]) -> Vec<(Value, AntigravityOAuthStore)> {
    let mut found = Vec::new();
    for dir in dirs {
        for candidate in antigravity_oauth_files_in_dir(dir) {
            if let Ok(raw) = fs::read_to_string(&candidate) {
                if !raw.trim().is_empty() {
                    found.push((
                        parse_antigravity_oauth_value(&raw),
                        AntigravityOAuthStore::File(candidate),
                    ));
                }
            }
        }
    }
    found
}

fn antigravity_oauth_credential(spec: &AccountSpec) -> Result<(Value, AntigravityOAuthStore)> {
    if let Some(name) = &spec.token_env {
        let raw = env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                anyhow!("configured Antigravity environment variable {name} is not set")
            })?;
        return Ok((
            parse_antigravity_oauth_value(&raw),
            AntigravityOAuthStore::None,
        ));
    }
    if let Some(reference) = spec.token_secret_ref.as_ref().or(spec.secret_ref.as_ref()) {
        let raw = resolve_secret_ref(reference)?;
        return Ok((
            parse_antigravity_oauth_value(&raw),
            AntigravityOAuthStore::from_secret_ref(reference),
        ));
    }

    let mut candidates = Vec::new();
    if let Some(dir) = &spec.config_dir {
        candidates.extend(read_antigravity_oauth_files(&[expand_home(dir)]));
    } else {
        let mut agy_dirs = Vec::new();
        if let Some(dir) = env::var_os("ANTIGRAVITY_APP_DATA_DIR") {
            let dir = PathBuf::from(dir);
            agy_dirs.push(if dir.is_absolute() {
                dir
            } else {
                expand_home(&dir)
            });
        }
        agy_dirs.push(home_dir().join(".gemini/antigravity-cli"));
        candidates.extend(read_antigravity_oauth_files(&agy_dirs));
        if let Some(found) = read_antigravity_keyring(spec.allow_keychain) {
            candidates.push(found);
        }
        candidates.extend(read_antigravity_oauth_files(&[home_dir().join(".gemini")]));
    }

    let has_env_client_id = env::var("ANTIGRAVITY_OAUTH_CLIENT_ID")
        .ok()
        .is_some_and(|value| !value.trim().is_empty());
    if let Some(selected) =
        select_antigravity_oauth_candidate(candidates, Utc::now(), has_env_client_id)
    {
        return Ok(selected);
    }
    if cfg!(target_os = "macos") && !spec.allow_keychain && spec.config_dir.is_none() {
        return Err(anyhow!(
            "no Antigravity OAuth token file found; set allowKeychain: true to read agy's macOS Keychain item, or configure configDir / tokenEnv / tokenSecretRef"
        ));
    }
    Err(anyhow!(
        "no Antigravity OAuth credential found (checked ~/.gemini/antigravity-cli/antigravity-oauth-token, ~/.gemini/oauth_creds.json, and system keyring via secret-tool)"
    ))
}

fn antigravity_cloudcode_headers(token: &str) -> Result<HeaderMap> {
    let mut headers = bearer_headers(token)?;
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(ANTIGRAVITY_CLOUDCODE_USER_AGENT),
    );
    Ok(headers)
}

fn collect_antigravity_cloudcode_with(
    oauth: &Value,
    store: &AntigravityOAuthStore,
    mut post: impl FnMut(&str, Value, HeaderMap) -> Result<Value>,
    refresh: impl FnOnce(&Value) -> Result<Value>,
) -> Result<CollectedCapacity> {
    let now = Utc::now();
    let expired = antigravity_oauth_expiry(oauth).is_some_and(|expires| expires <= now);
    let has_refresh = oauth
        .get("refresh_token")
        .or_else(|| oauth.get("refreshToken"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let oauth = if expired && has_refresh {
        let refreshed = refresh(oauth)?;
        if let Err(error) = store.save(&refreshed) {
            eprintln!("herdr: failed to persist refreshed Antigravity OAuth: {error:#}");
        }
        refreshed
    } else {
        oauth.clone()
    };
    if antigravity_oauth_expiry(&oauth).is_some_and(|expires| expires <= Utc::now()) {
        return Err(anyhow!(
            "Google OAuth access token expired; re-authenticate in Antigravity or Gemini CLI"
        ));
    }
    let token = antigravity_oauth_access_token(&oauth)
        .ok_or_else(|| anyhow!("Google OAuth credential is missing access_token"))?;
    let headers = antigravity_cloudcode_headers(token)?;
    let redact = |error: anyhow::Error| redact_secret_error(error, &[token]);

    let mut summary_error = None;
    let mut summary = None;
    for base in [
        ANTIGRAVITY_DAILY_CLOUDCODE_BASE,
        ANTIGRAVITY_PROD_CLOUDCODE_BASE,
    ] {
        let url = format!("{base}/v1internal:retrieveUserQuotaSummary");
        match post(&url, json!({}), headers.clone()) {
            Ok(payload) => {
                if let Ok(collected) = parse_antigravity_quota_summary(&payload) {
                    summary = Some(collected);
                    break;
                }
            }
            Err(error) => {
                summary_error = Some(redact(error));
            }
        }
    }

    let load_url = format!("{ANTIGRAVITY_PROD_CLOUDCODE_BASE}/v1internal:loadCodeAssist");
    let load_body = json!({
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI"
        }
    });
    let (project_id, tier_label) = match post(&load_url, load_body, headers.clone()) {
        Ok(payload) => {
            let project = payload
                .get("cloudaicompanionProject")
                .and_then(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("id").and_then(Value::as_str))
                })
                .map(str::to_string);
            let tier = payload
                .pointer("/paidTier/name")
                .or_else(|| payload.pointer("/currentTier/name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            (project, tier)
        }
        Err(_) => (None, String::new()),
    };

    let quota_url = format!("{ANTIGRAVITY_PROD_CLOUDCODE_BASE}/v1internal:retrieveUserQuota");
    let quota_body = match project_id {
        Some(project) if !project.is_empty() => json!({ "project": project }),
        _ => json!({}),
    };
    let models = post(&quota_url, quota_body, headers)
        .map_err(redact)
        .and_then(|payload| parse_antigravity_cloudcode_quota(&payload, tier_label.clone()));
    match (summary, models) {
        (Some(summary), Ok(models)) => Ok(combine_antigravity_summary_and_gemini(summary, models)),
        (Some(mut summary), Err(_)) => {
            if summary.credential_label.is_empty() {
                summary.credential_label = tier_label;
            }
            Ok(summary)
        }
        (None, Ok(models)) => Ok(models.into_collected()),
        (None, Err(error)) => Err(summary_error.unwrap_or(error)),
    }
}

fn collect_antigravity_oauth(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let (oauth, store) = antigravity_oauth_credential(spec)?;
    collect_antigravity_cloudcode_with(&oauth, &store, post_json, |value| {
        refresh_antigravity_oauth_with(value, |name| env::var(name).ok(), post_form_json)
    })
}

fn collect_antigravity(spec: &AccountSpec) -> Result<CollectedCapacity> {
    let source = spec.source.to_ascii_lowercase();
    if spec.auth_type.eq_ignore_ascii_case("api") || source == "api" {
        return Ok(CollectedCapacity::limits(unknown_balance(
            "Google AI Studio exposes no prepaid balance endpoint for ordinary API keys",
        )));
    }
    let has_explicit_oauth =
        spec.token_env.is_some() || spec.token_secret_ref.is_some() || spec.secret_ref.is_some();
    match source.as_str() {
        "local" | "antigravity" | "ide" | "app" => collect_antigravity_local(spec),
        "oauth" | "cloudcode" | "gemini-cli" | "agy" => collect_antigravity_oauth(spec),
        _ if has_explicit_oauth => collect_antigravity_oauth(spec),
        _ => match collect_antigravity_oauth(spec) {
            Ok(collected) => Ok(collected),
            Err(oauth_error) => match collect_antigravity_local(spec) {
                Ok(collected) => Ok(collected),
                Err(local_error) => {
                    Err(anyhow!("{oauth_error:#}; local fallback: {local_error:#}"))
                }
            },
        },
    }
}

fn money_limit(name: &str, remaining: f64, total: Option<f64>) -> CapacityLimit {
    CapacityLimit {
        name: name.into(),
        kind: "balance".into(),
        unit: "usd".into(),
        remaining: Some(remaining),
        total,
        remaining_percent: None,
        resets_at: None,
        status: LimitStatus::Ok,
        detail: String::new(),
    }
}

fn parse_amp_decimal(value: &str) -> Option<f64> {
    let mut parts = value.split('.');
    let integer = parts.next()?;
    let fraction = parts.next();
    if parts.next().is_some()
        || fraction
            .is_some_and(|value| value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let groups: Vec<_> = integer.split(',').collect();
    let valid_integer = if groups.len() == 1 {
        !integer.is_empty() && integer.bytes().all(|c| c.is_ascii_digit())
    } else {
        (1..=3).contains(&groups[0].len())
            && groups[0].bytes().all(|c| c.is_ascii_digit())
            && groups[1..]
                .iter()
                .all(|group| group.len() == 3 && group.bytes().all(|c| c.is_ascii_digit()))
    };
    if !valid_integer {
        return None;
    }
    let value: f64 = value.replace(',', "").parse().ok()?;
    value.is_finite().then_some(value)
}

fn parse_amp_percent(value: &str) -> Option<f64> {
    parse_amp_decimal(value).filter(|value| *value <= 100.0)
}

/// A balance written `$1.96`, or `-$0.01` once it is overdrawn.
fn amp_balance_limit(name: &str, balance: &str) -> Option<CapacityLimit> {
    if let Some(overdrawn) = balance.strip_prefix("-$") {
        let mut limit = amp_money_limit(name, overdrawn, None)?;
        limit.remaining = limit.remaining.map(|value| -value);
        return Some(limit);
    }
    amp_money_limit(name, balance.strip_prefix('$')?, None)
}

fn amp_money_limit(name: &str, remaining: &str, total: Option<&str>) -> Option<CapacityLimit> {
    let total = match total {
        Some(value) => Some(parse_amp_decimal(value)?),
        None => None,
    };
    let remaining = parse_amp_decimal(remaining)?;
    let mut limit = money_limit(name, remaining, total);
    limit.remaining_percent = total
        .filter(|total| *total > 0.0)
        .map(|total| clamp_percent(remaining / total * 100.0));
    Some(limit)
}

/// The exact contracted `amp usage --details` advisory line. Lines are
/// trimmed before this comparison (see `parse_amp_usage_at`'s per-line
/// `str::trim`), so this only needs to match the trimmed contract text
/// itself, not a prefix: an unrecognized `# Run ...` line must still count
/// as unrecognized output rather than being silently swallowed as metadata.
const AMP_USAGE_DETAILS_ADVICE: &str = "# Run `amp usage --details` for more detailed information.";

fn amp_metadata_line(line: &str) -> bool {
    line.is_empty()
        || line == AMP_USAGE_DETAILS_ADVICE
        || [
            "Signed in",
            "Logged in as ",
            "Account: ",
            "Learn more:",
            "Manage billing:",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || line.starts_with("https://")
        || line.starts_with("http://")
        || amp_provider_subscription_line(line)
        || line
            .strip_prefix("**All-time orbs started:** ")
            .is_some_and(|count| !count.is_empty() && count.bytes().all(|c| c.is_ascii_digit()))
}

/// `**Claude Subscription "Name":** …`: a subscription of the user's own that
/// Amp routes models through. Amp does not bill it, and it has its own card,
/// so it is informational here. Distinct from Amp's own plan line,
/// `**Amp Megawatt Subscription:** …`, which carries no quoted name, and from
/// explicit `**Workspace …:**` lines, which always take precedence.
fn amp_provider_subscription_line(line: &str) -> bool {
    line.strip_prefix("**")
        .filter(|rest| !rest.starts_with("Workspace "))
        .and_then(|rest| rest.split_once(":** "))
        .and_then(|(label, _)| label.split_once(" Subscription \""))
        .is_some_and(|(provider, name)| {
            valid_amp_name(provider) && name.strip_suffix('"').is_some_and(valid_amp_name)
        })
}

/// Parses an explicit `Workspace <name>: <amount> remaining…` or
/// `**Workspace <name>:** <amount> remaining…` line.
/// For the plain form, evaluates each `: ` separator from left to right against
/// the full balance grammar (amount, ` remaining`, and optional advice suffix)
/// so colons or currency-like tokens inside the workspace name (such as
/// `Budget: -$10 tier`) are preserved while later dollar amounts in trailing
/// advice cannot replace the workspace balance.
fn parse_amp_workspace_line(line: &str) -> Option<CapacityLimit> {
    let parse_candidate = |name: &str, value: &str| {
        let (remaining, suffix) = value.split_once(" remaining")?;
        if !valid_amp_name(name) || !valid_amp_advice_suffix(suffix) {
            return None;
        }
        amp_balance_limit(&format!("Workspace {name}"), remaining)
    };
    if let Some(rest) = line.strip_prefix("**Workspace ") {
        let (name, value) = rest.split_once(":** ")?;
        return parse_candidate(name, value);
    }
    let rest = line.strip_prefix("Workspace ")?;
    rest.match_indices(": ")
        .find_map(|(index, _)| parse_candidate(&rest[..index], &rest[index + 2..]))
}

/// The heading of Amp's pricing explanation. Only the `- ` bullets that follow
/// it are skipped, so a bullet anywhere else is still unrecognized output.
const AMP_CHARGING_HEADING: &str = "## How Usage Is Charged";

/// Conclusive signed-out/authentication markers only. "run amp login" alone is
/// deliberately excluded: Amp CLI also surfaces it as account-switching advice
/// while already signed in (see `signed_in_amp_usage_can_include_login_advice`),
/// so it cannot be treated as unconditional proof of a signed-out session.
/// Routed external provider rows (`**<Provider> Subscription "<name>":** …`)
/// are excluded so an external provider's auth status is not mistaken for an
/// Amp CLI login failure.
fn amp_signed_out_line(line: &str) -> bool {
    if amp_provider_subscription_line(line) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    [
        "not signed in",
        "not logged in",
        "sign in to amp",
        "authentication required",
        "authentication failed",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn valid_amp_advice_suffix(suffix: &str) -> bool {
    suffix.is_empty()
        || ((suffix.starts_with(" (") || suffix.starts_with(" - "))
            && (suffix.contains("https://") || suffix.contains("http://")))
}

fn valid_amp_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_control)
}

/// A generic, non-sensitive notice shown when Amp usage output contained text
/// the parser did not understand. Never derived from the raw output, so it is
/// safe to render and to persist in cache/probe JSON.
const AMP_PARTIAL_WARNING: &str =
    "Amp usage output included lines that were not understood; some balances may be missing.";

/// The exact, conclusive Amp signed-out/authentication error message. Shared
/// between `parse_amp_usage_at` (which raises it) and `collect_account`
/// (which recognizes it to suppress stale-cache fallback for this provider),
/// so the two stay in sync without brittle substring matching.
const AMP_SIGNED_OUT_ERROR: &str = "Amp CLI is signed out";

#[derive(Debug)]
struct AmpUsage {
    limits: Vec<CapacityLimit>,
    warning: Option<String>,
}

/// Parses the two usage-lane percentages and the days-until-renewal
/// countdown from the text following "**<plan> Subscription:** " (or
/// "Subscription <plan>: "). Handles both the older plain `X% other usage
/// and Y% orb usage remaining - resets upon renewal in N days` line and the
/// current `agent usage $A of $B remaining (X%), orb usage Ch of Dh <name>
/// orb hours remaining (Y%) - period ..., ends in N days` line. The
/// absolute dollar/hour amounts in the current form are intentionally
/// discarded: this line has only ever surfaced a percent-of-entitlement
/// value, so dropping the new absolute figures keeps the existing
/// percent-only `CapacityLimit` representation rather than half-adopting
/// units the rest of this branch doesn't model.
fn parse_amp_subscription_percentages(rest: &str) -> Option<(f64, f64, i64)> {
    let (other, orb, days) = if let Some((other, rest)) = rest.split_once("% other usage and ") {
        let (orb, days) = rest.split_once("% orb usage remaining - resets upon renewal in ")?;
        (other, orb, days)
    } else {
        let rest = rest.strip_prefix("agent usage $")?;
        let (_, rest) = rest.split_once(" of $")?;
        let (_, rest) = rest.split_once(" remaining (")?;
        let (other, rest) = rest.split_once("%), orb usage ")?;
        let (_, rest) = rest.split_once("h of ")?;
        let (_, rest) = rest.split_once("h ")?;
        let (_, rest) = rest.split_once(" orb hours remaining (")?;
        let (orb, rest) = rest.split_once("%) - period ")?;
        let (_, days) = rest.split_once(", ends in ")?;
        (other, orb, days)
    };
    let days = days
        .strip_suffix(" days")
        .or_else(|| days.strip_suffix(" day"))?;
    let (Some(other), Some(orb), Some(days)) = (
        parse_amp_percent(other),
        parse_amp_percent(orb),
        days.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| days.parse::<i64>().ok())
            .flatten(),
    ) else {
        return None;
    };
    Some((other, orb, days))
}

fn parse_amp_usage_at(output: &str, now: DateTime<Utc>) -> Result<AmpUsage> {
    let mut limits = Vec::new();
    let mut contract_lines = 0;
    let mut parsed_lines = 0;
    let mut signed_out = false;
    let mut in_charging_section = false;
    for line in output.lines().map(str::trim) {
        if line == AMP_CHARGING_HEADING {
            in_charging_section = true;
            continue;
        }
        if in_charging_section {
            if line.is_empty() || line.starts_with("- ") {
                continue;
            }
            in_charging_section = false;
        }
        // Checked before metadata classification: a conclusive signed-out or
        // authentication-failure marker must win even on a line that also
        // matches a metadata prefix like "Logged in as ", so metadata
        // classification can never suppress it. Informational sections (such
        // as the pricing bullets under `## How Usage Is Charged`) and routed
        // external provider rows are skipped before signed-out detection so
        // explanatory or external-provider text cannot mark Amp signed out.
        if amp_signed_out_line(line) {
            signed_out = true;
            continue;
        }
        if amp_metadata_line(line) {
            continue;
        }
        contract_lines += 1;
        if let Some(rest) = line.strip_prefix("Amp Free: $") {
            let Some((remaining, rest)) = rest.split_once("/$") else {
                continue;
            };
            let Some((total, detail)) = rest.split_once(" remaining (replenishes +$") else {
                continue;
            };
            let Some(rate) = detail.strip_suffix("/hour)") else {
                continue;
            };
            let Some(mut limit) = amp_money_limit("Amp Free", remaining, Some(total)) else {
                continue;
            };
            let Some(rate) = parse_amp_decimal(rate) else {
                continue;
            };
            limit.detail = format!("replenishes ${rate:.2}/hour");
            limits.push(limit);
            parsed_lines += 1;
            continue;
        }
        if let Some(percent) = line
            .strip_prefix("Amp Free: ")
            .and_then(|value| value.strip_suffix("% remaining today (resets daily)"))
            .and_then(parse_amp_percent)
        {
            limits.push(CapacityLimit {
                name: "Amp Free".into(),
                kind: "quota".into(),
                unit: "percent".into(),
                remaining: None,
                total: None,
                remaining_percent: Some(percent),
                resets_at: None,
                status: LimitStatus::Ok,
                detail: "resets daily".into(),
            });
            parsed_lines += 1;
            continue;
        }
        if line.starts_with("Workspace ") || line.starts_with("**Workspace ") {
            if let Some(limit) = parse_amp_workspace_line(line) {
                limits.push(limit);
                parsed_lines += 1;
            }
            continue;
        }
        let subscription_line = line
            .strip_prefix("Subscription ")
            .and_then(|rest| rest.split_once(": "))
            .or_else(|| {
                line.strip_prefix("**")
                    .and_then(|rest| rest.split_once(" Subscription:** "))
            });
        if let Some((plan, rest)) = subscription_line {
            if !valid_amp_name(plan) {
                continue;
            }
            let Some((other, orb, days)) = parse_amp_subscription_percentages(rest) else {
                continue;
            };
            let Some(reset) =
                Duration::try_days(days).and_then(|days| now.checked_add_signed(days))
            else {
                continue;
            };
            let day_unit = if days == 1 { "day" } else { "days" };
            for (lane, percent, detail) in [
                (
                    "other",
                    other,
                    format!("renewal reported in {days} {day_unit}"),
                ),
                ("orb", orb, String::new()),
            ] {
                limits.push(CapacityLimit {
                    name: format!("{plan} · {lane}"),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(percent),
                    resets_at: Some(reset),
                    status: LimitStatus::Ok,
                    detail,
                });
            }
            parsed_lines += 1;
            continue;
        }
        if let Some((remaining, suffix)) = line
            .strip_prefix("Individual credits: ")
            .or_else(|| line.strip_prefix("**Individual credits:** "))
            .and_then(|value| value.split_once(" remaining"))
        {
            if valid_amp_advice_suffix(suffix) {
                if let Some(limit) = amp_balance_limit("Individual credits", remaining) {
                    limits.push(limit);
                    parsed_lines += 1;
                }
            }
            continue;
        }
    }
    if signed_out {
        return Err(anyhow!(AMP_SIGNED_OUT_ERROR));
    }
    if limits.is_empty() {
        return Err(anyhow!(
            "Amp usage output did not match text contract v{AMP_USAGE_TEXT_VERSION}"
        ));
    }
    let warning = (parsed_lines != contract_lines).then(|| AMP_PARTIAL_WARNING.to_string());
    Ok(AmpUsage { limits, warning })
}

#[cfg(unix)]
fn read_pipe(
    mut pipe: impl Read + AsRawFd + Send + 'static,
    child_exited: Arc<AtomicBool>,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
    if flags == -1
        || unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let mut chunk = [0_u8; 8192];
        let result = loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break Ok(output),
                Ok(read) => output.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if child_exited.load(Ordering::Acquire) {
                        break Ok(output);
                    }
                    thread::sleep(StdDuration::from_millis(10));
                }
                Err(error) => break Err(error),
            }
        };
        let _ = sender.send(result);
    });
    Ok(receiver)
}

#[cfg(not(unix))]
fn read_pipe(
    mut pipe: impl Read + Send + 'static,
    _child_exited: Arc<()>,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let result = pipe.read_to_end(&mut output).map(|_| output);
        let _ = sender.send(result);
    });
    Ok(receiver)
}

fn command_diagnostic(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    truncate_text(&text.split_whitespace().collect::<Vec<_>>().join(" "), 300)
}

fn stop_running_command(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn command_stdout_with_timeout(
    program: &Path,
    args: &[String],
    timeout: StdDuration,
) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("start {}", program.display()))?;
    #[cfg(unix)]
    let child_exited = Arc::new(AtomicBool::new(false));
    #[cfg(not(unix))]
    let child_exited = Arc::new(());
    let stdout = read_pipe(
        child.stdout.take().context("capture command stdout")?,
        Arc::clone(&child_exited),
    )?;
    let stderr = read_pipe(
        child.stderr.take().context("capture command stderr")?,
        Arc::clone(&child_exited),
    )?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("wait for command")? {
            break status;
        }
        if Instant::now() >= deadline {
            stop_running_command(&mut child);
            #[cfg(unix)]
            child_exited.store(true, Ordering::Release);
            return Err(anyhow!(
                "command timed out after {}s",
                timeout.as_secs_f64()
            ));
        }
        thread::sleep(StdDuration::from_millis(10));
    };
    #[cfg(unix)]
    child_exited.store(true, Ordering::Release);
    let receive = |reader: &Receiver<io::Result<Vec<u8>>>| {
        reader
            .recv_timeout(StdDuration::from_secs(1))
            .map_err(|_| anyhow!("command output collection timed out"))?
            .map_err(anyhow::Error::from)
    };
    let stdout = receive(&stdout)?;
    let stderr = receive(&stderr)?;
    if !status.success() {
        let diagnostic = command_diagnostic(&stderr);
        return if diagnostic.is_empty() {
            Err(anyhow!("command failed with status {status}"))
        } else {
            Err(anyhow!("command failed with status {status}: {diagnostic}"))
        };
    }
    Ok(stdout)
}

fn collect_amp(_spec: &AccountSpec) -> Result<CollectedCapacity> {
    let stdout =
        command_stdout_with_timeout(Path::new("amp"), &["usage".into()], AMP_USAGE_TIMEOUT)
            .context("run official amp usage command")?;
    let output = String::from_utf8(stdout).context("amp usage output is not UTF-8")?;
    let usage = parse_amp_usage_at(&output, Utc::now())?;
    Ok(CollectedCapacity {
        limits: usage.limits,
        credential_label: String::new(),
        capacity_scope: String::new(),
        warning: usage.warning.unwrap_or_default(),
    })
}

fn collect_limits(spec: &AccountSpec) -> Result<CollectedCapacity> {
    match spec.provider.as_str() {
        "amp" => collect_amp(spec),
        "anthropic" => collect_anthropic(spec).map(CollectedCapacity::limits),
        "antigravity" => collect_antigravity(spec),
        "commandcode" => collect_commandcode(spec),
        "openai" => collect_openai(spec).map(CollectedCapacity::limits),
        "openrouter" => collect_openrouter(spec),
        "ultramarine" => collect_ultramarine(spec),
        "zen" => collect_zen(spec),
        provider => Err(anyhow!("unknown provider: {provider}")),
    }
}

/// True only for the exact, conclusive Amp signed-out/authentication error on
/// an Amp account. Deliberately narrow (provider match plus an exact message
/// match against the single error `parse_amp_usage_at` raises for this case)
/// so transient Amp failures (timeout, command error, unrecognized text) and
/// every other provider keep the normal stale-cache fallback in
/// `collect_account`; only this conclusive case must never show stale limits,
/// per issue #8.
fn is_amp_signed_out_error(spec: &AccountSpec, error: &anyhow::Error) -> bool {
    spec.provider == "amp" && error.to_string() == AMP_SIGNED_OUT_ERROR
}

fn cache_path(spec: &AccountSpec) -> PathBuf {
    let digest = Sha256::digest(format!("{}\0{}", spec.provider, spec.account_id).as_bytes());
    state_dir().join(format!("account-{}.json", hex_lower(&digest[..16])))
}

fn collector_fingerprint(spec: &AccountSpec) -> String {
    let secret_fingerprint = |reference: Option<&SecretRef>| {
        reference
            .map(|reference| {
                format!(
                    "{}\0{}\0{}",
                    reference.kind, reference.service, reference.account
                )
            })
            .unwrap_or_default()
    };
    // For Claude Code accounts the credential location depends on the resolved
    // config dir (which may come from `CLAUDE_CONFIG_DIR`), not just
    // `spec.config_dir`. Fold that resolved dir into the fingerprint so the
    // cache entry invalidates when the account follows a different
    // `.claude-accounts/<name>` prefix.
    let config_dir_display = if spec.provider == "anthropic" && spec.secret_ref.is_none() {
        claude_config_dir(spec).display().to_string()
    } else {
        spec.config_dir
            .as_ref()
            .map(expand_home)
            .unwrap_or_default()
            .display()
            .to_string()
    };
    let material = format!(
        "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
        spec.provider,
        spec.auth_type,
        spec.source,
        config_dir_display,
        spec.allow_keychain,
        spec.codex_home
            .as_ref()
            .map(expand_home)
            .unwrap_or_default()
            .display(),
        spec.token_env.as_deref().unwrap_or_default(),
        spec.management_key_env.as_deref().unwrap_or_default(),
        spec.pi_auth_path
            .as_ref()
            .map(expand_home)
            .unwrap_or_default()
            .display(),
        secret_fingerprint(spec.secret_ref.as_ref()),
        secret_fingerprint(spec.token_secret_ref.as_ref()),
        secret_fingerprint(spec.management_secret_ref.as_ref())
    );
    hex_lower(&Sha256::digest(material.as_bytes()))
}

fn read_cached_from(spec: &AccountSpec, path: &Path) -> Option<CapacityAccount> {
    let account: CapacityAccount = serde_json::from_value(read_json(path)?).ok()?;
    (account.collector_fingerprint == collector_fingerprint(spec)
        && !predates_sign_out(path, account.fetched_at))
    .then_some(account)
}

const MAX_STALE_CACHE_AGE: Duration = Duration::hours(24);

fn stale_cache_is_usable(fetched_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let age = now.signed_duration_since(fetched_at);
    age >= Duration::zero() && age <= MAX_STALE_CACHE_AGE
}

fn stale_age_label(fetched_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = now.signed_duration_since(fetched_at).num_seconds().max(0);
    if seconds < 60 {
        "now".into()
    } else if seconds < 60 * 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / (60 * 60))
    }
}

/// Drop the cached quota of a signed-out account. A directory that refuses the
/// unlink can still let the file be emptied in place.
fn invalidate_cache(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => fs::write(path, []),
        _ => Ok(()),
    }
}

/// Prefix of the sign-out marker files that sit beside a cache entry.
fn marker_prefix(path: &Path) -> String {
    format!(
        "{}.signed-out.",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cache")
    )
}

/// Every sign-out marker beside the cache entry, with its time. The time is
/// part of the file name, so a marker whose content was never written still
/// counts. Names that do not parse as markers are skipped. `None` only when the
/// directory cannot be listed; a missing directory has no markers.
fn sign_out_markers(path: &Path) -> Option<Vec<(PathBuf, DateTime<Utc>)>> {
    let prefix = marker_prefix(path);
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut markers = Vec::new();
    for entry in entries {
        // A listing that fails partway may have hidden the newest marker.
        let entry = entry.ok()?;
        let name = entry.file_name();
        let nanos = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|rest| rest.split('-').next())
            .and_then(|nanos| nanos.parse::<i64>().ok());
        if let Some(nanos) = nanos {
            markers.push((entry.path(), DateTime::from_timestamp_nanos(nanos)));
        }
    }
    Some(markers)
}

/// Record that an account was found signed out. Every sign-out creates a marker
/// file of its own and never replaces another, so a delayed write cannot move
/// the sign-out time backwards. Markers older than this one are dropped. The time is the file name; the
/// file stays empty.
fn mark_signed_out(path: &Path) -> io::Result<()> {
    mark_signed_out_at(path, Utc::now())
}

fn mark_signed_out_at(path: &Path, at: DateTime<Utc>) -> io::Result<()> {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let marker = path.with_file_name(format!(
        "{}{:020}-{}-{}",
        marker_prefix(path),
        at.timestamp_nanos_opt().unwrap_or(0),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)?;
    for (older, marked_at) in sign_out_markers(path).unwrap_or_default() {
        if marked_at < at {
            let _ = fs::remove_file(older);
        }
    }
    Ok(())
}

/// Whether a collection that started at `started` is older than the account's
/// latest sign-out, so its quota must not be cached or reused. Markers that
/// cannot be read count as a sign-out the collection may predate.
fn predates_sign_out(path: &Path, started: DateTime<Utc>) -> bool {
    let Some(markers) = sign_out_markers(path) else {
        return true;
    };
    markers
        .into_iter()
        .map(|(_, at)| at)
        .max()
        .is_some_and(|signed_out_at| started <= signed_out_at)
}

fn collect_account(spec: &AccountSpec, refresh_seconds: i64, force: bool) -> CapacityAccount {
    let path = cache_path(spec);
    collect_account_with(spec, &path, refresh_seconds, force, collect_limits)
}

fn collect_account_with(
    spec: &AccountSpec,
    path: &Path,
    refresh_seconds: i64,
    force: bool,
    collect: impl FnOnce(&AccountSpec) -> Result<CollectedCapacity>,
) -> CapacityAccount {
    let read = || {
        read_cached_from(spec, path).map(|mut account| {
            account.provider.clone_from(&spec.provider);
            account.account_id.clone_from(&spec.account_id);
            account.label.clone_from(&spec.label);
            account.auth_type.clone_from(&spec.auth_type);
            account
        })
    };
    let is_fresh = |account: &CapacityAccount| {
        !force && (Utc::now() - account.fetched_at).num_seconds() < refresh_seconds
    };
    if let Some(fresh) = read().filter(is_fresh) {
        return fresh;
    }
    let started = Utc::now();
    match collect(spec) {
        Ok(collected) => {
            let account = CapacityAccount {
                provider: spec.provider.clone(),
                account_id: spec.account_id.clone(),
                label: spec.label.clone(),
                auth_type: spec.auth_type.clone(),
                credential_label: collected.credential_label,
                capacity_scope: collected.capacity_scope,
                limits: collected.limits,
                fetched_at: started,
                error: String::new(),
                warning: collected.warning,
                collector_fingerprint: collector_fingerprint(spec),
            };
            if !predates_sign_out(path, started) {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let temporary = path.with_extension("json.tmp");
                if fs::write(&temporary, serde_json::to_vec(&account).unwrap_or_default()).is_ok() {
                    let _ = fs::rename(temporary, path);
                }
            }
            account
        }
        Err(error) => {
            // An unrecorded sign-out lets an older quota reappear later.
            let (marker_error, cache_error) = if error.is::<SignedOut>() {
                (mark_signed_out(path).err(), invalidate_cache(path).err())
            } else {
                (None, None)
            };
            // Read after collecting, so a sign-out seen meanwhile applies.
            let mut account = account_for_collection_error(spec, read(), error);
            account.warning = match (marker_error, cache_error) {
                (Some(marker), Some(cache)) => format!(
                    "sign-out could not be recorded ({marker}); an older quota may reappear; failed to clear cached quota: {cache}"
                ),
                (Some(marker), None) => format!(
                    "sign-out could not be recorded ({marker}); an older quota may reappear"
                ),
                (None, Some(cache)) => format!("failed to clear cached quota: {cache}"),
                (None, None) => account.warning,
            };
            account
        }
    }
}

/// Turns a `collect_limits` failure into the account to report: either the
/// previous cached value marked stale, or a fresh unavailable placeholder.
///
/// A conclusive Amp signed-out/authentication result must never fall back to
/// a previously cached successful value: per issue #8, that case is
/// unavailable, not stale. Every other error (transient Amp failures, and
/// all other providers) keeps the normal stale-cache fallback.
fn account_for_collection_error(
    spec: &AccountSpec,
    cached: Option<CapacityAccount>,
    error: anyhow::Error,
) -> CapacityAccount {
    if let Some(signed_out) = error.downcast_ref::<SignedOut>() {
        let mut account = unavailable_account(spec, signed_out.hint.clone());
        account.limits[0].status = LimitStatus::SignedOut;
        account.error.clear();
        account.collector_fingerprint = collector_fingerprint(spec);
        return account;
    }
    let usable_cache = if is_amp_signed_out_error(spec, &error) {
        None
    } else {
        cached.filter(|account| stale_cache_is_usable(account.fetched_at, Utc::now()))
    };
    if let Some(mut cached) = usable_cache {
        cached.error = format!("{error:#}");
        for limit in &mut cached.limits {
            limit.status = LimitStatus::Stale;
        }
        cached
    } else {
        let detail = format!("{error:#}");
        CapacityAccount {
            provider: spec.provider.clone(),
            account_id: spec.account_id.clone(),
            label: spec.label.clone(),
            auth_type: spec.auth_type.clone(),
            credential_label: String::new(),
            capacity_scope: String::new(),
            limits: vec![CapacityLimit {
                name: "capacity".into(),
                kind: "quota".into(),
                unit: "percent".into(),
                remaining: None,
                total: None,
                remaining_percent: None,
                resets_at: None,
                status: LimitStatus::Unavailable,
                detail: detail.clone(),
            }],
            fetched_at: Utc::now(),
            error: detail,
            warning: String::new(),
            collector_fingerprint: collector_fingerprint(spec),
        }
    }
}

fn collect_with_bounded_parallelism<T, R>(
    items: &[T],
    maximum_workers: usize,
    collect: impl Fn(&T) -> R + Send + Sync,
) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    if items.is_empty() {
        return Vec::new();
    }

    let workers = maximum_workers.max(1).min(items.len());
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..workers {
            let sender = sender.clone();
            let next = &next;
            let collect = &collect;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if index >= items.len() {
                    break;
                }
                // The receiver is drained below before the scoped workers are joined, so
                // a slow account cannot prevent a completed account from being recorded.
                sender
                    .send((index, collect(&items[index])))
                    .expect("collection receiver remains available");
            });
        }
        drop(sender);

        let mut results = (0..items.len()).map(|_| None).collect::<Vec<Option<R>>>();
        for (index, result) in receiver {
            results[index] = Some(result);
        }
        results
            .into_iter()
            .map(|result| result.expect("every collection worker returns one result"))
            .collect()
    })
}

fn collect_all(config: &Config, force: bool) -> Result<Vec<CapacityAccount>> {
    let refresh = config
        .refresh_seconds
        .unwrap_or(DEFAULT_REFRESH_SECONDS)
        .max(60);
    let (specs, mut accounts) = configured_accounts(config);
    accounts.extend(collect_with_bounded_parallelism(
        &specs,
        MAX_CONCURRENT_COLLECTORS,
        |spec| collect_account(spec, refresh, force),
    ));
    Ok(accounts)
}

fn provider_name(provider: &str) -> &'static str {
    match provider {
        "amp" => "AMP",
        "anthropic" => "CLAUDE",
        "antigravity" => "GOOGLE ANTIGRAVITY",
        "commandcode" => "COMMAND CODE",
        "openai" => "CHATGPT / OPENAI",
        "openrouter" => "OPENROUTER",
        "ultramarine" => "ULTRAMARINE",
        "zen" => "OPENCODE ZEN",
        _ => "CONFIG",
    }
}

fn provider_color(provider: &str) -> &'static str {
    match provider {
        "amp" => "\x1b[38;5;141m",
        "anthropic" => "\x1b[38;5;173m",
        "antigravity" => "\x1b[38;5;39m",
        "commandcode" => "\x1b[38;5;111m",
        "openai" => "\x1b[38;5;37m",
        "openrouter" => "\x1b[38;5;75m",
        "ultramarine" => "\x1b[38;5;63m",
        "zen" => "\x1b[38;5;110m",
        _ => "",
    }
}

fn render_bar(percent: f64, width: usize, warning: f64, critical: f64) -> String {
    let percent = clamp_percent(percent);
    let filled = (percent / 100.0 * width as f64).round() as usize;
    let color = if percent < critical {
        "\x1b[31m"
    } else if percent < warning {
        "\x1b[33m"
    } else {
        "\x1b[32m"
    };
    format!(
        "{color}{}\x1b[2m{}\x1b[0m",
        "█".repeat(filled),
        "░".repeat(width - filled)
    )
}

fn format_reset(reset: Option<DateTime<Utc>>) -> String {
    let Some(seconds) = reset
        .map(|time| (time - Utc::now()).num_seconds())
        .filter(|value| *value > 0)
    else {
        return String::new();
    };
    let minutes = seconds / 60;
    let days = minutes / 1440;
    let hours = (minutes % 1440) / 60;
    let minutes = minutes % 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// `$1.96`, or `-$0.01` for an overdrawn balance.
fn usd(value: f64) -> String {
    if value.is_sign_negative() {
        format!("-${:.2}", -value)
    } else {
        format!("${value:.2}")
    }
}

fn limit_summary(limit: &CapacityLimit) -> String {
    if limit.kind == "unlimited" {
        return if limit.status == LimitStatus::Stale {
            "unlimited ~".into()
        } else {
            "unlimited".into()
        };
    }
    match limit.status {
        LimitStatus::Unavailable => "unavailable ⚠".into(),
        LimitStatus::SignedOut => "signed out".into(),
        LimitStatus::Unknown => "unknown".into(),
        _ if limit.unit == "usd" && limit.remaining.is_some() => usd(limit.remaining.unwrap()),
        _ if limit.remaining_percent.is_some() => {
            format!("{}%", limit.remaining_percent.unwrap().round())
        }
        _ => "unknown".into(),
    }
}

fn truncate_text(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.into();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let mut used = 0;
    let mut result = String::new();
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + character_width > width - 1 {
            break;
        }
        result.push(character);
        used += character_width;
    }
    result.push('…');
    result
}

fn pad_text(text: &str, width: usize) -> String {
    let text = truncate_text(text, width);
    let padding = width.saturating_sub(UnicodeWidthStr::width(text.as_str()));
    format!("{text}{}", " ".repeat(padding))
}

const DEFAULT_LIMIT_LABEL_WIDTH: usize = 12;

fn is_bar_quota_limit(limit: &CapacityLimit) -> bool {
    !matches!(
        limit.status,
        LimitStatus::Unknown | LimitStatus::Unavailable
    ) && limit.kind != "unlimited"
        && !(limit.unit == "usd" && limit.remaining.is_some())
        && limit.remaining_percent.is_some()
}

fn antigravity_label_width(limits: &[CapacityLimit], inner_width: usize) -> usize {
    let bar_limits = limits.iter().filter(|limit| is_bar_quota_limit(limit));
    let longest_name = bar_limits
        .clone()
        .map(|limit| UnicodeWidthStr::width(limit.name.as_str()))
        .max()
        .unwrap_or(DEFAULT_LIMIT_LABEL_WIDTH);
    let desired = longest_name.max(DEFAULT_LIMIT_LABEL_WIDTH);
    let max_overhead = bar_limits
        .map(|limit| {
            let stale = if limit.status == LimitStatus::Stale {
                2
            } else {
                0
            };
            let reset = format_reset(limit.resets_at);
            let reset_width = if reset.is_empty() {
                0
            } else {
                UnicodeWidthStr::width(reset.as_str()) + 4
            };
            10 + stale + reset_width
        })
        .max()
        .unwrap_or(10);
    let available = inner_width.saturating_sub(max_overhead).max(1);
    desired.min(available)
}

fn render_limit(limit: &CapacityLimit, config: &Config, compact: bool, width: usize) -> String {
    render_limit_with_label_width(limit, config, compact, width, DEFAULT_LIMIT_LABEL_WIDTH)
}

fn render_limit_with_label_width(
    limit: &CapacityLimit,
    config: &Config,
    compact: bool,
    width: usize,
    label_width: usize,
) -> String {
    let stale = if limit.status == LimitStatus::Stale {
        " ~"
    } else {
        ""
    };
    if limit.kind == "unlimited" {
        let summary = limit_summary(limit);
        let name_width = width.saturating_sub(summary.chars().count() + 1).max(1);
        return format!("{} {summary}", pad_text(&limit.name, name_width));
    }
    if matches!(
        limit.status,
        LimitStatus::Unknown | LimitStatus::Unavailable | LimitStatus::SignedOut
    ) {
        let summary = limit_summary(limit);
        let name_width = width.saturating_sub(summary.chars().count() + 1).max(1);
        return format!("{} {summary}", pad_text(&limit.name, name_width));
    }
    if limit.unit == "usd" && limit.remaining.is_some() {
        return render_money_limit(limit, config, compact, true, width);
    }
    let Some(percent) = limit.remaining_percent else {
        let name = truncate_text(&limit.name, width.saturating_sub(8).max(1));
        return format!("{name} unknown");
    };
    if compact {
        let summary = format!("{:>3}%{stale}", percent.round());
        let name = truncate_text(
            &limit.name,
            width.saturating_sub(summary.chars().count() + 1).max(1),
        );
        return format!("{name} {summary}");
    }
    let reset = format_reset(limit.resets_at);
    let reset = if reset.is_empty() {
        String::new()
    } else {
        format!("  ↻ {reset}")
    };
    let reset_width = UnicodeWidthStr::width(reset.as_str());
    let max_label_width = width
        .saturating_sub(1 + 4 + 5 + stale.len() + reset_width)
        .max(1);
    let label_width = label_width.min(max_label_width);
    let fixed_width = label_width + 1 + 5 + stale.len() + reset_width;
    let bar_width = width.saturating_sub(fixed_width).max(4);
    format!(
        "{} {} {:>3}%{stale}{reset}",
        pad_text(&limit.name, label_width),
        render_bar(
            percent,
            bar_width,
            config.warning_percent.unwrap_or(20.0),
            config.critical_percent.unwrap_or(10.0)
        ),
        percent.round()
    )
}

fn render_money_limit(
    limit: &CapacityLimit,
    config: &Config,
    compact: bool,
    include_remaining: bool,
    width: usize,
) -> String {
    let remaining = limit.remaining.unwrap_or(0.0);
    let stale = if limit.status == LimitStatus::Stale {
        " ~"
    } else {
        ""
    };
    let total = limit.total.map(|total| format!("/${total:.2}"));
    let total = total.as_deref().unwrap_or_default();
    let suffix = if include_remaining && !compact {
        " remaining"
    } else {
        ""
    };
    let amount = usd(remaining);
    let summary = format!("{amount}{total}{suffix}{stale}");
    if UnicodeWidthStr::width(summary.as_str()) + 2 > width {
        return truncate_text(&summary, width);
    }
    let name_width = width.saturating_sub(summary.chars().count() + 1).max(1);
    if compact {
        return format!("{} {summary}", pad_text(&limit.name, name_width));
    }
    let color_value = limit.remaining_percent.unwrap_or(remaining);
    let (warning, critical) = if limit.total.is_some() {
        (
            config.warning_percent.unwrap_or(20.0),
            config.critical_percent.unwrap_or(10.0),
        )
    } else {
        (
            config.warning_usd.unwrap_or(10.0),
            config.critical_usd.unwrap_or(5.0),
        )
    };
    let color = if color_value < critical {
        "\x1b[31m"
    } else if color_value < warning {
        "\x1b[33m"
    } else {
        "\x1b[32m"
    };
    format!(
        "{} {color}{amount}\x1b[0m{total}{suffix}{stale}",
        pad_text(&limit.name, name_width)
    )
}

fn render_amp_limits(
    limits: &[CapacityLimit],
    config: &Config,
    compact: bool,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut index = 0;
    while index < limits.len() {
        let limit = &limits[index];
        let subscription = limit.name.strip_suffix(" · other").filter(|plan| {
            limits
                .get(index + 1)
                .is_some_and(|next| next.name == format!("{plan} · orb"))
        });
        if let Some(plan) = subscription {
            let reset = format_reset(limit.resets_at);
            let heading = if reset.is_empty() {
                plan.to_string()
            } else if compact {
                format!("{plan} · {reset}")
            } else {
                format!("{plan} [renewal in {reset}]")
            };
            lines.push(format!(
                "  \x1b[1m{}\x1b[0m",
                truncate_text(&heading, width.saturating_sub(2))
            ));
            let indent = if compact { "  " } else { "    " };
            for (lane, name) in [(&limits[index], "Other"), (&limits[index + 1], "Orbs")] {
                let mut lane = lane.clone();
                lane.name = name.into();
                lane.resets_at = None;
                lane.detail.clear();
                lines.push(format!(
                    "{indent}{}",
                    render_limit(&lane, config, compact, width.saturating_sub(indent.len()))
                ));
            }
            index += 2;
            continue;
        }

        let mut rendered = limit.clone();
        if rendered.name == "Individual credits" {
            rendered.name = "Available Credits".into();
        }
        let rendered_line = if rendered.name == "Available Credits" {
            render_money_limit(&rendered, config, compact, false, width.saturating_sub(2))
        } else {
            render_limit(&rendered, config, compact, width.saturating_sub(2))
        };
        lines.push(format!("  {rendered_line}"));
        if !compact && !rendered.detail.is_empty() {
            lines.push(format!(
                "  \x1b[2m{}\x1b[0m",
                truncate_text(&rendered.detail, width.saturating_sub(2))
            ));
        }
        index += 1;
    }
    lines
}

fn herdr_panes() -> Vec<Pane> {
    let Ok(output) = Command::new("herdr").args(["pane", "list"]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|value| serde_json::from_value(value.pointer("/result/panes")?.clone()).ok())
        .unwrap_or_default()
}

fn automatic_provider(agent: &str) -> Option<&'static str> {
    match agent {
        "claude" | "claude-code" => Some("anthropic"),
        "codex" => Some("openai"),
        "antigravity" | "agy" | "gemini" | "gemini-cli" => Some("antigravity"),
        "pi" => {
            let settings = read_json(home_dir().join(".pi/agent/settings.json"))?;
            match settings.get("defaultProvider").and_then(Value::as_str)? {
                "anthropic" => Some("anthropic"),
                "google" | "google-antigravity" | "google-gemini-cli" => Some("antigravity"),
                "openai" | "openai-codex" => Some("openai"),
                "openrouter" => Some("openrouter"),
                _ => None,
            }
        }
        // Amp routing is dynamic server-side state. Model branding is not
        // sufficient evidence of the user's billing account.
        _ => None,
    }
}

fn resolve_binding(
    pane: &Pane,
    config: &Config,
    accounts: &[CapacityAccount],
) -> Option<AgentBinding> {
    if let Some(binding) = config
        .bindings
        .iter()
        .find(|binding| !binding.pane_id.is_empty() && binding.pane_id == pane.pane_id)
    {
        return Some(binding.clone());
    }
    let by_agent: Vec<_> = config
        .bindings
        .iter()
        .filter(|binding| binding.pane_id.is_empty() && binding.agent == pane.agent)
        .collect();
    if by_agent.len() == 1 {
        return Some(by_agent[0].clone());
    }
    let provider = automatic_provider(&pane.agent)?;
    let candidates: Vec<_> = accounts
        .iter()
        .filter(|account| account.provider == provider)
        .collect();
    (candidates.len() == 1).then(|| AgentBinding {
        agent: pane.agent.clone(),
        provider: provider.into(),
        account_id: candidates[0].account_id.clone(),
        pane_id: pane.pane_id.clone(),
        model: String::new(),
    })
}

fn agent_name(agent: &str) -> &'static str {
    match agent {
        "claude" | "claude-code" => "Claude Code",
        "codex" => "Codex",
        "antigravity" | "agy" => "Antigravity",
        "gemini" | "gemini-cli" => "Gemini CLI",
        "pi" => "Pi",
        "amp" | "ampcode" => "Ampcode",
        _ => "",
    }
}

fn render_agents(config: &Config, accounts: &[CapacityAccount], width: usize) -> Vec<String> {
    let panes = herdr_panes();
    let mut lines = Vec::new();
    for pane in panes
        .iter()
        .filter(|pane| !agent_name(&pane.agent).is_empty())
    {
        if lines.is_empty() {
            lines.extend([
                "\x1b[1mAgents\x1b[0m".into(),
                format!(
                    "\x1b[2m{}\x1b[0m",
                    "─".repeat(width.saturating_sub(1).max(1))
                ),
            ]);
        }
        let label = if !pane.label.is_empty() {
            &pane.label
        } else if !pane.display_agent.is_empty() {
            &pane.display_agent
        } else {
            agent_name(&pane.agent)
        };
        lines.push(truncate_text(&format!("● {label}"), width));
        let Some(binding) = resolve_binding(pane, config, accounts) else {
            let reason = if matches!(pane.agent.as_str(), "amp" | "ampcode") {
                "dynamic route; configure a binding"
            } else {
                "account unresolved"
            };
            let detail = truncate_text(
                &format!("{} · {reason}", agent_name(&pane.agent)),
                width.saturating_sub(2),
            );
            lines.push(format!("  \x1b[2m{detail}\x1b[0m"));
            continue;
        };
        let Some(account) = accounts.iter().find(|account| {
            account.provider == binding.provider && account.account_id == binding.account_id
        }) else {
            let detail =
                truncate_text("configured account is unavailable", width.saturating_sub(2));
            lines.push(format!("  \x1b[2m{detail}\x1b[0m"));
            continue;
        };
        lines.push(truncate_text(
            &format!("  {} · {}", provider_name(&account.provider), account.label),
            width,
        ));
        if let Some(limit) = account.limits.first() {
            let summary = if limit.status == LimitStatus::SignedOut {
                limit_summary(limit)
            } else {
                format!("{} remaining", limit_summary(limit))
            };
            lines.push(truncate_text(&format!("  {summary}"), width));
        }
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// The sign-in hint of a signed-out account, which renders as one dimmed line.
fn signed_out_hint(account: &CapacityAccount) -> Option<&str> {
    match account.limits.as_slice() {
        [limit] if limit.status == LimitStatus::SignedOut => Some(&limit.detail),
        _ => None,
    }
}

/// Format a signed-out account as one dimmed line that fits within `width`:
/// include the sign-in hint whenever the full line fits (regardless of compact
/// mode), and otherwise preserve the `signed out` status in narrow panes by
/// truncating the label before the status.
fn render_signed_out_line(label: &str, hint: &str, width: usize) -> String {
    let status = "signed out";
    let text = if !hint.is_empty() {
        let with_hint = format!("{label} · {status} · {hint}");
        if UnicodeWidthStr::width(with_hint.as_str()) <= width {
            with_hint
        } else {
            format_signed_out_without_hint(label, status, width)
        }
    } else {
        format_signed_out_without_hint(label, status, width)
    };
    format!("\x1b[2m{text}\x1b[0m")
}

fn format_signed_out_without_hint(label: &str, status: &str, width: usize) -> String {
    let with_sep = format!("{label} · {status}");
    if UnicodeWidthStr::width(with_sep.as_str()) <= width {
        return with_sep;
    }
    let sep_suffix = format!(" · {status}");
    let sep_suffix_width = UnicodeWidthStr::width(sep_suffix.as_str());
    if width >= sep_suffix_width + 2 {
        let label_width = width - sep_suffix_width;
        return format!("{}{sep_suffix}", truncate_text(label, label_width));
    }
    let space_suffix = format!(" {status}");
    let space_suffix_width = UnicodeWidthStr::width(space_suffix.as_str());
    if width >= space_suffix_width + 2 {
        let label_width = width - space_suffix_width;
        return format!("{}{space_suffix}", truncate_text(label, label_width));
    }
    truncate_text(status, width)
}

fn render(config: &Config, accounts: &[CapacityAccount], compact: bool, width: usize) -> String {
    if width < 20 {
        let mut lines = vec![truncate_text("Capacity", width)];
        for account in accounts {
            if let Some(hint) = signed_out_hint(account) {
                lines.push(render_signed_out_line(&account.label, hint, width));
                continue;
            }
            let summary = account
                .limits
                .first()
                .map(limit_summary)
                .unwrap_or_else(|| "unknown".into());
            lines.push(truncate_text(
                &format!("{} {summary}", account.label),
                width,
            ));
        }
        if accounts.is_empty() {
            lines.push(truncate_text("No accounts", width));
        }
        return lines.join("\n");
    }
    let compact = compact || width < 36;
    let mut lines = vec![
        if compact {
            "\x1b[1mCapacity\x1b[0m".into()
        } else {
            "\x1b[1mModel Capacity\x1b[0m".into()
        },
        String::new(),
    ];
    for provider in [
        "invalid",
        "amp",
        "anthropic",
        "antigravity",
        "commandcode",
        "openai",
        "openrouter",
        "ultramarine",
        "zen",
    ] {
        let group: Vec<_> = accounts
            .iter()
            .filter(|account| account.provider == provider)
            .collect();
        if group.is_empty() {
            continue;
        }
        lines.push(format!(
            "{}\x1b[1m{}\x1b[0m",
            provider_color(provider),
            provider_name(provider)
        ));
        lines.push(format!(
            "\x1b[2m{}\x1b[0m",
            "─".repeat(width.saturating_sub(1).max(8))
        ));
        for account in group {
            if let Some(hint) = signed_out_hint(account) {
                lines.push(render_signed_out_line(&account.label, hint, width));
                if !compact && !account.warning.is_empty() {
                    lines.push(format!(
                        "  \x1b[33m{}\x1b[0m",
                        truncate_text(&account.warning, width.saturating_sub(2))
                    ));
                }
                lines.push(String::new());
                continue;
            }
            let stale_age = if account
                .limits
                .iter()
                .any(|limit| limit.status == LimitStatus::Stale)
            {
                Some(stale_age_label(account.fetched_at, Utc::now()))
            } else {
                None
            };
            let stale = stale_age
                .as_ref()
                .map_or_else(String::new, |age| format!(" \x1b[33m(stale {age})\x1b[0m"));
            let stale_width = stale_age.map_or(0, |age| age.len() + 9);
            let label_width = width.saturating_sub(stale_width);
            lines.push(format!(
                "\x1b[1m{}{stale}\x1b[0m",
                truncate_text(&account.label, label_width)
            ));
            if account.provider == "amp" {
                lines.extend(render_amp_limits(&account.limits, config, compact, width));
            } else {
                let inner_width = width.saturating_sub(2);
                let limit_label_width = if account.provider == "antigravity" {
                    antigravity_label_width(&account.limits, inner_width)
                } else {
                    DEFAULT_LIMIT_LABEL_WIDTH
                };
                for limit in &account.limits {
                    lines.push(format!(
                        "  {}",
                        render_limit_with_label_width(
                            limit,
                            config,
                            compact,
                            inner_width,
                            limit_label_width,
                        )
                    ));
                    if !compact && !limit.detail.is_empty() {
                        lines.push(format!(
                            "  \x1b[2m{}\x1b[0m",
                            truncate_text(&limit.detail, inner_width)
                        ));
                    }
                }
            }
            if !compact && !account.warning.is_empty() {
                lines.push(format!(
                    "  \x1b[33m{}\x1b[0m",
                    truncate_text(&account.warning, width.saturating_sub(2))
                ));
            }
            let error_is_already_shown = account
                .limits
                .iter()
                .any(|limit| limit.detail == account.error);
            if !compact && !account.error.is_empty() && !error_is_already_shown {
                lines.push(format!(
                    "  \x1b[2mlast refresh failed: {}\x1b[0m",
                    truncate_text(&account.error, width.saturating_sub(24))
                ));
            }
            lines.push(String::new());
        }
    }
    if accounts.is_empty() {
        lines.extend([
            truncate_text("No accounts configured.", width),
            truncate_text(&format!("Configure {}", config_path().display()), width),
        ]);
    }
    if config.show_bindings && !compact {
        lines.push(String::new());
        lines.extend(render_agents(config, accounts, width));
    }
    lines.join("\n").trim_end().into()
}

fn terminal_width() -> usize {
    if let Some(width) = env::var("MODEL_CAPACITY_WIDTH")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|width: &usize| *width > 0)
    {
        return width;
    }
    #[cfg(unix)]
    {
        let width = |fd| {
            let mut size = libc::winsize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            (unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0)
                .then(|| usize::from(size.ws_col))
        };
        if let Some(width) = width(io::stdout().as_raw_fd()) {
            return width;
        }
        if let Ok(tty) = fs::File::open("/dev/tty") {
            if let Some(width) = width(tty.as_raw_fd()) {
                return width;
            }
        }
    }
    env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|width: &usize| *width > 0)
        .unwrap_or(20)
}

enum PaneEvent {
    Key(char),
    Resized,
}

/// Set from the SIGWINCH handler; the pane loop re-renders when it is seen.
#[cfg(unix)]
static PANE_RESIZED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_pane_resize(_signal: libc::c_int) {
    PANE_RESIZED.store(true, Ordering::SeqCst);
}

/// Clear and report the resize flag. Called right before the width is read so
/// the flag means "resized since the width this frame was rendered with".
fn take_pane_resized() -> bool {
    #[cfg(unix)]
    {
        PANE_RESIZED.swap(false, Ordering::SeqCst)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Herdr spawns a plugin pane's PTY at the target pane's size and only applies
/// the split's own size afterwards. With a warm cache the first render happens
/// before that resize lands, so the pane must re-render on SIGWINCH rather
/// than trust its startup width for the rest of its life.
fn watch_pane_resize() {
    #[cfg(unix)]
    unsafe {
        libc::signal(
            libc::SIGWINCH,
            on_pane_resize as *const () as libc::sighandler_t,
        );
    }
}

fn pane_event() -> Result<PaneEvent> {
    let _ = Command::new("stty").args(["raw", "-echo"]).status();
    let event = wait_for_pane_event();
    let _ = Command::new("stty").arg("sane").status();
    event
}

#[cfg(unix)]
fn wait_for_pane_event() -> Result<PaneEvent> {
    let stdin = io::stdin();
    let mut poll_fd = libc::pollfd {
        fd: stdin.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        if take_pane_resized() {
            return Ok(PaneEvent::Resized);
        }
        // A short timeout keeps the resize flag observed even where the
        // signal does not interrupt poll (SA_RESTART semantics on macOS).
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 250) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("wait for pane key");
        }
        if ready == 0 {
            continue;
        }
        let mut byte = [0_u8; 1];
        stdin
            .lock()
            .read_exact(&mut byte)
            .context("read pane key")?;
        return Ok(PaneEvent::Key(byte[0] as char));
    }
}

#[cfg(not(unix))]
fn wait_for_pane_event() -> Result<PaneEvent> {
    let mut byte = [0_u8; 1];
    io::stdin().read_exact(&mut byte).context("read pane key")?;
    Ok(PaneEvent::Key(byte[0] as char))
}

fn pane_view(compact: bool) -> Result<()> {
    let config = load_config()?;
    let interactive = io::stdin().is_terminal();
    if interactive {
        watch_pane_resize();
    }
    let mut force = false;
    loop {
        let accounts = collect_all(&config, force)?;
        loop {
            take_pane_resized();
            let width = terminal_width();
            let output = render(&config, &accounts, compact, width);
            if !interactive {
                println!("{output}");
                return Ok(());
            }
            let prompt = truncate_text("[r] refresh · other closes", width);
            println!("\x1b[2J\x1b[H{output}\n\n\x1b[2m{prompt}\x1b[0m");
            match pane_event()? {
                PaneEvent::Resized => continue,
                PaneEvent::Key('r' | 'R') => break,
                PaneEvent::Key(_) => return Ok(()),
            }
        }
        force = true;
    }
}

fn probe() -> Result<()> {
    let config = load_config()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&collect_all(&config, true)?)?
    );
    Ok(())
}

fn main() -> Result<()> {
    match env::args().nth(1).as_deref().unwrap_or("pane") {
        "pane" => pane_view(false),
        "compact" => pane_view(true),
        "probe" => probe(),
        "version" => {
            println!("{VERSION}");
            Ok(())
        }
        command => Err(anyhow!("unknown command: {command}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_used_to_remaining_and_keeps_zero_distinct() {
        assert_eq!(
            quota_limit("5h", Some(28.0), None).remaining_percent,
            Some(72.0)
        );
        assert_eq!(
            quota_limit("5h", Some(100.0), None).remaining_percent,
            Some(0.0)
        );
        assert_eq!(quota_limit("5h", None, None).status, LimitStatus::Unknown);
    }

    #[test]
    fn parses_codex_windows() {
        let limits = json!({
            "primary": {"window_minutes": 300, "used_percent": 37},
            "secondary": {"window_minutes": 10080, "used_percent": 18},
            "secondary_window": {"window_minutes": 43200, "used_percent": 10}
        });
        let windows = codex_windows(&limits);
        assert_eq!(
            windows
                .iter()
                .map(|limit| (&limit.name, limit.remaining_percent))
                .collect::<Vec<_>>(),
            vec![
                (&"5h".into(), Some(63.0)),
                (&"7d".into(), Some(82.0)),
                (&"720h".into(), Some(90.0))
            ]
        );
    }

    #[test]
    fn parses_commandcode_credits_and_subscription_windows() {
        let credits = json!({
            "credits": {
                "monthlyCredits": 42.0,
                "purchasedCredits": 3.0,
                "freeCredits": 1.0
            },
            "windowLimits": {
                "limited": true,
                "fiveHour": {"used": 4.0, "cap": 14.0, "resetAt": "2026-09-20T04:00:00Z"},
                "weekly": {"used": 10.0, "cap": 35.0, "resetAt": "2026-09-25T04:00:00Z"}
            }
        });
        let subscription = json!({"data": {"planId": "individual-goat", "monthlyCredits": 70.0}});
        let collected = parse_commandcode_capacity(&credits, &subscription).unwrap();
        assert_eq!(collected.credential_label, "individual-goat");
        assert_eq!(collected.capacity_scope, "subscription_credits");
        assert_eq!(
            collected
                .limits
                .iter()
                .map(|limit| limit.name.as_str())
                .collect::<Vec<_>>(),
            vec!["monthly credits", "extra credits", "5h", "7d"]
        );
        assert_eq!(
            collected.limits[2].remaining_percent,
            Some(100.0 - 4.0 / 14.0 * 100.0)
        );
        assert_eq!(
            collected.limits[3].remaining_percent,
            Some(100.0 - 10.0 / 35.0 * 100.0)
        );
    }

    #[test]
    fn commandcode_windows_are_capped_by_drained_credit_balance() {
        // Live shape: monthly credits nearly drained, windows not yet started
        // (used 0, resetAt 0). Even with purchased extra credits available, the
        // subscription windows only govern monthly credits and must not claim
        // 100% capacity.
        let credits = json!({
            "credits": {
                "monthlyCredits": 0.0498169406,
                "purchasedCredits": 20.0,
                "freeCredits": 0
            },
            "windowLimits": {
                "limited": true,
                "fiveHour": {"used": 0, "cap": 14, "exceeded": false, "resetAt": 0},
                "weekly": {"used": 0, "cap": 35, "exceeded": false, "resetAt": 0}
            }
        });
        let subscription = json!({"data": {"planId": "individual-goat"}});
        let collected = parse_commandcode_capacity(&credits, &subscription).unwrap();
        let extra = collected
            .limits
            .iter()
            .find(|l| l.name == "extra credits")
            .unwrap();
        assert!((extra.remaining.unwrap() - 20.0).abs() < 1e-9);
        let five_hour = collected.limits.iter().find(|l| l.name == "5h").unwrap();
        let weekly = collected.limits.iter().find(|l| l.name == "7d").unwrap();
        assert!((five_hour.remaining_percent.unwrap() - 0.0498169406 / 14.0 * 100.0).abs() < 1e-9);
        assert!((weekly.remaining_percent.unwrap() - 0.0498169406 / 35.0 * 100.0).abs() < 1e-9);
        assert_eq!(five_hour.resets_at, None);
        assert_eq!(weekly.resets_at, None);
    }

    #[test]
    fn commandcode_window_distinguishes_missing_and_explicit_zero_monthly_balance() {
        let subscription = json!({"data": {"planId": "individual-goat"}});

        // Missing credit fields must not fabricate a 0% window remaining.
        let missing_credits = json!({
            "windowLimits": {
                "limited": true,
                "fiveHour": {"used": 4.0, "cap": 14.0, "resetAt": "2026-09-20T04:00:00Z"},
                "weekly": {"used": 10.0, "cap": 35.0, "resetAt": "2026-09-25T04:00:00Z"}
            }
        });
        let collected = parse_commandcode_capacity(&missing_credits, &subscription).unwrap();
        let five_hour = collected.limits.iter().find(|l| l.name == "5h").unwrap();
        let weekly = collected.limits.iter().find(|l| l.name == "7d").unwrap();
        assert!((five_hour.remaining_percent.unwrap() - (100.0 - 4.0 / 14.0 * 100.0)).abs() < 1e-9);
        assert!((weekly.remaining_percent.unwrap() - (100.0 - 10.0 / 35.0 * 100.0)).abs() < 1e-9);

        // Explicit zero monthlyCredits caps subscription windows to 0% even when
        // purchased extra credits remain on their own line.
        let explicit_zero = json!({
            "credits": {
                "monthlyCredits": 0.0,
                "purchasedCredits": 20.0,
                "freeCredits": 0.0
            },
            "windowLimits": {
                "limited": true,
                "fiveHour": {"used": 4.0, "cap": 14.0, "resetAt": "2026-09-20T04:00:00Z"},
                "weekly": {"used": 10.0, "cap": 35.0, "resetAt": "2026-09-25T04:00:00Z"}
            }
        });
        let collected = parse_commandcode_capacity(&explicit_zero, &subscription).unwrap();
        let extra = collected
            .limits
            .iter()
            .find(|l| l.name == "extra credits")
            .unwrap();
        assert!((extra.remaining.unwrap() - 20.0).abs() < 1e-9);
        let five_hour = collected.limits.iter().find(|l| l.name == "5h").unwrap();
        let weekly = collected.limits.iter().find(|l| l.name == "7d").unwrap();
        assert_eq!(five_hour.remaining_percent, Some(0.0));
        assert_eq!(weekly.remaining_percent, Some(0.0));
    }

    #[test]
    fn parses_ultramarine_prepaid_balance() {
        let payload = json!({
            "object": "usage_summary",
            "organization": "org_example",
            "billing_status": "active",
            "available_nanodollars": 9_997_241_620_i64,
            "reserved_nanodollars": 2_500_000_000_i64,
            "period_start": 1_790_812_800_i64,
            "period_end": 1_793_491_200_i64,
            "requests": 15
        });
        let collected = parse_ultramarine_capacity(&payload).unwrap();
        assert_eq!(collected.capacity_scope, "prepaid_balance");
        assert_eq!(collected.limits.len(), 1);
        let limit = &collected.limits[0];
        assert_eq!(limit.name, "Ultramarine balance");
        assert_eq!(limit.kind, "balance");
        assert_eq!(limit.unit, "usd");
        assert!((limit.remaining.unwrap() - 9.99724162).abs() < 1e-9);
        assert_eq!(limit.total, None);
        assert_eq!(limit.status, LimitStatus::Ok);
        assert_eq!(limit.detail, "$2.50 reserved");
    }

    #[test]
    fn rejects_invalid_ultramarine_balance() {
        assert!(parse_ultramarine_capacity(&json!({"billing_status": "active"})).is_err());
        assert!(parse_ultramarine_capacity(&json!({"available_nanodollars": -1})).is_err());
    }

    #[test]
    fn parses_amp_free_dollar_contract() {
        let limits = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/free_dollars.txt"),
            Utc::now(),
        )
        .unwrap()
        .limits;
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].name, "Amp Free");
        assert_eq!(limits[0].remaining, Some(4.71));
        assert_eq!(limits[0].total, Some(10.0));
        assert!(limits[0]
            .remaining_percent
            .is_some_and(|percent| (percent - 47.1).abs() < 0.001));
        assert_eq!(limits[0].detail, "replenishes $0.42/hour");
    }

    #[test]
    fn parses_amp_free_daily_contract_without_inventing_reset_time() {
        let limits = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/free_daily.txt"),
            Utc::now(),
        )
        .unwrap()
        .limits;
        assert_eq!(limits[0].remaining_percent, Some(61.0));
        assert_eq!(limits[0].resets_at, None);
        assert_eq!(limits[0].detail, "resets daily");
    }

    #[test]
    fn parses_amp_subscription_lanes_and_approximate_renewal() {
        let now = DateTime::parse_from_rfc3339("2026-08-11T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let limits =
            parse_amp_usage_at(include_str!("../tests/fixtures/amp/subscription.txt"), now)
                .unwrap()
                .limits;
        assert_eq!(
            limits
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining_percent))
                .collect::<Vec<_>>(),
            vec![
                ("Megawatt · other", Some(97.0)),
                ("Megawatt · orb", Some(100.0))
            ]
        );
        assert!(limits
            .iter()
            .all(|limit| limit.resets_at == Some(now + Duration::days(29))));
        assert_eq!(
            limits
                .iter()
                .filter(|limit| limit.detail == "renewal reported in 29 days")
                .count(),
            1
        );
    }

    #[test]
    fn parses_amp_subscription_agent_and_orb_hours_contract() {
        let now = DateTime::parse_from_rfc3339("2026-09-09T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let usage = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/current_agent_orb_hours.txt"),
            now,
        )
        .unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(
            usage
                .limits
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining_percent))
                .collect::<Vec<_>>(),
            vec![
                ("Amp Megawatt · other", Some(100.0)),
                ("Amp Megawatt · orb", Some(100.0)),
                ("Individual credits", None),
            ]
        );
        assert!(usage
            .limits
            .iter()
            .filter(|limit| limit.name.starts_with("Amp Megawatt"))
            .all(|limit| limit.resets_at == Some(now + Duration::days(27))));
    }

    #[test]
    fn parses_singular_amp_subscription_renewal_day() {
        let now = DateTime::parse_from_rfc3339("2026-08-11T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let limits = parse_amp_usage_at(
            "Subscription Megawatt: 97% other usage and 100% orb usage remaining - resets upon renewal in 1 day",
            now,
        )
        .unwrap()
        .limits;
        assert_eq!(limits.len(), 2);
        assert!(limits
            .iter()
            .all(|limit| limit.resets_at == Some(now + Duration::days(1))));
        assert_eq!(limits[0].detail, "renewal reported in 1 day");
    }

    #[test]
    fn parses_amp_individual_and_multiple_workspace_balances() {
        let credits = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/credits.txt"),
            Utc::now(),
        )
        .unwrap()
        .limits;
        assert_eq!(credits[0].remaining, Some(25.64));

        let workspaces = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/workspaces.txt"),
            Utc::now(),
        )
        .unwrap()
        .limits;
        assert_eq!(workspaces.len(), 2);
        assert_eq!(workspaces[0].name, "Workspace Example One");
        assert_eq!(workspaces[0].remaining, Some(1234.56));
        assert_eq!(workspaces[1].remaining, Some(78.90));
    }

    #[test]
    fn parses_combined_amp_contract_and_ignores_identity_and_advice() {
        let usage = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/combined.txt"),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(usage.limits.len(), 5);
        assert!(usage.limits.iter().all(|limit| !limit.name.contains('@')));
        assert!(usage.warning.is_none());
    }

    #[test]
    fn parses_amp_bold_workspace_and_skips_provider_subscriptions_and_pricing() {
        let usage = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/current_provider_subscriptions.txt"),
            Utc::now(),
        )
        .unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(
            usage
                .limits
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining))
                .collect::<Vec<_>>(),
            vec![
                ("Individual credits", Some(1.96)),
                ("Workspace example-team", Some(-0.01)),
            ]
        );
    }

    #[test]
    fn amp_pricing_bullets_are_only_skipped_under_their_heading() {
        let stray_bullet = "**Individual credits:** $1.96 remaining\n- a new bullet";
        let usage = parse_amp_usage_at(stray_bullet, Utc::now()).unwrap();
        assert_eq!(usage.warning.as_deref(), Some(AMP_PARTIAL_WARNING));

        let section_then_new_line = "**Individual credits:** $1.96 remaining\n\n\
            ## How Usage Is Charged\n\n- Self-hosted orbs: free.\n\nSomething new";
        let usage = parse_amp_usage_at(section_then_new_line, Utc::now()).unwrap();
        assert_eq!(usage.warning.as_deref(), Some(AMP_PARTIAL_WARNING));
    }

    #[test]
    fn amp_plan_line_is_not_mistaken_for_a_provider_subscription() {
        assert!(amp_provider_subscription_line(
            r#"**Claude Subscription "Work":** usage temporarily unavailable"#
        ));
        assert!(!amp_provider_subscription_line(
            "**Amp Megawatt Subscription:** 0% other usage and 100% orb usage remaining - resets upon renewal in 18 days"
        ));
        assert!(!amp_provider_subscription_line(
            r#"**Workspace Team Subscription "Alpha":** $5.00 remaining"#
        ));
    }

    #[test]
    fn parses_amp_workspace_names_with_colons_and_subscription_text() {
        let plain_colons = "Workspace Engineering: Platform: $5.00 remaining\n\
            Workspace Engineering: Overdrawn: -$0.01 remaining";
        let usage = parse_amp_usage_at(plain_colons, Utc::now()).unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(
            usage
                .limits
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining))
                .collect::<Vec<_>>(),
            vec![
                ("Workspace Engineering: Platform", Some(5.0)),
                ("Workspace Engineering: Overdrawn", Some(-0.01)),
            ]
        );

        for line in [
            "Workspace Budget: -$10 tier: $5.00 remaining",
            "**Workspace Budget: -$10 tier:** $5.00 remaining",
        ] {
            let output = format!("Individual credits: $1.96 remaining\n{line}");
            let usage = parse_amp_usage_at(&output, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 2, "expected 2 limits for {line}");
            assert_eq!(usage.limits[0].name, "Individual credits");
            assert_eq!(usage.limits[0].remaining, Some(1.96));
            assert_eq!(usage.limits[1].name, "Workspace Budget: -$10 tier");
            assert_eq!(usage.limits[1].remaining, Some(5.0));
        }

        for line in [
            "Workspace Budget: -$10 tier: -$0.01 remaining - https://ampcode.com/workspaces/budget",
            "**Workspace Budget: -$10 tier:** -$0.01 remaining - https://ampcode.com/workspaces/budget",
        ] {
            let usage = parse_amp_usage_at(line, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 1, "expected 1 limit for {line}");
            assert_eq!(usage.limits[0].name, "Workspace Budget: -$10 tier");
            assert_eq!(usage.limits[0].remaining, Some(-0.01));
        }

        for line in [
            "Workspace Team Subscription: $5.00 remaining",
            "**Workspace Team Subscription:** $5.00 remaining",
        ] {
            let usage = parse_amp_usage_at(line, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 1, "expected 1 limit for {line}");
            assert_eq!(usage.limits[0].name, "Workspace Team Subscription");
            assert_eq!(usage.limits[0].remaining, Some(5.0));
        }

        for line in [
            r#"Workspace Team Subscription "Alpha": $5.00 remaining"#,
            r#"**Workspace Team Subscription "Alpha":** $5.00 remaining"#,
        ] {
            let usage = parse_amp_usage_at(line, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 1, "expected 1 limit for {line}");
            assert_eq!(
                usage.limits[0].name,
                r#"Workspace Team Subscription "Alpha""#
            );
            assert_eq!(usage.limits[0].remaining, Some(5.0));
        }
    }

    #[test]
    fn parses_amp_workspace_balance_before_trailing_dollar_amount() {
        for line in [
            "Workspace Team: $5.00 remaining - https://example.invalid/billing - previous balance: $20.00 remaining",
            "**Workspace Team:** $5.00 remaining - https://example.invalid/billing - previous balance: $20.00 remaining",
        ] {
            let usage = parse_amp_usage_at(line, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 1, "expected 1 limit for {line}");
            assert_eq!(usage.limits[0].name, "Workspace Team");
            assert_eq!(usage.limits[0].remaining, Some(5.0));
        }

        for line in [
            "Workspace Budget: -$10 tier: -$0.01 remaining - https://example.invalid/billing - previous balance: $20.00 remaining",
            "**Workspace Budget: -$10 tier:** -$0.01 remaining - https://example.invalid/billing - previous balance: $20.00 remaining",
        ] {
            let usage = parse_amp_usage_at(line, Utc::now()).unwrap();
            assert!(usage.warning.is_none(), "unexpected warning for {line}");
            assert_eq!(usage.limits.len(), 1, "expected 1 limit for {line}");
            assert_eq!(usage.limits[0].name, "Workspace Budget: -$10 tier");
            assert_eq!(usage.limits[0].remaining, Some(-0.01));
        }
    }

    #[test]
    fn amp_pricing_section_auth_wording_does_not_mark_amp_signed_out() {
        let pricing_bullet_only = "Individual credits: $1.96 remaining\n\n\
            ## How Usage Is Charged\n\n\
            - Sign in to Amp to see your plan pricing.";
        let usage = parse_amp_usage_at(pricing_bullet_only, Utc::now()).unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].name, "Individual credits");
        assert_eq!(usage.limits[0].remaining, Some(1.96));

        let with_amp_auth_failure = format!("{pricing_bullet_only}\n\nAuthentication required.");
        let error = parse_amp_usage_at(&with_amp_auth_failure, Utc::now()).unwrap_err();
        assert_eq!(error.to_string(), AMP_SIGNED_OUT_ERROR);

        let stray_auth_bullet =
            "Individual credits: $1.96 remaining\n- Sign in to Amp to see your plan pricing.";
        let error = parse_amp_usage_at(stray_auth_bullet, Utc::now()).unwrap_err();
        assert_eq!(error.to_string(), AMP_SIGNED_OUT_ERROR);
    }

    #[test]
    fn amp_provider_subscription_auth_status_does_not_mark_amp_signed_out() {
        let provider_auth_only = "**Individual credits:** $1.96 remaining\n\
            **Claude Subscription \"Work\":** authentication required - https://ampcode.com/settings/model-routing";
        let usage = parse_amp_usage_at(provider_auth_only, Utc::now()).unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].name, "Individual credits");
        assert_eq!(usage.limits[0].remaining, Some(1.96));

        let with_amp_auth_failure =
            format!("{provider_auth_only}\nAuthentication required. Run amp login.");
        let error = parse_amp_usage_at(&with_amp_auth_failure, Utc::now()).unwrap_err();
        assert_eq!(error.to_string(), AMP_SIGNED_OUT_ERROR);
    }

    #[test]
    fn overdrawn_balance_renders_with_the_sign_before_the_dollar() {
        for (input, expected_remaining, expected_display) in [
            ("-$0.01", -0.01, "-$0.01"),
            ("-$0.00", -0.0, "-$0.00"),
            ("$0.00", 0.0, "$0.00"),
        ] {
            let limit = amp_balance_limit("Workspace team", input).unwrap();
            assert_eq!(limit.remaining, Some(expected_remaining));
            assert_eq!(
                limit.remaining.unwrap().is_sign_negative(),
                expected_remaining.is_sign_negative(),
                "sign bit mismatch for {input}"
            );
            assert_eq!(limit_summary(&limit), expected_display);
            let full = strip_ansi(&render_money_limit(
                &limit,
                &Config::default(),
                false,
                true,
                40,
            ));
            assert!(
                full.trim_end()
                    .ends_with(&format!("{expected_display} remaining")),
                "unexpected full line for {input}: {full}"
            );
            let compact = strip_ansi(&render_money_limit(
                &limit,
                &Config::default(),
                true,
                true,
                40,
            ));
            assert!(
                compact.trim_end().ends_with(expected_display),
                "unexpected compact line for {input}: {compact}"
            );
        }
    }

    #[test]
    fn parses_current_amp_cli_bold_labels_and_details_advice() {
        let now = DateTime::parse_from_rfc3339("2026-08-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let usage = parse_amp_usage_at(
            include_str!("../tests/fixtures/amp/current_bold_labels.txt"),
            now,
        )
        .unwrap();
        assert!(usage.warning.is_none());
        assert_eq!(
            usage
                .limits
                .iter()
                .map(|limit| (
                    limit.name.as_str(),
                    limit.remaining_percent,
                    limit.remaining
                ))
                .collect::<Vec<_>>(),
            vec![
                ("Amp Megawatt · other", Some(0.0), None),
                ("Amp Megawatt · orb", Some(100.0), None),
                ("Individual credits", None, Some(2.95)),
            ]
        );
        assert!(usage
            .limits
            .iter()
            .take(2)
            .all(|limit| limit.resets_at == Some(now + Duration::days(18))));
    }

    #[test]
    fn rejects_malformed_bold_amp_subscription_and_credits_labels() {
        for output in [
            "**Amp Megawatt Subscription** 0% other usage and 100% orb usage remaining - resets upon renewal in 18 days",
            "**Individual credits** $2.95 remaining",
        ] {
            assert!(parse_amp_usage_at(output, Utc::now()).is_err());
        }
    }

    #[test]
    fn rejects_amp_signed_out_and_parse_drift_instead_of_returning_zero() {
        for output in [
            "You are not signed in. Run amp login.",
            "Amp Free now has plenty remaining",
            "Amp Free: $4.71/$oops remaining (replenishes +$0.42/hour)",
            "Amp Free: -1% remaining today (resets daily)",
            "Amp Free: 101% remaining today (resets daily)",
            "Individual credits: $NaN remaining",
            "Individual credits: $5.00 remaining unexpected text",
            "Workspace Demo\u{1b}[2J: $5.00 remaining",
            "Subscription Demo\u{7}: 97% other usage and 100% orb usage remaining - resets upon renewal in 29 days",
            "Subscription Megawatt: 97% other usage and 100% orb usage remaining - resets upon renewal in 999999999999999999 days",
        ] {
            assert!(parse_amp_usage_at(output, Utc::now()).is_err());
        }
    }

    #[test]
    fn amp_signed_out_output_is_unavailable_not_partial() {
        let error =
            parse_amp_usage_at("You are not signed in. Run amp login.", Utc::now()).unwrap_err();
        assert!(error.to_string().contains("signed out"));
    }

    #[test]
    fn amp_signed_out_marker_wins_even_with_a_parsed_looking_limit_line() {
        let error = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\nYou are not signed in. Run amp login.",
            Utc::now(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("signed out"));
    }

    #[test]
    fn amp_authentication_failure_marker_wins_even_with_a_parsed_looking_limit_line() {
        let error = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\nAuthentication required. Run amp login.",
            Utc::now(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("signed out"));
    }

    #[test]
    fn amp_metadata_shaped_authentication_failure_still_wins_over_a_parsed_looking_limit_line() {
        let error = parse_amp_usage_at(
            "Logged in as stale@example.invalid — authentication failed\nIndividual credits: $5.00 remaining",
            Utc::now(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("signed out"));
    }

    #[test]
    fn amp_usage_keeps_parsed_limits_visible_when_a_line_is_an_unrecognized_run_advice() {
        let usage = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\n# Run something-new for more info.",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].remaining, Some(5.00));
        assert_eq!(usage.warning.as_deref(), Some(AMP_PARTIAL_WARNING));
    }

    #[test]
    fn amp_usage_keeps_parsed_limits_visible_when_a_line_is_an_unrecognized_notice() {
        let usage = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\nNote: usage percentages are approximate.",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].remaining, Some(5.00));
        assert_eq!(usage.warning.as_deref(), Some(AMP_PARTIAL_WARNING));
    }

    #[test]
    fn amp_usage_keeps_parsed_limits_visible_for_an_unrecognized_new_balance_type() {
        let usage = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\nTeam Demo: $50.00 remaining",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].name, "Individual credits");
        assert!(usage.warning.is_some());
    }

    #[test]
    fn amp_usage_does_not_retain_a_misleading_value_for_a_malformed_known_line() {
        let usage = parse_amp_usage_at(
            "Individual credits: $5.00 remaining\nWorkspace changed format",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(usage.limits.len(), 1);
        assert!(!usage
            .limits
            .iter()
            .any(|limit| limit.name.contains("Workspace")));
        assert!(usage.warning.is_some());
    }

    #[test]
    fn amp_partial_warning_is_rendered_and_serializes_without_raw_output() {
        let mut account = test_account("billing", "AMP billing", 0.0);
        account.provider = "amp".into();
        account.limits = parse_amp_usage_at("Individual credits: $5.00 remaining", Utc::now())
            .unwrap()
            .limits;
        account.warning = AMP_PARTIAL_WARNING.into();
        let output = strip_ansi(&render(&Config::default(), &[account.clone()], false, 80));
        assert!(output.contains("not understood"));

        let probe = serde_json::to_value(&account).unwrap();
        assert_eq!(probe["warning"], AMP_PARTIAL_WARNING);
        assert!(!probe.to_string().contains("Workspace changed format"));
        assert!(!probe.to_string().contains("Team Demo"));
    }

    #[test]
    fn signed_in_amp_usage_can_include_login_advice() {
        let limits = parse_amp_usage_at(
            "Individual credits: $25.64 remaining\nRun amp login to switch accounts",
            Utc::now(),
        )
        .unwrap()
        .limits;
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].remaining, Some(25.64));
    }

    #[cfg(unix)]
    #[test]
    fn amp_process_contract_sets_no_color_and_null_stdin() {
        let output = command_stdout_with_timeout(
            Path::new("sh"),
            &[
                "-c".into(),
                "test \"$NO_COLOR\" = 1 && ! read value && printf ok".into(),
            ],
            StdDuration::from_secs(1),
        )
        .unwrap();
        assert_eq!(output, b"ok");
    }

    #[cfg(unix)]
    #[test]
    fn amp_process_contract_surfaces_missing_failure_and_timeout() {
        assert!(command_stdout_with_timeout(
            Path::new("definitely-not-a-real-amp-command"),
            &[],
            StdDuration::from_secs(1)
        )
        .is_err());
        assert!(command_stdout_with_timeout(
            Path::new("sh"),
            &["-c".into(), "exit 7".into()],
            StdDuration::from_secs(1)
        )
        .is_err());
        let started = Instant::now();
        assert!(command_stdout_with_timeout(
            Path::new("sh"),
            &["-c".into(), "sleep 2 & wait".into()],
            StdDuration::from_millis(30)
        )
        .is_err());
        assert!(started.elapsed() < StdDuration::from_millis(500));
    }

    #[cfg(unix)]
    #[test]
    fn successful_command_does_not_wait_for_descendant_pipe_holders() {
        let started = Instant::now();
        let output = command_stdout_with_timeout(
            Path::new("sh"),
            &["-c".into(), "sleep 2 & printf ok".into()],
            StdDuration::from_secs(1),
        )
        .unwrap();
        assert_eq!(output, b"ok");
        assert!(started.elapsed() < StdDuration::from_millis(500));
    }

    #[cfg(unix)]
    #[test]
    fn command_failure_includes_sanitized_stderr() {
        let error = command_stdout_with_timeout(
            Path::new("sh"),
            &[
                "-c".into(),
                "printf 'not signed in; run amp login\\n' >&2; exit 1".into(),
            ],
            StdDuration::from_secs(1),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not signed in; run amp login"));
        assert!(!error.contains('\n'));
    }

    #[test]
    fn config_mistakes_become_unavailable_accounts() {
        let config: Config = serde_json::from_value(json!({
            "accounts": [
                {"provider": "anthropic", "accountId": "ok", "label": "OK"},
                {"provider": "claude", "accountId": "typo", "label": "Typo"},
                {"provider": "openai", "accountId": "", "label": "Empty"},
                {"provider": "anthropic", "accountId": "ok", "label": "Duplicate"}
            ]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&config);
        assert_eq!(specs.len(), 1);
        assert_eq!(errors.len(), 3);
        assert!(errors
            .iter()
            .all(|account| account.limits[0].status == LimitStatus::Unavailable));
    }

    #[test]
    fn bounded_collection_runs_mixed_collectors_concurrently_and_keeps_input_order() {
        let tasks = [
            ("slow-first", 120_u64, true),
            ("fast", 20, true),
            ("failed", 30, false),
            ("slow-last", 120, true),
            ("fast-last", 20, true),
        ];
        let active = Arc::new(AtomicUsize::new(0));
        let maximum_active = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let results = collect_with_bounded_parallelism(&tasks, 2, {
            let active = Arc::clone(&active);
            let maximum_active = Arc::clone(&maximum_active);
            move |(name, delay_ms, succeeds)| {
                let current = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                maximum_active.fetch_max(current, std::sync::atomic::Ordering::SeqCst);
                thread::sleep(StdDuration::from_millis(*delay_ms));
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                succeeds.then_some(*name).ok_or(*name)
            }
        });

        assert!(started.elapsed() < StdDuration::from_millis(230));
        assert_eq!(maximum_active.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            results,
            vec![
                Ok("slow-first"),
                Ok("fast"),
                Err("failed"),
                Ok("slow-last"),
                Ok("fast-last"),
            ]
        );
    }

    #[test]
    fn rejects_ambiguous_amp_account_configuration() {
        let config: Config = serde_json::from_value(json!({
            "accounts": [
                {"provider": "amp", "accountId": "default", "label": "AMP"},
                {"provider": "amp", "accountId": "work", "label": "Work AMP"},
                {
                    "provider": "amp",
                    "accountId": "settings",
                    "label": "Settings AMP",
                    "ampSettingsPath": "/tmp/amp-settings.json"
                }
            ]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&config);
        assert_eq!(specs.len(), 1);
        assert_eq!(errors.len(), 2);
        assert!(errors.iter().any(|account| account
            .error
            .contains("only one Amp account can be configured")));
        assert!(errors
            .iter()
            .any(|account| account.error.contains("ampSettingsPath")));
    }

    #[test]
    fn parses_limited_and_unlimited_openrouter_keys_with_safe_identity() {
        let limited = parse_openrouter_key(
            &json!({"data": {
                "label": "sk-or-v1-…cafe",
                "is_management_key": false,
                "limit": 100.0,
                "limit_remaining": 25.0,
                "limit_reset": "monthly"
            }}),
            OpenRouterScope::Key,
        )
        .unwrap();
        assert_eq!(limited.credential_label, "sk-or-v1-…cafe");
        assert_eq!(limited.capacity_scope, "key_spending_limit");
        assert_eq!(limited.limits[0].name, "key spending limit");
        assert_eq!(limited.limits[0].remaining, Some(25.0));
        assert_eq!(limited.limits[0].remaining_percent, Some(25.0));
        assert_eq!(limited.limits[0].detail, "resets monthly");

        let unlimited = parse_openrouter_key(
            &json!({"data": {
                "label": "sk-or-v1-…beef",
                "is_management_key": false,
                "limit": null,
                "limit_remaining": null,
                "limit_reset": null
            }}),
            OpenRouterScope::Key,
        )
        .unwrap();
        assert_eq!(unlimited.limits[0].status, LimitStatus::Unknown);
        assert_eq!(unlimited.limits[0].kind, "unlimited");
        assert_eq!(limit_summary(&unlimited.limits[0]), "unlimited");
        assert!(unlimited.limits[0]
            .detail
            .contains("key is valid and unlimited"));
        assert!(unlimited.limits[0].detail.contains("management key"));

        let optional_metadata_absent = parse_openrouter_key(
            &json!({"data": {"limit": 5.0, "limit_remaining": 4.0}}),
            OpenRouterScope::Key,
        )
        .unwrap();
        assert!(optional_metadata_absent.credential_label.is_empty());
        assert_eq!(optional_metadata_absent.limits[0].remaining, Some(4.0));
    }

    #[test]
    fn management_key_reports_account_wide_credits() {
        let mut requests = 0;
        let collected = collect_openrouter_with(
            OpenRouterScope::Management,
            "management-secret",
            |url, headers| {
                requests += 1;
                assert!(headers.get(AUTHORIZATION).is_some());
                if url.ends_with("/key") {
                    Ok(json!({"data": {
                        "label": "sk-or-mgmt-…1234",
                        "is_management_key": true
                    }}))
                } else {
                    Ok(json!({"data": {"total_credits": 50.0, "total_usage": 12.5}}))
                }
            },
        )
        .unwrap();
        assert_eq!(requests, 2);
        assert_eq!(collected.credential_label, "sk-or-mgmt-…1234");
        assert_eq!(collected.capacity_scope, "account_credits");
        assert_eq!(collected.limits[0].name, "account credits");
        assert_eq!(collected.limits[0].remaining, Some(37.5));

        let optional_metadata_absent =
            parse_openrouter_key(&json!({"data": {}}), OpenRouterScope::Management).unwrap();
        assert!(optional_metadata_absent.credential_label.is_empty());
        assert_eq!(optional_metadata_absent.capacity_scope, "account_credits");
    }

    #[test]
    fn openrouter_rejects_invalid_keys_and_scope_mismatches_without_echoing_secrets() {
        let secret = "never-print-this-key";
        let error = collect_openrouter_with(OpenRouterScope::Key, secret, |_url, _headers| {
            Err(anyhow!("HTTP 401: invalid key {secret}"))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("401"));
        assert!(error.contains("invalid key"));
        assert!(error.contains("[redacted]"));
        assert!(!error.contains(secret));

        let management_as_key = parse_openrouter_key(
            &json!({"data": {"label": "masked", "is_management_key": true}}),
            OpenRouterScope::Key,
        )
        .unwrap_err()
        .to_string();
        assert!(management_as_key.contains("is a management key"));
        let key_as_management = parse_openrouter_key(
            &json!({"data": {"label": "masked", "is_management_key": false}}),
            OpenRouterScope::Management,
        )
        .unwrap_err()
        .to_string();
        assert!(key_as_management.contains("ordinary API key"));
        let deprecated_flag = parse_openrouter_key(
            &json!({"data": {"is_provisioning_key": true}}),
            OpenRouterScope::Key,
        )
        .unwrap_err()
        .to_string();
        assert!(deprecated_flag.contains("is a management key"));
    }

    #[test]
    fn resolves_keychain_secrets_and_reports_lookup_and_platform_errors() {
        let reference = SecretRef {
            kind: "macos-keychain".into(),
            service: "capacity-openrouter".into(),
            account: "management".into(),
        };
        let secret =
            resolve_secret_ref_with(&reference, true, |_| Ok(" secret-value\n".into())).unwrap();
        assert_eq!(secret, "secret-value");

        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "openrouter",
            "accountId": "default",
            "label": "OpenRouter",
            "managementSecretRef": {
                "kind": "macos-keychain",
                "service": "capacity-openrouter",
                "account": "management"
            }
        }))
        .unwrap();
        let (scope, secret) =
            openrouter_credential_with(&spec, |_| None, |_| Ok("management-secret".into()))
                .unwrap();
        assert_eq!(scope, OpenRouterScope::Management);
        assert_eq!(secret, "management-secret");

        let missing = resolve_secret_ref_with(&reference, true, |_| {
            Err(anyhow!(
                "no macOS Keychain item for the configured service and account"
            ))
        })
        .unwrap_err()
        .to_string();
        assert!(missing.contains("no macOS Keychain item"));
        assert!(
            resolve_secret_ref_with(&reference, false, |_| unreachable!())
                .unwrap_err()
                .to_string()
                .contains("require macOS")
        );

        let unsupported = SecretRef {
            kind: "vault".into(),
            ..reference
        };
        assert!(
            resolve_secret_ref_with(&unsupported, true, |_| unreachable!())
                .unwrap_err()
                .to_string()
                .contains("unsupported secret reference kind")
        );
    }

    #[test]
    fn parses_claude_usage_limits_array_and_five_hour_seven_day_fallback() {
        let limits = parse_claude_usage(&json!({
            "limits": [
                {"kind": "session", "percent": 28},
                {"kind": "weekly_all", "percent": 52, "resets_in_seconds": 3600}
            ]
        }));
        assert_eq!(
            limits
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining_percent))
                .collect::<Vec<_>>(),
            vec![("5h", Some(72.0)), ("7d", Some(48.0))]
        );

        let fallback = parse_claude_usage(&json!({
            "five_hour": {"utilization": 10.0},
            "seven_day": {"utilization": 90.0}
        }));
        assert_eq!(
            fallback
                .iter()
                .map(|limit| (limit.name.as_str(), limit.remaining_percent))
                .collect::<Vec<_>>(),
            vec![("5h", Some(90.0)), ("7d", Some(10.0))]
        );
    }

    #[test]
    fn expired_claude_config_token_yields_to_current_keychain_token() {
        let expired_file = json!({
            "accessToken": "expired-file-token",
            "expiresAt": (Utc::now() - Duration::minutes(1)).to_rfc3339()
        });
        let fresh_keychain = json!({
            "accessToken": "fresh-keychain-token",
            "expiresAt": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });

        let dir = std::env::temp_dir().join(format!(
            "herdr-claude-current-keychain-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".credentials.json"),
            json!({"claudeAiOauth": expired_file}).to_string(),
        )
        .unwrap();

        let credentials = claude_credentials_with(&dir, true, true, |_| {
            Ok(Some(
                json!({"claudeAiOauth": fresh_keychain})
                    .to_string()
                    .into_bytes(),
            ))
        })
        .unwrap();
        let (selected, store) = &credentials.candidates[0];
        assert!(matches!(store, ClaudeCredentialStore::Keychain { .. }));
        assert_eq!(selected["accessToken"], "fresh-keychain-token");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_oauth_usage_distinguishes_success_expired_and_endpoint_rejection() {
        let oauth = json!({"accessToken": "token", "expiresAt": (Utc::now() + Duration::hours(1)).to_rfc3339()});
        let success = claude_oauth_usage_with(&oauth, |_url, headers| {
            assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer token");
            Ok(json!({"five_hour": {"utilization": 20.0}, "seven_day": {"utilization": 40.0}}))
        })
        .unwrap();
        assert_eq!(success[0].remaining_percent, Some(80.0));

        let expired_oauth = json!({"accessToken": "token", "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339()});
        let expired = claude_oauth_usage_with(&expired_oauth, |_url, _headers| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(expired.contains("expired"));

        let rejected = claude_oauth_usage_with(&oauth, |_url, _headers| {
            Err(anyhow!("HTTP 403: OAuth token unauthorized for token"))
        })
        .unwrap_err()
        .to_string();
        assert!(rejected.contains("403"));
        assert!(rejected.contains("[redacted]"));
        assert!(!rejected.contains("token"));
    }

    #[test]
    fn claude_usage_refreshes_expired_access_token_then_retries() {
        // Access token expired, but a usable refresh token is still present:
        // herdr must refresh, persist to the store, then call usage with the
        // new access token instead of surfacing an "expired" error.
        use std::sync::{Arc, Mutex};
        let saved: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
        let saved_for_persist = saved.clone();

        let expired_oauth = json!({
            "accessToken": "old-access",
            "refreshToken": "old-refresh",
            "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339(),
            "refreshTokenExpiresAt": (Utc::now() + Duration::days(30)).to_rfc3339(),
            "scopes": ["user:inference", "user:profile"],
        });
        let refreshed = json!({
            "accessToken": "new-access",
            "refreshToken": "new-refresh",
            "expiresAt": (Utc::now() + Duration::hours(1)).to_rfc3339(),
            "refreshTokenExpiresAt": (Utc::now() + Duration::days(30)).to_rfc3339(),
            "scopes": ["user:inference", "user:profile"],
        });

        // Persist via a File store to a temp path so the write is observable
        // without touching the real macOS Keychain.
        let dir =
            std::env::temp_dir().join(format!("herdr-claude-refresh-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(".credentials.json");
        let store = ClaudeCredentialStore::File(path.clone());

        let limits = claude_usage_with_refresh(
            &expired_oauth,
            &store,
            |url, headers| {
                assert_eq!(url, "https://api.anthropic.com/api/oauth/usage");
                assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer new-access");
                Ok(json!({"five_hour": {"utilization": 20.0}, "seven_day": {"utilization": 40.0}}))
            },
            |_| Ok(refreshed.clone()),
        )
        .unwrap();
        assert_eq!(limits[0].remaining_percent, Some(80.0));

        // The refreshed payload was persisted back as {"claudeAiOauth": {...}}.
        let persisted: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(persisted["claudeAiOauth"]["accessToken"], "new-access");
        let _ = saved_for_persist; // silence unused if assertion path changes
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn claude_usage_keeps_expired_error_without_refresh_token() {
        // No refresh token available: herdr cannot refresh, so the login is
        // conclusively gone (signed out) without ever calling refresh or usage.
        let expired = json!({
            "accessToken": "token",
            "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339(),
        });
        let store = ClaudeCredentialStore::None;
        let error = claude_usage_with_refresh(
            &expired,
            &store,
            |_url, _headers| unreachable!("usage must not be called"),
            |_| unreachable!("refresh must not be called"),
        )
        .unwrap_err();
        assert!(error.is::<SignedOut>());
    }

    #[test]
    fn claude_usage_treats_blank_refresh_token_as_absent_without_calling_refresh() {
        for blank in ["", "   "] {
            let expired = json!({
                "accessToken": "token",
                "refreshToken": blank,
                "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339(),
            });
            let error = claude_usage_with_refresh(
                &expired,
                &ClaudeCredentialStore::None,
                |_url, _headers| unreachable!("usage must not be called"),
                |_| unreachable!("refresh must not be called for blank refreshToken"),
            )
            .unwrap_err();
            assert!(error.is::<SignedOut>());
        }
    }

    #[test]
    fn claude_refresh_rejected_with_invalid_grant_is_signed_out() {
        let expired = json!({
            "accessToken": "token",
            "refreshToken": "revoked-secret",
            "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339(),
        });
        let run = |status: u16, body: String| {
            claude_usage_with_refresh(
                &expired,
                &ClaudeCredentialStore::None,
                |_url, _headers| unreachable!("usage must not be called"),
                move |oauth| {
                    refresh_claude_oauth_with(oauth, |_url, _body, _headers| {
                        Err(http_status_error(status, &body))
                    })
                },
            )
            .unwrap_err()
        };

        // 400 with parsed OAuth error == "invalid_grant" is conclusively signed out.
        let revoked = run(400, r#"{"error":"invalid_grant"}"#.into());
        assert!(revoked.is::<SignedOut>());

        // A long error_description (>300 chars) before `"error":"invalid_grant"`
        // must still be classified before diagnostic truncation.
        let long_desc = "x".repeat(400);
        let long_revoked = run(
            400,
            format!(r#"{{"error_description":"{long_desc}","error":"invalid_grant"}}"#),
        );
        assert!(long_revoked.is::<SignedOut>());

        // A 5xx outage whose body contains the literal "invalid_grant" is NOT
        // proof that the login is gone.
        let outage_json = run(503, r#"{"error":"invalid_grant"}"#.into());
        assert!(!outage_json.is::<SignedOut>());
        let outage_text = run(
            503,
            "upstream unavailable: invalid_grant for revoked-secret".into(),
        );
        assert!(!outage_text.is::<SignedOut>());
        assert!(!format!("{outage_text:#}").contains("revoked-secret"));

        // A 400 with a different OAuth error code mentioning invalid_grant in
        // error_description is also not an invalid_grant rejection.
        let other_400 = run(
            400,
            r#"{"error":"invalid_request","error_description":"not invalid_grant"}"#.into(),
        );
        assert!(!other_400.is::<SignedOut>());
    }

    #[test]
    fn claude_credentials_distinguishes_missing_from_lookup_and_parse_errors() {
        let base = std::env::temp_dir().join(format!(
            "herdr-claude-creds-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let missing_dir = base.join("missing");
        fs::create_dir_all(&missing_dir).unwrap();

        // Missing file without Keychain -> conclusively None.
        assert!(
            claude_credentials_with(&missing_dir, false, false, |_| unreachable!())
                .unwrap()
                .candidates
                .is_empty()
        );

        // Missing file + confirmed missing Keychain item -> conclusively None.
        assert!(
            claude_credentials_with(&missing_dir, true, true, |_| Ok(None))
                .unwrap()
                .candidates
                .is_empty()
        );

        // Missing file + locked Keychain error -> lookup Err (not None).
        let locked = claude_credentials_with(&missing_dir, true, true, |_| {
            Err(anyhow!(
                "macOS Keychain lookup failed: interaction not allowed"
            ))
        })
        .err()
        .unwrap();
        assert!(locked.to_string().contains("Keychain lookup failed"));

        // Malformed .credentials.json -> parse Err (not None), and collect_anthropic
        // must not turn it into SignedOut.
        let corrupt_dir = base.join("corrupt");
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join(".credentials.json"), "{not-json").unwrap();
        assert!(
            claude_credentials_with(&corrupt_dir, false, false, |_| unreachable!())
                .unwrap()
                .store_error
                .is_some()
        );
        let corrupt_spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "corrupt",
            "label": "Claude (corrupt)",
            "authType": "oauth",
            "source": "claude-code",
            "configDir": corrupt_dir,
        }))
        .unwrap();
        assert!(!collect_anthropic(&corrupt_spec)
            .unwrap_err()
            .is::<SignedOut>());

        // Unreadable .credentials.json (a directory where a file is expected) -> Err (not None),
        // and collect_anthropic must not turn it into SignedOut.
        let unreadable_dir = base.join("unreadable");
        fs::create_dir_all(unreadable_dir.join(".credentials.json")).unwrap();
        assert!(
            claude_credentials_with(&unreadable_dir, false, false, |_| unreachable!())
                .unwrap()
                .store_error
                .is_some()
        );
        let unreadable_spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "unreadable",
            "label": "Claude (unreadable)",
            "authType": "oauth",
            "source": "claude-code",
            "configDir": unreadable_dir,
        }))
        .unwrap();
        assert!(!collect_anthropic(&unreadable_spec)
            .unwrap_err()
            .is::<SignedOut>());

        // Expired file credential + optional Keychain lookup finds no item ->
        // keep the file credential eligible for refresh.
        let expired_dir = base.join("expired-file");
        fs::create_dir_all(&expired_dir).unwrap();
        fs::write(
            expired_dir.join(".credentials.json"),
            json!({
                "claudeAiOauth": {
                    "accessToken": "expired-token",
                    "refreshToken": "usable-refresh",
                    "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339()
                }
            })
            .to_string(),
        )
        .unwrap();
        let credentials = claude_credentials_with(&expired_dir, true, true, |_| Ok(None)).unwrap();
        let (oauth, store) = &credentials.candidates[0];
        assert_eq!(oauth["refreshToken"], "usable-refresh");
        assert!(matches!(store, ClaudeCredentialStore::File(_)));

        // Expired file credential + locked Keychain -> lookup Err (preserve cache).
        assert!(claude_credentials_with(&expired_dir, true, true, |_| {
            Err(anyhow!("macOS Keychain lookup failed: locked"))
        })
        .is_err());

        // classify_keychain_lookup distinguishes exit 44 (not found) from other failures.
        assert!(
            classify_keychain_lookup(Some(44), false, Vec::new(), b"not found")
                .unwrap()
                .is_none()
        );
        assert!(classify_keychain_lookup(Some(36), false, Vec::new(), b"locked").is_err());
        assert_eq!(
            classify_keychain_lookup(Some(0), true, b"secret".to_vec(), b"").unwrap(),
            Some(b"secret".to_vec())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn claude_tries_every_store_before_reporting_a_file_error_or_signed_out() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-claude-stores-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let oauth = |access: &str, refresh: &str, hours: i64| {
            json!({"claudeAiOauth": {
                "accessToken": access,
                "refreshToken": refresh,
                "expiresAt": (Utc::now() + Duration::hours(hours)).to_rfc3339()
            }})
            .to_string()
        };
        // Collects with the given file and Keychain contents. The grant
        // "revoked" is rejected; any other grant yields a new access token.
        let collect = |file: &str, keychain: Option<String>| {
            fs::write(dir.join(".credentials.json"), file).unwrap();
            let credentials =
                claude_credentials_with(&dir, true, true, |_| Ok(keychain.map(String::into_bytes)))
                    .unwrap();
            let mut used = String::new();
            let result = collect_claude_credentials(
                credentials,
                "claude /login",
                |_, headers| {
                    used = headers[AUTHORIZATION].to_str().unwrap().into();
                    Ok(json!({"five_hour": {"utilization": 25.0}}))
                },
                |oauth| {
                    if oauth["refreshToken"] == "revoked" {
                        return Err(http_status_error(400, r#"{"error":"invalid_grant"}"#));
                    }
                    // Stop before persisting: this test never writes a store.
                    Err(anyhow!("refreshed with {}", oauth["refreshToken"]))
                },
            );
            (result, used)
        };

        // Unreadable file, current Keychain token.
        let (result, used) = collect("{not-json", Some(oauth("kc", "", 1)));
        assert!(result.is_ok());
        assert_eq!(used, "Bearer kc");

        // Expired file token with no grant, or a revoked one: the Keychain
        // grant is tried.
        for file_grant in ["", "revoked"] {
            let (result, _) = collect(
                &oauth("file", file_grant, -2),
                Some(oauth("kc", "kc-grant", -1)),
            );
            assert_eq!(
                result.unwrap_err().to_string(),
                "refreshed with \"kc-grant\""
            );
        }

        // Neither store is usable: signed out.
        let (result, _) = collect(&oauth("file", "", -2), Some(oauth("kc", "revoked", -1)));
        assert!(result.unwrap_err().is::<SignedOut>());

        // A malformed Keychain item does not stop the file grant, and is
        // reported only when the file cannot supply quota.
        let (result, _) = collect(&oauth("file", "file-grant", -2), Some("{not-json".into()));
        assert_eq!(
            result.unwrap_err().to_string(),
            "refreshed with \"file-grant\""
        );
        let (result, _) = collect(&oauth("file", "revoked", -2), Some("{not-json".into()));
        let error = result.unwrap_err();
        assert!(!error.is::<SignedOut>());
        assert!(error.to_string().contains("parse macOS Keychain item"));

        // An unreadable file may hold the login, so it is not signed out.
        for keychain in [None, Some(oauth("kc", "revoked", -1))] {
            let (result, _) = collect("{not-json", keychain);
            let error = result.unwrap_err();
            assert!(!error.is::<SignedOut>());
            assert!(error.to_string().contains("parse Claude credential file"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_out_cache_is_dropped_even_when_it_cannot_be_unlinked() {
        use std::os::unix::fs::PermissionsExt;

        // Root ignores the permissions this test relies on.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-readonly",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "herdr-signed-out-readonly-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let cache_file = dir.join("account.json");
        let chmod = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let succeed = |_: &AccountSpec| {
            Ok(CollectedCapacity::limits(vec![quota_limit(
                "5h",
                Some(28.0),
                None,
            )]))
        };
        let logged_out = |_: &AccountSpec| Err(signed_out("claude /login"));

        collect_account_with(&spec, &cache_file, 180, false, succeed);
        chmod(&dir, 0o555);
        // The marker cannot be created, though the file can be emptied: the
        // card says the sign-out was not recorded.
        let forced = collect_account_with(&spec, &cache_file, 180, true, logged_out);
        assert!(forced.warning.contains("sign-out could not be recorded"));
        assert!(forced.warning.contains("older quota may reappear"));
        assert!(!forced.warning.contains("failed to clear"));
        let reopened = collect_account_with(&spec, &cache_file, 180, false, logged_out);
        assert_eq!(reopened.limits[0].status, LimitStatus::SignedOut);

        // Neither unlink nor truncate is possible: say so on the card.
        chmod(&dir, 0o755);
        collect_account_with(&spec, &cache_file, 180, true, succeed);
        chmod(&cache_file, 0o444);
        chmod(&dir, 0o555);
        let stuck = collect_account_with(&spec, &cache_file, 180, true, logged_out);
        assert!(stuck.warning.contains("failed to clear cached quota"));
        assert!(stuck.warning.contains("sign-out could not be recorded"));
        let rendered = render(&Config::default(), &[stuck], false, 120);
        assert!(rendered.contains("sign-out could not be recorded"));

        chmod(&dir, 0o755);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_out_marker_discards_older_successful_collection() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-race",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let cache_file = std::env::temp_dir().join(format!(
            "herdr-signed-out-race-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let quota = || {
            Ok(CollectedCapacity::limits(vec![quota_limit(
                "5h",
                Some(28.0),
                None,
            )]))
        };

        // A collection that is overtaken by a sign-out returns without waiting
        // for it, and does not cache its result.
        let older = collect_account_with(&spec, &cache_file, 180, true, |_| {
            collect_account_with(&spec, &cache_file, 180, true, |_| {
                Err(signed_out("claude /login"))
            });
            quota()
        });
        assert!(!cache_file.exists());

        // One that had already passed that check and writes late is ignored,
        // both as fresh quota and as a stale fallback.
        fs::write(&cache_file, serde_json::to_vec(&older).unwrap()).unwrap();
        let next = collect_account_with(&spec, &cache_file, 180, false, |_| {
            Err(anyhow!("server unavailable"))
        });
        assert_eq!(next.limits[0].status, LimitStatus::Unavailable);

        // Signing back in caches again.
        collect_account_with(&spec, &cache_file, 180, true, |_| quota());
        assert!(read_cached_from(&spec, &cache_file).is_some());

        for (marker, _) in sign_out_markers(&cache_file).unwrap_or_default() {
            let _ = fs::remove_file(marker);
        }
        let _ = fs::remove_file(cache_file);
    }

    #[test]
    fn delayed_older_sign_out_marker_does_not_hide_a_newer_one() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-delayed",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "herdr-signed-out-delayed-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let cache_file = dir.join("account.json");
        let t1 = Utc::now() - Duration::seconds(30);
        let t2 = t1 + Duration::seconds(10);
        let t3 = t1 + Duration::seconds(20);

        mark_signed_out_at(&cache_file, t3).unwrap();
        // The sign-out at t1 is recorded only after the one at t3.
        mark_signed_out_at(&cache_file, t1).unwrap();
        assert!(predates_sign_out(&cache_file, t2));
        assert!(predates_sign_out(&cache_file, t3));
        assert!(!predates_sign_out(&cache_file, t3 + Duration::seconds(1)));

        // A collection that started at t2 is neither written nor reused.
        let stale = CapacityAccount {
            fetched_at: t2,
            collector_fingerprint: collector_fingerprint(&spec),
            ..unavailable_account(&spec, String::new())
        };
        fs::write(&cache_file, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(read_cached_from(&spec, &cache_file).is_none());
        let next = collect_account_with(&spec, &cache_file, 180, false, |_| {
            Err(anyhow!("server unavailable"))
        });
        assert_eq!(next.limits[0].status, LimitStatus::Unavailable);

        // A newer sign-out drops the older markers only.
        mark_signed_out_at(&cache_file, t3 + Duration::seconds(5)).unwrap();
        assert_eq!(sign_out_markers(&cache_file).unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_sign_out_marker_counts_at_its_name_time() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-empty-marker",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "herdr-signed-out-empty-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let cache_file = dir.join("account.json");
        let at = Utc::now() - Duration::seconds(30);
        mark_signed_out_at(&cache_file, at).unwrap();
        let markers = sign_out_markers(&cache_file).unwrap();
        assert_eq!(markers.len(), 1);
        assert_eq!(fs::metadata(&markers[0].0).unwrap().len(), 0);
        // A name that is not a marker is ignored.
        fs::write(dir.join("account.json.signed-out.junk"), []).unwrap();
        assert_eq!(sign_out_markers(&cache_file).unwrap().len(), 1);

        assert!(predates_sign_out(&cache_file, at));
        assert!(!predates_sign_out(&cache_file, at + Duration::seconds(1)));
        collect_account_with(&spec, &cache_file, 180, true, |_| {
            Ok(CollectedCapacity::limits(vec![quota_limit(
                "5h",
                Some(28.0),
                None,
            )]))
        });
        assert!(read_cached_from(&spec, &cache_file).is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_sign_out_markers_reject_older_collections() {
        use std::os::unix::fs::PermissionsExt;
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-unlistable",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "herdr-signed-out-unlistable-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let cache_file = dir.join("account.json");
        // A missing directory means no sign-out.
        assert!(!predates_sign_out(&cache_file, Utc::now()));

        let older = CapacityAccount {
            fetched_at: Utc::now() - Duration::seconds(10),
            collector_fingerprint: collector_fingerprint(&spec),
            ..unavailable_account(&spec, String::new())
        };
        mark_signed_out_at(&cache_file, Utc::now()).unwrap();
        fs::write(&cache_file, serde_json::to_vec(&older).unwrap()).unwrap();
        // Writable and searchable, but not listable.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::read_dir(&dir).is_ok() {
            // Running as a user that ignores directory modes (root).
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        assert!(sign_out_markers(&cache_file).is_none());
        assert!(predates_sign_out(&cache_file, Utc::now()));
        assert!(read_cached_from(&spec, &cache_file).is_none());
        // Neither a fresh read nor the stale fallback reuses the older entry,
        // and the collection is not written to the cache.
        let before = fs::read(&cache_file).unwrap();
        let fresh = collect_account_with(&spec, &cache_file, 180, false, |_| {
            Err(anyhow!("server unavailable"))
        });
        assert_eq!(fresh.limits[0].status, LimitStatus::Unavailable);
        collect_account_with(&spec, &cache_file, 180, true, |_| {
            Ok(CollectedCapacity::limits(vec![quota_limit(
                "5h",
                Some(28.0),
                None,
            )]))
        });
        assert_eq!(fs::read(&cache_file).unwrap(), before);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn named_claude_secret_ref_signed_out_guides_keychain_update_and_preserves_lookup_errors() {
        let reference = SecretRef {
            kind: "macos-keychain".into(),
            service: "herdr-model-capacity-claude".into(),
            account: "personal".into(),
        };
        let expired_secret = json!({
            "claudeAiOauth": {
                "accessToken": "expired-named-token",
                "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339()
            }
        })
        .to_string();

        // Expired OAuth copy with no refresh token -> signed out with login + Keychain update hint.
        let expired_err = collect_anthropic_secret_ref_with_refresh(
            &reference,
            None,
            |_| Ok(expired_secret.clone()),
            |_url, _headers| unreachable!("usage must not be called"),
            |_| unreachable!("refresh must not be called"),
        )
        .unwrap_err();
        let expired_so = expired_err.downcast_ref::<SignedOut>().expect("signed out");
        assert!(expired_so.hint.contains("claude /login"));
        assert!(expired_so
            .hint
            .contains("herdr-model-capacity-claude/personal"));

        // When configDir is also configured, include its shell-safe CLAUDE_CONFIG_DIR.
        let with_dir = collect_anthropic_secret_ref_with_refresh(
            &reference,
            Some(Path::new("/tmp/Claude Work")),
            |_| Ok(expired_secret),
            |_url, _headers| unreachable!("usage must not be called"),
            |_| unreachable!("refresh must not be called"),
        )
        .unwrap_err();
        let with_dir_so = with_dir.downcast_ref::<SignedOut>().expect("signed out");
        assert!(with_dir_so
            .hint
            .contains("CLAUDE_CONFIG_DIR='/tmp/Claude Work' claude /login"));
        assert!(with_dir_so
            .hint
            .contains("herdr-model-capacity-claude/personal"));

        // Confirmed missing named Keychain item -> signed out with update hint.
        let missing_err = collect_anthropic_secret_ref_with_refresh(
            &reference,
            None,
            |_| Err(anyhow::Error::new(KeychainItemNotFound)),
            |_url, _headers| unreachable!("usage must not be called"),
            |_| unreachable!("refresh must not be called"),
        )
        .unwrap_err();
        let missing_so = missing_err.downcast_ref::<SignedOut>().expect("signed out");
        assert!(missing_so.hint.contains("claude /login"));
        assert!(missing_so
            .hint
            .contains("herdr-model-capacity-claude/personal"));

        // Keychain lookup error (e.g. locked Keychain) stays an ordinary error.
        let lookup_err = collect_anthropic_secret_ref_with_refresh(
            &reference,
            None,
            |_| Err(anyhow!("macOS Keychain lookup failed: locked")),
            |_url, _headers| unreachable!("usage must not be called"),
            |_| unreachable!("refresh must not be called"),
        )
        .unwrap_err();
        assert!(!lookup_err.is::<SignedOut>());
    }

    #[test]
    fn refresh_claude_oauth_maps_response_and_rotates_refresh_token() {
        // The refresh grant request shape and the response mapping are pinned:
        // client_id/scope are sent, refresh_token is rotated when returned,
        // expiresAt becomes a millisecond epoch, and subscriptionType survives.
        let oauth = json!({
            "accessToken": "old-access",
            "refreshToken": "old-refresh",
            "expiresAt": (Utc::now() - Duration::hours(1)).to_rfc3339(),
            "refreshTokenExpiresAt": (Utc::now() + Duration::days(30)).to_rfc3339(),
            "scopes": ["user:inference", "user:profile"],
            "subscriptionType": "pro",
            "rateLimitTier": "default_claude_ai",
        });
        let after = Utc::now();

        let merged = refresh_claude_oauth_with(&oauth, |_url, body, _headers| {
            assert_eq!(body["grant_type"], "refresh_token");
            assert_eq!(body["refresh_token"], "old-refresh");
            assert_eq!(body["client_id"], CLAUDE_OAUTH_CLIENT_ID);
            assert_eq!(body["scope"], "user:inference user:profile");
            Ok(json!({
                "access_token": "new-access",
                "refresh_token": "rotated-refresh",
                "expires_in": 28800,
                "refresh_token_expires_in": 2505600,
                "scope": "user:inference user:profile",
                "token_type": "Bearer",
            }))
        })
        .unwrap();

        assert_eq!(merged["accessToken"], "new-access");
        assert_eq!(merged["refreshToken"], "rotated-refresh");
        assert_eq!(merged["subscriptionType"], "pro");
        assert_eq!(merged["rateLimitTier"], "default_claude_ai");
        // expiresAt is a millisecond epoch ~8h in the future.
        let exp = parse_time(merged.get("expiresAt")).unwrap();
        assert!(exp > after);
        assert!(exp <= after + Duration::seconds(28805));
        let rte = parse_time(merged.get("refreshTokenExpiresAt")).unwrap();
        assert!(rte > after);
        assert_eq!(merged["scopes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn standard_and_named_claude_credentials_collect_independently_with_distinct_reasons() {
        // The standard `Claude Code-credentials` Keychain item, modeled as the
        // OAuth payload `claude_credentials` would hand to the collector.
        let standard_oauth = json!({
            "accessToken": "standard-token",
            "expiresAt": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });
        let standard_limits = claude_oauth_usage_with(&standard_oauth, |_url, _headers| {
            Ok(json!({"five_hour": {"utilization": 30.0}, "seven_day": {"utilization": 10.0}}))
        })
        .unwrap();
        assert_eq!(standard_limits[0].remaining_percent, Some(70.0));

        // A named Keychain item under
        // herdr-model-capacity-claude/personal holding an OAuth-shaped
        // credential, collected independently from the standard item.
        let named = SecretRef {
            kind: "macos-keychain".into(),
            service: "herdr-model-capacity-claude".into(),
            account: "personal".into(),
        };
        let named_limits = collect_anthropic_secret_ref_with(
            &named,
            |_| {
                Ok(json!({"claudeAiOauth": {
                    "accessToken": "named-token",
                    "expiresAt": (Utc::now() + Duration::hours(1)).to_rfc3339()
                }})
                .to_string())
            },
            |_url, _headers| {
                Ok(json!({"five_hour": {"utilization": 5.0}, "seven_day": {"utilization": 15.0}}))
            },
        )
        .unwrap();
        assert_eq!(named_limits[0].remaining_percent, Some(95.0));

        // A genuine setup-token-shaped secret is reported as unsupported, never
        // as zero, and never re-attempts the network.
        let setup_token = collect_anthropic_secret_ref_with(
            &named,
            |_| Ok("cc-setup-token-not-oauth-shaped".into()),
            |_url, _headers| unreachable!("setup-token credentials must not call the endpoint"),
        )
        .unwrap();
        assert_eq!(setup_token.len(), 1);
        assert_eq!(setup_token[0].status, LimitStatus::Unknown);
        assert!(setup_token[0].remaining_percent.is_none());
        assert!(setup_token[0]
            .detail
            .contains("not an OAuth-shaped payload"));
        assert!(!setup_token[0]
            .detail
            .contains("cc-setup-token-not-oauth-shaped"));
    }

    #[test]
    fn distinct_anthropic_accounts_get_unique_cache_keys_and_independent_fingerprints() {
        let standard: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "work",
            "label": "Work",
            "authType": "oauth",
            "allowKeychain": true
        }))
        .unwrap();
        let mut personal: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "personal",
            "label": "Personal",
            "authType": "oauth",
            "secretRef": {
                "kind": "macos-keychain",
                "service": "herdr-model-capacity-claude",
                "account": "personal"
            }
        }))
        .unwrap();

        assert_ne!(cache_path(&standard), cache_path(&personal));
        let standard_fingerprint = collector_fingerprint(&standard);
        let original_personal_fingerprint = collector_fingerprint(&personal);
        assert_ne!(standard_fingerprint, original_personal_fingerprint);

        // Changing the personal account's credential reference invalidates only
        // its own cache entry; the standard account refreshes independently.
        personal.secret_ref.as_mut().unwrap().account = "alt".into();
        assert_ne!(
            collector_fingerprint(&personal),
            original_personal_fingerprint
        );
        assert_eq!(collector_fingerprint(&standard), standard_fingerprint);
    }

    #[test]
    fn duplicate_keychain_reference_does_not_become_a_third_subscription() {
        let config: Config = serde_json::from_value(json!({
            "accounts": [
                {
                    "provider": "anthropic",
                    "accountId": "work",
                    "label": "Work",
                    "secretRef": {
                        "kind": "macos-keychain",
                        "service": "herdr-model-capacity-claude",
                        "account": "shared"
                    }
                },
                {
                    "provider": "anthropic",
                    "accountId": "personal",
                    "label": "Personal",
                    "secretRef": {
                        "kind": "macos-keychain",
                        "service": "herdr-model-capacity-claude",
                        "account": "shared"
                    }
                }
            ]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&config);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].account_id, "work");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].error.contains("duplicate Keychain reference"));
    }

    #[test]
    fn rejects_ambiguous_openrouter_sources_and_fingerprints_secret_selectors() {
        let config: Config = serde_json::from_value(json!({
            "accounts": [{
                "provider": "openrouter",
                "accountId": "default",
                "label": "OpenRouter",
                "tokenEnv": "OPENROUTER_API_KEY",
                "tokenSecretRef": {
                    "kind": "macos-keychain",
                    "service": "capacity-openrouter",
                    "account": "ordinary"
                }
            }]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&config);
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].error.contains("exactly one OpenRouter"));

        let generic_ref: Config = serde_json::from_value(json!({
            "accounts": [{
                "provider": "openrouter",
                "accountId": "wrong-ref",
                "label": "OpenRouter",
                "secretRef": {
                    "kind": "macos-keychain",
                    "service": "capacity-openrouter",
                    "account": "ordinary"
                }
            }]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&generic_ref);
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0]
            .error
            .contains("secretRef is not valid for OpenRouter"));

        let mut first: AccountSpec = serde_json::from_value(json!({
            "provider": "openrouter",
            "accountId": "default",
            "label": "OpenRouter",
            "tokenSecretRef": {
                "kind": "macos-keychain",
                "service": "capacity-openrouter",
                "account": "ordinary"
            }
        }))
        .unwrap();
        let original = collector_fingerprint(&first);
        first.token_secret_ref.as_mut().unwrap().account = "other".into();
        assert_ne!(original, collector_fingerprint(&first));
    }

    #[test]
    fn openrouter_card_omits_identity_and_scope_but_preserves_capacity_data() {
        let collected = parse_openrouter_key(
            &json!({"data": {
                "label": "sk-or-v1-…cafe",
                "is_management_key": false,
                "limit": 10.0,
                "limit_remaining": 8.0
            }}),
            OpenRouterScope::Key,
        )
        .unwrap();
        let key_account = CapacityAccount {
            provider: "openrouter".into(),
            account_id: "default".into(),
            label: "Personal OpenRouter".into(),
            auth_type: "api".into(),
            credential_label: collected.credential_label,
            capacity_scope: collected.capacity_scope,
            limits: collected.limits,
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        };
        let credits = parse_openrouter_credits(
            &json!({"data": {"total_credits": 50.0, "total_usage": 12.5}}),
            "sk-or-mgmt-…1234".into(),
        )
        .unwrap();
        let credits_account = CapacityAccount {
            provider: "openrouter".into(),
            account_id: "management".into(),
            label: "Work OpenRouter".into(),
            auth_type: "api".into(),
            credential_label: credits.credential_label,
            capacity_scope: credits.capacity_scope,
            limits: credits.limits,
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        };
        let accounts = [key_account, credits_account];
        let pane = strip_ansi(&render(&Config::default(), &accounts, false, 80));
        assert!(pane.contains("Personal OpenRouter"));
        assert!(pane.contains("$8.00/$10.00 remaining"));
        assert!(pane.contains("Work OpenRouter"));
        assert!(pane.contains("$37.50/$50.00 remaining"));
        assert!(!pane.contains("OpenRouter key spending limit"));
        assert!(!pane.contains("account-wide OpenRouter credits"));
        assert!(!pane.contains("key ID sk-or-v1-…cafe"));
        assert!(!pane.contains("key ID sk-or-mgmt-…1234"));
        let compact = strip_ansi(&render(&Config::default(), &accounts, true, 30));
        assert!(compact.contains("Personal OpenRouter"));
        assert!(compact.contains("$8.00/$10.00"));
        assert!(compact.contains("Work OpenRouter"));
        assert!(compact.contains("$37.50/$50.00"));
        let probe = serde_json::to_value(&accounts[0]).unwrap();
        assert_eq!(probe["credentialLabel"], "sk-or-v1-…cafe");
        assert_eq!(probe["capacityScope"], "key_spending_limit");
    }

    #[test]
    fn renders_multiple_accounts_as_separate_capacity_lines() {
        let accounts = vec![
            test_account("personal", "Personal", 28.0),
            test_account("work", "Work", 9.0),
        ];
        let output = render(&Config::default(), &accounts, true, 40);
        assert!(output.contains("Personal") && output.contains("72%"));
        assert!(output.contains("Work") && output.contains("91%"));
    }

    #[test]
    fn ultra_compact_render_never_exceeds_pty_width() {
        let accounts = vec![test_account("personal", "個人 subscription", 28.0)];
        let output = render(&Config::default(), &accounts, false, 4);
        assert!(output.lines().all(|line| UnicodeWidthStr::width(line) <= 4));
    }

    #[test]
    fn renders_amp_cards_in_narrow_and_wide_layouts() {
        // `render` formats resets against the real clock, so the fixture's
        // "renewal in 29 days" must be parsed relative to now or it expires.
        let now = Utc::now();
        let mut limits =
            parse_amp_usage_at(include_str!("../tests/fixtures/amp/subscription.txt"), now)
                .unwrap()
                .limits;
        limits.push(money_limit("Individual credits", 25.64, None));
        let account = CapacityAccount {
            provider: "amp".into(),
            account_id: "billing".into(),
            label: "AMP billing".into(),
            auth_type: "cli".into(),
            credential_label: String::new(),
            capacity_scope: String::new(),
            limits,
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        };
        for width in [30, 80] {
            let output = strip_ansi(&render(
                &Config::default(),
                std::slice::from_ref(&account),
                false,
                width,
            ));
            assert!(output.contains("AMP"));
            assert!(output.contains("AMP billing"));
            assert!(output.contains("$25.64"));
            assert!(output.contains("Other"));
            assert!(output.contains("Orbs"));
        }
        let output = strip_ansi(&render(
            &Config::default(),
            std::slice::from_ref(&account),
            false,
            80,
        ));
        assert!(output.contains("Megawatt [renewal in "));
        assert!(output.contains("Other"));
        assert!(output.contains("Orbs"));
        assert!(output.contains("Available Credits"));
        assert!(!output.contains("Individual credits"));
        assert!(!output.contains("renewal reported"));
        assert!(!output.contains("$25.64 remaining"));
        assert_eq!(output.matches("renewal in").count(), 1);

        let mut narrow_account = account.clone();
        let narrow_reset = Utc::now() + Duration::days(29);
        narrow_account.limits[0].resets_at = Some(narrow_reset);
        narrow_account.limits[1].resets_at = Some(narrow_reset);
        let narrow_output = strip_ansi(&render(
            &Config::default(),
            std::slice::from_ref(&narrow_account),
            false,
            24,
        ));
        assert!(narrow_output.contains("Megawatt · "));

        let warning_output = render(
            &Config {
                critical_usd: Some(30.0),
                ..Config::default()
            },
            std::slice::from_ref(&account),
            false,
            80,
        );
        assert!(warning_output.contains("\x1b[31m$25.64\x1b[0m"));

        let mut expired = account.clone();
        expired.limits[0].resets_at = Some(Utc::now() - Duration::days(1));
        expired.limits[1].resets_at = expired.limits[0].resets_at;
        let expired_output = strip_ansi(&render(
            &Config::default(),
            std::slice::from_ref(&expired),
            false,
            80,
        ));
        assert!(!expired_output.contains("renewal in"));
        assert!(!expired_output.contains("renewal reported"));
    }

    #[test]
    fn compact_money_keeps_its_name_and_amp_free_shows_its_cap() {
        let credits = money_limit("API credits", 1234.56, None);
        let compact = render_money_limit(&credits, &Config::default(), true, true, 18);
        assert!(compact.contains("API"));
        assert!(!compact.contains("remaining"));

        let amp_free = amp_money_limit("Amp Free", "4.71", Some("10")).unwrap();
        let wide = render_money_limit(&amp_free, &Config::default(), false, true, 80);
        assert!(strip_ansi(&wide).contains("$4.71/$10.00 remaining"));
        assert!(wide.contains("\x1b[32m$4.71\x1b[0m"));
    }

    #[test]
    fn stale_unknown_money_is_not_rendered_as_zero() {
        let limit = CapacityLimit {
            name: "key limit".into(),
            kind: "credits".into(),
            unit: "usd".into(),
            remaining: None,
            total: None,
            remaining_percent: None,
            resets_at: None,
            status: LimitStatus::Stale,
            detail: "this key has no spending limit".into(),
        };
        let output = render_limit(&limit, &Config::default(), false, 60);
        assert!(output.contains("unknown"));
        assert!(!output.contains("$0.00"));
    }

    #[test]
    fn stale_cache_expires_after_a_day_and_reports_its_age() {
        let now = DateTime::parse_from_rfc3339("2026-08-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(stale_cache_is_usable(now - Duration::hours(24), now));
        assert!(!stale_cache_is_usable(
            now - Duration::hours(24) - Duration::seconds(1),
            now
        ));
        assert!(!stale_cache_is_usable(now + Duration::seconds(1), now));
        assert_eq!(stale_age_label(now - Duration::seconds(30), now), "now");
        assert_eq!(stale_age_label(now - Duration::minutes(5), now), "5m");
        assert_eq!(stale_age_label(now - Duration::hours(3), now), "3h");
    }

    fn amp_spec(account_id: &str, label: &str) -> AccountSpec {
        serde_json::from_value(json!({
            "provider": "amp",
            "accountId": account_id,
            "label": label,
            "authType": "cli"
        }))
        .unwrap()
    }

    fn cached_amp_account_with_credits(remaining: f64) -> CapacityAccount {
        CapacityAccount {
            provider: "amp".into(),
            account_id: "billing".into(),
            label: "AMP billing".into(),
            auth_type: "cli".into(),
            credential_label: String::new(),
            capacity_scope: String::new(),
            limits: vec![money_limit("Individual credits", remaining, None)],
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        }
    }

    #[test]
    fn amp_signed_out_error_clears_cached_limits_and_becomes_unavailable() {
        let spec = amp_spec("billing", "AMP billing");
        let cached = cached_amp_account_with_credits(25.64);
        let account =
            account_for_collection_error(&spec, Some(cached), anyhow!(AMP_SIGNED_OUT_ERROR));
        assert_eq!(account.limits.len(), 1);
        assert_eq!(account.limits[0].status, LimitStatus::Unavailable);
        assert!(account.limits[0].remaining.is_none());
        assert!(!account
            .limits
            .iter()
            .any(|limit| limit.status == LimitStatus::Stale));
        assert!(account.error.contains("signed out"));
    }

    #[test]
    fn transient_amp_error_still_reuses_stale_cached_limits() {
        let spec = amp_spec("billing", "AMP billing");
        let cached = cached_amp_account_with_credits(25.64);
        let account = account_for_collection_error(
            &spec,
            Some(cached),
            anyhow!("command timed out after 10s"),
        );
        assert_eq!(account.limits.len(), 1);
        assert_eq!(account.limits[0].status, LimitStatus::Stale);
        assert_eq!(account.limits[0].remaining, Some(25.64));
    }

    #[test]
    fn missing_claude_credential_is_signed_out_with_a_login_hint() {
        let dir = std::env::temp_dir().join(format!("herdr-signed-out-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed",
            "label": "Claude (lapsed)",
            "authType": "oauth",
            "source": "claude-code",
            "configDir": dir,
        }))
        .unwrap();
        let error = collect_anthropic(&spec).unwrap_err();
        let _ = fs::remove_dir_all(&dir);
        let signed_out = error.downcast_ref::<SignedOut>().expect("signed out");
        assert!(signed_out.hint.starts_with("CLAUDE_CONFIG_DIR="));
        assert!(signed_out.hint.ends_with("claude /login"));
    }

    #[test]
    fn signed_out_account_drops_cache_and_renders_one_dim_line_in_its_group() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let cached = test_account("lapsed", "Claude (lapsed)", 64.0);
        let hint = "CLAUDE_CONFIG_DIR=~/.claude-accounts/lapsed claude /login";
        let lapsed = account_for_collection_error(&spec, Some(cached), signed_out(hint));
        assert_eq!(lapsed.limits.len(), 1);
        assert_eq!(lapsed.limits[0].status, LimitStatus::SignedOut);
        assert_eq!(lapsed.limits[0].detail, hint);
        assert!(lapsed.error.is_empty());
        assert!(serde_json::to_value(&lapsed)
            .unwrap()
            .get("error")
            .is_none());
        assert!(lapsed.limits[0].remaining_percent.is_none());

        let accounts = [
            test_account("first", "Claude (first)", 28.0),
            lapsed,
            test_account("last", "Claude (last)", 90.0),
        ];
        let raw = render(&Config::default(), &accounts, false, 100);
        let line = "Claude (lapsed) · signed out · CLAUDE_CONFIG_DIR=~/.claude-accounts/lapsed claude /login";
        assert!(raw.contains(&format!("\x1b[2m{line}")));
        let output = strip_ansi(&raw);
        let lines: Vec<_> = output.lines().map(str::trim_end).collect();
        let at = lines.iter().position(|text| *text == line).unwrap();
        // Stays in place within its provider group, with nothing beneath it
        // but the card separator, and no warning marker.
        assert!(lines[..at]
            .iter()
            .any(|text| text.starts_with("Claude (first)")));
        assert!(lines[at..]
            .iter()
            .any(|text| text.starts_with("Claude (last)")));
        assert_eq!(lines[at + 1], "");
        assert!(!output.contains('⚠'));
    }

    #[test]
    fn signed_out_forced_refresh_invalidates_disk_cache_for_subsequent_collection() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed-disk",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let cache_file = std::env::temp_dir().join(format!(
            "herdr-signed-out-cache-{}-{}.json",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        // Initial collection succeeds and writes the disk cache.
        let initial = collect_account_with(&spec, &cache_file, 180, false, |_| {
            Ok(CollectedCapacity::limits(vec![quota_limit(
                "5h",
                Some(28.0),
                None,
            )]))
        });
        assert_eq!(initial.limits[0].status, LimitStatus::Ok);
        assert!(cache_file.exists());

        // Ordinary collection within refreshSeconds reuses the disk cache.
        let from_cache = collect_account_with(&spec, &cache_file, 180, false, |_| {
            unreachable!("fresh disk cache must be reused before sign-out")
        });
        assert_eq!(from_cache.limits[0].remaining_percent, Some(72.0));

        // Forced refresh (pressing `r`) sees conclusive SignedOut and removes the disk cache.
        let hint = "CLAUDE_CONFIG_DIR=~/.claude-accounts/lapsed claude /login";
        let forced = collect_account_with(&spec, &cache_file, 180, true, |_| Err(signed_out(hint)));
        assert_eq!(forced.limits[0].status, LimitStatus::SignedOut);
        assert_eq!(forced.limits[0].detail, hint);
        assert!(forced.error.is_empty());
        assert!(!cache_file.exists());

        // Reopening the pane (ordinary collection within refreshSeconds) must not
        // resurrect the pre-logout quota from disk.
        let reopened =
            collect_account_with(&spec, &cache_file, 180, false, |_| Err(signed_out(hint)));
        assert_eq!(reopened.limits[0].status, LimitStatus::SignedOut);
        assert!(reopened.limits[0].remaining_percent.is_none());
        assert!(reopened.error.is_empty());

        let _ = fs::remove_file(&cache_file);
    }

    #[test]
    fn signed_out_render_shows_hint_in_wide_compact_mode_and_preserves_dim_status_when_narrow() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "lapsed",
            "label": "Claude (lapsed)",
        }))
        .unwrap();
        let hint = "CLAUDE_CONFIG_DIR=~/.claude-accounts/lapsed claude /login";
        let lapsed = account_for_collection_error(&spec, None, signed_out(hint));

        // Explicit compact mode at 120 columns still shows the full login command.
        let compact_wide = render(&Config::default(), std::slice::from_ref(&lapsed), true, 120);
        let full_line = format!("Claude (lapsed) · signed out · {hint}");
        assert!(compact_wide.contains(&format!("\x1b[2m{full_line}\x1b[0m")));

        // Below 20 columns the narrow fallback still dims the line and preserves
        // the signed-out status within the pane width.
        for width in [12, 14, 18, 24, 30] {
            let raw = render(
                &Config::default(),
                std::slice::from_ref(&lapsed),
                false,
                width,
            );
            let dimmed_line = raw
                .lines()
                .find(|line| line.starts_with("\x1b[2m") && strip_ansi(line).contains("signed out"))
                .unwrap_or_else(|| {
                    panic!("expected dimmed signed-out line at width {width}, got:\n{raw}")
                });
            let visible = strip_ansi(dimmed_line);
            assert!(
                UnicodeWidthStr::width(visible.as_str()) <= width,
                "width {width} exceeded by {visible:?}"
            );
        }
    }

    #[test]
    fn login_hints_quote_paths_with_spaces_and_quotes_for_shell_assignment() {
        let home = home_dir();
        assert_eq!(
            claude_login_hint(&home.join(".claude-accounts/work")),
            "CLAUDE_CONFIG_DIR=~/.claude-accounts/work claude /login"
        );
        assert_eq!(
            claude_login_hint(&home.join("Claude Work")),
            "CLAUDE_CONFIG_DIR=~/'Claude Work' claude /login"
        );
        assert_eq!(
            claude_login_hint(&home.join("Bob's Claude")),
            "CLAUDE_CONFIG_DIR=~/'Bob'\\''s Claude' claude /login"
        );
        assert_eq!(
            codex_login_hint(Path::new("~/Codex Work")),
            "CODEX_HOME=~/'Codex Work' codex login"
        );
        assert_eq!(
            codex_login_hint(Path::new("/tmp/Bob's \"Codex\"")),
            "CODEX_HOME='/tmp/Bob'\\''s \"Codex\"' codex login"
        );
    }

    #[test]
    fn fresh_failure_error_is_not_rendered_twice() {
        let error = "no Claude OAuth credential in /missing";
        let mut account = test_account("personal", "Personal", 28.0);
        account.limits[0].status = LimitStatus::Unavailable;
        account.limits[0].detail = error.into();
        account.error = error.into();
        let output = strip_ansi(&render(&Config::default(), &[account], false, 80));
        assert_eq!(output.matches(error).count(), 1);
        assert!(!output.contains("last refresh failed"));
    }

    #[test]
    fn keychain_is_opt_in_even_without_a_claude_config_directory() {
        let spec: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "personal",
            "label": "Personal",
            "authType": "oauth",
            "source": "claude-code"
        }))
        .unwrap();
        assert!(spec.config_dir.is_none());
        assert!(!spec.allow_keychain);
    }

    #[test]
    fn claude_config_dir_fingerprint_matches_claude_code_namespacing() {
        // Claude Code namespaces its Keychain item by config dir: the service
        // for a non-default dir is
        // `Claude Code-credentials-<sha256(abs_config_dir)[:8]>`. Pin the
        // contract (first 8 hex chars of SHA-256 of the absolute dir) with a
        // synthetic path so a future change in Claude Code's namespacing can't
        // silently break resolution here.
        let dir = Path::new("/home/user/.claude-accounts/work");
        let expected: String = hex_lower(&Sha256::digest(dir.to_string_lossy().as_bytes()))
            .get(..8)
            .unwrap()
            .into();
        assert_eq!(claude_config_dir_fingerprint(dir), expected);
        // Sanity-check the helper against a known digest prefix.
        assert_eq!(&hex_lower(&Sha256::digest(b"abc"))[..8], "ba7816bf");
    }

    #[test]
    fn claude_config_dir_prefers_explicit_then_env_then_default() {
        // Explicit configDir wins over the env var.
        let explicit: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "a",
            "label": "A",
            "configDir": "/explicit/claude"
        }))
        .unwrap();
        env::set_var("CLAUDE_CONFIG_DIR", "/env/claude");
        assert_eq!(
            claude_config_dir(&explicit),
            PathBuf::from("/explicit/claude")
        );

        // No explicit configDir: fall back to CLAUDE_CONFIG_DIR, ~-expanded.
        let none: AccountSpec = serde_json::from_value(json!({
            "provider": "anthropic",
            "accountId": "a",
            "label": "A"
        }))
        .unwrap();
        assert_eq!(claude_config_dir(&none), expand_home("/env/claude"));

        // No configDir, no env: default ~/.claude.
        env::remove_var("CLAUDE_CONFIG_DIR");
        assert_eq!(claude_config_dir(&none), home_dir().join(".claude"));
    }

    #[test]
    fn long_ascii_and_cjk_amp_names_stay_within_the_pane() {
        let account = CapacityAccount {
            provider: "amp".into(),
            account_id: "billing".into(),
            label: "Very long Amp billing account label".into(),
            auth_type: "cli".into(),
            credential_label: String::new(),
            capacity_scope: String::new(),
            limits: vec![
                money_limit("Workspace A very long workspace capacity name", 24.0, None),
                CapacityLimit {
                    name: "非常に長いワークスペース名 · orb".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(94.0),
                    resets_at: None,
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
            ],
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        };
        for width in [20, 30, 36, 80] {
            let output = render(
                &Config::default(),
                std::slice::from_ref(&account),
                false,
                width,
            );
            assert!(output
                .lines()
                .all(|line| UnicodeWidthStr::width(strip_ansi(line).as_str()) <= width));
        }
    }

    #[test]
    fn every_limit_branch_stays_within_the_pane_width() {
        let mut account = test_account("personal", "Personal", 28.0);
        account.limits = vec![
            CapacityLimit {
                name: "7d · A very long model display name".into(),
                status: LimitStatus::Stale,
                ..quota_limit("unused", Some(28.0), None)
            },
            CapacityLimit {
                name: "A very long API credit balance name".into(),
                kind: "credits".into(),
                unit: "usd".into(),
                remaining: Some(12.34),
                total: None,
                remaining_percent: None,
                resets_at: None,
                status: LimitStatus::Stale,
                detail: String::new(),
            },
            CapacityLimit {
                name: "A very long unknown capacity name".into(),
                kind: "quota".into(),
                unit: "percent".into(),
                remaining: None,
                total: None,
                remaining_percent: None,
                resets_at: None,
                status: LimitStatus::Unknown,
                detail: String::new(),
            },
        ];
        for width in 20..=60 {
            let output = render(
                &Config::default(),
                std::slice::from_ref(&account),
                false,
                width,
            );
            for line in output.lines() {
                let line = strip_ansi(line);
                assert!(
                    UnicodeWidthStr::width(line.as_str()) <= width,
                    "line exceeds width {width}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn correlates_app_server_responses_and_ignores_notifications() {
        let mut messages = vec![
            json!({"method": "account/rateLimits/updated", "params": {}}),
            json!({"id": 3, "result": {"rateLimits": {"primary": {}}}}),
            json!({"id": 99, "result": {}}),
            json!({"id": 2, "result": {"account": {"type": "chatgpt"}}}),
        ]
        .into_iter();
        let CodexAppServerResponse::Active {
            account,
            rate_limits: limits,
        } = collect_app_server_responses(|| Ok(messages.next().expect("test message"))).unwrap()
        else {
            panic!("expected active codex account");
        };
        assert_eq!(account.pointer("/account/type"), Some(&json!("chatgpt")));
        assert!(limits.get("rateLimits").is_some());
    }

    #[test]
    fn codex_app_server_signed_out_is_independent_of_rate_limit_error_and_order() {
        // Rate-limit auth error arrives BEFORE account/read reports explicit null.
        let mut rate_limit_first = vec![
            json!({"id": 3, "error": {"code": -32000, "message": "not authenticated"}}),
            json!({"id": 2, "result": {"account": null}}),
        ]
        .into_iter();
        assert!(matches!(
            collect_app_server_responses(|| Ok(rate_limit_first.next().expect("test message")))
                .unwrap(),
            CodexAppServerResponse::SignedOut
        ));

        // account/read reports explicit null BEFORE rate-limit reply arrives.
        let mut account_first = vec![
            json!({"id": 2, "result": {"account": null}}),
            json!({"id": 3, "error": {"code": -32000, "message": "not authenticated"}}),
        ]
        .into_iter();
        assert!(matches!(
            collect_app_server_responses(|| Ok(account_first.next().expect("test message")))
                .unwrap(),
            CodexAppServerResponse::SignedOut
        ));

        // Malformed account/read result `{}` (missing `"account"` key) stays a
        // collection error rather than a conclusive logout.
        let mut malformed = vec![
            json!({"id": 3, "result": {"rateLimits": {}}}),
            json!({"id": 2, "result": {}}),
        ]
        .into_iter();
        let malformed_err =
            collect_app_server_responses(|| Ok(malformed.next().expect("test message")))
                .unwrap_err();
        assert!(malformed_err.to_string().contains("omitted account"));

        // Signed-in account with a rate-limit error propagates the rate-limit error.
        let mut active_with_error = vec![
            json!({"id": 3, "error": {"code": -32000, "message": "upstream 503"}}),
            json!({"id": 2, "result": {"account": {"type": "chatgpt"}}}),
        ]
        .into_iter();
        let rate_err =
            collect_app_server_responses(|| Ok(active_with_error.next().expect("test message")))
                .unwrap_err();
        assert!(rate_err.to_string().contains("upstream 503"));

        // collect_openai_with maps SignedOut to a shell-safe CODEX_HOME login hint.
        let err = collect_openai_with(Path::new("~/Codex Work"), || {
            Ok(CodexAppServerResponse::SignedOut)
        })
        .unwrap_err();
        let so = err.downcast_ref::<SignedOut>().expect("signed out");
        assert_eq!(so.hint, "CODEX_HOME=~/'Codex Work' codex login");
    }

    #[test]
    fn surfaces_app_server_errors_without_token_fallback() {
        let mut messages = vec![
            json!({"id": 2, "error": {"code": -32000, "message": "not authenticated"}}),
            json!({"id": 3, "result": {"rateLimits": {}}}),
        ]
        .into_iter();
        let error = collect_app_server_responses(|| Ok(messages.next().expect("test message")))
            .unwrap_err();
        assert!(error.to_string().contains("not authenticated"));
    }

    #[test]
    fn cache_keys_do_not_collapse_sanitized_account_ids() {
        let first = test_spec("work/us", "~/.codex-a");
        let second = test_spec("work-us", "~/.codex-a");
        assert_ne!(cache_path(&first), cache_path(&second));
    }

    #[test]
    fn collector_fingerprint_changes_with_codex_home() {
        let first = test_spec("work", "~/.codex-a");
        let second = test_spec("work", "~/.codex-b");
        assert_ne!(
            collector_fingerprint(&first),
            collector_fingerprint(&second)
        );
    }

    #[test]
    fn explicit_binding_wins_and_amp_is_never_guessed() {
        let accounts = vec![
            test_account("personal", "Personal", 20.0),
            test_account("work", "Work", 10.0),
        ];
        let config = Config {
            bindings: vec![AgentBinding {
                agent: "pi".into(),
                provider: "anthropic".into(),
                account_id: "work".into(),
                pane_id: String::new(),
                model: String::new(),
            }],
            ..Config::default()
        };
        assert_eq!(
            resolve_binding(
                &Pane {
                    pane_id: "p".into(),
                    agent: "pi".into(),
                    label: String::new(),
                    display_agent: String::new()
                },
                &config,
                &accounts
            )
            .unwrap()
            .account_id,
            "work"
        );
        assert!(resolve_binding(
            &Pane {
                pane_id: "a".into(),
                agent: "amp".into(),
                label: String::new(),
                display_agent: String::new()
            },
            &Config::default(),
            &accounts
        )
        .is_none());
    }

    fn test_account(id: &str, label: &str, used: f64) -> CapacityAccount {
        CapacityAccount {
            provider: "anthropic".into(),
            account_id: id.into(),
            label: label.into(),
            auth_type: "oauth".into(),
            credential_label: String::new(),
            capacity_scope: String::new(),
            limits: vec![quota_limit("5h", Some(used), None)],
            fetched_at: Utc::now(),
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        }
    }

    fn test_spec(id: &str, codex_home: &str) -> AccountSpec {
        AccountSpec {
            provider: "openai".into(),
            account_id: id.into(),
            label: "Test".into(),
            auth_type: "oauth".into(),
            source: "codex".into(),
            config_dir: None,
            allow_keychain: false,
            secret_ref: None,
            codex_home: Some(codex_home.into()),
            token_env: None,
            management_key_env: None,
            token_secret_ref: None,
            management_secret_ref: None,
            pi_auth_path: None,
            amp_settings_path: None,
        }
    }

    #[test]
    fn parses_antigravity_quota_summary_groups_and_windows() {
        let payload = json!({
            "response": {
                "planName": "Google AI Pro",
                "groups": [
                    {
                        "displayName": "Claude & GPT Models",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "displayName": "Weekly Limit",
                                "window": "weekly",
                                "remainingFraction": 0.42,
                                "resetTime": "2026-11-24T10:00:00Z"
                            },
                            {
                                "bucketId": "3p-5h",
                                "displayName": "5-Hour Window",
                                "window": "5h",
                                "remainingFraction": 0.0,
                                "resetTime": "2026-11-20T18:45:00Z"
                            },
                            {
                                "bucketId": "3p-daily",
                                "displayName": "Daily Limit",
                                "window": "daily"
                            }
                        ]
                    },
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {
                                "bucketId": "gemini-5h",
                                "displayName": "5-Hour Window",
                                "window": "5h",
                                "remainingFraction": 0.93,
                                "resetTime": "2026-11-20T21:30:00Z"
                            },
                            {
                                "bucketId": "gemini-weekly",
                                "displayName": "Weekly Limit",
                                "window": "weekly"
                            }
                        ]
                    }
                ]
            }
        });
        let collected = parse_antigravity_quota_summary(&payload).unwrap();
        assert_eq!(collected.credential_label, "Google AI Pro");
        assert_eq!(collected.capacity_scope, "subscription_quota");
        // Gemini groups in the summary are ignored; only non-Gemini groups are kept.
        assert_eq!(collected.limits.len(), 3);

        // Explicit 0.0 fraction is distinct from unknown.
        assert_eq!(collected.limits[0].name, "5h · Cl/GPT");
        assert_eq!(collected.limits[0].remaining_percent, Some(0.0));
        assert_eq!(collected.limits[0].status, LimitStatus::Ok);
        assert!(collected.limits[0].resets_at.is_some());

        // Missing remainingFraction stays Unknown, never fabricated as zero.
        assert_eq!(collected.limits[1].name, "1d · Cl/GPT");
        assert_eq!(collected.limits[1].remaining_percent, None);
        assert_eq!(collected.limits[1].status, LimitStatus::Unknown);

        assert_eq!(collected.limits[2].name, "7d · Cl/GPT");
        assert!((collected.limits[2].remaining_percent.unwrap() - 42.0).abs() < 1e-6);
    }

    #[test]
    fn rejects_antigravity_out_of_range_quota_fraction() {
        let negative = json!({
            "groups": [{
                "displayName": "Claude and GPT models",
                "buckets": [{
                    "bucketId": "3p-5h",
                    "remainingFraction": -0.1
                }]
            }]
        });
        assert!(parse_antigravity_quota_summary(&negative).is_err());

        let too_large = json!({
            "buckets": [{
                "modelId": "gemini-2.5-pro",
                "remainingFraction": 1.5
            }]
        });
        assert!(parse_antigravity_cloudcode_quota(&too_large, String::new()).is_err());
    }

    #[test]
    fn parses_antigravity_user_status_per_model_and_dedups_same_id() {
        let payload = json!({
            "userStatus": {
                "email": "private@example.com",
                "name": "Private Name",
                "planStatus": {
                    "planInfo": {
                        "planName": "Google AI Ultra",
                        "teamsTier": "TEAMS_TIER_PRO"
                    }
                },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 3.1 Pro (High)",
                            "modelOrAlias": { "model": "gemini-3.1-pro" },
                            "quotaInfo": {
                                "remainingFraction": 0.65,
                                "resetTime": "2026-11-20T22:00:00Z"
                            }
                        },
                        {
                            "label": "Gemini 3.1 Pro (Low)",
                            "modelOrAlias": { "model": "gemini-3.1-pro" },
                            "quotaInfo": {
                                "remainingFraction": 0.90,
                                "resetTime": "2026-11-20T23:00:00Z"
                            }
                        },
                        {
                            "label": "Gemini 2.5 Pro",
                            "modelOrAlias": { "model": "MODEL_PLACEHOLDER_M18" },
                            "quotaInfo": {
                                "remainingFraction": 0.80,
                                "resetTime": "2026-11-20T21:30:00Z"
                            }
                        },
                        {
                            "label": "Gemini 3 Flash",
                            "modelOrAlias": { "model": "gemini-3-flash" },
                            "quotaInfo": {
                                "remainingFraction": 1.0,
                                "resetTime": "2026-11-20T22:00:00Z"
                            }
                        },
                        {
                            "label": "Claude Sonnet 4.5 (Thinking)",
                            "quotaInfo": {
                                "remainingFraction": 0.35,
                                "resetTime": "2026-11-20T20:00:00Z"
                            }
                        },
                        {
                            "label": "GPT-OSS 120B",
                            "quotaInfo": {
                                "remainingFraction": 0.50,
                                "resetTime": "2026-11-20T21:00:00Z"
                            }
                        }
                    ]
                }
            }
        });
        let collected = parse_antigravity_user_status(&payload)
            .unwrap()
            .into_collected();
        assert_eq!(collected.credential_label, "Google AI Ultra");
        assert!(!collected.credential_label.contains("private@example.com"));
        let names: Vec<_> = collected.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Gemini 2.5 Pro",
                "gemini-3-flash",
                "gemini-3.1-pro",
                "Claude Sonnet 4.5 (Thinking)",
                "GPT-OSS 120B",
            ]
        );
        assert!((collected.limits[0].remaining_percent.unwrap() - 80.0).abs() < 1e-6);
        assert!((collected.limits[1].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
        assert!((collected.limits[2].remaining_percent.unwrap() - 65.0).abs() < 1e-6);
        assert!((collected.limits[3].remaining_percent.unwrap() - 35.0).abs() < 1e-6);
        assert!((collected.limits[4].remaining_percent.unwrap() - 50.0).abs() < 1e-6);
    }

    #[test]
    fn parses_antigravity_cloudcode_buckets() {
        let payload = json!({
            "buckets": [
                {
                    "modelId": "gemini-2.5-flash",
                    "remainingFraction": 0.95,
                    "resetTime": "2026-11-20T21:00:00Z"
                },
                {
                    "modelId": "gemini-2.5-pro",
                    "remainingFraction": 0.80,
                    "resetTime": "2026-11-20T20:00:00Z"
                },
                {
                    "modelId": "gemini-2.5-pro",
                    "remainingFraction": 0.90,
                    "resetTime": "2026-11-20T22:00:00Z"
                }
            ]
        });
        let collected = parse_antigravity_cloudcode_quota(&payload, "Google AI Pro".into())
            .unwrap()
            .into_collected();
        assert_eq!(collected.credential_label, "Google AI Pro");
        assert_eq!(collected.limits.len(), 2);
        assert_eq!(collected.limits[0].name, "gemini-2.5-flash");
        assert!((collected.limits[0].remaining_percent.unwrap() - 95.0).abs() < 1e-6);
        assert_eq!(
            collected.limits[0].resets_at,
            parse_time(Some(&json!("2026-11-20T21:00:00Z")))
        );
        assert_eq!(collected.limits[1].name, "gemini-2.5-pro");
        assert!((collected.limits[1].remaining_percent.unwrap() - 80.0).abs() < 1e-6);
        assert_eq!(
            collected.limits[1].resets_at,
            parse_time(Some(&json!("2026-11-20T20:00:00Z")))
        );
    }

    #[test]
    fn parses_antigravity_processes_and_listening_ports() {
        let ps_output = "\
  101 /usr/share/antigravity/language_server_linux_x64 --app_data_dir antigravity --extension_server_port 41234 --csrf_token ide-secret
  102 /usr/share/antigravity/language_server_linux_x64 --app_data_dir antigravity
  103 /home/user/.local/bin/agy --app-data-dir antigravity-cli
  104 /home/user/.local/bin/agy --help
  105 /usr/bin/unrelated_server --csrf_token other
";
        let processes = parse_antigravity_processes(ps_output, None);
        // Tokenless desktop language server (102), `agy --help` (104), and unrelated (105) skipped.
        assert_eq!(processes.len(), 2);
        // Language server with an explicit CSRF token is prioritized ahead of tokenless `agy`.
        assert_eq!(processes[0].pid, 101);
        assert_eq!(processes[0].csrf_token.as_deref(), Some("ide-secret"));
        assert_eq!(processes[0].extension_server_port, Some(41234));
        assert_eq!(processes[1].pid, 103);
        assert!(processes[1].is_agy);

        let filtered = parse_antigravity_processes(ps_output, Some("antigravity-cli"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 103);

        let lsof_output = "\
COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME
language_ 101 user   12u  IPv4  12345      0t0  TCP 127.0.0.1:45123 (LISTEN)
language_ 101 user   13u  IPv6  12346      0t0  TCP [::1]:45124 (LISTEN)
language_ 101 user   14u  IPv4  12347      0t0  TCP 192.168.1.5:8080 (LISTEN)
";
        assert_eq!(parse_lsof_listen_ports(lsof_output), vec![45123, 45124]);

        let ss_output = "\
State   Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
LISTEN  0      128    127.0.0.1:45123     0.0.0.0:*         users:((\"language_server\",pid=101,fd=12))
LISTEN  0      128    127.0.0.1:49999     0.0.0.0:*         users:((\"other\",pid=999,fd=3))
";
        assert_eq!(parse_ss_listen_ports(ss_output, 101), vec![45123]);
    }

    #[test]
    fn antigravity_local_endpoint_falls_back_from_summary_to_status_and_redacts_csrf() {
        let mut calls = Vec::new();
        let (collected, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            Some("super-secret-csrf"),
            |url, _body, headers| {
                assert_eq!(
                    headers
                        .get("x-codeium-csrf-token")
                        .and_then(|v| v.to_str().ok()),
                    Some("super-secret-csrf")
                );
                calls.push(url.to_string());
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Err(anyhow!("HTTP 404: not found"))
                } else {
                    Ok(json!({
                        "userStatus": {
                            "cascadeModelConfigData": {
                                "clientModelConfigs": [{
                                    "label": "Gemini 3.1 Pro (High)",
                                    "quotaInfo": { "remainingFraction": 0.75 }
                                }]
                            }
                        }
                    }))
                }
            },
        )
        .unwrap();
        assert!(!is_summary);
        assert_eq!(calls.len(), 2);
        assert_eq!(collected.limits[0].name, "Gemini 3.1 Pro (High)");
        assert!((collected.limits[0].remaining_percent.unwrap() - 75.0).abs() < 1e-6);

        let error = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            Some("super-secret-csrf"),
            |_url, _body, _headers| Err(anyhow!("rejected super-secret-csrf")),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(!message.contains("super-secret-csrf"));
        assert!(message.contains("[redacted]"));
    }

    #[test]
    fn antigravity_cloudcode_refreshes_expired_oauth_and_falls_back_to_retrieve_user_quota() {
        let expired_oauth = json!({
            "access_token": "old-access-token",
            "refresh_token": "secret-refresh-token",
            "expiry_date": (Utc::now() - Duration::hours(1)).timestamp_millis(),
            "client_id": "test-client-id"
        });
        let refreshed = refresh_antigravity_oauth_with(
            &expired_oauth,
            |_| None,
            |url, params| {
                assert_eq!(url, GOOGLE_OAUTH_TOKEN_URL);
                assert!(params.contains(&("grant_type", "refresh_token")));
                assert!(params.contains(&("refresh_token", "secret-refresh-token")));
                assert!(params.contains(&("client_id", "test-client-id")));
                Ok(json!({
                    "access_token": "fresh-access-token",
                    "expires_in": 3600
                }))
            },
        )
        .unwrap();
        assert_eq!(
            refreshed.get("access_token").and_then(Value::as_str),
            Some("fresh-access-token")
        );

        let collected = collect_antigravity_cloudcode_with(
            &expired_oauth,
            &AntigravityOAuthStore::None,
            |url, _body, headers| {
                assert_eq!(
                    headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
                    Some("Bearer fresh-access-token")
                );
                assert_eq!(
                    headers.get(USER_AGENT).and_then(|v| v.to_str().ok()),
                    Some(ANTIGRAVITY_CLOUDCODE_USER_AGENT)
                );
                if url.contains("retrieveUserQuotaSummary") {
                    Err(anyhow!("HTTP 404: unsupported"))
                } else if url.contains("loadCodeAssist") {
                    Ok(json!({
                        "cloudaicompanionProject": "proj-123",
                        "paidTier": { "name": "Google AI Pro" }
                    }))
                } else {
                    Ok(json!({
                        "buckets": [{
                            "modelId": "gemini-2.5-pro",
                            "remainingFraction": 0.60,
                            "resetTime": "2026-11-20T22:00:00Z"
                        }]
                    }))
                }
            },
            |_| Ok(refreshed.clone()),
        )
        .unwrap();
        assert_eq!(collected.credential_label, "Google AI Pro");
        assert_eq!(collected.limits[0].name, "gemini-2.5-pro");
        assert!((collected.limits[0].remaining_percent.unwrap() - 60.0).abs() < 1e-6);

        let err = collect_antigravity_cloudcode_with(
            &refreshed,
            &AntigravityOAuthStore::None,
            |_url, _body, _headers| Err(anyhow!("HTTP 401: fresh-access-token invalid")),
            |_| unreachable!(),
        )
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(!message.contains("fresh-access-token"));
        assert!(message.contains("[redacted]"));
    }

    #[test]
    fn antigravity_summary_is_merged_with_gemini_model_quota() {
        // Live shape: the summary only reports the Claude/GPT group, while the
        // exhausted Gemini models appear only in retrieveUserQuota.
        let oauth = json!({
            "access_token": "live-access-token",
            "expiry": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });
        let summary = json!({
            "groups": [{
                "displayName": "Claude and GPT models",
                "buckets": [
                    {"bucketId": "3p-weekly", "window": "weekly", "resetTime": "2026-12-20T10:41:04Z", "remainingFraction": 0.8273393},
                    {"bucketId": "3p-5h", "window": "5h", "resetTime": "2026-12-13T15:41:04Z", "remainingFraction": 0.65467846}
                ]
            }]
        });
        let quota = json!({
            "buckets": [
                {"modelId": "claude-opus-5-5-high", "remainingFraction": 1, "resetTime": "2026-12-13T15:43:14Z"},
                {"modelId": "gemini-3-flash", "remainingFraction": 0, "resetTime": "2026-12-13T10:50:05Z"},
                {"modelId": "gemini-4-hydrogen-sonar", "remainingFraction": 0, "resetTime": "2026-12-13T10:50:05Z"},
                {"modelId": "tab_flash_lite_preview", "remainingFraction": 1}
            ]
        });
        let collected = collect_antigravity_cloudcode_with(
            &oauth,
            &AntigravityOAuthStore::None,
            |url, _body, _headers| {
                if url.contains("retrieveUserQuotaSummary") {
                    Ok(summary.clone())
                } else if url.contains("loadCodeAssist") {
                    Ok(json!({"paidTier": {"name": "Google AI Pro"}}))
                } else {
                    Ok(quota.clone())
                }
            },
            |_| unreachable!(),
        )
        .unwrap();
        let names: Vec<_> = collected.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "gemini-3-flash",
                "gemini-4-hydrogen-sonar",
                "5h · Cl/GPT",
                "7d · Cl/GPT",
            ]
        );
        assert_eq!(collected.limits[0].remaining_percent, Some(0.0));
        assert_eq!(
            collected.limits[0].resets_at,
            parse_time(Some(&json!("2026-12-13T10:50:05Z")))
        );
        assert_eq!(collected.limits[1].remaining_percent, Some(0.0));
        assert_eq!(
            collected.limits[1].resets_at,
            parse_time(Some(&json!("2026-12-13T10:50:05Z")))
        );
        assert!((collected.limits[2].remaining_percent.unwrap() - 65.467846).abs() < 1e-4);
        assert!((collected.limits[3].remaining_percent.unwrap() - 82.73393).abs() < 1e-4);
        assert_eq!(collected.credential_label, "Google AI Pro");
    }

    #[test]
    fn antigravity_local_summary_is_merged_with_gemini_model_quota() {
        let (collected, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(json!({"groups": [{
                        "displayName": "Claude and GPT models",
                        "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1.0}]
                    }]}))
                } else {
                    Ok(
                        json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {
                                "label": "Gemini 3.1 Pro (High)",
                                "modelOrAlias": {"model": "gemini-3.1-pro"},
                                "quotaInfo": {"remainingFraction": 0.0}
                            },
                            {"label": "Claude Opus 5.5", "quotaInfo": {"remainingFraction": 1.0}}
                        ]}}}),
                    )
                }
            },
        )
        .unwrap();
        assert!(is_summary);
        let names: Vec<_> = collected.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["gemini-3.1-pro", "5h · Cl/GPT"]);
        assert_eq!(collected.limits[0].remaining_percent, Some(0.0));
    }

    #[test]
    fn antigravity_summary_ignores_gemini_groups_and_shows_per_model_rows() {
        let oauth = json!({
            "access_token": "live-access-token",
            "expiry": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });
        let summary = json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.90}]
                },
                {
                    "displayName": "Gemini Pro",
                    "buckets": [{"bucketId": "gemini-pro-5h", "window": "5h", "remainingFraction": 0.80}]
                },
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.70},
                        {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.41}
                    ]
                }
            ]
        });

        // Remote path: Gemini summary groups are ignored; Gemini rows come only
        // from retrieveUserQuota using Google's model IDs while non-Gemini
        // windows come from the summary.
        let remote = collect_antigravity_cloudcode_with(
            &oauth,
            &AntigravityOAuthStore::None,
            |url, _body, _headers| {
                if url.contains("retrieveUserQuotaSummary") {
                    Ok(summary.clone())
                } else if url.contains("loadCodeAssist") {
                    Ok(json!({"paidTier": {"name": "Google AI Pro"}}))
                } else {
                    Ok(json!({
                        "buckets": [
                            {"modelId": "claude-opus-5-5-high", "remainingFraction": 1.0},
                            {"modelId": "gemini-3-flash", "remainingFraction": 0.0},
                            {"modelId": "gemini-4-hydrogen-sonar", "remainingFraction": 0.0},
                            {"modelId": "tab_flash_lite_preview", "remainingFraction": 1.0}
                        ]
                    }))
                }
            },
            |_| unreachable!(),
        )
        .unwrap();
        let remote_names: Vec<_> = remote.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            remote_names,
            vec![
                "gemini-3-flash",
                "gemini-4-hydrogen-sonar",
                "5h · Cl/GPT",
                "7d · Cl/GPT",
            ]
        );
        assert_eq!(remote.limits[0].remaining_percent, Some(0.0));
        assert_eq!(remote.limits[1].remaining_percent, Some(0.0));
        assert!((remote.limits[2].remaining_percent.unwrap() - 41.0).abs() < 1e-6);
        assert!((remote.limits[3].remaining_percent.unwrap() - 70.0).abs() < 1e-6);

        // Local path: same rule through GetUserStatus.
        let (local, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(summary.clone())
                } else {
                    Ok(
                        json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {
                                "label": "Gemini 4 Hydrogen Sonar",
                                "modelOrAlias": {"model": "gemini-4-hydrogen-sonar"},
                                "quotaInfo": {"remainingFraction": 0.0}
                            },
                            {
                                "label": "Gemini 3 Flash",
                                "modelOrAlias": {"model": "gemini-3-flash"},
                                "quotaInfo": {"remainingFraction": 0.0}
                            },
                            {"label": "Claude Opus 5.5", "quotaInfo": {"remainingFraction": 1.0}}
                        ]}}}),
                    )
                }
            },
        )
        .unwrap();
        assert!(is_summary);
        let local_names: Vec<_> = local.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            local_names,
            vec![
                "gemini-3-flash",
                "gemini-4-hydrogen-sonar",
                "5h · Cl/GPT",
                "7d · Cl/GPT",
            ]
        );
        assert_eq!(local.limits[0].remaining_percent, Some(0.0));
        assert_eq!(local.limits[1].remaining_percent, Some(0.0));
        assert!((local.limits[2].remaining_percent.unwrap() - 41.0).abs() < 1e-6);
        assert!((local.limits[3].remaining_percent.unwrap() - 70.0).abs() < 1e-6);
    }

    #[test]
    fn antigravity_summary_cases_show_each_gemini_model_row() {
        let oauth = json!({
            "access_token": "live-access-token",
            "expiry": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });

        // Case 1 (round-4 finding): flat summary naming `gemini-2.5-pro` at 80%
        // is ignored; both `gemini-2.5-pro` (100%) and `gemini-3.1-pro` (0%)
        // appear as distinct rows with their own fractions and reset times on
        // both remote and local paths.
        let flat_pro_summary = json!({
            "buckets": [{
                "modelId": "gemini-2.5-pro",
                "window": "5h",
                "remainingFraction": 0.80
            }]
        });
        assert!(parse_antigravity_quota_summary(&flat_pro_summary).is_err());

        let case1_remote = collect_antigravity_cloudcode_with(
            &oauth,
            &AntigravityOAuthStore::None,
            |url, _body, _headers| {
                if url.contains("retrieveUserQuotaSummary") {
                    Ok(flat_pro_summary.clone())
                } else if url.contains("loadCodeAssist") {
                    Ok(json!({"paidTier": {"name": "Google AI Pro"}}))
                } else {
                    Ok(json!({
                        "buckets": [
                            {
                                "modelId": "gemini-2.5-pro",
                                "remainingFraction": 1.0,
                                "resetTime": "2026-12-14T10:00:00Z"
                            },
                            {
                                "modelId": "gemini-3.1-pro",
                                "remainingFraction": 0.0,
                                "resetTime": "2026-12-14T15:00:00Z"
                            }
                        ]
                    }))
                }
            },
            |_| unreachable!(),
        )
        .unwrap();
        let case1_remote_names: Vec<_> = case1_remote
            .limits
            .iter()
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(case1_remote_names, vec!["gemini-2.5-pro", "gemini-3.1-pro"]);
        assert!((case1_remote.limits[0].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(
            case1_remote.limits[0].resets_at,
            parse_time(Some(&json!("2026-12-14T10:00:00Z")))
        );
        assert_eq!(case1_remote.limits[1].remaining_percent, Some(0.0));
        assert_eq!(
            case1_remote.limits[1].resets_at,
            parse_time(Some(&json!("2026-12-14T15:00:00Z")))
        );

        let (case1_local, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(flat_pro_summary.clone())
                } else {
                    Ok(
                        json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {
                                "label": "Gemini 2.5 Pro",
                                "modelOrAlias": {"model": "gemini-2.5-pro"},
                                "quotaInfo": {
                                    "remainingFraction": 1.0,
                                    "resetTime": "2026-12-14T10:00:00Z"
                                }
                            },
                            {
                                "label": "Gemini 3.1 Pro",
                                "modelOrAlias": {"model": "gemini-3.1-pro"},
                                "quotaInfo": {
                                    "remainingFraction": 0.0,
                                    "resetTime": "2026-12-14T15:00:00Z"
                                }
                            }
                        ]}}}),
                    )
                }
            },
        )
        .unwrap();
        assert!(!is_summary);
        let case1_local_names: Vec<_> =
            case1_local.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(case1_local_names, vec!["gemini-2.5-pro", "gemini-3.1-pro"]);
        assert!((case1_local.limits[0].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(
            case1_local.limits[0].resets_at,
            parse_time(Some(&json!("2026-12-14T10:00:00Z")))
        );
        assert_eq!(case1_local.limits[1].remaining_percent, Some(0.0));
        assert_eq!(
            case1_local.limits[1].resets_at,
            parse_time(Some(&json!("2026-12-14T15:00:00Z")))
        );

        // Label-only local configs without modelId / modelOrAlias also stay
        // separate instead of collapsing into a family name.
        let (case1_local_labels, _) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(flat_pro_summary.clone())
                } else {
                    Ok(
                        json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {"label": "Gemini 2.5 Pro", "quotaInfo": {"remainingFraction": 1.0}},
                            {"label": "Gemini 3.1 Pro", "quotaInfo": {"remainingFraction": 0.0}}
                        ]}}}),
                    )
                }
            },
        )
        .unwrap();
        let label_only_names: Vec<_> = case1_local_labels
            .limits
            .iter()
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(label_only_names, vec!["Gemini 2.5 Pro", "Gemini 3.1 Pro"]);
        assert!((case1_local_labels.limits[0].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(case1_local_labels.limits[1].remaining_percent, Some(0.0));

        // Case 2a & 2b: summary groups named `Gemini Pro and Flash` or `Gemini Pro`
        // with an opaque `modelId` are both ignored; every reported Gemini model
        // appears as its own row alongside non-Gemini summary windows.
        for gemini_summary_with_clgpt in [
            json!({
                "groups": [
                    {
                        "displayName": "Gemini Pro and Flash",
                        "buckets": [{"bucketId": "gemini-pro-5h", "window": "5h", "remainingFraction": 0.80}]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.65}]
                    }
                ]
            }),
            json!({
                "groups": [
                    {
                        "displayName": "Gemini Pro",
                        "buckets": [{
                            "bucketId": "gemini-pro-5h",
                            "modelId": "opaque-model-id",
                            "window": "5h",
                            "remainingFraction": 0.10
                        }]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.65}]
                    }
                ]
            }),
        ] {
            let remote = collect_antigravity_cloudcode_with(
                &oauth,
                &AntigravityOAuthStore::None,
                |url, _body, _headers| {
                    if url.contains("retrieveUserQuotaSummary") {
                        Ok(gemini_summary_with_clgpt.clone())
                    } else if url.contains("loadCodeAssist") {
                        Ok(json!({"paidTier": {"name": "Google AI Pro"}}))
                    } else {
                        Ok(json!({
                            "buckets": [
                                {"modelId": "gemini-3.1-pro", "remainingFraction": 1.0},
                                {"modelId": "gemini-3-flash", "remainingFraction": 0.0},
                                {"modelId": "claude-opus-5-5-high", "remainingFraction": 1.0}
                            ]
                        }))
                    }
                },
                |_| unreachable!(),
            )
            .unwrap();
            let remote_names: Vec<_> = remote.limits.iter().map(|l| l.name.as_str()).collect();
            assert_eq!(
                remote_names,
                vec!["gemini-3-flash", "gemini-3.1-pro", "5h · Cl/GPT"]
            );
            assert_eq!(remote.limits[0].remaining_percent, Some(0.0));
            assert!((remote.limits[1].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
            assert!((remote.limits[2].remaining_percent.unwrap() - 65.0).abs() < 1e-6);

            let (local, is_summary) = collect_antigravity_from_endpoint_with(
                "https://127.0.0.1:45123",
                None,
                |url, _body, _headers| {
                    if url.ends_with("RetrieveUserQuotaSummary") {
                        Ok(gemini_summary_with_clgpt.clone())
                    } else {
                        Ok(json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {
                                "label": "Gemini 3.1 Pro (High)",
                                "modelOrAlias": {"model": "gemini-3.1-pro"},
                                "quotaInfo": {"remainingFraction": 1.0}
                            },
                            {
                                "label": "Gemini 3 Flash",
                                "modelOrAlias": {"model": "gemini-3-flash"},
                                "quotaInfo": {"remainingFraction": 0.0}
                            },
                            {"label": "Claude Opus 5.5", "quotaInfo": {"remainingFraction": 1.0}}
                        ]}}}))
                    }
                },
            )
            .unwrap();
            assert!(is_summary);
            let local_names: Vec<_> = local.limits.iter().map(|l| l.name.as_str()).collect();
            assert_eq!(
                local_names,
                vec!["gemini-3-flash", "gemini-3.1-pro", "5h · Cl/GPT"]
            );
            assert_eq!(local.limits[0].remaining_percent, Some(0.0));
            assert!((local.limits[1].remaining_percent.unwrap() - 100.0).abs() < 1e-6);
            assert!((local.limits[2].remaining_percent.unwrap() - 65.0).abs() < 1e-6);
        }
    }

    #[test]
    fn antigravity_summary_keeps_gemini_identified_by_label_with_non_gemini_alias() {
        let summary = json!({
            "groups": [{
                "displayName": "Claude and GPT models",
                "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.65}]
            }]
        });
        let expected_reset = parse_time(Some(&json!("2026-12-15T10:00:00Z")));

        // Local path: label identifies Gemini while alias (`pro-2.5`) is displayed.
        let (local, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(summary.clone())
                } else {
                    Ok(
                        json!({"userStatus": {"cascadeModelConfigData": {"clientModelConfigs": [
                            {
                                "label": "Gemini 2.5 Pro",
                                "modelOrAlias": {"alias": "pro-2.5"},
                                "quotaInfo": {
                                    "remainingFraction": 0.0,
                                    "resetTime": "2026-12-15T10:00:00Z"
                                }
                            },
                            {"label": "Claude Opus 5.5", "quotaInfo": {"remainingFraction": 1.0}}
                        ]}}}),
                    )
                }
            },
        )
        .unwrap();
        assert!(is_summary);
        let local_names: Vec<_> = local.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(local_names, vec!["pro-2.5", "5h · Cl/GPT"]);
        assert_eq!(local.limits[0].remaining_percent, Some(0.0));
        assert_eq!(local.limits[0].resets_at, expected_reset);
        assert!((local.limits[1].remaining_percent.unwrap() - 65.0).abs() < 1e-6);

        // Remote path: same recognition from label/displayName while displaying reported ID/alias.
        let oauth = json!({
            "access_token": "live-access-token",
            "expiry": (Utc::now() + Duration::hours(1)).to_rfc3339()
        });
        let remote = collect_antigravity_cloudcode_with(
            &oauth,
            &AntigravityOAuthStore::None,
            |url, _body, _headers| {
                if url.contains("retrieveUserQuotaSummary") {
                    Ok(summary.clone())
                } else if url.contains("loadCodeAssist") {
                    Ok(json!({"paidTier": {"name": "Google AI Pro"}}))
                } else {
                    Ok(json!({
                        "buckets": [
                            {
                                "label": "Gemini 2.5 Pro",
                                "modelId": "pro-2.5",
                                "remainingFraction": 0.0,
                                "resetTime": "2026-12-15T10:00:00Z"
                            },
                            {"modelId": "claude-opus-5-5-high", "remainingFraction": 1.0}
                        ]
                    }))
                }
            },
            |_| unreachable!(),
        )
        .unwrap();
        let remote_names: Vec<_> = remote.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(remote_names, vec!["pro-2.5", "5h · Cl/GPT"]);
        assert_eq!(remote.limits[0].remaining_percent, Some(0.0));
        assert_eq!(remote.limits[0].resets_at, expected_reset);
        assert!((remote.limits[1].remaining_percent.unwrap() - 65.0).abs() < 1e-6);
    }

    #[test]
    fn antigravity_local_summary_falls_back_to_command_model_configs_and_keeps_summary() {
        // GetUserStatus omits clientModelConfigs; GetCommandModelConfigs provides
        // exhausted `gemini-3.1-pro` to combine with the saved summary.
        let (collected, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(json!({"groups": [{
                        "displayName": "Claude and GPT models",
                        "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.75}]
                    }]}))
                } else if url.ends_with("GetUserStatus") {
                    Ok(json!({"userStatus": {}}))
                } else {
                    assert!(url.ends_with("GetCommandModelConfigs"));
                    Ok(json!({"clientModelConfigs": [
                        {
                            "label": "Gemini 3.1 Pro (High)",
                            "modelOrAlias": {"model": "gemini-3.1-pro"},
                            "quotaInfo": {"remainingFraction": 0.0}
                        },
                        {"label": "Claude Opus 5.5", "quotaInfo": {"remainingFraction": 1.0}}
                    ]}))
                }
            },
        )
        .unwrap();
        assert!(is_summary);
        let names: Vec<_> = collected.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["gemini-3.1-pro", "5h · Cl/GPT"]);
        assert_eq!(collected.limits[0].remaining_percent, Some(0.0));
        assert!((collected.limits[1].remaining_percent.unwrap() - 75.0).abs() < 1e-6);

        // When both model endpoints fail, the saved summary is still returned.
        let (summary_only, is_summary) = collect_antigravity_from_endpoint_with(
            "https://127.0.0.1:45123",
            None,
            |url, _body, _headers| {
                if url.ends_with("RetrieveUserQuotaSummary") {
                    Ok(json!({"groups": [{
                        "displayName": "Claude and GPT models",
                        "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.75}]
                    }]}))
                } else {
                    Err(anyhow!("HTTP 500: unavailable"))
                }
            },
        )
        .unwrap();
        assert!(is_summary);
        let names: Vec<_> = summary_only
            .limits
            .iter()
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(names, vec!["5h · Cl/GPT"]);
        assert!((summary_only.limits[0].remaining_percent.unwrap() - 75.0).abs() < 1e-6);
    }

    #[test]
    fn antigravity_config_validation_and_api_unknown_balance() {
        let config: Config = serde_json::from_value(json!({
            "accounts": [
                {
                    "provider": "antigravity",
                    "accountId": "good",
                    "label": "Google AI Pro",
                    "authType": "subscription"
                },
                {
                    "provider": "antigravity",
                    "accountId": "bad-source",
                    "label": "Bad source",
                    "source": "bogus"
                },
                {
                    "provider": "antigravity",
                    "accountId": "bad-mgmt",
                    "label": "Bad mgmt",
                    "managementKeyEnv": "FOO"
                },
                {
                    "provider": "antigravity",
                    "accountId": "conflict",
                    "label": "Conflict",
                    "tokenEnv": "A",
                    "tokenSecretRef": {
                        "kind": "macos-keychain",
                        "service": "svc",
                        "account": "acct"
                    }
                }
            ]
        }))
        .unwrap();
        let (specs, errors) = configured_accounts(&config);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].account_id, "good");
        assert_eq!(errors.len(), 3);

        let api_spec: AccountSpec = serde_json::from_value(json!({
            "provider": "antigravity",
            "accountId": "studio-key",
            "label": "Google AI Studio",
            "authType": "api"
        }))
        .unwrap();
        let api_result = collect_antigravity(&api_spec).unwrap();
        assert_eq!(api_result.limits.len(), 1);
        assert_eq!(api_result.limits[0].status, LimitStatus::Unknown);
        assert!(api_result.limits[0].remaining.is_none());
    }

    #[test]
    fn parses_antigravity_oauth_formats_and_ignores_go_zero_expiry() {
        // Go `oauth2.Token` with RFC3339 `expiry`
        let go_token = parse_antigravity_oauth_value(
            r#"{"access_token":"ya29.abc","refresh_token":"1//xyz","expiry":"2026-11-21T08:00:00Z"}"#,
        );
        assert_eq!(antigravity_oauth_access_token(&go_token), Some("ya29.abc"));
        assert!(antigravity_oauth_expiry(&go_token).is_some());

        // Go zero timestamp (`0001-01-01T00:00:00Z`) must not look expired.
        let zero_expiry = parse_antigravity_oauth_value(
            r#"{"access_token":"ya29.abc","expiry":"0001-01-01T00:00:00Z"}"#,
        );
        assert_eq!(antigravity_oauth_expiry(&zero_expiry), None);

        // Nested token object, hex-encoded JSON, and `go-keyring-base64:` (macOS `zalando/go-keyring`).
        let nested = r#"{"token":{"access_token":"ya29.nested"}}"#;
        assert_eq!(
            antigravity_oauth_access_token(&parse_antigravity_oauth_value(nested)),
            Some("ya29.nested")
        );
        let hex = hex_lower(nested.as_bytes());
        assert_eq!(
            antigravity_oauth_access_token(&parse_antigravity_oauth_value(&hex)),
            Some("ya29.nested")
        );
        // `{"access_token":"ya29.mac"}` base64-encoded as `zalando/go-keyring` stores on macOS.
        let go_keyring = "go-keyring-base64:eyJhY2Nlc3NfdG9rZW4iOiJ5YTI5Lm1hYyJ9";
        assert_eq!(
            antigravity_oauth_access_token(&parse_antigravity_oauth_value(go_keyring)),
            Some("ya29.mac")
        );
        let hex_go_keyring = hex_lower(go_keyring.as_bytes());
        assert_eq!(
            antigravity_oauth_access_token(&parse_antigravity_oauth_value(&hex_go_keyring)),
            Some("ya29.mac")
        );

        // Refreshing a Go `oauth2.Token` updates `expiry` so it is no longer seen as expired.
        let expired_go = json!({
            "access_token": "old",
            "refresh_token": "rt",
            "expiry": (Utc::now() - Duration::hours(1)).to_rfc3339(),
            "client_id": "cid"
        });
        let refreshed_go = refresh_antigravity_oauth_with(
            &expired_go,
            |_| None,
            |_, _| Ok(json!({"access_token": "new", "expires_in": 3600})),
        )
        .unwrap();
        assert!(antigravity_oauth_expiry(&refreshed_go).is_some_and(|exp| exp > Utc::now()));

        // Flat buckets array in quota summary fallback keeps non-Gemini buckets
        // and ignores Gemini buckets.
        let flat_summary = json!({
            "buckets": [
                {
                    "bucketId": "gemini-5h",
                    "remainingFraction": 0.88,
                    "resetTime": "2026-11-21T15:00:00Z"
                },
                {
                    "bucketId": "3p-5h",
                    "remainingFraction": 0.41,
                    "resetTime": "2026-11-21T15:00:00Z"
                }
            ]
        });
        let parsed = parse_antigravity_quota_summary(&flat_summary).unwrap();
        assert_eq!(parsed.limits.len(), 1);
        assert_eq!(parsed.limits[0].name, "5h · Cl/GPT");
        assert!((parsed.limits[0].remaining_percent.unwrap() - 41.0).abs() < 1e-6);
    }

    #[test]
    fn expired_antigravity_file_yields_to_current_keyring_token() {
        let now = Utc::now();
        let expired_gemini_cli = json!({
            "access_token": "ya29.old-gemini-cli",
            "refresh_token": "1//old",
            "expiry_date": (now - Duration::days(30)).timestamp_millis()
        });
        let fresh_expiry = (now + Duration::minutes(45)).to_rfc3339();
        let agy_envelope = json!({
            "auth_method": "consumer",
            "id_token_email": "user@example.com",
            "token": {
                "access_token": "ya29.fresh-agy",
                "refresh_token": "1//agy",
                "token_type": "Bearer",
                "expiry": fresh_expiry
            }
        });
        let parsed_agy = parse_antigravity_oauth_value(&agy_envelope.to_string());
        assert_eq!(
            antigravity_oauth_access_token(&parsed_agy),
            Some("ya29.fresh-agy")
        );
        assert!(antigravity_oauth_is_current(&parsed_agy, now));

        let (selected, source) = select_antigravity_oauth_candidate(
            vec![
                (expired_gemini_cli.clone(), "file"),
                (parsed_agy, "keyring"),
            ],
            now,
            false,
        )
        .unwrap();
        assert_eq!(source, "keyring");
        assert_eq!(
            antigravity_oauth_access_token(&selected),
            Some("ya29.fresh-agy")
        );

        let refreshable_expired = json!({
            "access_token": "ya29.expired-refreshable",
            "refresh_token": "1//rt",
            "client_id": "cid",
            "expiry_date": (now - Duration::hours(1)).timestamp_millis()
        });
        let (_, source) = select_antigravity_oauth_candidate(
            vec![
                (expired_gemini_cli, "unrefreshable"),
                (refreshable_expired, "refreshable"),
            ],
            now,
            false,
        )
        .unwrap();
        assert_eq!(source, "refreshable");
    }

    #[test]
    fn renders_antigravity_card_within_pane_widths() {
        let now = Utc::now();
        let account = CapacityAccount {
            provider: "antigravity".into(),
            account_id: "google-pro".into(),
            label: "Google AI Pro".into(),
            auth_type: "subscription".into(),
            credential_label: "Google AI Pro".into(),
            capacity_scope: "subscription_quota".into(),
            limits: vec![
                CapacityLimit {
                    name: "gemini-3-flash".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(0.0),
                    resets_at: Some(now + Duration::hours(2) + Duration::minutes(12)),
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
                CapacityLimit {
                    name: "gemini-4-hydrogen-sonar".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(0.0),
                    resets_at: Some(now + Duration::hours(2) + Duration::minutes(12)),
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
                CapacityLimit {
                    name: "gemini-2.5-pro".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(100.0),
                    resets_at: Some(now + Duration::hours(5)),
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
                CapacityLimit {
                    name: "5h · Cl/GPT".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(65.0),
                    resets_at: Some(now + Duration::hours(2) + Duration::minutes(12)),
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
                CapacityLimit {
                    name: "7d · Cl/GPT".into(),
                    kind: "quota".into(),
                    unit: "percent".into(),
                    remaining: None,
                    total: None,
                    remaining_percent: Some(83.0),
                    resets_at: Some(now + Duration::days(3)),
                    status: LimitStatus::Ok,
                    detail: String::new(),
                },
            ],
            fetched_at: now,
            error: String::new(),
            warning: String::new(),
            collector_fingerprint: String::new(),
        };

        // Full Antigravity model IDs render untruncated at standard/default pane widths (60 and 80)
        // and all bars in the card align on the widened label column.
        for width in [60, 80] {
            let wide = strip_ansi(&render(
                &Config::default(),
                std::slice::from_ref(&account),
                false,
                width,
            ));
            assert!(wide.contains("GOOGLE ANTIGRAVITY"));
            assert!(wide.contains("Google AI Pro"));
            assert!(wide.contains("  gemini-3-flash          "));
            assert!(wide.contains("  gemini-4-hydrogen-sonar "));
            assert!(wide.contains("  gemini-2.5-pro          "));
            assert!(wide.contains("  5h · Cl/GPT             "));
            assert!(wide.contains("  7d · Cl/GPT             "));
            assert!(!wide.contains('…'));
            let bar_columns: Vec<usize> = wide
                .lines()
                .filter_map(|line| {
                    line.find(['█', '░'])
                        .map(|idx| UnicodeWidthStr::width(&line[..idx]))
                })
                .collect();
            assert_eq!(bar_columns.len(), 5);
            assert!(bar_columns.iter().all(|&col| col == bar_columns[0]));
        }

        // Other providers keep their unchanged 12-character label width, and a summary-only
        // Antigravity card (only 5h/7d Cl/GPT) also stays at 12 characters.
        let mut claude = test_account("personal", "Personal", 72.0);
        claude.limits.push(CapacityLimit {
            name: "longer-than-twelve".into(),
            ..quota_limit("unused", Some(50.0), None)
        });
        let combined = strip_ansi(&render(
            &Config::default(),
            &[claude, account.clone()],
            false,
            80,
        ));
        assert!(combined.contains("  5h           "));
        assert!(combined.contains("  longer-than… "));
        assert!(combined.contains("  gemini-4-hydrogen-sonar "));

        let mut summary_only = account.clone();
        summary_only.limits = account.limits[3..].to_vec();
        let summary_render = strip_ansi(&render(
            &Config::default(),
            std::slice::from_ref(&summary_only),
            false,
            60,
        ));
        let summary_bar_col = summary_render
            .lines()
            .find(|line| line.contains("5h · Cl/GPT"))
            .and_then(|line| {
                line.find(['█', '░'])
                    .map(|idx| UnicodeWidthStr::width(&line[..idx]))
            })
            .unwrap();
        assert_eq!(summary_bar_col, 2 + DEFAULT_LIMIT_LABEL_WIDTH + 1);

        // When a non-compact pane is too narrow for the full 23-char ID + bar + % + reset
        // (e.g. width 36), the long ID truncates with `…` so bar, percentage, and reset fit
        // without overflowing the pane.
        let narrow_bar = strip_ansi(&render(
            &Config::default(),
            std::slice::from_ref(&account),
            false,
            36,
        ));
        assert!(narrow_bar.contains("gemini-4-hydro…"));
        assert!(narrow_bar.contains("gemini-3-flash"));
        assert!(narrow_bar.contains("  0%  ↻ "));

        // Every width stays strictly within the pane width.
        for width in 18..=80 {
            let output = render(
                &Config::default(),
                std::slice::from_ref(&account),
                false,
                width,
            );
            for line in output.lines() {
                let plain = strip_ansi(line);
                assert!(
                    UnicodeWidthStr::width(plain.as_str()) <= width,
                    "line exceeds width {width}: {plain:?}"
                );
            }
        }
    }

    fn strip_ansi(text: &str) -> String {
        let mut result = String::new();
        let mut characters = text.chars();
        while let Some(character) = characters.next() {
            if character == '\u{1b}' {
                for character in characters.by_ref() {
                    if character.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                result.push(character);
            }
        }
        result
    }
}
