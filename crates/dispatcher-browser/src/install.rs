//! Native-messaging host installation (ARCHITECTURE.md §8c, "Install"): a
//! wrapper script that runs `dispatch browser native-host`, and a host
//! manifest per browser that points at it.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::wire::{NATIVE_HOST_NAME, builtin_extension_ids, extension_origin, is_extension_id};

/// A Chromium-based browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Browser {
    Chrome,
    Chromium,
    Brave,
    Edge,
}

impl Browser {
    pub const ALL: [Browser; 4] = [Self::Chrome, Self::Chromium, Self::Brave, Self::Edge];

    pub fn name(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Chromium => "chromium",
            Self::Brave => "brave",
            Self::Edge => "edge",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.name() == name)
    }

    /// The browser's user data directory.
    pub fn profile_dir(self, home: &Path, os: Os) -> PathBuf {
        match os {
            Os::MacOs => {
                let base = home.join("Library").join("Application Support");
                match self {
                    Self::Chrome => base.join("Google").join("Chrome"),
                    Self::Chromium => base.join("Chromium"),
                    Self::Brave => base.join("BraveSoftware").join("Brave-Browser"),
                    Self::Edge => base.join("Microsoft Edge"),
                }
            }
            Os::Linux => {
                let base = home.join(".config");
                match self {
                    Self::Chrome => base.join("google-chrome"),
                    Self::Chromium => base.join("chromium"),
                    Self::Brave => base.join("BraveSoftware").join("Brave-Browser"),
                    Self::Edge => base.join("microsoft-edge"),
                }
            }
        }
    }

    /// Where the browser looks for per-user host manifests.
    pub fn manifest_path(self, home: &Path, os: Os) -> PathBuf {
        self.profile_dir(home, os)
            .join("NativeMessagingHosts")
            .join(format!("{NATIVE_HOST_NAME}.json"))
    }
}

impl fmt::Display for Browser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The operating systems with per-user manifest directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Linux,
}

impl Os {
    /// This OS, if supported (Windows registers hosts in the registry: later).
    pub fn current() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

/// What to install.
#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub home: PathBuf,
    pub os: Os,
    /// Browsers to install for; empty: every one whose profile directory
    /// exists, else Chrome.
    pub browsers: Vec<Browser>,
    /// Extension ids allowed besides the built-in ones
    /// ([`builtin_extension_ids`]: the development id, and the store id once
    /// known).
    pub extension_ids: Vec<String>,
    /// The `dispatch` executable.
    pub dispatch_exe: PathBuf,
    /// The daemon socket the native host should use.
    pub daemon_socket: PathBuf,
    /// Where the wrapper script goes.
    pub wrapper: PathBuf,
}

/// `<data dir>/dispatcher/browser/native-host`.
pub fn default_wrapper_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("dispatcher").join("browser").join("native-host"))
}

/// What [`plan`] decided to write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub wrapper: PathBuf,
    pub wrapper_script: String,
    pub manifest: String,
    pub manifests: Vec<(Browser, PathBuf)>,
    pub allowed_origins: Vec<String>,
}

/// Errors from planning an install.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("{0:?} is not a Chrome extension id (32 letters a-p)")]
    ExtensionId(String),
    #[error("the path {} is not valid UTF-8", .0.display())]
    Path(PathBuf),
    #[error("cannot write {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Single-quotes `s` for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The host manifest's `allowed_origins`: the built-in ids first, then the
/// extra ones (validated), without duplicates.
pub fn allowed_origins<'a>(
    builtin: impl IntoIterator<Item = &'a str>,
    extra: &[String],
) -> Result<Vec<String>, InstallError> {
    let mut ids: Vec<String> = Vec::new();
    for id in builtin {
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_owned());
        }
    }
    for id in extra {
        let id = id.trim();
        if !is_extension_id(id) {
            return Err(InstallError::ExtensionId(id.to_owned()));
        }
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_owned());
        }
    }
    Ok(ids.iter().map(|id| extension_origin(id)).collect())
}

/// Computes the files without writing them.
pub fn plan(options: &InstallOptions) -> Result<InstallPlan, InstallError> {
    let allowed_origins = allowed_origins(builtin_extension_ids(), &options.extension_ids)?;
    let utf8 = |p: &Path| {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| InstallError::Path(p.to_owned()))
    };
    let wrapper_script = format!(
        "#!/bin/sh\n\
         # Dispatcher's native-messaging host, written by `dispatch browser install`.\n\
         # Chrome starts it with the extension's origin as the first argument.\n\
         exec {} --socket {} browser native-host \"$@\"\n",
        shell_quote(&utf8(&options.dispatch_exe)?),
        shell_quote(&utf8(&options.daemon_socket)?),
    );
    let manifest = serde_json::to_string_pretty(&json!({
        "name": NATIVE_HOST_NAME,
        "description": "Dispatcher browser bridge",
        "path": utf8(&options.wrapper)?,
        "type": "stdio",
        "allowed_origins": allowed_origins,
    }))
    .map_err(|e| InstallError::Io {
        path: options.wrapper.clone(),
        source: io::Error::other(e),
    })?;
    let browsers = if options.browsers.is_empty() {
        let found: Vec<Browser> = Browser::ALL
            .into_iter()
            .filter(|b| b.profile_dir(&options.home, options.os).is_dir())
            .collect();
        if found.is_empty() {
            vec![Browser::Chrome]
        } else {
            found
        }
    } else {
        options.browsers.clone()
    };
    let manifests = browsers
        .into_iter()
        .map(|b| (b, b.manifest_path(&options.home, options.os)))
        .collect();
    Ok(InstallPlan {
        wrapper: options.wrapper.clone(),
        wrapper_script,
        manifest: format!("{manifest}\n"),
        manifests,
        allowed_origins,
    })
}

/// Writes the wrapper (mode 0755) and every manifest.
pub fn install(plan: &InstallPlan) -> Result<(), InstallError> {
    write(&plan.wrapper, &plan.wrapper_script, true)?;
    for (_, path) in &plan.manifests {
        write(path, &plan.manifest, false)?;
    }
    Ok(())
}

/// Removes the wrapper and the manifests of `browsers` (every browser when
/// empty). Returns the files that were removed.
pub fn uninstall(
    home: &Path,
    os: Os,
    browsers: &[Browser],
    wrapper: &Path,
) -> Result<Vec<PathBuf>, InstallError> {
    let browsers: &[Browser] = if browsers.is_empty() {
        &Browser::ALL
    } else {
        browsers
    };
    let mut removed = Vec::new();
    let paths = browsers
        .iter()
        .map(|b| b.manifest_path(home, os))
        .chain(std::iter::once(wrapper.to_owned()));
    for path in paths {
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(InstallError::Io { path, source }),
        }
    }
    Ok(removed)
}

fn write(path: &Path, contents: &str, executable: bool) -> Result<(), InstallError> {
    let io_err = |source| InstallError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_err)?;
    }
    fs::write(path, contents).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{DEV_EXTENSION_ID, STORE_EXTENSION_ID};

    fn options(home: &Path) -> InstallOptions {
        InstallOptions {
            home: home.to_owned(),
            os: Os::Linux,
            browsers: Vec::new(),
            extension_ids: vec!["abcdefghijklmnopabcdefghijklmnop".into()],
            dispatch_exe: PathBuf::from("/opt/it's here/dispatch"),
            daemon_socket: PathBuf::from("/run/user/1/dispatcher/daemon.sock"),
            wrapper: home.join("data").join("native-host"),
        }
    }

    #[test]
    fn plans_detected_browsers_and_quotes_paths() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".config/chromium")).unwrap();
        fs::create_dir_all(home.path().join(".config/BraveSoftware/Brave-Browser")).unwrap();
        let plan = plan(&options(home.path())).unwrap();
        let browsers: Vec<Browser> = plan.manifests.iter().map(|(b, _)| *b).collect();
        assert_eq!(browsers, [Browser::Chromium, Browser::Brave]);
        assert!(
            plan.manifests[0]
                .1
                .ends_with(".config/chromium/NativeMessagingHosts/rs.dispatche.dispatcher.json")
        );
        assert!(
            plan.wrapper_script.contains(r"exec '/opt/it'\''s here/dispatch' --socket '/run/user/1/dispatcher/daemon.sock' browser native-host"),
            "{}",
            plan.wrapper_script
        );
        let manifest: serde_json::Value = serde_json::from_str(&plan.manifest).unwrap();
        assert_eq!(manifest["name"], NATIVE_HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        let mut expected: Vec<String> = builtin_extension_ids().map(extension_origin).collect();
        expected.push("chrome-extension://abcdefghijklmnopabcdefghijklmnop/".into());
        assert_eq!(manifest["allowed_origins"], json!(expected));
        assert_eq!(
            manifest["allowed_origins"][0], "chrome-extension://iomjdcjlfinnfpgcgbhglkopkcahgiok/",
            "the development id comes first"
        );
    }

    #[test]
    fn allowed_origins_list_dev_store_and_extra_ids_once() {
        let dev = "iomjdcjlfinnfpgcgbhglkopkcahgiok";
        let store = "ponmlkjihgfedcbaponmlkjihgfedcba";
        let extra = "abcdefghijklmnopabcdefghijklmnop";
        let origins = allowed_origins(
            [dev, store],
            &[extra.into(), store.into(), format!(" {extra} ")],
        )
        .unwrap();
        assert_eq!(
            origins,
            [
                format!("chrome-extension://{dev}/"),
                format!("chrome-extension://{store}/"),
                format!("chrome-extension://{extra}/"),
            ]
        );
        assert!(matches!(
            allowed_origins([dev], &["not-an-id".into()]),
            Err(InstallError::ExtensionId(id)) if id == "not-an-id"
        ));
    }

    #[test]
    fn manifest_allows_the_store_id_once_known() {
        let home = tempfile::tempdir().unwrap();
        let mut opts = options(home.path());
        opts.extension_ids.clear();
        let plan = plan(&opts).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&plan.manifest).unwrap();
        let origins: Vec<&str> = manifest["allowed_origins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap())
            .collect();
        assert_eq!(origins[0], extension_origin(DEV_EXTENSION_ID));
        match STORE_EXTENSION_ID {
            Some(store) => assert_eq!(
                origins,
                [extension_origin(DEV_EXTENSION_ID), extension_origin(store)]
            ),
            None => assert_eq!(origins, [extension_origin(DEV_EXTENSION_ID)]),
        }
    }

    #[test]
    fn installs_and_uninstalls() {
        let home = tempfile::tempdir().unwrap();
        let mut opts = options(home.path());
        opts.os = Os::MacOs;
        opts.browsers = vec![Browser::Chrome, Browser::Edge];
        let plan = plan(&opts).unwrap();
        install(&plan).unwrap();
        let chrome = home.path().join(
            "Library/Application Support/Google/Chrome/NativeMessagingHosts/rs.dispatche.dispatcher.json",
        );
        assert!(chrome.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&plan.wrapper).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let removed = uninstall(home.path(), Os::MacOs, &[], &plan.wrapper).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(!chrome.exists());
    }

    #[test]
    fn rejects_bad_ids_and_defaults_to_chrome() {
        let home = tempfile::tempdir().unwrap();
        let mut opts = options(home.path());
        opts.extension_ids = vec!["nope".into()];
        assert!(matches!(plan(&opts), Err(InstallError::ExtensionId(_))));
        opts.extension_ids.clear();
        let plan = plan(&opts).unwrap();
        assert_eq!(plan.manifests[0].0, Browser::Chrome);
        assert_eq!(plan.allowed_origins.len(), builtin_extension_ids().count());
    }
}
