//! The limits that Claude and ChatGPT answer for the login on this machine.
//!
//! Owns the login files, both requests and the format of both answers. When to
//! ask, and what to do with a late answer, is the collector's decision
//! (`usage.rs`), which this module does not know.
//!
//! - never spawns `claude` / `codex` / Node
//! - OAuth refresh rewrites `.credentials.json` only via `ReplaceFileW` after a
//!   reparse-point-safe open; it never follows credential symlinks

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    ptr,
};

use serde::Deserialize;
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
    Storage::FileSystem::{
        FlushFileBuffers, ReadFile, ReplaceFileW, WriteFile, CREATE_NEW, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_OPEN_REPARSE_POINT, REPLACEFILE_WRITE_THROUGH,
    },
};

use crate::core::{parse_rfc3339_ms, FetchErrorKind, LimitWindow, ProviderUsage};

use super::{
    regular_file::{
        create_file, open_existing_without_following_reparse, regular_file_id, wide_os_path,
        FileId, OwnedHandle,
    },
    update::unix_now_ms,
};

const MAX_HEADER_VALUE_BYTES: usize = 8 * 1_024;
const MAX_CREDENTIAL_FILE_BYTES: usize = 256 * 1_024;
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const HTTP_UNAUTHORIZED: u32 = 401;

#[must_use]
fn is_safe_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HEADER_VALUE_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn bearer_headers(token: &str, extra_lines: &str) -> Option<String> {
    is_safe_header_value(token).then(|| format!("Authorization: Bearer {token}\r\n{extra_lines}"))
}

fn read_regular_file(path: &Path) -> Option<String> {
    String::from_utf8(read_regular_file_bytes(path, MAX_CREDENTIAL_FILE_BYTES)?.0).ok()
}

fn read_regular_file_bytes(path: &Path, maximum_bytes: usize) -> Option<(Vec<u8>, FileId)> {
    let owned = OwnedHandle(open_existing_without_following_reparse(path)?);
    let id = regular_file_id(owned.0)?;
    Some((read_handle_bytes(owned.0, maximum_bytes)?, id))
}

fn read_handle_bytes(handle: HANDLE, maximum_bytes: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    let mut chunk = [0_u8; 8_192];
    loop {
        let mut read = 0_u32;
        if unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                ptr::null_mut(),
            )
        } == 0
        {
            return None;
        }
        if read == 0 {
            break;
        }
        let read = read as usize;
        if body.len().saturating_add(read) > maximum_bytes {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(body)
}

fn persist_claude_credentials(claude_dir: &Path, creds: &ClaudeCreds) -> bool {
    let path = claude_dir.join(".credentials.json");
    let Some((raw, original_id)) = read_regular_file_bytes(&path, MAX_CREDENTIAL_FILE_BYTES) else {
        return false;
    };
    let Ok(text) = String::from_utf8(raw) else {
        return false;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(oauth) = value.get_mut("claudeAiOauth") else {
        return false;
    };
    oauth["accessToken"] = serde_json::Value::String(creds.access_token.clone());
    if let Some(refresh) = &creds.refresh_token {
        oauth["refreshToken"] = serde_json::Value::String(refresh.clone());
    }
    if let Some(expires) = creds.expires_at_ms {
        oauth["expiresAt"] = serde_json::Value::from(expires);
    }
    let Ok(encoded) = serde_json::to_vec(&value) else {
        return false;
    };

    let Some(tmp) = create_exclusive_tmp(&path, &encoded) else {
        return false;
    };
    let replaced = replace_regular_file(&path, &tmp, original_id);
    if !replaced {
        let _ = fs::remove_file(&tmp);
    }
    replaced
}

fn create_exclusive_tmp(original: &Path, encoded: &[u8]) -> Option<PathBuf> {
    let directory = original.parent()?;
    for attempt in 0..8_u32 {
        let tmp = directory.join(format!(
            ".credentials.{}.{attempt}.tmp",
            unix_now_ms().saturating_add(u64::from(attempt))
        ));
        let Some(handle) = create_file(
            &tmp,
            GENERIC_READ | GENERIC_WRITE,
            0,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
        ) else {
            continue;
        };
        let owned = OwnedHandle(handle);
        if regular_file_id(owned.0).is_none() {
            drop(owned);
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if !write_handle_all(owned.0, encoded) {
            drop(owned);
            let _ = fs::remove_file(&tmp);
            return None;
        }
        drop(owned);
        return Some(tmp);
    }
    None
}

fn write_handle_all(handle: HANDLE, encoded: &[u8]) -> bool {
    let mut written_total = 0_usize;
    while written_total < encoded.len() {
        let mut written = 0_u32;
        let remaining = &encoded[written_total..];
        if unsafe {
            WriteFile(
                handle,
                remaining.as_ptr(),
                remaining.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        } == 0
            || written == 0
        {
            return false;
        }
        written_total += written as usize;
    }
    (unsafe { FlushFileBuffers(handle) }) != 0
}

fn replace_regular_file(original: &Path, tmp: &Path, original_id: FileId) -> bool {
    let Some(handle) = open_existing_without_following_reparse(original) else {
        return false;
    };
    let owned = OwnedHandle(handle);
    let Some(current_id) = regular_file_id(owned.0) else {
        return false;
    };
    drop(owned);
    if current_id != original_id {
        return false;
    }
    let backup = original.with_file_name(format!(".credentials.{}.bak", unix_now_ms()));
    let original_wide = wide_os_path(original);
    let tmp_wide = wide_os_path(tmp);
    let backup_wide = wide_os_path(&backup);
    let (Some(original_wide), Some(tmp_wide), Some(backup_wide)) =
        (original_wide, tmp_wide, backup_wide)
    else {
        return false;
    };
    let replaced = unsafe {
        ReplaceFileW(
            original_wide.as_ptr(),
            tmp_wide.as_ptr(),
            backup_wide.as_ptr(),
            REPLACEFILE_WRITE_THROUGH,
            ptr::null(),
            ptr::null(),
        )
    } != 0;
    let _ = fs::remove_file(backup);
    replaced
}

#[derive(Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<ClaudeOauth>,
}

#[derive(Deserialize)]
struct ClaudeOauth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<u64>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(rename = "rateLimitTier", alias = "rate_limit_tier")]
    rate_limit_tier: Option<String>,
}

struct ClaudeCreds {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<u64>,
    plan: Option<String>,
}

fn read_claude_credentials(claude_dir: &Path) -> Option<ClaudeCreds> {
    let raw = read_regular_file(&claude_dir.join(".credentials.json"))?;
    let file: ClaudeCredentialsFile = serde_json::from_str(&raw).ok()?;
    let oauth = file.oauth?;
    let access_token = oauth.access_token.filter(|token| !token.is_empty())?;
    Some(ClaudeCreds {
        access_token,
        refresh_token: oauth.refresh_token.filter(|token| !token.is_empty()),
        expires_at_ms: oauth.expires_at.map(normalize_expiry_ms),
        plan: claude_plan_slug(oauth.subscription_type, oauth.rate_limit_tier),
    })
}

/// Like Claude Code: `subscriptionType` is the plan, and `rateLimitTier` only
/// tells Max from Ultra. A Team premium seat carries the 5x tier but is Team.
fn claude_plan_slug(kind: Option<String>, tier: Option<String>) -> Option<String> {
    let kind = kind.filter(|kind| !kind.is_empty());
    let tier = tier.filter(|tier| !tier.is_empty());
    match kind.as_deref() {
        Some("max") | None => tier.or(kind),
        Some(_) => kind,
    }
}

fn normalize_expiry_ms(expires: u64) -> u64 {
    if expires < 100_000_000_000 {
        expires.saturating_mul(1_000)
    } else {
        expires
    }
}

fn claude_token_expired(creds: &ClaudeCreds) -> bool {
    creds
        .expires_at_ms
        .is_some_and(|expires| expires <= unix_now_ms())
}

#[derive(Deserialize)]
struct ClaudeUsageResponse {
    five_hour: Option<ClaudeUsageWindow>,
    seven_day: Option<ClaudeUsageWindow>,
    seven_day_fable: Option<ClaudeUsageWindow>,
    #[serde(default)]
    model_scoped: Vec<ClaudeModelScoped>,
    #[serde(default)]
    limits: Vec<ClaudeScopedLimit>,
}

#[derive(Deserialize)]
struct ClaudeModelScoped {
    display_name: Option<String>,
    utilization: Option<f64>,
    percent: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeScopedLimit {
    kind: Option<String>,
    percent: Option<f64>,
    utilization: Option<f64>,
    resets_at: Option<String>,
    scope: Option<ClaudeLimitScope>,
}

#[derive(Deserialize)]
struct ClaudeLimitScope {
    model: Option<ClaudeLimitModel>,
}

#[derive(Deserialize)]
struct ClaudeLimitModel {
    display_name: Option<String>,
}

#[derive(Clone, Deserialize)]
struct ClaudeUsageWindow {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    expires_at: Option<u64>,
}

/// One HTTPS call of a Claude limit fetch. Tests answer it without a network.
struct HttpsCall<'a> {
    host: &'a str,
    path: &'a str,
    headers: &'a str,
    /// `Some` is a POST, `None` a GET.
    payload: Option<&'a [u8]>,
    maximum_bytes: usize,
}

/// Status and body, or why there was no answer.
type HttpsAnswer = Result<(u32, Vec<u8>), String>;

fn send_https(call: &HttpsCall<'_>) -> HttpsAnswer {
    let &HttpsCall {
        host,
        path,
        headers,
        payload,
        maximum_bytes,
    } = call;
    match payload {
        None => super::update::https_get(host, path, headers, maximum_bytes),
        Some(payload) => super::update::https_post(host, path, headers, payload, maximum_bytes),
    }
}

/// Renews the login only when its token is expired or the usage request is
/// unauthorized, as docs/PRIVACY.md promises: a renewal rewrites a file that
/// Claude Code uses too, and helps against no other failure (#139).
pub(super) fn fetch_claude_limits(claude_dir: &Path) -> Result<ProviderUsage, FetchErrorKind> {
    fetch_claude_limits_with(claude_dir, &mut send_https)
}

fn fetch_claude_limits_with(
    claude_dir: &Path,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> Result<ProviderUsage, FetchErrorKind> {
    let Some(mut creds) = read_claude_credentials(claude_dir) else {
        return claude_access_without_login(claude_dir, env_has_anthropic_key());
    };
    if claude_token_expired(&creds) {
        let _ = refresh_claude_credentials(claude_dir, &mut creds, send);
    }
    let (mut status, mut body) = claude_usage_request(&creds.access_token, send)?;
    if status == HTTP_UNAUTHORIZED && refresh_claude_credentials(claude_dir, &mut creds, send) {
        (status, body) = claude_usage_request(&creds.access_token, send)?;
    }
    if status != 200 {
        return Err(FetchErrorKind::HttpStatus);
    }
    let text = String::from_utf8(body).map_err(|_| FetchErrorKind::Parse)?;
    parse_claude_usage_response(&text, creds.plan.as_deref()).ok_or(FetchErrorKind::Parse)
}

/// No claude.ai login: API-key access when Claude Code has a key configured,
/// otherwise signed out. A login wins when both exist, since only it has
/// live 5h / 7d limits (#112).
fn claude_access_without_login(
    claude_dir: &Path,
    env_has_key: bool,
) -> Result<ProviderUsage, FetchErrorKind> {
    let settings = read_regular_file(&claude_dir.join("settings.json"));
    if env_has_key || claude_settings_configure_api_key(settings.as_deref()) {
        let mut usage = ProviderUsage::default();
        usage.set_api_access();
        Ok(usage)
    } else {
        Err(FetchErrorKind::AuthMissing)
    }
}

/// Claude Code's documented API-key sources: `ANTHROPIC_API_KEY` /
/// `ANTHROPIC_AUTH_TOKEN`. Only presence is checked; the value is never kept.
fn env_has_anthropic_key() -> bool {
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

#[derive(Deserialize)]
struct ClaudeSettingsFile {
    #[serde(rename = "apiKeyHelper")]
    api_key_helper: Option<String>,
    env: Option<HashMap<String, serde_json::Value>>,
}

/// `~/.claude/settings.json` with `apiKeyHelper`, or an `env` block that sets
/// `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN`.
fn claude_settings_configure_api_key(raw: Option<&str>) -> bool {
    let Some(file) = raw.and_then(|raw| serde_json::from_str::<ClaudeSettingsFile>(raw).ok())
    else {
        return false;
    };
    let helper = file
        .api_key_helper
        .is_some_and(|helper| !helper.trim().is_empty());
    let env_key = file.env.is_some_and(|env| {
        ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
            .into_iter()
            .any(|name| {
                env.get(name)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            })
    });
    helper || env_key
}

/// Status and body, whatever the status: the caller decides what a refusal means.
fn claude_usage_request(
    token: &str,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> Result<(u32, Vec<u8>), FetchErrorKind> {
    let headers = bearer_headers(token, "anthropic-beta: oauth-2025-04-20\r\n")
        .ok_or(FetchErrorKind::AuthMissing)?;
    send(&HttpsCall {
        host: "api.anthropic.com",
        path: "/api/oauth/usage",
        headers: &headers,
        payload: None,
        maximum_bytes: 16 * 1_024,
    })
    .map_err(|_| FetchErrorKind::Transport)
}

fn refresh_claude_credentials(
    claude_dir: &Path,
    creds: &mut ClaudeCreds,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> bool {
    let Some(refresh_token) = creds.refresh_token.as_deref() else {
        return false;
    };
    if !is_safe_header_value(refresh_token) {
        return false;
    }
    let payload = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
    })
    .to_string();
    let headers = "Content-Type: application/json\r\n";
    for host in ["platform.claude.com", "console.anthropic.com"] {
        let Ok((status, body)) = send(&HttpsCall {
            host,
            path: "/v1/oauth/token",
            headers,
            payload: Some(payload.as_bytes()),
            maximum_bytes: 8 * 1_024,
        }) else {
            continue;
        };
        if status == 404 || status == 405 {
            continue;
        }
        if status != 200 {
            return false;
        }
        let Ok(text) = String::from_utf8(body) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<OAuthTokenResponse>(&text) else {
            return false;
        };
        let Some(access) = parsed.access_token.filter(|token| !token.is_empty()) else {
            return false;
        };
        if !is_safe_header_value(&access) {
            return false;
        }
        creds.access_token = access;
        if let Some(next) = parsed.refresh_token.filter(|token| !token.is_empty()) {
            if !is_safe_header_value(&next) {
                return false;
            }
            creds.refresh_token = Some(next);
        }
        creds.expires_at_ms = Some(parsed.expires_at.map_or_else(
            || {
                unix_now_ms()
                    .saturating_add(parsed.expires_in.unwrap_or(3_600).saturating_mul(1_000))
            },
            normalize_expiry_ms,
        ));
        return persist_claude_credentials(claude_dir, creds);
    }
    false
}

#[derive(Deserialize)]
struct CodexAuthFile {
    auth_mode: Option<String>,
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    tokens: Option<CodexAuthTokens>,
}

impl CodexAuthFile {
    /// Codex on an OpenAI API key, per openai/codex `AuthDotJson`
    /// (`codex-rs/login/src/auth/storage.rs`, 13ab0b254): `auth_mode` is
    /// `apikey`; files written before `auth_mode` have `OPENAI_API_KEY` and
    /// no ChatGPT `tokens`. Other modes (ChatGPT, Bedrock, headers, …) are not.
    fn uses_api_key(&self) -> bool {
        match self.auth_mode.as_deref() {
            Some(mode) => mode == "apikey",
            None => {
                self.tokens.is_none()
                    && self
                        .openai_api_key
                        .as_deref()
                        .is_some_and(|key| !key.is_empty())
            }
        }
    }
}

#[derive(Deserialize)]
struct CodexAuthTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct WhamUsageResponse {
    plan_type: Option<String>,
    rate_limit: Option<WhamRateLimit>,
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Deserialize)]
pub(super) struct ResetCredits {
    available_count: Option<i64>,
}

#[derive(Deserialize)]
struct WhamRateLimit {
    primary_window: Option<WhamWindow>,
    secondary_window: Option<WhamWindow>,
}

#[derive(Deserialize)]
struct WhamWindow {
    used_percent: Option<f64>,
    limit_window_seconds: Option<u64>,
    reset_at: Option<f64>,
}

pub(super) fn fetch_codex_wham_limits(codex_home: &Path) -> Result<ProviderUsage, FetchErrorKind> {
    let raw =
        read_regular_file(&codex_home.join("auth.json")).ok_or(FetchErrorKind::AuthMissing)?;
    let file: CodexAuthFile = serde_json::from_str(&raw).map_err(|_| FetchErrorKind::Parse)?;
    if file.uses_api_key() {
        // No ChatGPT plan or limits to fetch; the heading becomes `OpenAI API`.
        let mut usage = ProviderUsage::default();
        usage.set_api_access();
        return Ok(usage);
    }
    let tokens = file.tokens.ok_or(FetchErrorKind::AuthMissing)?;
    let access = tokens
        .access_token
        .filter(|token| !token.is_empty())
        .ok_or(FetchErrorKind::AuthMissing)?;
    let account = tokens
        .account_id
        .filter(|id| !id.is_empty())
        .ok_or(FetchErrorKind::AuthMissing)?;
    if !is_safe_header_value(&access) || !is_safe_header_value(&account) {
        return Err(FetchErrorKind::AuthMissing);
    }
    let (status, body) = super::update::https_get(
        "chatgpt.com",
        "/backend-api/wham/usage",
        &format!(
            "Authorization: Bearer {access}\r\nChatGPT-Account-Id: {account}\r\nAccept: application/json\r\n"
        ),
        16 * 1_024,
    )
    .map_err(|_| FetchErrorKind::Transport)?;
    if status != 200 {
        return Err(FetchErrorKind::HttpStatus);
    }
    let text = String::from_utf8(body).map_err(|_| FetchErrorKind::Parse)?;
    parse_wham_usage_response(&text).ok_or(FetchErrorKind::Parse)
}

fn parse_wham_usage_response(body: &str) -> Option<ProviderUsage> {
    let parsed: WhamUsageResponse = serde_json::from_str(body).ok()?;
    let mut usage = ProviderUsage {
        banked_reset_available: reset_credit_count(parsed.rate_limit_reset_credits),
        ..ProviderUsage::default()
    };
    if let Some(rate) = parsed.rate_limit {
        usage.primary = rate.primary_window.and_then(wham_window);
        usage.secondary = rate.secondary_window.and_then(wham_window);
    }
    if let Some(plan) = parsed.plan_type {
        usage.set_chatgpt_plan(&plan);
    }
    if usage.primary.is_none()
        && usage.secondary.is_none()
        && usage.banked_reset_available.is_none()
    {
        None
    } else {
        Some(usage)
    }
}

pub(super) fn reset_credit_count(credits: Option<ResetCredits>) -> Option<u16> {
    let count = credits?.available_count?;
    u16::try_from(count).ok()
}

fn wham_window(window: WhamWindow) -> Option<LimitWindow> {
    let used = window.used_percent?;
    Some(LimitWindow {
        used_tenths: (used * 10.0).round().clamp(0.0, 1000.0) as u16,
        resets_at_ms: window
            .reset_at
            .map(|seconds| (seconds * 1000.0) as u64)
            .unwrap_or(0),
        window_minutes: window
            .limit_window_seconds
            .map(|seconds| (seconds / 60) as u16)
            .unwrap_or(0),
    })
}

pub(super) fn apply_provider_limits(target: &mut ProviderUsage, limits: ProviderUsage) {
    target.primary = limits.primary;
    target.secondary = limits.secondary;
    target.fable = limits.fable;
    target.banked_reset_available = limits.banked_reset_available;
    if limits.plan_len != 0 {
        target.plan = limits.plan;
        target.plan_len = limits.plan_len;
    } else if target.is_api_access() {
        // A login replaced the API key. Its unknown plan must not keep "API".
        target.plan_len = 0;
    }
}

fn parse_claude_usage_response(body: &str, plan: Option<&str>) -> Option<ProviderUsage> {
    let parsed: ClaudeUsageResponse = serde_json::from_str(body).ok()?;
    let fable = extract_fable_window(&parsed);
    let mut usage = ProviderUsage {
        primary: claude_window(parsed.five_hour, 300),
        secondary: claude_window(parsed.seven_day, 10_080),
        fable,
        ..ProviderUsage::default()
    };
    if let Some(plan) = plan {
        usage.set_plan(plan);
    }
    if usage.primary.is_none() && usage.secondary.is_none() && usage.fable.is_none() {
        None
    } else {
        Some(usage)
    }
}

fn extract_fable_window(parsed: &ClaudeUsageResponse) -> Option<LimitWindow> {
    if let Some(window) = claude_window(parsed.seven_day_fable.clone(), 10_080) {
        return Some(window);
    }
    for scoped in &parsed.model_scoped {
        if !is_fable_label(scoped.display_name.as_deref()) {
            continue;
        }
        if let Some(window) = claude_scoped_window(
            scoped.utilization,
            scoped.percent,
            scoped.resets_at.as_deref(),
        ) {
            return Some(window);
        }
    }
    for limit in &parsed.limits {
        if !limit
            .kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("weekly_scoped"))
        {
            continue;
        }
        let name = limit
            .scope
            .as_ref()
            .and_then(|scope| scope.model.as_ref())
            .and_then(|model| model.display_name.as_deref());
        if !is_fable_label(name) {
            continue;
        }
        if let Some(window) =
            claude_scoped_window(limit.utilization, limit.percent, limit.resets_at.as_deref())
        {
            return Some(window);
        }
    }
    None
}

fn is_fable_label(name: Option<&str>) -> bool {
    name.is_some_and(|label| label.to_ascii_lowercase().contains("fable"))
}

fn claude_scoped_window(
    utilization: Option<f64>,
    percent: Option<f64>,
    resets_at: Option<&str>,
) -> Option<LimitWindow> {
    claude_window(
        Some(ClaudeUsageWindow {
            utilization: utilization.or(percent),
            resets_at: resets_at.map(str::to_owned),
        }),
        10_080,
    )
}

fn claude_window(window: Option<ClaudeUsageWindow>, minutes: u16) -> Option<LimitWindow> {
    let window = window?;
    let used = window.utilization?;
    Some(LimitWindow {
        used_tenths: (used * 10.0).round().clamp(0.0, 1000.0) as u16,
        resets_at_ms: window
            .resets_at
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .unwrap_or(0),
        window_minutes: minutes,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        apply_provider_limits, claude_access_without_login, claude_plan_slug,
        claude_settings_configure_api_key, fetch_claude_limits_with, fetch_codex_wham_limits,
        is_safe_header_value, parse_claude_usage_response, parse_wham_usage_response,
        persist_claude_credentials, read_claude_credentials, read_regular_file, unix_now_ms,
        CodexAuthFile, FetchErrorKind,
    };
    use std::{fs, path::PathBuf};

    #[test]
    fn c2_header_values_reject_crlf_and_empty_tokens() {
        assert!(is_safe_header_value("eyJhbGciOiJIUzI1NiJ9.payload.sig"));
        assert!(!is_safe_header_value(""));
        assert!(!is_safe_header_value("abc\r\nX-Injected: 1"));
        assert!(!is_safe_header_value("abc\n"));
        assert!(!is_safe_header_value("token with space"));
    }

    fn api_test_dir(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "run-dog-{name}-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        root
    }

    #[test]
    fn component_codex_api_key_auth_reads_as_openai_api() {
        let parse = |raw: &str| serde_json::from_str::<CodexAuthFile>(raw).expect("auth.json");
        assert!(
            parse(r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-x","tokens":null}"#).uses_api_key()
        );
        assert!(parse(r#"{"auth_mode":"apikey","OPENAI_API_KEY":null}"#).uses_api_key());
        // Written before `auth_mode` existed.
        assert!(parse(r#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#).uses_api_key());
        assert!(
            !parse(r#"{"OPENAI_API_KEY":"sk-x","tokens":{"access_token":"a"}}"#).uses_api_key()
        );
        assert!(!parse(r#"{"OPENAI_API_KEY":""}"#).uses_api_key());
        // Both machines checked on 2026-10-31 have this shape: ChatGPT login.
        assert!(!parse(
            r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{"access_token":"a"},"last_refresh":"x"}"#
        )
        .uses_api_key());
        assert!(!parse(r#"{"auth_mode":"bedrockApiKey","OPENAI_API_KEY":null}"#).uses_api_key());

        let root = api_test_dir("codex-apikey");
        fs::write(
            root.join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test"}"#,
        )
        .expect("auth.json");
        let usage = fetch_codex_wham_limits(&root);
        let _ = fs::remove_dir_all(&root);
        let usage = usage.expect("API-key access needs no network");
        assert_eq!(usage.plan_label().as_deref(), Some("API"));
        assert_eq!(usage.primary, None);
        assert_eq!(usage.secondary, None);
        assert_eq!(
            crate::core::format_usage_heading("Codex", usage.plan_label().as_deref()),
            "OpenAI API"
        );
    }

    #[test]
    fn component_claude_api_key_without_login_reads_as_claude_api() {
        assert!(claude_settings_configure_api_key(Some(
            r#"{"apiKeyHelper":"~/bin/get-key.cmd"}"#
        )));
        assert!(claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-test"}}"#
        )));
        assert!(claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"gateway-token"}}"#
        )));
        assert!(!claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_API_KEY":"","DISABLE_TELEMETRY":"1"},"apiKeyHelper":" "}"#
        )));
        assert!(!claude_settings_configure_api_key(Some(
            r#"{"model":"opus"}"#
        )));
        assert!(!claude_settings_configure_api_key(Some("not json")));
        assert!(!claude_settings_configure_api_key(None));

        let root = api_test_dir("claude-apikey");
        assert_eq!(
            claude_access_without_login(&root, false).map(|usage| usage.plan_len),
            Err(FetchErrorKind::AuthMissing)
        );
        let from_env = claude_access_without_login(&root, true).expect("env key");
        assert_eq!(from_env.plan_label().as_deref(), Some("API"));
        fs::write(
            root.join("settings.json"),
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-test"}}"#,
        )
        .expect("settings.json");
        let from_settings = claude_access_without_login(&root, false);
        let _ = fs::remove_dir_all(&root);
        let from_settings = from_settings.expect("settings key");
        assert_eq!(
            crate::core::format_usage_heading("Claude", from_settings.plan_label().as_deref()),
            "Claude API"
        );
        assert_eq!(from_settings.primary, None);
    }

    #[test]
    fn component_login_after_api_key_drops_the_api_label() {
        let session = crate::core::LimitWindow {
            used_tenths: 120,
            resets_at_ms: u64::MAX,
            window_minutes: 300,
        };
        let login_without_plan = crate::core::ProviderUsage {
            primary: Some(session),
            ..crate::core::ProviderUsage::default()
        };

        let mut shown = crate::core::ProviderUsage::default();
        shown.set_api_access();
        assert!(shown.is_api_access());
        apply_provider_limits(&mut shown, login_without_plan);
        assert_eq!(shown.plan_label(), None);
        assert!(!shown.is_api_access());
        assert_eq!(shown.primary, Some(session));

        // A real plan still survives a fetch that omits it.
        let mut max = crate::core::ProviderUsage::default();
        max.set_plan("max");
        apply_provider_limits(&mut max, login_without_plan);
        assert_eq!(max.plan_label().as_deref(), Some("Max"));

        let mut api = crate::core::ProviderUsage::default();
        api.set_api_access();
        let mut chatgpt = login_without_plan;
        chatgpt.set_chatgpt_plan("plus");
        apply_provider_limits(&mut api, chatgpt);
        assert_eq!(api.plan_label().as_deref(), Some("ChatGPT Plus"));
    }

    #[test]
    fn component_fetched_limits_replace_every_shown_limit() {
        let window = |used_tenths, window_minutes| crate::core::LimitWindow {
            used_tenths,
            resets_at_ms: 1_778_091_218_000,
            window_minutes,
        };
        let fetched = crate::core::ProviderUsage {
            primary: Some(window(120, 300)),
            secondary: Some(window(340, 10_080)),
            fable: Some(window(560, 10_080)),
            banked_reset_available: Some(2),
            ..crate::core::ProviderUsage::default()
        };
        let mut shown = crate::core::ProviderUsage::default();
        shown.add_month_nanos(7);
        let counted = shown;

        apply_provider_limits(&mut shown, fetched);
        assert_eq!(shown.primary, fetched.primary);
        assert_eq!(shown.secondary, fetched.secondary);
        assert_eq!(shown.fable, fetched.fable);
        assert_eq!(shown.banked_reset_available, Some(2));
        assert_eq!(shown.month_cost_nanos, 7);

        // What the next answer omits is gone, and what was counted stays.
        apply_provider_limits(&mut shown, crate::core::ProviderUsage::default());
        assert_eq!(shown, counted);
    }

    fn sample_claude_credentials() -> String {
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-test","expiresAt":4102444800000,"subscriptionType":"pro"}}"#.to_owned()
    }

    #[test]
    fn component_regular_credentials_file_is_read_from_the_opened_handle() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-regular-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        fs::write(root.join(".credentials.json"), sample_claude_credentials())
            .expect("credentials");
        let creds = read_claude_credentials(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            creds.map(|value| value.access_token),
            Some("sk-ant-test".to_owned())
        );
    }

    #[test]
    fn component_symlink_credentials_are_not_followed() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-link-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        let target = root.join("elsewhere.json");
        fs::write(&target, sample_claude_credentials()).expect("target");
        let link = root.join(".credentials.json");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        let creds = read_claude_credentials(&root);
        let through_link = read_regular_file(&link);
        let _ = fs::remove_dir_all(&root);
        if !linked {
            return;
        }
        assert!(creds.is_none());
        assert!(through_link.is_none());
    }

    #[test]
    fn component_credential_replace_updates_regular_file_and_refuses_symlinks() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-replace-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        fs::write(root.join(".credentials.json"), sample_claude_credentials())
            .expect("credentials");
        let mut creds = read_claude_credentials(&root).expect("readable");
        creds.access_token = "sk-ant-refreshed".to_owned();
        creds.refresh_token = Some("refresh-token".to_owned());
        creds.expires_at_ms = Some(4102444800000);
        assert!(persist_claude_credentials(&root, &creds));
        let stored = read_claude_credentials(&root).expect("replaced");
        assert_eq!(stored.access_token, "sk-ant-refreshed");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-token"));

        let linked_root = root.join("linked");
        fs::create_dir_all(&linked_root).expect("linked dir");
        let target = linked_root.join("elsewhere.json");
        fs::write(&target, sample_claude_credentials()).expect("target");
        let link = linked_root.join(".credentials.json");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        let persist_link = persist_claude_credentials(&linked_root, &creds);
        let target_after = fs::read_to_string(&target).ok();
        let _ = fs::remove_dir_all(&root);
        if linked {
            assert!(!persist_link);
            assert_eq!(
                target_after.as_deref(),
                Some(sample_claude_credentials().as_str())
            );
        }
    }

    const USAGE_OF_OLD: &str = "GET api.anthropic.com/api/oauth/usage old-access";
    const USAGE_OF_NEW: &str = "GET api.anthropic.com/api/oauth/usage new-access";
    const RENEW_OLD: &str = "POST platform.claude.com/v1/oauth/token old-refresh";
    const RENEW_OLD_FALLBACK: &str = "POST console.anthropic.com/v1/oauth/token old-refresh";
    const LIMITS: (u32, &str) = (200, r#"{"five_hour":{"utilization":12.5}}"#);
    const RENEWED: (u32, &str) = (
        200,
        r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
    );
    /// Status 0 stands for a host that cannot be reached.
    const UNREACHABLE: (u32, &str) = (0, "");
    const VALID_UNTIL_2100_MS: u64 = 4_102_444_800_000;

    struct ClaudeFetchRun {
        result: Result<crate::core::ProviderUsage, FetchErrorKind>,
        /// Method, address and the token that was sent, in order.
        sent: Vec<String>,
        login_before: String,
        login_after: String,
        files_after: Vec<String>,
    }

    fn claude_login(access: &str, expires_at: u64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"old-refresh","expiresAt":{expires_at},"scopes":["user:profile"],"subscriptionType":"pro"}},"other":1}}"#
        )
    }

    /// One whole limit fetch on a login file in a folder of its own. The usage
    /// address and the token addresses answer from their own lists; a request
    /// beyond the list finds the host unreachable.
    fn run_claude_fetch(
        name: &str,
        login: &str,
        usage: &[(u32, &str)],
        renewal: &[(u32, &str)],
    ) -> ClaudeFetchRun {
        let root = api_test_dir(&format!("claude-fetch-{name}"));
        let path = root.join(".credentials.json");
        fs::write(&path, login).expect("login file");
        let mut usage = usage.iter();
        let mut renewal = renewal.iter();
        let mut sent = Vec::new();
        let result = fetch_claude_limits_with(&root, &mut |call| {
            let (method, token, answer) = match call.payload {
                None => {
                    assert!(call
                        .headers
                        .contains("anthropic-beta: oauth-2025-04-20\r\n"));
                    let token = call
                        .headers
                        .lines()
                        .find_map(|line| line.strip_prefix("Authorization: Bearer "));
                    ("GET", token.unwrap_or("?").to_owned(), usage.next())
                }
                Some(payload) => {
                    assert_eq!(call.headers, "Content-Type: application/json\r\n");
                    let grant: serde_json::Value = serde_json::from_slice(payload).expect("grant");
                    assert_eq!(grant["grant_type"], "refresh_token");
                    assert_eq!(grant["client_id"], super::CLAUDE_OAUTH_CLIENT_ID);
                    let token = grant["refresh_token"].as_str().unwrap_or("?").to_owned();
                    ("POST", token, renewal.next())
                }
            };
            sent.push(format!("{method} {}{} {token}", call.host, call.path));
            match answer {
                Some(&(status, body)) if status != 0 => Ok((status, body.as_bytes().to_vec())),
                _ => Err("unreachable".to_owned()),
            }
        });
        let login_after = fs::read_to_string(&path).expect("login file stays");
        let mut files_after: Vec<String> = fs::read_dir(&root)
            .expect("folder")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        files_after.sort();
        let _ = fs::remove_dir_all(&root);
        ClaudeFetchRun {
            result,
            sent,
            login_before: login.to_owned(),
            login_after,
            files_after,
        }
    }

    impl ClaudeFetchRun {
        fn error(&self) -> Option<FetchErrorKind> {
            self.result.as_ref().err().copied()
        }

        fn assert_login_untouched(&self, case: &str) {
            assert_eq!(self.login_after, self.login_before, "{case}");
            assert_eq!(self.files_after, [".credentials.json"], "{case}");
        }
    }

    #[test]
    fn component_valid_claude_login_is_used_as_it_is() {
        // Claude Code writes milliseconds; an expiry in seconds is understood too.
        for expires_at in [VALID_UNTIL_2100_MS, VALID_UNTIL_2100_MS / 1_000] {
            let login = claude_login("old-access", expires_at);
            let run = run_claude_fetch("valid", &login, &[LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD], "{expires_at}");
            run.assert_login_untouched(&expires_at.to_string());
            let usage = run.result.expect("limits");
            assert_eq!(usage.primary.map(|window| window.used_tenths), Some(125));
            assert_eq!(usage.plan_label().as_deref(), Some("Pro"));
        }
    }

    #[test]
    fn component_claude_login_is_not_renewed_after_other_failures() {
        // docs/PRIVACY.md: only an expired token or an unauthorized request
        // renews the login and rewrites the file (#139).
        let login = claude_login("old-access", VALID_UNTIL_2100_MS);
        for (case, answer, expected) in [
            ("forbidden", (403, "{}"), FetchErrorKind::HttpStatus),
            ("rate limit", (429, "{}"), FetchErrorKind::HttpStatus),
            ("server error", (500, "{}"), FetchErrorKind::HttpStatus),
            ("unavailable", (503, ""), FetchErrorKind::HttpStatus),
            ("no limits", (200, "{}"), FetchErrorKind::Parse),
            ("not JSON", (200, "<html>"), FetchErrorKind::Parse),
            ("unreachable", UNREACHABLE, FetchErrorKind::Transport),
        ] {
            let run = run_claude_fetch("other", &login, &[answer, LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD], "{case}");
            assert_eq!(run.error(), Some(expected), "{case}");
            run.assert_login_untouched(case);
        }

        // A token that cannot go into a header is never sent, nor renewed.
        let login = claude_login("old access", VALID_UNTIL_2100_MS);
        let run = run_claude_fetch("unsafe", &login, &[LIMITS], &[RENEWED]);
        assert!(run.sent.is_empty(), "{:?}", run.sent);
        assert_eq!(run.error(), Some(FetchErrorKind::AuthMissing));
        run.assert_login_untouched("unsafe token");
    }

    #[test]
    fn component_unauthorized_claude_request_renews_the_login_once() {
        let login = claude_login("old-access", VALID_UNTIL_2100_MS);
        let before_ms = unix_now_ms();
        let run = run_claude_fetch("401", &login, &[(401, "{}"), LIMITS], &[RENEWED]);
        let after_ms = unix_now_ms();
        assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD, USAGE_OF_NEW]);
        assert_eq!(
            run.result.map(|usage| usage.primary.is_some()),
            Ok(true),
            "the repeated request is the result"
        );

        // Only the three renewed values change, and no copy of the login stays.
        assert_eq!(run.files_after, [".credentials.json"]);
        let mut stored: serde_json::Value =
            serde_json::from_str(&run.login_after).expect("login file");
        let expires_at = stored["claudeAiOauth"]["expiresAt"].as_u64().expect("time");
        assert!((before_ms + 3_600_000..=after_ms + 3_600_000).contains(&expires_at));
        assert_eq!(stored["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "new-refresh");
        stored["claudeAiOauth"]["accessToken"] = "old-access".into();
        stored["claudeAiOauth"]["refreshToken"] = "old-refresh".into();
        stored["claudeAiOauth"]["expiresAt"] = VALID_UNTIL_2100_MS.into();
        let original: serde_json::Value = serde_json::from_str(&login).expect("login");
        assert_eq!(stored, original);

        // The repeated request is the last one, whatever it answers.
        for (answer, expected) in [
            ((401, "{}"), FetchErrorKind::HttpStatus),
            ((429, "{}"), FetchErrorKind::HttpStatus),
            ((200, "{}"), FetchErrorKind::Parse),
            (UNREACHABLE, FetchErrorKind::Transport),
        ] {
            let usage = [(401, "{}"), answer, LIMITS];
            let run = run_claude_fetch("401-twice", &login, &usage, &[RENEWED, RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD, USAGE_OF_NEW]);
            assert_eq!(run.error(), Some(expected), "{answer:?}");
        }
    }

    #[test]
    fn component_expired_claude_login_is_renewed_before_the_usage_request() {
        for expires_at in [1_700_000_000_000, 1_700_000_000] {
            let login = claude_login("old-access", expires_at);
            let run = run_claude_fetch("expired", &login, &[LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [RENEW_OLD, USAGE_OF_NEW], "{expires_at}");
            assert!(run.result.is_ok());
            assert!(run.login_after.contains("new-refresh"));
        }

        // Both conditions in one fetch: each renews once, and then it ends.
        let login = claude_login("old-access", 1);
        let usage = [(401, "{}"), (401, "{}"), LIMITS];
        let run = run_claude_fetch("expired-401", &login, &usage, &[RENEWED; 3]);
        let renew_new = RENEW_OLD.replace("old-refresh", "new-refresh");
        assert_eq!(
            run.sent,
            [RENEW_OLD, USAGE_OF_NEW, &renew_new, USAGE_OF_NEW]
        );
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));

        // The answer may name the time instead of a duration; milliseconds are stored.
        let login = claude_login("old-access", 1);
        let named = r#"{"access_token":"new-access","expires_at":4102444800}"#;
        let run = run_claude_fetch("expires-at", &login, &[LIMITS], &[(200, named)]);
        let stored: serde_json::Value = serde_json::from_str(&run.login_after).expect("login file");
        assert_eq!(stored["claudeAiOauth"]["expiresAt"], VALID_UNTIL_2100_MS);
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "old-refresh");
    }

    #[test]
    fn component_refused_claude_renewal_keeps_the_login_file() {
        let valid = claude_login("old-access", VALID_UNTIL_2100_MS);
        for (case, answer) in [
            ("refused", (400, r#"{"error":"invalid_grant"}"#)),
            ("error with tokens", (500, RENEWED.1)),
            ("not JSON", (200, "<html>")),
            ("no token", (200, r#"{"refresh_token":"new-refresh"}"#)),
            ("empty token", (200, r#"{"access_token":""}"#)),
            ("unsafe token", (200, r#"{"access_token":"new access"}"#)),
            (
                "unsafe refresh token",
                (200, r#"{"access_token":"a","refresh_token":"b c"}"#),
            ),
        ] {
            let usage = [(401, "{}"), LIMITS];
            let run = run_claude_fetch("refused", &valid, &usage, &[answer, RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD], "{case}");
            assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus), "{case}");
            run.assert_login_untouched(case);
        }

        // An expired token is still tried: the clock of this PC may be wrong.
        let expired = claude_login("old-access", 1);
        let run = run_claude_fetch("clock", &expired, &[LIMITS], &[(400, "{}")]);
        assert_eq!(run.sent, [RENEW_OLD, USAGE_OF_OLD]);
        assert!(run.result.is_ok());
        run.assert_login_untouched("expired, renewal refused");

        // A refresh token with a space is no token and is never sent.
        let unsafe_login = valid.replace("old-refresh", "old refresh");
        let usage = [(401, "{}"), LIMITS];
        let run = run_claude_fetch("unsafe-refresh", &unsafe_login, &usage, &[RENEWED]);
        assert_eq!(run.sent, [USAGE_OF_OLD]);
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));

        // Without a refresh token there is nothing to renew with.
        let run = run_claude_fetch(
            "no-refresh",
            &sample_claude_credentials(),
            &[(401, "{}"), LIMITS],
            &[RENEWED],
        );
        assert_eq!(
            run.sent,
            ["GET api.anthropic.com/api/oauth/usage sk-ant-test"]
        );
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));
        run.assert_login_untouched("no refresh token");
    }

    #[test]
    fn component_claude_renewal_uses_the_second_address_only_when_the_first_is_gone() {
        let login = claude_login("old-access", 1);
        for first in [(404, ""), (405, ""), UNREACHABLE] {
            let run = run_claude_fetch("fallback", &login, &[LIMITS], &[first, RENEWED]);
            assert_eq!(
                run.sent,
                [RENEW_OLD, RENEW_OLD_FALLBACK, USAGE_OF_NEW],
                "{first:?}"
            );
            assert!(run.login_after.contains("new-access"), "{first:?}");
        }

        let nowhere = [UNREACHABLE, UNREACHABLE];
        let run = run_claude_fetch("nowhere", &login, &[LIMITS], &nowhere);
        assert_eq!(run.sent, [RENEW_OLD, RENEW_OLD_FALLBACK, USAGE_OF_OLD]);
        run.assert_login_untouched("no token address");
    }

    #[test]
    fn component_claude_limit_payload_round_trips() {
        let claude = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":28.4,"resets_at":"2026-08-16T07:39:00Z"},"seven_day":{"utilization":13,"resets_at":"2026-08-18T00:00:00Z"}}"#,
            Some("max"),
        )
        .expect("claude limits");
        assert_eq!(claude.plan_label().as_deref(), Some("Max"));
        assert_eq!(claude.primary.unwrap().used_tenths, 284);
        assert_eq!(claude.secondary.unwrap().window_minutes, 10_080);

        let max_20x = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":34.0}}"#,
            Some("default_claude_max_20x"),
        )
        .expect("claude max 20x");
        assert_eq!(max_20x.plan_label().as_deref(), Some("Ultra"));
        assert!(max_20x.fable.is_none());

        let max_5x = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":34.0}}"#,
            Some("default_claude_max_5x"),
        )
        .expect("claude max 5x");
        assert_eq!(max_5x.plan_label().as_deref(), Some("Max"));
    }

    #[test]
    fn component_claude_plan_comes_from_subscription_type_and_max_tier() {
        let plan = |kind: Option<&str>, tier: Option<&str>| {
            claude_plan_slug(kind.map(str::to_owned), tier.map(str::to_owned))
        };
        // Local credentials on 2026-10-31: subscriptionType max + 20x tier.
        assert_eq!(
            plan(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("default_claude_max_20x")
        );
        assert_eq!(plan(Some("max"), None).as_deref(), Some("max"));
        assert_eq!(
            plan(None, Some("default_claude_max_5x")).as_deref(),
            Some("default_claude_max_5x")
        );
        // A Team premium seat carries the 5x tier but is still Team.
        assert_eq!(
            plan(Some("team"), Some("default_claude_max_5x")).as_deref(),
            Some("team")
        );
        assert_eq!(plan(Some("pro"), Some("")).as_deref(), Some("pro"));
        assert_eq!(plan(Some(""), Some("")), None);
        assert_eq!(plan(None, None), None);
    }

    #[test]
    fn component_claude_fable_model_scoped_is_not_the_weekly_all_models_window() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":61.0,"resets_at":"2026-08-16T07:39:00Z"},"seven_day":{"utilization":40.0,"resets_at":"2026-08-18T00:00:00Z"},"model_scoped":[{"display_name":"Fable","utilization":41.0,"resets_at":"2026-08-18T00:00:00Z"}]}"#,
            Some("max"),
        )
        .expect("claude with fable");
        assert_eq!(usage.secondary.unwrap().used_tenths, 400);
        assert_eq!(usage.fable.unwrap().used_tenths, 410);
        assert_eq!(usage.fable.unwrap().window_minutes, 10_080);
        assert_eq!(
            usage.fable.unwrap().resets_at_ms,
            usage.secondary.unwrap().resets_at_ms
        );
    }

    #[test]
    fn component_claude_fable_weekly_scoped_limit_uses_percent() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":8.0},"seven_day":{"utilization":2.0},"limits":[{"kind":"weekly_scoped","percent":65.0,"resets_at":"2026-07-31T23:59:59Z","scope":{"model":{"display_name":"Fable"}},"is_active":true}]}"#,
            None,
        )
        .expect("weekly_scoped fable");
        assert_eq!(usage.fable.unwrap().used_tenths, 650);
        assert_eq!(usage.secondary.unwrap().used_tenths, 20);
    }

    #[test]
    fn component_claude_absent_fable_is_not_invented() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":10.0},"seven_day":{"utilization":20.0},"model_scoped":[{"display_name":"Opus","utilization":90.0}],"limits":[{"kind":"weekly_scoped","percent":12.0,"scope":{"model":{"display_name":"Sonnet"}}}]}"#,
            None,
        )
        .expect("no fable");
        assert!(usage.fable.is_none());
        assert_eq!(usage.secondary.unwrap().used_tenths, 200);
    }

    #[test]
    fn component_claude_seven_day_fable_field_is_accepted_when_present() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":2.0},"seven_day_fable":{"utilization":55.0,"resets_at":"2026-08-18T00:00:00Z"}}"#,
            None,
        )
        .expect("seven_day_fable");
        assert_eq!(usage.fable.unwrap().used_tenths, 550);
    }

    #[test]
    fn component_claude_answer_without_limits_is_an_error() {
        for body in [
            "{}",
            r#"{"five_hour":null,"seven_day":null}"#,
            r#"{"five_hour":{"utilization":null,"resets_at":"2026-08-16T07:39:00Z"}}"#,
        ] {
            assert_eq!(
                parse_claude_usage_response(body, Some("max")),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn component_claude_windows_stay_within_0_and_100_percent() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":130.0,"resets_at":"2026-08-16T07:39:00Z"},"seven_day":{"utilization":-1.0}}"#,
            None,
        )
        .expect("windows");
        let session = usage.primary.expect("session");
        assert_eq!(session.used_tenths, 1_000);
        assert_eq!(session.resets_at_ms, 1_786_865_940_000);
        assert_eq!(usage.secondary.expect("week").used_tenths, 0);
    }

    #[test]
    fn component_claude_fable_limit_of_another_kind_is_not_the_weekly_one() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":10.0},"limits":[{"kind":"session_scoped","percent":65.0,"scope":{"model":{"display_name":"Fable"}}},{"percent":70.0,"scope":{"model":{"display_name":"Fable"}}}]}"#,
            None,
        )
        .expect("session window");
        assert_eq!(usage.fable, None);
    }

    #[test]
    fn component_chatgpt_wham_usage_maps_primary_and_weekly_windows() {
        let usage = parse_wham_usage_response(
            r#"{"plan_type":"pro","rate_limit":{"primary_window":{"used_percent":34,"limit_window_seconds":18000,"reset_at":1778091218},"secondary_window":{"used_percent":37,"limit_window_seconds":604800,"reset_at":1778605571}}}"#,
        )
        .expect("wham usage");
        assert_eq!(usage.plan_label().as_deref(), Some("ChatGPT Pro 200"));
        assert_eq!(usage.primary.unwrap().window_minutes, 300);
        assert_eq!(usage.primary.unwrap().used_tenths, 340);
        assert_eq!(usage.secondary.unwrap().window_minutes, 10_080);
        assert_eq!(usage.secondary.unwrap().used_tenths, 370);
        assert!(usage.banked_reset_available.is_none());
    }

    #[test]
    fn component_chatgpt_wham_usage_reads_banked_reset_count() {
        let usage = parse_wham_usage_response(
            r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":27,"limit_window_seconds":18000,"reset_at":1782770922},"secondary_window":{"used_percent":4,"limit_window_seconds":604800,"reset_at":1783357722}},"rate_limit_reset_credits":{"available_count":2}}"#,
        )
        .expect("wham with banked resets");
        assert_eq!(usage.plan_label().as_deref(), Some("ChatGPT Plus"));
        assert_eq!(usage.banked_reset_available, Some(2));
        assert_eq!(usage.primary.unwrap().used_tenths, 270);
        assert_eq!(usage.secondary.unwrap().used_tenths, 40);
    }

    #[test]
    fn component_chatgpt_wham_usage_does_not_invent_banked_reset() {
        assert_eq!(
            parse_wham_usage_response(
                r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":27,"limit_window_seconds":18000,"reset_at":1782770922}}}"#,
            )
            .expect("windows only")
            .banked_reset_available,
            None
        );
        assert_eq!(
            parse_wham_usage_response(r#"{"rate_limit_reset_credits":{"available_count":0}}"#)
                .expect("zero banked")
                .banked_reset_available,
            Some(0)
        );
    }

    #[test]
    fn component_chatgpt_wham_answer_without_limits_is_an_error() {
        for body in [
            "{}",
            r#"{"plan_type":"plus"}"#,
            r#"{"plan_type":"plus","rate_limit":{"primary_window":null,"secondary_window":null}}"#,
        ] {
            assert_eq!(parse_wham_usage_response(body), None, "{body}");
        }
    }

    #[test]
    fn component_chatgpt_wham_reset_time_is_in_seconds_and_use_stays_within_100_percent() {
        let usage = parse_wham_usage_response(
            r#"{"rate_limit":{"primary_window":{"used_percent":130,"limit_window_seconds":18000,"reset_at":1778091218}}}"#,
        )
        .expect("wham usage");
        let session = usage.primary.expect("session");
        assert_eq!(session.resets_at_ms, 1_778_091_218_000);
        assert_eq!(session.used_tenths, 1_000);
    }

    #[test]
    fn component_chatgpt_wham_impossible_reset_count_is_ignored() {
        for count in ["-1", "65536"] {
            let body = format!(
                r#"{{"rate_limit":{{"primary_window":{{"used_percent":27}}}},"rate_limit_reset_credits":{{"available_count":{count}}}}}"#
            );
            let usage = parse_wham_usage_response(&body).expect("session window");
            assert_eq!(usage.banked_reset_available, None, "{count}");
        }
    }
}
