use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const GITHUB_API_URL: &str = "https://api.github.com/repos/sharat/cluster-cli/releases/latest";
const REPO_URL: &str = "https://github.com/sharat/cluster-cli";
const INSTALL_METHOD_FILE: &str = "install_method";

/// Cap on how long any upgrade subprocess may run before it is killed. Generous
/// because `cargo install` compiles from source, but bounded so a wedged
/// `brew`/`curl` can't hang the process forever.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(900);

const BUNDLED_INSTALL_SCRIPT: &[u8] = include_bytes!("../install.sh");

/// Run a subprocess to completion under `UPGRADE_TIMEOUT`, surfacing stderr on
/// failure. `kill_on_drop` means a timeout actually terminates the child rather
/// than leaking it, since dropping the future drops the `Child`.
async fn run_checked(label: &str, mut cmd: Command) -> Result<()> {
    cmd.kill_on_drop(true);

    let output = tokio::time::timeout(UPGRADE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            anyhow!("{label} timed out after {}s and was terminated", UPGRADE_TIMEOUT.as_secs())
        })?
        .map_err(|e| anyhow!("Failed to run {label}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("{label} failed: {}", stderr.trim()));
    }

    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InstallMethod {
    Curl,
    Homebrew,
    Cargo,
    Unknown,
}

impl InstallMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallMethod::Curl => "curl",
            InstallMethod::Homebrew => "homebrew",
            InstallMethod::Cargo => "cargo",
            InstallMethod::Unknown => "unknown",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "curl" => Some(InstallMethod::Curl),
            "homebrew" => Some(InstallMethod::Homebrew),
            "cargo" => Some(InstallMethod::Cargo),
            "unknown" => Some(InstallMethod::Unknown),
            // Anything else is a corrupt/stale file. Return None so the caller
            // falls back to path-based detection instead of silently pinning
            // the method to Unknown.
            _ => None,
        }
    }
}

/// Stage an install script in the user-owned config directory without ever
/// following an existing path. `create_new` rejects a pre-existing symlink,
/// preventing a local path redirection from clobbering an arbitrary file.
fn stage_install_script(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

/// Pick the install channel for the binary at `exe` (symlinks resolved).
///
/// Evidence about this particular binary (a Homebrew Cellar path, a Cargo
/// install record) beats the stored method, which is one file shared by every
/// copy on the machine. Only a stored `curl` is honoured: it marks custom
/// `--install-dir` installs that the path can't identify.
fn detect_method(
    exe: Option<&Path>,
    stored: Option<InstallMethod>,
    cargo_home: Option<&Path>,
    cargo_tracked: bool,
) -> InstallMethod {
    let path = exe.map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();

    if path.contains("/Cellar/") {
        InstallMethod::Homebrew
    } else if cargo_tracked {
        InstallMethod::Cargo
    } else if stored == Some(InstallMethod::Curl) {
        InstallMethod::Curl
    } else if path.contains("/.cargo/bin/")
        || path.contains("/cargo/bin/")
        || cargo_home.is_some_and(|home| exe.and_then(Path::parent) == Some(&home.join("bin")))
    {
        InstallMethod::Cargo
    } else if path.contains("/.local/bin/") || path.contains("/usr/local/bin/") {
        InstallMethod::Curl
    } else {
        InstallMethod::Unknown
    }
}

/// The Cargo install root that owns `exe`, if its `.crates.toml` lists
/// cluster-cli. This covers `cargo install`, `--git`, `--path` and `--root`.
fn tracked_cargo_root(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent().filter(|dir| dir.file_name().is_some_and(|name| name == "bin"))?;
    let root = bin.parent()?;
    let record = std::fs::read_to_string(root.join(".crates.toml")).ok()?;
    let file_name = format!("\"{}\"", exe.file_name()?.to_str()?);
    record
        .lines()
        .any(|line| line.starts_with("\"cluster-cli ") && line.contains(&file_name))
        .then(|| root.to_path_buf())
}

/// The running binary with symlinks resolved, so that e.g.
/// `/opt/homebrew/bin/cluster` is seen as the Cellar file it points to.
fn resolve_exe(exe: PathBuf) -> PathBuf {
    // Windows canonical paths are `\\?\` prefixed, which bash and cargo reject.
    if cfg!(windows) { exe } else { exe.canonicalize().unwrap_or(exe) }
}

/// What `--upgrade` will do for this binary.
#[derive(Debug, PartialEq)]
enum UpgradePlan {
    Homebrew,
    Cargo {
        args: Vec<String>,
    },
    InstallScript {
        install_dir: PathBuf,
    },
    /// Not managed by any known installer, so nothing is modified.
    Manual,
}

impl UpgradePlan {
    fn describe(&self) -> String {
        match self {
            UpgradePlan::Homebrew => "brew upgrade cluster-cli".to_string(),
            UpgradePlan::Cargo { args } => format!("cargo {}", args.join(" ")),
            UpgradePlan::InstallScript { install_dir } => {
                format!("bundled install.sh into {}", install_dir.display())
            }
            UpgradePlan::Manual => "manual (nothing is changed automatically)".to_string(),
        }
    }
}

/// Whether `brew list --versions` output includes the `latest` release.
fn brew_has_version(listing: &str, latest: &str) -> bool {
    let latest = latest.trim_start_matches('v');
    // Homebrew appends `_N` to a rebuilt formula revision.
    listing.split_whitespace().any(|v| v.split('_').next() == Some(latest))
}

pub struct Updater {
    current_version: String,
    install_method: InstallMethod,
    exe: Option<PathBuf>,
    cargo_root: Option<PathBuf>,
}

impl Updater {
    pub fn new(current_version: &str) -> Self {
        let exe = std::env::current_exe().ok().map(resolve_exe);
        let cargo_root = exe.as_deref().and_then(tracked_cargo_root);
        let cargo_home = std::env::var_os("CARGO_HOME").map(|home| resolve_exe(home.into()));
        let install_method = detect_method(
            exe.as_deref(),
            Self::get_stored_install_method(),
            cargo_home.as_deref(),
            cargo_root.is_some(),
        );
        Self { current_version: current_version.to_string(), install_method, exe, cargo_root }
    }

    fn get_stored_install_method() -> Option<InstallMethod> {
        let path = Self::install_method_file_path();
        if let Ok(content) = std::fs::read_to_string(&path) {
            return InstallMethod::from_str(content.trim());
        }
        None
    }

    fn install_method_file_path() -> PathBuf {
        crate::config::Config::dir_path().join(INSTALL_METHOD_FILE)
    }

    fn upgrade_plan(&self, tag: &str) -> UpgradePlan {
        match self.install_method {
            InstallMethod::Homebrew => UpgradePlan::Homebrew,
            // The crate isn't on crates.io, so build the release tag from git.
            InstallMethod::Cargo => {
                let mut args: Vec<String> =
                    ["install", "--git", REPO_URL, "--tag", tag, "--locked"]
                        .map(String::from)
                        .to_vec();
                if let Some(root) = &self.cargo_root {
                    args.extend(["--root".to_string(), root.display().to_string()]);
                }
                args.push("cluster-cli".to_string());
                UpgradePlan::Cargo { args }
            }
            // The script always writes `cluster`, so a renamed copy would be
            // left behind at the old version.
            InstallMethod::Curl => self
                .exe
                .as_deref()
                .filter(|exe| exe.file_stem().is_some_and(|name| name == "cluster"))
                .and_then(Path::parent)
                .map_or(UpgradePlan::Manual, |dir| UpgradePlan::InstallScript {
                    install_dir: dir.to_path_buf(),
                }),
            InstallMethod::Unknown => UpgradePlan::Manual,
        }
    }

    fn manual_instructions(&self, tag: &str) -> String {
        let exe = self
            .exe
            .as_ref()
            .map_or_else(|| "an unknown location".to_string(), |path| path.display().to_string());
        format!(
            "Can't tell how the binary at {exe} was installed, so it was left unchanged.\n\
             Replace it with the {tag} download from {REPO_URL}/releases/tag/{tag},\n\
             or upgrade with the tool that installed it."
        )
    }

    /// Store the installation method for future reference
    pub fn store_install_method(method: InstallMethod) -> Result<()> {
        let config_dir = crate::config::Config::dir_path();

        std::fs::create_dir_all(&config_dir)?;

        let path = config_dir.join(INSTALL_METHOD_FILE);
        std::fs::write(&path, method.as_str())?;

        Ok(())
    }

    /// Check if an update is available
    pub async fn check_update(&self) -> Result<Option<GithubRelease>> {
        let client = reqwest::Client::builder()
            .user_agent("cluster-cli")
            .timeout(std::time::Duration::from_secs(10))
            .build()?;

        let release: GithubRelease = client
            .get(GITHUB_API_URL)
            .send()
            .await
            .context("Failed to fetch latest release")?
            .json()
            .await
            .context("Failed to parse release JSON")?;

        let latest_version = release.tag_name.trim_start_matches('v');
        let current_version = self.current_version.trim_start_matches('v');

        // Compare versions using semver
        if let (Ok(latest), Ok(current)) =
            (semver::Version::parse(latest_version), semver::Version::parse(current_version))
        {
            if latest > current {
                return Ok(Some(release));
            }
        }

        Ok(None)
    }

    /// Get update notification message for display
    pub fn get_update_notification(&self, release: &GithubRelease) -> String {
        let latest = &release.tag_name;
        let current = &self.current_version;
        let how = match self.upgrade_plan(latest) {
            UpgradePlan::Manual => "Run 'cluster --upgrade' for instructions".to_string(),
            UpgradePlan::InstallScript { .. } => "Run 'cluster --upgrade' to update".to_string(),
            plan => format!("Run 'cluster --upgrade' or '{}'", plan.describe()),
        };
        format!("Update available: {current} → {latest}. {how}")
    }

    /// Perform the upgrade to the release tagged `tag`
    pub async fn upgrade(&self, tag: &str) -> Result<()> {
        match self.upgrade_plan(tag) {
            UpgradePlan::Homebrew => self.upgrade_via_homebrew(tag).await,
            UpgradePlan::Cargo { args } => self.upgrade_via_cargo(&args).await,
            UpgradePlan::InstallScript { install_dir } => {
                self.upgrade_via_curl(&install_dir).await
            }
            UpgradePlan::Manual => Err(anyhow!(self.manual_instructions(tag))),
        }
    }

    async fn upgrade_via_homebrew(&self, tag: &str) -> Result<()> {
        println!("Upgrading cluster-cli via Homebrew...");

        let mut cmd = Command::new("brew");
        cmd.args(["upgrade", "cluster-cli"]);
        run_checked("Homebrew upgrade", cmd).await?;

        // `brew upgrade` also succeeds when the tap has nothing newer.
        let mut list = Command::new("brew");
        list.args(["list", "--versions", "cluster-cli"]).kill_on_drop(true);
        let output = tokio::time::timeout(UPGRADE_TIMEOUT, list.output())
            .await
            .context("brew list timed out")?
            .context("Failed to run brew list")?;
        if !brew_has_version(&String::from_utf8_lossy(&output.stdout), tag) {
            return Err(anyhow!(
                "Homebrew did not install {tag}; the formula may not be updated yet. \
                 Try 'brew update' and run the upgrade again later."
            ));
        }

        println!("✅ Upgrade successful!");
        Ok(())
    }

    /// Upgrade by running the install script bundled into this binary.
    ///
    /// The script itself is never downloaded: it is as trustworthy as the binary,
    /// and the upgrade doesn't depend on raw.githubusercontent.com. It fetches
    /// the latest release from github.com and verifies its checksum.
    async fn upgrade_via_curl(&self, install_dir: &Path) -> Result<()> {
        println!("Upgrading cluster-cli in {} via install script...", install_dir.display());

        // The config directory is user-owned, unlike the system temp directory.
        // `create_new` rejects a pre-created file or symlink rather than opening
        // it, so the script cannot be redirected to another path.
        let config_dir = crate::config::Config::dir_path();
        std::fs::create_dir_all(&config_dir).context("Failed to create config directory")?;
        let script_path = config_dir.join(format!("install-script-{}.sh", std::process::id()));
        stage_install_script(&script_path, BUNDLED_INSTALL_SCRIPT).with_context(|| {
            format!("Failed to securely stage install script at {}", script_path.display())
        })?;

        let mut cmd = Command::new("bash");
        // Replace the running copy, wherever it is, not the default directory.
        cmd.arg(&script_path).env("INSTALL_DIR", install_dir);
        let result = run_checked("Install script", cmd).await;
        let _ = std::fs::remove_file(&script_path);
        result?;

        println!("✅ Upgrade successful!");
        println!("The new version will be available when you next run cluster.");
        Ok(())
    }

    async fn upgrade_via_cargo(&self, args: &[String]) -> Result<()> {
        println!("Upgrading cluster-cli via Cargo (building from source)...");

        let mut cmd = Command::new("cargo");
        cmd.args(args);
        run_checked("Cargo install", cmd).await?;

        println!("✅ Upgrade successful!");
        Ok(())
    }

    /// Show current installation info
    pub fn show_info(&self) {
        println!("cluster-cli {}", self.current_version);
        println!("Installation method: {}", self.install_method.as_str());
        if let Some(exe) = &self.exe {
            println!("Binary: {}", exe.display());
        }
        println!("Upgrades via: {}", self.upgrade_plan("<latest-tag>").describe());
        println!("Config directory: {}", crate::config::Config::dir_path().display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_install_method_from_str() {
        assert_eq!(InstallMethod::from_str("curl"), Some(InstallMethod::Curl));
        assert_eq!(InstallMethod::from_str("homebrew"), Some(InstallMethod::Homebrew));
        assert_eq!(InstallMethod::from_str("cargo"), Some(InstallMethod::Cargo));
        assert_eq!(InstallMethod::from_str("unknown"), Some(InstallMethod::Unknown));
    }

    #[test]
    fn install_method_from_str_rejects_unrecognized_values() {
        // A corrupt or stale file must not silently read as `Unknown` — None
        // lets the caller fall back to path-based detection.
        assert_eq!(InstallMethod::from_str(""), None);
        assert_eq!(InstallMethod::from_str("apt"), None);
        assert_eq!(InstallMethod::from_str("garbage"), None);
    }

    #[test]
    fn install_method_round_trips_through_as_str() {
        for method in [
            InstallMethod::Curl,
            InstallMethod::Homebrew,
            InstallMethod::Cargo,
            InstallMethod::Unknown,
        ] {
            assert_eq!(InstallMethod::from_str(method.as_str()), Some(method));
        }
    }

    fn updater(method: InstallMethod, exe: &str, cargo_root: Option<&str>) -> Updater {
        Updater {
            current_version: "0.4.0".to_string(),
            install_method: method,
            exe: Some(PathBuf::from(exe)),
            cargo_root: cargo_root.map(PathBuf::from),
        }
    }

    #[test]
    fn detects_the_channel_from_the_binary_path() {
        use InstallMethod::{Cargo, Curl, Homebrew, Unknown};
        for (path, expected) in [
            ("/opt/homebrew/Cellar/cluster-cli/0.4.0/bin/cluster", Homebrew),
            ("/usr/local/Cellar/cluster-cli/0.4.0/bin/cluster", Homebrew),
            ("/home/linuxbrew/.linuxbrew/Cellar/cluster-cli/0.4.0/bin/cluster", Homebrew),
            ("/home/me/.linuxbrew/Cellar/cluster-cli/0.4.0/bin/cluster", Homebrew),
            // Inside a brew prefix, but not a file Homebrew manages.
            ("/opt/homebrew/bin/cluster", Unknown),
            ("/home/me/.local/bin/cluster", Curl),
            ("/usr/local/bin/cluster", Curl),
            ("/home/me/.cargo/bin/cluster", Cargo),
            ("/opt/rust/cargo/bin/cluster", Cargo),
            (r"C:\Users\me\.cargo\bin\cluster.exe", Cargo),
            ("/srv/cargo-home/bin/cluster", Cargo),
            ("/home/me/Downloads/cluster", Unknown),
            ("/home/me/tools/bin/cluster", Unknown),
        ] {
            let detected = detect_method(
                Some(Path::new(path)),
                None,
                Some(Path::new("/srv/cargo-home")),
                false,
            );
            assert_eq!(detected, expected, "{path}");
        }
    }

    #[test]
    fn binary_evidence_beats_the_stored_method() {
        use InstallMethod::{Cargo, Curl, Homebrew, Unknown};
        for (path, stored, tracked, expected) in [
            ("/opt/homebrew/Cellar/cluster-cli/1/bin/cluster", Some(Curl), false, Homebrew),
            ("/home/me/.cargo/bin/cluster", Some(Curl), true, Cargo),
            // `install.sh --install-dir` pointed at directories the path misreads.
            ("/home/me/.cargo/bin/cluster", Some(Curl), false, Curl),
            ("/home/me/tools/cluster", Some(Curl), false, Curl),
            // Stale records from another copy are ignored.
            ("/home/me/.local/bin/cluster", Some(Homebrew), false, Curl),
            ("/home/me/.local/bin/cluster", Some(Cargo), false, Curl),
            ("/home/me/Downloads/cluster", Some(Homebrew), false, Unknown),
            ("/home/me/Downloads/cluster", Some(Unknown), false, Unknown),
        ] {
            let detected = detect_method(Some(Path::new(path)), stored, None, tracked);
            assert_eq!(detected, expected, "{path} with stored {stored:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_binary_is_detected_through_its_symlink() {
        let prefix = std::env::temp_dir().join(format!("cluster-brew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&prefix);
        std::fs::create_dir_all(prefix.join("Cellar/cluster-cli/0.4.0/bin")).unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::write(prefix.join("Cellar/cluster-cli/0.4.0/bin/cluster"), "").unwrap();
        std::os::unix::fs::symlink(
            "../Cellar/cluster-cli/0.4.0/bin/cluster",
            prefix.join("bin/cluster"),
        )
        .unwrap();

        let exe = resolve_exe(prefix.join("bin/cluster"));
        let detected = detect_method(Some(&exe), Some(InstallMethod::Curl), None, false);
        std::fs::remove_dir_all(&prefix).unwrap();

        assert_eq!(detected, InstallMethod::Homebrew);
    }

    #[test]
    fn cargo_install_record_identifies_the_install_root() {
        let root = std::env::temp_dir().join(format!("cluster-cargo-{}", std::process::id()));
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin/cluster");
        assert_eq!(tracked_cargo_root(&exe), None);

        let record = |name: &str| {
            format!(
                "[v1]\n\"{name} 0.4.0 (git+https://github.com/sharat/cluster-cli#abc)\" = [\"cluster\"]\n"
            )
        };
        std::fs::write(root.join(".crates.toml"), record("other-tool")).unwrap();
        assert_eq!(tracked_cargo_root(&exe), None);
        std::fs::write(root.join(".crates.toml"), record("cluster-cli")).unwrap();
        assert_eq!(tracked_cargo_root(&exe), Some(root.clone()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn each_channel_upgrades_through_itself() {
        use InstallMethod::{Cargo, Curl, Homebrew, Unknown};
        let plan = |method, exe, root| updater(method, exe, root).upgrade_plan("v0.5.0");
        let cargo = "cargo install --git https://github.com/sharat/cluster-cli --tag v0.5.0 --locked";

        assert_eq!(
            plan(Homebrew, "/opt/homebrew/Cellar/cluster-cli/1/bin/cluster", None),
            UpgradePlan::Homebrew
        );
        assert_eq!(
            plan(Cargo, "/home/me/.cargo/bin/cluster", None).describe(),
            format!("{cargo} cluster-cli")
        );
        assert_eq!(
            plan(Cargo, "/opt/tools/bin/cluster", Some("/opt/tools")).describe(),
            format!("{cargo} --root /opt/tools cluster-cli")
        );
        for dir in ["/home/me/.local/bin", "/usr/local/bin", "/home/me/my tools"] {
            let exe = format!("{dir}/cluster");
            assert_eq!(
                updater(Curl, &exe, None).upgrade_plan("v0.5.0"),
                UpgradePlan::InstallScript { install_dir: PathBuf::from(dir) }
            );
        }
        assert_eq!(plan(Curl, "/usr/local/bin/cluster-old", None), UpgradePlan::Manual);
        assert_eq!(plan(Unknown, "/home/me/Downloads/cluster", None), UpgradePlan::Manual);
    }

    #[tokio::test]
    async fn unknown_install_is_left_alone_with_instructions() {
        let updater = updater(InstallMethod::Unknown, "/home/me/Downloads/cluster", None);
        let message = updater.upgrade("v0.5.0").await.unwrap_err().to_string();
        assert!(message.contains("/home/me/Downloads/cluster"));
        assert!(message.contains("releases/tag/v0.5.0"));
    }

    #[test]
    fn brew_listing_must_include_the_new_release() {
        assert!(brew_has_version("cluster-cli 0.4.0 0.5.0\n", "v0.5.0"));
        assert!(brew_has_version("cluster-cli 0.5.0_1\n", "v0.5.0"));
        assert!(!brew_has_version("cluster-cli 0.1.4\n", "v0.5.0"));
    }

    #[test]
    fn bundled_installer_records_curl_source_with_installed_binary() {
        let script =
            std::str::from_utf8(BUNDLED_INSTALL_SCRIPT).expect("install script should be UTF-8");

        assert!(script.contains("\"$INSTALL_DIR/$BINARY_NAME\" --record-install-method curl"));
        assert!(!script.contains("raw.githubusercontent.com"));
    }
}
