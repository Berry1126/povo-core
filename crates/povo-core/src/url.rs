//! URL construction matching the Android client's `VLI-*` header scheme.
//!
//! Confirmed against the project-owned API reference and authorized traffic as:
//!   with prefix:    {prefix}/{version}/jp/ja/mobile/{relative_path}
//!   without prefix: /{version}/jp/ja/mobile/{relative_path}
//!
//! `telco/settings` is the one confirmed exception that uses locale `en`
//! instead of `ja`; callers pass the locale explicitly for that reason.
//!
//! Not every route is localized, and this formula cannot express the ones
//! that aren't — Quilt pages live directly at `/api/v1/quilt/page/{page}`,
//! so anything routed through here returns `404` for them. Use
//! `PovoClient::get_raw_json`, which skips this construction entirely.

use crate::error::PovoError;

pub const HOST_APP: &str = "https://app.povo.jp";
pub const USER_SERVICE_PREFIX: &str = "/api/v3/user-service";

fn check_common_chars(s: &str, label: &str) -> Result<(), PovoError> {
    if s.contains("://") {
        return Err(PovoError::InvalidArgument(format!(
            "{label} must not contain a URL scheme: {s}"
        )));
    }
    if s.chars().any(|c| c.is_control() || c == '\\' || c == '@') {
        return Err(PovoError::InvalidArgument(format!(
            "{label} contains disallowed characters: {s}"
        )));
    }
    Ok(())
}

fn check_no_dot_segments(path_part: &str, label: &str) -> Result<(), PovoError> {
    if path_part.split('/').any(|seg| seg == "..") {
        return Err(PovoError::InvalidArgument(format!(
            "{label} must not contain '..' segments: {path_part}"
        )));
    }
    Ok(())
}

fn validate_segment(seg: &str, label: &str, allow_slash: bool) -> Result<(), PovoError> {
    check_common_chars(seg, label)?;
    let trimmed = seg.trim_matches('/');
    if trimmed.is_empty() {
        return Err(PovoError::InvalidArgument(format!(
            "{label} must not be empty"
        )));
    }
    if seg.contains('?') || seg.contains('#') || seg.chars().any(|c| c.is_whitespace()) {
        return Err(PovoError::InvalidArgument(format!(
            "{label} contains query, fragment, or whitespace: {seg}"
        )));
    }
    if !allow_slash && trimmed.contains('/') {
        return Err(PovoError::InvalidArgument(format!(
            "{label} must not contain '/': {seg}"
        )));
    }
    if trimmed.contains("//") {
        return Err(PovoError::InvalidArgument(format!(
            "{label} must not contain empty path segments: {seg}"
        )));
    }
    check_no_dot_segments(trimmed, label)?;
    Ok(())
}

/// Validate a host-relative raw path (`get_raw_json` / `post_raw_json`) so it
/// cannot escape `HOST_APP` via schemes, protocol-relative `//`, `@` userinfo,
/// backslashes, or `..` traversal.
pub fn validate_raw_path(raw: &str) -> Result<String, PovoError> {
    check_common_chars(raw, "path")?;
    let path_only = raw.split(['?', '#']).next().unwrap_or(raw);
    if path_only.is_empty() || raw.starts_with("//") {
        return Err(PovoError::InvalidArgument(format!(
            "expected a host-relative path, got: {raw}"
        )));
    }
    check_no_dot_segments(path_only, "path")?;
    Ok(if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("/{raw}")
    })
}

/// Build and validate a localized path so neither route segments nor
/// `relative_path` can hijack the host or traverse out of the route prefix.
pub fn build_validated_path(
    prefix: Option<&str>,
    version: &str,
    locale: &str,
    relative_path: &str,
) -> Result<String, PovoError> {
    if let Some(p) = prefix {
        validate_segment(p, "prefix", true)?;
    }
    validate_segment(version, "version", true)?;
    validate_segment(locale, "locale", false)?;
    check_common_chars(relative_path, "relative_path")?;
    let rel_path_only = relative_path.split(['?', '#']).next().unwrap_or(relative_path);
    check_no_dot_segments(rel_path_only, "relative_path")?;
    Ok(build_path(prefix, version, locale, relative_path))
}

pub fn build_path(prefix: Option<&str>, version: &str, locale: &str, relative_path: &str) -> String {
    let relative_path = relative_path.trim_start_matches('/');
    match prefix {
        Some(prefix) => format!(
            "{}/{}/jp/{}/mobile/{}",
            prefix.trim_end_matches('/'),
            version,
            locale,
            relative_path
        ),
        None => format!("/{}/jp/{}/mobile/{}", version, locale, relative_path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_verified_user_service_paths() {
        assert_eq!(
            build_path(Some(USER_SERVICE_PREFIX), "v4", "ja", "otp"),
            "/api/v3/user-service/v4/jp/ja/mobile/otp"
        );
        assert_eq!(
            build_path(Some(USER_SERVICE_PREFIX), "v4", "ja", "users/auth"),
            "/api/v3/user-service/v4/jp/ja/mobile/users/auth"
        );
        assert_eq!(
            build_path(Some("/user-service"), "v5/public", "ja", "users/auth"),
            "/user-service/v5/public/jp/ja/mobile/users/auth"
        );
    }

    #[test]
    fn matches_verified_account_paths() {
        assert_eq!(
            build_path(None, "v4", "ja", "account/usage/plan/get"),
            "/v4/jp/ja/mobile/account/usage/plan/get"
        );
        assert_eq!(
            build_path(None, "v5", "ja", "layout/bills/info"),
            "/v5/jp/ja/mobile/layout/bills/info"
        );
        assert_eq!(
            build_path(None, "v4", "en", "telco/settings"),
            "/v4/jp/en/mobile/telco/settings"
        );
    }

    #[test]
    fn rejects_host_hijack_and_traversal() {
        assert!(build_validated_path(Some("https://evil.invalid"), "v4", "ja", "a").is_err());
        assert!(build_validated_path(None, "v4@evil.invalid", "ja", "a").is_err());
        assert!(build_validated_path(None, "v4", "ja/../../x", "a").is_err());
        assert!(build_validated_path(None, "v4", "ja", "../secret").is_err());
        assert!(build_validated_path(None, "v4", "ja", "a\r\nb").is_err());

        assert!(validate_raw_path("//evil.invalid/x").is_err());
        assert!(validate_raw_path("https://evil.invalid/x").is_err());
        assert!(validate_raw_path("/a/../b").is_err());
        assert!(validate_raw_path("/a@evil.invalid").is_err());
        assert_eq!(
            validate_raw_path("api/v1/quilt/page/x?a=1").unwrap(),
            "/api/v1/quilt/page/x?a=1"
        );
    }
}
