//! The native-messaging host as actions (ARCHITECTURE.md §8c, "Install"):
//! `browser.host.status`, `browser.host.install` and
//! `browser.host.uninstall`, so the app's Settings window, agents' readers
//! and the CLI share one implementation of what `dispatch browser install`
//! does.
//!
//! Installing needs the `dispatch` executable the wrapper script runs and
//! the daemon socket it relays to. The process that registers the module
//! knows them ([`NativeHostSetup`]): the daemon (its own executable), the
//! app's embedded host (the bundled `dispatch`), the CLI. Without an
//! executable, install is `unsupported`; status works anyway.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::bridge::BrowserBridge;
use crate::install::{self, Browser, InstallOptions, Os, default_wrapper_path};
use crate::wire::{
    DEV_EXTENSION_ID, STORE_EXTENSION_ID, builtin_extension_ids, extension_origin, is_extension_id,
};

/// Where the native host goes and what it runs. Installed as a service by
/// [`crate::register`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeHostSetup {
    /// The user's home directory (browsers' manifest directories are under it).
    pub home: Option<PathBuf>,
    /// `None` on platforms without per-user manifest directories (Windows).
    pub os: Option<Os>,
    /// The wrapper script, `<data dir>/dispatcher/browser/native-host`.
    pub wrapper: Option<PathBuf>,
    /// The `dispatch` executable the wrapper runs; `None`: install is
    /// unsupported in this process.
    pub dispatch_exe: Option<PathBuf>,
    /// The daemon socket the native host relays to.
    pub daemon_socket: Option<PathBuf>,
}

impl NativeHostSetup {
    /// This user's directories, with nothing to install.
    pub fn detect() -> Self {
        Self {
            home: dirs::home_dir(),
            os: Os::current(),
            wrapper: default_wrapper_path(),
            dispatch_exe: None,
            daemon_socket: None,
        }
    }

    /// [`detect`](Self::detect), able to install a wrapper that runs
    /// `dispatch_exe --socket daemon_socket browser native-host`.
    pub fn with_exe(dispatch_exe: PathBuf, daemon_socket: PathBuf) -> Self {
        Self {
            dispatch_exe: Some(dispatch_exe),
            daemon_socket: Some(daemon_socket),
            ..Self::detect()
        }
    }
}

fn setup(cx: &ActionContext) -> Result<NativeHostSetup, ActionError> {
    Ok((*cx.service::<Arc<NativeHostSetup>>()?).as_ref().clone())
}

/// The extension ids the user trusted in `browser.toml`
/// (`dispatch browser install --extension-id`); none without a bridge.
fn trusted_ids(cx: &ActionContext) -> Vec<String> {
    cx.service::<Arc<BrowserBridge>>()
        .map(|bridge| bridge.config().get().extension_ids)
        .unwrap_or_default()
}

/// Every extension id a manifest must allow: the built-in ones (development
/// and Chrome Web Store), then `trusted`, each once.
fn expected_ids(trusted: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let all = builtin_extension_ids()
        .map(str::to_owned)
        .chain(trusted.iter().map(|id| id.trim().to_owned()));
    for id in all {
        if is_extension_id(&id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Home and OS, or `unsupported`.
fn platform(setup: &NativeHostSetup) -> Result<(PathBuf, Os, PathBuf), ActionError> {
    let os = setup.os.ok_or_else(|| {
        ActionError::unsupported(
            "the browser bridge supports macOS and Linux for now (Windows is planned)",
        )
    })?;
    let home = setup
        .home
        .clone()
        .ok_or_else(|| ActionError::unsupported("no home directory"))?;
    let wrapper = setup
        .wrapper
        .clone()
        .ok_or_else(|| ActionError::unsupported("no data directory for the native host"))?;
    Ok((home, os, wrapper))
}

fn parse_browsers(names: &[String]) -> Result<Vec<Browser>, ActionError> {
    names
        .iter()
        .map(|name| {
            Browser::parse(name).ok_or_else(|| {
                ActionError::invalid_input(format!(
                    "unknown browser {name:?}: expected chrome, chromium, brave or edge"
                ))
            })
        })
        .collect()
}

/// The display name of a browser.
fn label(browser: Browser) -> &'static str {
    match browser {
        Browser::Chrome => "Chrome",
        Browser::Chromium => "Chromium",
        Browser::Brave => "Brave",
        Browser::Edge => "Edge",
    }
}

/// Why a native host must not point at `exe`: a copy that goes away, such
/// as the app run straight from its disk image (`/Volumes/...`) or a
/// translocated copy macOS made of an app still in Downloads.
pub fn install_problem(exe: &Path) -> Option<String> {
    let text = exe.to_string_lossy();
    if text.starts_with("/Volumes/") {
        Some(format!(
            "{} is on a disk image that will be ejected; move Dispatcher to Applications, open it from there, then install",
            exe.display()
        ))
    } else if text.contains("/AppTranslocation/") {
        Some(
            "macOS is running a temporary copy of Dispatcher (App Translocation); move it to Applications, open it from there, then install"
                .to_owned(),
        )
    } else {
        None
    }
}

/// Undoes the single quoting `install::plan` writes (`'a'\''b'`).
fn shell_unquote(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(r"\'") {
            out.push('\'');
            rest = after;
            continue;
        }
        let inner = rest.strip_prefix('\'')?;
        let end = inner.find('\'')?;
        out.push_str(&inner[..end]);
        rest = &inner[end + 1..];
    }
    Some(out)
}

/// The executable and socket a wrapper script runs, from its `exec` line.
pub fn wrapper_target(script: &str) -> Option<(PathBuf, PathBuf)> {
    let line = script
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("exec "))?;
    let (exe, rest) = line.split_once(" --socket ")?;
    let (socket, _) = rest.split_once(" browser native-host")?;
    Some((
        PathBuf::from(shell_unquote(exe)?),
        PathBuf::from(shell_unquote(socket)?),
    ))
}

// --- browser.host.status ----------------------------------------------------

/// One browser's host manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostBrowser {
    /// `chrome`, `chromium`, `brave` or `edge`.
    pub browser: String,
    /// `Chrome`, `Chromium`, `Brave`, `Edge`.
    pub label: String,
    /// The browser's profile directory exists (it looks installed).
    pub detected: bool,
    /// Where the manifest goes.
    pub manifest_path: String,
    /// A Dispatcher manifest is there.
    pub installed: bool,
    /// The manifest is there but broken (unreadable, pointing at a missing
    /// wrapper or executable, or not allowing every trusted extension id):
    /// install again to repair it.
    pub needs_repair: bool,
    /// What is wrong, when `needs_repair`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Output of `browser.host.status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostStatusOutput {
    /// This platform has per-user manifest directories (macOS, Linux).
    pub supported: bool,
    /// This process can install the host (it knows the `dispatch` executable).
    pub can_install: bool,
    /// The wrapper script.
    pub wrapper_path: Option<String>,
    pub wrapper_installed: bool,
    /// The executable the installed wrapper runs.
    pub wrapper_exe: Option<String>,
    /// The daemon socket the installed wrapper relays to.
    pub wrapper_socket: Option<String>,
    /// The executable an install from here would use.
    pub dispatch_exe: Option<String>,
    /// Why installing from here is refused (the app runs from its disk
    /// image or a translocated copy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_problem: Option<String>,
    /// The Chrome Web Store extension's id (always allowed).
    pub extension_id: String,
    /// Every id the manifests must allow: the development and store ids,
    /// then those trusted in `browser.toml`.
    pub extension_ids: Vec<String>,
    pub browsers: Vec<HostBrowser>,
}

/// No input.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostStatusInput {}

fn browser_status(
    browser: Browser,
    home: &Path,
    os: Os,
    wrapper: &Path,
    wrapper_problem: Option<&str>,
    expected_ids: &[String],
) -> HostBrowser {
    let manifest = browser.manifest_path(home, os);
    let installed = manifest.is_file();
    let problem = if installed {
        match fs::read_to_string(&manifest)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        {
            None => Some("the manifest is not valid JSON".to_owned()),
            Some(doc) => match doc["path"].as_str() {
                Some(path) if Path::new(path) == wrapper => wrapper_problem
                    .map(str::to_owned)
                    .or_else(|| missing_origins(&doc, expected_ids)),
                Some(path) => Some(format!("the manifest points at {path}")),
                None => Some("the manifest has no path".to_owned()),
            },
        }
    } else {
        None
    };
    HostBrowser {
        browser: browser.name().to_owned(),
        label: label(browser).to_owned(),
        detected: browser.profile_dir(home, os).is_dir(),
        manifest_path: manifest.display().to_string(),
        installed,
        needs_repair: problem.is_some(),
        problem,
    }
}

/// What a manifest's `allowed_origins` lacks of `expected_ids`, if anything
/// (a host installed before the store id was known lacks the store's).
fn missing_origins(doc: &serde_json::Value, expected_ids: &[String]) -> Option<String> {
    let allowed: Vec<&str> = doc["allowed_origins"]
        .as_array()
        .map(|a| a.iter().filter_map(|o| o.as_str()).collect())
        .unwrap_or_default();
    let missing: Vec<&str> = expected_ids
        .iter()
        .filter(|id| !allowed.contains(&extension_origin(id).as_str()))
        .map(String::as_str)
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "the manifest doesn't allow extension {}",
            missing.join(", ")
        )
    })
}

/// The status of every browser's manifest and of the wrapper. `trusted`:
/// the extra extension ids from `browser.toml`, which manifests must allow
/// too.
pub fn host_status(setup: &NativeHostSetup, trusted: &[String]) -> HostStatusOutput {
    let dispatch_exe = setup.dispatch_exe.as_ref().map(|p| p.display().to_string());
    let extension_id = STORE_EXTENSION_ID.unwrap_or(DEV_EXTENSION_ID).to_owned();
    let extension_ids = expected_ids(trusted);
    let Ok((home, os, wrapper)) = platform(setup) else {
        return HostStatusOutput {
            supported: false,
            can_install: false,
            wrapper_path: None,
            wrapper_installed: false,
            wrapper_exe: None,
            wrapper_socket: None,
            dispatch_exe,
            install_problem: None,
            extension_id,
            extension_ids,
            browsers: Vec::new(),
        };
    };
    let script = fs::read_to_string(&wrapper).ok();
    let target = script.as_deref().and_then(wrapper_target);
    let wrapper_problem = match (&script, &target) {
        (None, _) => Some("the native-host script is missing".to_owned()),
        (Some(_), None) => Some("the native-host script is not Dispatcher's".to_owned()),
        (Some(_), Some((exe, _))) if !exe.is_file() => {
            Some(format!("{} no longer exists", exe.display()))
        }
        _ => None,
    };
    let install_problem = setup.dispatch_exe.as_deref().and_then(install_problem);
    HostStatusOutput {
        supported: true,
        can_install: setup.dispatch_exe.is_some()
            && setup.daemon_socket.is_some()
            && install_problem.is_none(),
        install_problem,
        wrapper_path: Some(wrapper.display().to_string()),
        wrapper_installed: script.is_some(),
        wrapper_exe: target.as_ref().map(|(exe, _)| exe.display().to_string()),
        wrapper_socket: target.as_ref().map(|(_, s)| s.display().to_string()),
        dispatch_exe,
        browsers: Browser::ALL
            .into_iter()
            .map(|b| {
                browser_status(
                    b,
                    &home,
                    os,
                    &wrapper,
                    wrapper_problem.as_deref(),
                    &extension_ids,
                )
            })
            .collect(),
        extension_id,
        extension_ids,
    }
}

/// `browser.host.status`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostStatus;

impl Action for HostStatus {
    const ID: &'static str = "browser.host.status";
    const TITLE: &'static str = "Browser: Native Host Status";
    const DESCRIPTION: &'static str = "Whether the native-messaging host the Dispatcher extension needs is installed, per browser (Chrome, Chromium, Brave, Edge), and whether an installed one needs repair.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = HostStatusInput;
    type Output = HostStatusOutput;

    fn run(
        &self,
        cx: ActionContext,
        _: HostStatusInput,
    ) -> BoxFuture<'static, Result<HostStatusOutput, ActionError>> {
        async move { Ok(host_status(&setup(&cx)?, &trusted_ids(&cx))) }.boxed()
    }
}

// --- browser.host.install / uninstall ----------------------------------------

/// Input of `browser.host.install` and `browser.host.uninstall`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostBrowsersInput {
    /// `chrome`, `chromium`, `brave` or `edge`. Install default: every
    /// browser that looks installed, else Chrome. Uninstall default: all.
    #[serde(default)]
    pub browsers: Vec<String>,
}

/// Output of `browser.host.install`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostInstallOutput {
    pub wrapper_path: String,
    /// The browsers a manifest was written for.
    pub browsers: Vec<String>,
    pub manifests: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub status: HostStatusOutput,
}

/// `browser.host.install`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostInstall;

impl Action for HostInstall {
    const ID: &'static str = "browser.host.install";
    const TITLE: &'static str = "Browser: Install Native Host";
    const DESCRIPTION: &'static str = "Installs (or repairs) the native-messaging host for the Dispatcher extension: a wrapper script and a manifest per browser, like `dispatch browser install`. Extension ids trusted in browser.toml stay allowed. Only the user may run it.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = HostBrowsersInput;
    type Output = HostInstallOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: HostBrowsersInput,
    ) -> BoxFuture<'static, Result<HostInstallOutput, ActionError>> {
        async move {
            let setup = setup(&cx)?;
            let (home, os, wrapper) = platform(&setup)?;
            let browsers = parse_browsers(&input.browsers)?;
            let (Some(dispatch_exe), Some(daemon_socket)) =
                (setup.dispatch_exe.clone(), setup.daemon_socket.clone())
            else {
                return Err(ActionError::unsupported(
                    "this process doesn't know the dispatch executable; run `dispatch browser install`",
                ));
            };
            if let Some(problem) = install_problem(&dispatch_exe) {
                return Err(ActionError::failed(problem)
                    .with_details(serde_json::json!({ "kind": "unstable_executable" })));
            }
            // Keep ids the user trusted (`dispatch browser install --extension-id`).
            let trusted = trusted_ids(&cx);
            let options = InstallOptions {
                home,
                os,
                browsers,
                extension_ids: trusted.clone(),
                dispatch_exe,
                daemon_socket,
                wrapper,
            };
            let plan = install::plan(&options).map_err(|e| ActionError::failed(e.to_string()))?;
            let written = plan.clone();
            tokio::task::spawn_blocking(move || install::install(&written))
                .await
                .map_err(|e| ActionError::internal(e.to_string()))?
                .map_err(|e| ActionError::failed(e.to_string()))?;
            Ok(HostInstallOutput {
                wrapper_path: plan.wrapper.display().to_string(),
                browsers: plan
                    .manifests
                    .iter()
                    .map(|(b, _)| b.name().to_owned())
                    .collect(),
                manifests: plan
                    .manifests
                    .iter()
                    .map(|(_, p)| p.display().to_string())
                    .collect(),
                allowed_origins: plan.allowed_origins,
                status: host_status(&setup, &trusted),
            })
        }
        .boxed()
    }
}

/// Output of `browser.host.uninstall`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostUninstallOutput {
    /// The files removed.
    pub removed: Vec<String>,
    pub status: HostStatusOutput,
}

/// `browser.host.uninstall`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostUninstall;

impl Action for HostUninstall {
    const ID: &'static str = "browser.host.uninstall";
    const TITLE: &'static str = "Browser: Uninstall Native Host";
    const DESCRIPTION: &'static str = "Removes the native-messaging host manifests of the given browsers (all by default). The wrapper script is removed only once no browser's manifest is left. Only the user may run it.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = HostBrowsersInput;
    type Output = HostUninstallOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: HostBrowsersInput,
    ) -> BoxFuture<'static, Result<HostUninstallOutput, ActionError>> {
        async move {
            let setup = setup(&cx)?;
            let (home, os, wrapper) = platform(&setup)?;
            let browsers = parse_browsers(&input.browsers)?;
            let removed = tokio::task::spawn_blocking(move || {
                uninstall_keeping_shared(&home, os, &browsers, &wrapper)
            })
            .await
            .map_err(|e| ActionError::internal(e.to_string()))?
            .map_err(|e| ActionError::failed(e.to_string()))?;
            Ok(HostUninstallOutput {
                removed: removed.iter().map(|p| p.display().to_string()).collect(),
                status: host_status(&setup, &trusted_ids(&cx)),
            })
        }
        .boxed()
    }
}

/// Removes the manifests of `browsers` (all when empty), and the wrapper
/// only when no other browser's manifest still uses it.
fn uninstall_keeping_shared(
    home: &Path,
    os: Os,
    browsers: &[Browser],
    wrapper: &Path,
) -> Result<Vec<PathBuf>, install::InstallError> {
    let targets: &[Browser] = if browsers.is_empty() {
        &Browser::ALL
    } else {
        browsers
    };
    let others_left = Browser::ALL
        .into_iter()
        .filter(|b| !targets.contains(b))
        .any(|b| b.manifest_path(home, os).is_file());
    let mut removed = Vec::new();
    let paths = targets
        .iter()
        .map(|b| b.manifest_path(home, os))
        .chain((!others_left).then(|| wrapper.to_owned()));
    for path in paths {
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(install::InstallError::Io { path, source }),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn setup(dir: &Path, exe: Option<PathBuf>) -> NativeHostSetup {
        NativeHostSetup {
            home: Some(dir.join("home")),
            os: Some(Os::MacOs),
            wrapper: Some(dir.join("data/native-host")),
            dispatch_exe: exe,
            daemon_socket: Some(dir.join("daemon.sock")),
        }
    }

    #[test]
    fn unquotes_what_plan_writes() {
        let script = "#!/bin/sh\nexec '/opt/it'\\''s here/dispatch' --socket '/run/d.sock' browser native-host \"$@\"\n";
        let (exe, socket) = wrapper_target(script).unwrap();
        assert_eq!(exe, Path::new("/opt/it's here/dispatch"));
        assert_eq!(socket, Path::new("/run/d.sock"));
        assert_eq!(wrapper_target("#!/bin/sh\necho hi\n"), None);
    }

    #[test]
    fn status_reports_missing_and_repairs() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("dispatch");
        fs::write(&exe, "").unwrap();
        let setup = setup(dir.path(), Some(exe.clone()));
        let home = setup.home.clone().unwrap();
        fs::create_dir_all(Browser::Brave.profile_dir(&home, Os::MacOs)).unwrap();

        let status = host_status(&setup, &[]);
        assert!(status.supported && status.can_install && !status.wrapper_installed);
        let brave = status
            .browsers
            .iter()
            .find(|b| b.browser == "brave")
            .unwrap();
        assert!(brave.detected && !brave.installed && !brave.needs_repair);

        let plan = install::plan(&InstallOptions {
            home: home.clone(),
            os: Os::MacOs,
            browsers: vec![Browser::Brave],
            extension_ids: Vec::new(),
            dispatch_exe: exe.clone(),
            daemon_socket: setup.daemon_socket.clone().unwrap(),
            wrapper: setup.wrapper.clone().unwrap(),
        })
        .unwrap();
        install::install(&plan).unwrap();
        let status = host_status(&setup, &[]);
        let brave = status
            .browsers
            .iter()
            .find(|b| b.browser == "brave")
            .unwrap();
        assert!(brave.installed && !brave.needs_repair, "{brave:?}");
        assert_eq!(status.wrapper_exe.as_deref(), exe.to_str());
        assert_eq!(
            status.extension_ids,
            [DEV_EXTENSION_ID, "cjggagjjhddnbcmflnhbbcfefbmchclf"]
        );

        // A manifest from before the store id was known: repair.
        let manifest = Browser::Brave.manifest_path(&home, Os::MacOs);
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        doc["allowed_origins"] = serde_json::json!([extension_origin(DEV_EXTENSION_ID)]);
        fs::write(&manifest, doc.to_string()).unwrap();
        let brave = host_status(&setup, &[])
            .browsers
            .into_iter()
            .find(|b| b.browser == "brave")
            .unwrap();
        assert!(brave.needs_repair, "{brave:?}");
        assert!(
            brave
                .problem
                .as_deref()
                .unwrap()
                .contains("cjggagjjhddnbcmflnhbbcfefbmchclf")
        );
        // An id trusted in browser.toml the manifest lacks: repair too.
        let extra = "abcdefghijklmnopabcdefghijklmnop".to_owned();
        install::install(&plan).unwrap();
        let status = host_status(&setup, std::slice::from_ref(&extra));
        let brave = status
            .browsers
            .iter()
            .find(|b| b.browser == "brave")
            .unwrap();
        assert!(brave.needs_repair && brave.problem.as_deref().unwrap().contains(&extra));
        assert_eq!(status.extension_ids.last(), Some(&extra));
        assert!(
            !host_status(&setup, &[])
                .browsers
                .iter()
                .any(|b| b.needs_repair)
        );

        // The executable went away (an uninstalled build): repair.
        fs::remove_file(&exe).unwrap();
        let status = host_status(&setup, &[]);
        let brave = status
            .browsers
            .iter()
            .find(|b| b.browser == "brave")
            .unwrap();
        assert!(brave.needs_repair);
        assert!(
            brave
                .problem
                .as_deref()
                .unwrap()
                .contains("no longer exists")
        );
    }

    #[test]
    fn refuses_disk_images_and_translocated_apps() {
        assert!(
            install_problem(Path::new(
                "/Volumes/Dispatcher/Dispatcher.app/Contents/MacOS/dispatch"
            ))
            .is_some()
        );
        assert!(
            install_problem(Path::new(
                "/private/var/folders/x/T/AppTranslocation/ABC/d/Dispatcher.app/Contents/MacOS/dispatch"
            ))
            .is_some()
        );
        assert_eq!(
            install_problem(Path::new(
                "/Applications/Dispatcher.app/Contents/MacOS/dispatch"
            )),
            None
        );
        let dir = tempfile::tempdir().unwrap();
        let mut s = setup(dir.path(), Some(PathBuf::from("/Volumes/D/dispatch")));
        let status = host_status(&s, &[]);
        assert!(!status.can_install && status.install_problem.is_some());
        s.dispatch_exe = None;
        assert!(host_status(&s, &[]).install_problem.is_none());
    }

    #[test]
    fn unsupported_platform() {
        let status = host_status(&NativeHostSetup::default(), &[]);
        assert!(!status.supported && !status.can_install && status.browsers.is_empty());
    }

    #[test]
    fn uninstalling_one_browser_keeps_the_shared_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let setup = setup(dir.path(), Some(PathBuf::from("/bin/sh")));
        let home = setup.home.clone().unwrap();
        let wrapper = setup.wrapper.clone().unwrap();
        let plan = install::plan(&InstallOptions {
            home: home.clone(),
            os: Os::MacOs,
            browsers: vec![Browser::Chrome, Browser::Edge],
            extension_ids: Vec::new(),
            dispatch_exe: PathBuf::from("/bin/sh"),
            daemon_socket: dir.path().join("daemon.sock"),
            wrapper: wrapper.clone(),
        })
        .unwrap();
        install::install(&plan).unwrap();
        let removed =
            uninstall_keeping_shared(&home, Os::MacOs, &[Browser::Edge], &wrapper).unwrap();
        assert_eq!(removed, [Browser::Edge.manifest_path(&home, Os::MacOs)]);
        assert!(wrapper.is_file());
        let removed = uninstall_keeping_shared(&home, Os::MacOs, &[], &wrapper).unwrap();
        assert!(removed.contains(&wrapper));
        assert!(!wrapper.exists());
    }
}
