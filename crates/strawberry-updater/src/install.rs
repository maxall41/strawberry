#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tempfile::{Builder, NamedTempFile, TempDir};

use super::github::get_target_asset_suffix;

const INSTALLER_DIR_PREFIX: &str = "strawberry-auto-update";

/// Writable target representing a concrete installation that can be updated in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceableInstall {
    #[cfg(target_os = "macos")]
    MacOsAppBundle(PathBuf),
    #[cfg(target_os = "linux")]
    LinuxAppImage(PathBuf),
    #[cfg(target_os = "windows")]
    WindowsExecutable(PathBuf),
}

/// How the running Strawberry binary was installed and whether it supports in-place updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallLocation {
    Replaceable(ReplaceableInstall),
    External,
    Development,
}

/// RAII staging directory for downloading and unpacking an update artifact.
pub struct InstallerDir(TempDir);

impl InstallerDir {
    /// Create a fresh temporary directory for staging an update download.
    pub fn create() -> Result<Self> {
        let dir = Builder::new()
            .prefix(INSTALLER_DIR_PREFIX)
            .tempdir()
            .context("Failed to create temporary update directory")?;
        Ok(Self(dir))
    }

    /// Return the filesystem path to this staging directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

/// Inspect the running process path and environment to classify how Strawberry is installed.
#[must_use]
pub fn detect_install_location(app_path: Option<&Path>) -> InstallLocation {
    if cfg!(debug_assertions) {
        return InstallLocation::Development;
    }

    if get_target_asset_suffix().is_none() {
        return InstallLocation::External;
    }

    detect_platform_install_location(app_path)
}

/// Return whether the current process can create and remove files inside `directory`.
fn is_directory_writable(directory: &Path) -> bool {
    NamedTempFile::new_in(directory).is_ok()
}

/// Classify a release installation on macOS by checking bundle structure and permissions.
#[cfg(target_os = "macos")]
fn detect_platform_install_location(app_path: Option<&Path>) -> InstallLocation {
    let Some(bundle_path) = app_path else {
        return InstallLocation::Development;
    };
    if bundle_path.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return InstallLocation::Development;
    }
    if bundle_path
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation")
    {
        return InstallLocation::External;
    }
    let Some(parent) = bundle_path.parent() else {
        return InstallLocation::External;
    };
    if !is_directory_writable(parent) || !is_directory_writable(bundle_path) {
        return InstallLocation::External;
    }
    InstallLocation::Replaceable(ReplaceableInstall::MacOsAppBundle(
        bundle_path.to_path_buf(),
    ))
}

/// Classify a release installation on Linux, enabling in-place updates for writable `AppImage`s.
#[cfg(target_os = "linux")]
fn detect_platform_install_location(_app_path: Option<&Path>) -> InstallLocation {
    let Some(appimage_path) = get_running_appimage_path() else {
        return InstallLocation::External;
    };
    let Some(parent) = appimage_path.parent() else {
        return InstallLocation::External;
    };
    if !is_directory_writable(parent) {
        return InstallLocation::External;
    }
    InstallLocation::Replaceable(ReplaceableInstall::LinuxAppImage(appimage_path))
}

/// Return the `AppImage` path this process runs from, ignoring an inherited `APPIMAGE` variable.
#[cfg(target_os = "linux")]
fn get_running_appimage_path() -> Option<PathBuf> {
    let appimage = env::var_os("APPIMAGE")?;
    // Child processes inherit APPIMAGE and APPDIR, so only trust them when this executable
    // actually lives inside the AppImage's mount.
    let appdir = Path::new(&env::var_os("APPDIR")?).canonicalize().ok()?;
    let exe = env::current_exe().ok()?;
    exe.starts_with(&appdir).then(|| PathBuf::from(appimage))
}

/// Return whether `exe_path` resides in a Cargo `target[/<triple>]/release` directory.
#[cfg(target_os = "windows")]
fn is_in_cargo_target_dir(exe_path: &Path) -> bool {
    let Some(parent) = exe_path.parent() else {
        return false;
    };
    if !parent.file_name().is_some_and(|name| name == "release") {
        return false;
    }
    let Some(grandparent) = parent.parent() else {
        return false;
    };
    if grandparent.file_name().is_some_and(|name| name == "target") {
        return true;
    }
    grandparent
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "target")
}

/// Classify a release installation on Windows by checking Cargo dev builds and writability.
#[cfg(target_os = "windows")]
fn detect_platform_install_location(app_path: Option<&Path>) -> InstallLocation {
    if env::var_os("CARGO").is_some() {
        return InstallLocation::Development;
    }
    let exe_path = app_path
        .map(Path::to_path_buf)
        .or_else(|| env::current_exe().ok());
    let Some(exe_path) = exe_path else {
        return InstallLocation::Development;
    };
    if is_in_cargo_target_dir(&exe_path) {
        return InstallLocation::Development;
    }
    let Some(parent) = exe_path.parent() else {
        return InstallLocation::External;
    };
    if !is_directory_writable(parent) {
        return InstallLocation::External;
    }
    InstallLocation::Replaceable(ReplaceableInstall::WindowsExecutable(exe_path))
}

/// Fallback classification for platforms without a packaged self-update implementation.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn detect_platform_install_location(_app_path: Option<&Path>) -> InstallLocation {
    InstallLocation::External
}

/// Replace the running installation with a verified asset and return the path to launch on restart.
pub async fn install_verified_asset(
    target: &ReplaceableInstall,
    installer_dir: &InstallerDir,
    downloaded_asset: &Path,
) -> Result<PathBuf> {
    #[cfg(not(target_os = "macos"))]
    let _ = installer_dir;

    match target {
        #[cfg(target_os = "macos")]
        ReplaceableInstall::MacOsAppBundle(target_app) => {
            macos::install_macos_dmg(target_app, installer_dir, downloaded_asset).await
        }
        #[cfg(target_os = "linux")]
        ReplaceableInstall::LinuxAppImage(target_appimage) => {
            linux::install_linux_appimage(target_appimage, downloaded_asset).await
        }
        #[cfg(target_os = "windows")]
        ReplaceableInstall::WindowsExecutable(target_exe) => {
            windows::install_windows_exe(target_exe, downloaded_asset).await
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::process::{Command as StdCommand, Stdio};

    use anyhow::{Context, Result, bail};
    use tempfile::Builder;
    use tokio::fs;
    use tokio::process::Command;

    use super::InstallerDir;

    /// RAII guard that force-detaches a mounted DMG if early exit skips explicit unmounting.
    struct MacOsUnmounter {
        mount_point: PathBuf,
        mounted: bool,
    }

    impl MacOsUnmounter {
        /// Wrap an active DMG mount point so it is always detached before cleanup.
        const fn new(mount_point: PathBuf) -> Self {
            Self {
                mount_point,
                mounted: true,
            }
        }

        /// Detach the DMG cleanly via `hdiutil detach`, falling back to `-force`.
        async fn unmount(&mut self) -> Result<()> {
            if !self.mounted {
                return Ok(());
            }
            self.mounted = false;
            let status = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-quiet"])
                .arg(&self.mount_point)
                .kill_on_drop(true)
                .status()
                .await
                .context("Failed to invoke hdiutil detach")?;
            if status.success() {
                return Ok(());
            }
            let forced = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-force", "-quiet"])
                .arg(&self.mount_point)
                .kill_on_drop(true)
                .status()
                .await
                .context("Failed to force-detach update disk image")?;
            if !forced.success() {
                bail!(
                    "Failed to detach update disk image at {}",
                    self.mount_point.display()
                );
            }
            Ok(())
        }
    }

    impl Drop for MacOsUnmounter {
        /// Ensure a mounted disk image is detached before its staging directory is removed.
        fn drop(&mut self) {
            if !self.mounted {
                return;
            }
            let _ = StdCommand::new("/usr/bin/hdiutil")
                .args(["detach", "-force", "-quiet"])
                .arg(&self.mount_point)
                .status();
        }
    }

    /// Mount `dmg_path`, stage its `.app` bundle next to `target_app`, swap it into place, and detach.
    pub async fn install_macos_dmg(
        target_app: &Path,
        installer_dir: &InstallerDir,
        dmg_path: &Path,
    ) -> Result<PathBuf> {
        let parent = target_app
            .parent()
            .context("Application bundle path has no parent directory")?;
        let mount_point = installer_dir.path().join("mount");
        fs::create_dir(&mount_point)
            .await
            .context("Failed to create DMG mount point")?;

        let attach = Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-quiet", "-mountpoint"])
            .arg(&mount_point)
            .arg(dmg_path)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .context("Failed to invoke hdiutil attach")?;
        if !attach.status.success() {
            let stderr = String::from_utf8_lossy(&attach.stderr);
            bail!("Failed to mount update disk image: {}", stderr.trim());
        }

        // Declared after `installer_dir` is borrowed so the DMG always detaches before temp cleanup.
        let mut unmounter = MacOsUnmounter::new(mount_point.clone());

        let mounted_app = find_mounted_app_bundle(&mount_point).await?;
        let stage_dir = Builder::new()
            .prefix(".strawberry-update-stage-")
            .tempdir_in(parent)
            .context("Failed to create sibling staging directory for Strawberry.app")?;
        let staged_app = stage_dir.path().join("Strawberry.app");
        fs::create_dir(&staged_app)
            .await
            .context("Failed to create staged application bundle directory")?;

        let mut source_arg = OsString::from(mounted_app.as_os_str());
        source_arg.push("/");
        let mut destination_arg = OsString::from(staged_app.as_os_str());
        destination_arg.push("/");

        let sync = Command::new("/usr/bin/rsync")
            .args(["-a"])
            .arg(&source_arg)
            .arg(&destination_arg)
            .kill_on_drop(true)
            .output()
            .await
            .context("Failed to invoke rsync to stage Strawberry.app")?;
        if !sync.status.success() {
            let stderr = String::from_utf8_lossy(&sync.stderr);
            bail!("Failed to stage Strawberry.app: {}", stderr.trim());
        }

        let backup_dir = Builder::new()
            .prefix(".strawberry-update-backup-")
            .tempdir_in(parent)
            .context("Failed to create backup directory for Strawberry.app")?;
        let backup_app = backup_dir.path().join("Strawberry.app");

        fs::rename(target_app, &backup_app)
            .await
            .context("Failed to move existing Strawberry.app aside")?;
        if let Err(error) = fs::rename(&staged_app, target_app).await {
            if let Err(restore_error) = fs::rename(&backup_app, target_app).await {
                // Dropping the backup TempDir would delete the only remaining copy of the app.
                let kept_backup = backup_dir.keep().join("Strawberry.app");
                return Err(error).context(format!(
                    "Failed to move updated Strawberry.app into place and to restore the \
                     previous version ({restore_error}); it was kept at {}",
                    kept_backup.display()
                ));
            }
            return Err(error).context("Failed to move updated Strawberry.app into place");
        }

        // The new bundle is already in place, so a stuck mount must not report the install as failed.
        if let Err(error) = unmounter.unmount().await {
            eprintln!("Auto-update installed but left the disk image mounted: {error:#}");
        }
        Ok(target_app.to_path_buf())
    }

    /// Locate the `.app` bundle inside the mounted disk image and validate its macOS layout.
    async fn find_mounted_app_bundle(mount_point: &Path) -> Result<PathBuf> {
        let preferred = mount_point.join("Strawberry.app");
        if is_valid_app_bundle(&preferred).await {
            return Ok(preferred);
        }

        let mut entries = fs::read_dir(mount_point)
            .await
            .context("Failed to inspect mounted update disk image")?;
        let mut candidates = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .context("Failed to read mounted update disk image entry")?
        {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("app")
                && is_valid_app_bundle(&path).await
            {
                candidates.push(path);
            }
        }

        match candidates.as_slice() {
            [only] => Ok(only.clone()),
            [] => bail!("Update disk image did not contain a valid .app bundle"),
            _ => bail!("Update disk image contained multiple .app bundles"),
        }
    }

    /// Return whether `path` contains a `Contents/MacOS` directory.
    async fn is_valid_app_bundle(path: &Path) -> bool {
        fs::metadata(path.join("Contents/MacOS"))
            .await
            .is_ok_and(|metadata| metadata.is_dir())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, Permissions};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use tempfile::NamedTempFile;
    use tokio::task;

    /// Atomically replace `target_appimage` with `downloaded_appimage` on the same filesystem.
    pub async fn install_linux_appimage(
        target_appimage: &Path,
        downloaded_appimage: &Path,
    ) -> Result<PathBuf> {
        let target = target_appimage.to_path_buf();
        let source = downloaded_appimage.to_path_buf();

        task::spawn_blocking(move || -> Result<PathBuf> {
            let parent = target
                .parent()
                .context("AppImage path has no parent directory")?;
            let mut staged =
                NamedTempFile::new_in(parent).context("Failed to create staged AppImage file")?;
            let mut input =
                fs::File::open(&source).context("Failed to open downloaded AppImage")?;
            io::copy(&mut input, &mut staged).context("Failed to copy downloaded AppImage")?;
            staged
                .as_file()
                .set_permissions(Permissions::from_mode(0o755))
                .context("Failed to mark updated AppImage executable")?;
            staged
                .as_file()
                .sync_all()
                .context("Failed to sync updated AppImage to disk")?;
            staged
                .persist(&target)
                .map_err(|error| error.error)
                .context("Failed to replace AppImage in place")?;
            Ok(target)
        })
        .await
        .context("AppImage installation task panicked")?
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use tokio::task;

    /// Replace the running Windows executable in place using `self-replace`.
    pub async fn install_windows_exe(target_exe: &Path, downloaded_exe: &Path) -> Result<PathBuf> {
        let target = target_exe.to_path_buf();
        let source = downloaded_exe.to_path_buf();

        task::spawn_blocking(move || -> Result<PathBuf> {
            self_replace::self_replace(&source)
                .context("Failed to replace running Strawberry executable")?;
            Ok(target)
        })
        .await
        .context("Windows executable installation task panicked")?
    }
}
