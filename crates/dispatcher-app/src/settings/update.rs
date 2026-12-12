//! "Check for updates" (Settings > General): only when the user clicks it.
//! The app makes no update check on its own (privacy).
//!
//! The request is an inline `request.send` (ARCHITECTURE.md §4), so it goes
//! through the app's own HTTP stack and the registry like any send, then
//! `response.get` reads the body: GitHub's latest-release JSON.

use std::cmp::Ordering;

use serde::Deserialize;
use serde_json::{Value, json};

/// GitHub's latest release of Dispatcher.
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/keanuharrell/dispatcher/releases/latest";

/// The releases page, for the "Download" link when no DMG is attached.
pub const RELEASES_PAGE: &str = "https://github.com/keanuharrell/dispatcher/releases";

/// How a Homebrew install updates.
pub const BREW_UPGRADE: &str = "brew upgrade --cask dispatcher";

/// The `request.send` input for the check.
pub fn send_input() -> Value {
    json!({
        "request": {
            "name": "Check for updates",
            "url": LATEST_RELEASE_URL,
            "headers": [
                { "name": "Accept", "value": "application/vnd.github+json" },
                { "name": "User-Agent", "value": concat!("dispatcher-app/", env!("CARGO_PKG_VERSION")) },
            ],
        }
    })
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// The latest release, as the check reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Without the leading `v`.
    pub version: String,
    /// The release page.
    pub page: String,
    /// The macOS disk image, when attached.
    pub dmg: Option<String>,
}

/// Parses GitHub's latest-release JSON.
pub fn parse_release(body: &str) -> Result<Release, String> {
    let release: GithubRelease =
        serde_json::from_str(body).map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
    let version = release.tag_name.trim_start_matches('v').to_owned();
    let dmg = release
        .assets
        .into_iter()
        .find(|a| a.name.ends_with(".dmg"))
        .map(|a| a.browser_download_url);
    Ok(Release {
        version,
        page: release.html_url.unwrap_or_else(|| RELEASES_PAGE.to_owned()),
        dmg,
    })
}

/// What the check found, compared with `current`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    UpToDate,
    Available(Release),
    /// The running build is newer than the latest release (a dev build).
    Ahead,
}

pub fn verdict(current: &str, latest: Release) -> Verdict {
    match dispatcher_protocol::build_info::compare_versions(&latest.version, current) {
        Some(Ordering::Greater) => Verdict::Available(latest),
        Some(Ordering::Less) => Verdict::Ahead,
        _ => Verdict::UpToDate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"{
        "tag_name": "v0.2.0",
        "html_url": "https://github.com/keanuharrell/dispatcher/releases/tag/v0.2.0",
        "assets": [
            {"name": "dispatch-0.2.0-aarch64-apple-darwin.tar.gz", "browser_download_url": "https://x/tar"},
            {"name": "Dispatcher-0.2.0.dmg", "browser_download_url": "https://x/dmg"}
        ]
    }"#;

    #[test]
    fn finds_the_version_and_dmg() {
        let release = parse_release(BODY).unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.dmg.as_deref(), Some("https://x/dmg"));
        assert!(parse_release("{}").is_err());
    }

    #[test]
    fn compares_versions() {
        let release = parse_release(BODY).unwrap();
        assert_eq!(
            verdict("0.1.0", release.clone()),
            Verdict::Available(release.clone())
        );
        assert_eq!(verdict("0.2.0", release.clone()), Verdict::UpToDate);
        assert_eq!(verdict("0.3.0", release), Verdict::Ahead);
    }

    #[test]
    fn the_check_is_an_inline_get() {
        let input = send_input();
        assert_eq!(input["request"]["url"], LATEST_RELEASE_URL);
        assert!(input.get("workspace").is_none(), "outside any workspace");
    }
}
