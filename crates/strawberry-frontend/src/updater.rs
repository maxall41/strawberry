use std::time::{Duration, Instant};

use gpui::{App, AppContext, Context, Entity, EventEmitter, Task};
use strawberry_updater::{
    InstallLocation, Version, WorkerUpdate, detect_install_location, parse_current_version,
    run_update_worker, should_poll_automatically,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::gui::actions::actions;

/// Delay before the first background update check after application startup.
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(5);
/// Interval between background update checks.
const POLL_INTERVAL: Duration = Duration::from_hours(1);
/// Longest delay between background checks after repeated failed downloads or installs.
const MAX_FAILURE_BACKOFF: Duration = Duration::from_hours(24);

actions!([CheckForUpdates, RestartToUpdate, OpenReleasePage]);

/// Whether an update check was triggered automatically in the background or by the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOrigin {
    Background,
    Manual,
}

/// Current lifecycle status of the automatic updater.
#[derive(Clone, Debug, PartialEq)]
pub enum AutoUpdateStatus {
    Idle,
    Checking,
    Downloading {
        version: Version,
        progress: Option<f32>,
    },
    Installing {
        version: Version,
    },
    Updated {
        version: Version,
    },
    Available {
        version: Version,
        release_url: String,
    },
}

/// One-shot user-facing notifications emitted by `AutoUpdater` for manual checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoUpdateEvent {
    UpToDate(Version),
    Failed(String),
}

/// Exponential backoff for background checks after updates that failed during download or install.
struct FailureBackoff {
    failures: u32,
    last_failure: Instant,
}

impl FailureBackoff {
    /// Return whether the backoff delay since the last failure has not yet elapsed.
    fn is_active(&self) -> bool {
        let delay = POLL_INTERVAL
            .saturating_mul(2_u32.saturating_pow(self.failures))
            .min(MAX_FAILURE_BACKOFF);
        self.last_failure.elapsed() < delay
    }
}

/// Abort a spawned Tokio worker task if the owning GPUI task is dropped or replaced.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    /// Cancel the in-flight Tokio task when this guard is dropped.
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Background coordinator for checking, downloading, verifying, and staging GitHub releases.
pub struct AutoUpdater {
    current_version: Version,
    staged_version: Option<Version>,
    install_location: InstallLocation,
    runtime: Handle,
    status: AutoUpdateStatus,
    active_origin: Option<CheckOrigin>,
    last_etag: Option<String>,
    failure_backoff: Option<FailureBackoff>,
    active_task: Option<Task<()>>,
    poll_task: Option<Task<()>>,
}

impl EventEmitter<AutoUpdateEvent> for AutoUpdater {}

impl AutoUpdater {
    /// Return the current updater lifecycle status.
    #[must_use]
    pub const fn status(&self) -> &AutoUpdateStatus {
        &self.status
    }

    /// Return whether a staged update is ready to be applied on restart.
    #[must_use]
    pub const fn is_ready_to_restart(&self) -> bool {
        matches!(self.status, AutoUpdateStatus::Updated { .. })
    }

    /// Return the GitHub release URL for an externally available update.
    #[must_use]
    pub const fn release_url(&self) -> Option<&str> {
        match &self.status {
            AutoUpdateStatus::Available { release_url, .. } => Some(release_url.as_str()),
            _ => None,
        }
    }

    /// Start an update check immediately, promoting an in-flight background check when manual.
    pub fn check_now(&mut self, origin: CheckOrigin, cx: &mut Context<Self>) {
        if let Some(active_origin) = self.active_origin {
            if origin == CheckOrigin::Manual && active_origin == CheckOrigin::Background {
                self.active_origin = Some(CheckOrigin::Manual);
                self.show_manual_check_progress(cx);
            }
            return;
        }
        if origin == CheckOrigin::Background && self.is_backing_off() {
            return;
        }

        let previous_status = self.status.clone();
        self.active_origin = Some(origin);
        if origin == CheckOrigin::Manual {
            self.show_manual_check_progress(cx);
        }

        let current_version = self.current_version.clone();
        let baseline_version = self
            .staged_version
            .clone()
            .unwrap_or_else(|| current_version.clone());
        let install_location = self.install_location.clone();
        let etag = self.last_etag.clone();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = self.runtime.spawn(async move {
            run_update_worker(
                current_version,
                baseline_version,
                install_location,
                etag,
                tx,
            )
            .await;
        });

        self.active_task = Some(cx.spawn(async move |this, cx| {
            let _abort_guard = AbortOnDrop(handle);
            while let Some(update) = rx.recv().await {
                let updated = this.update(cx, |updater, cx| {
                    updater.apply_worker_update(update, origin, &previous_status, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
            let _ = this.update(cx, |updater, _| {
                updater.active_task = None;
                updater.active_origin = None;
            });
        }));
    }

    /// Show the checking indicator for a manual check unless an update status is already shown.
    fn show_manual_check_progress(&mut self, cx: &mut Context<Self>) {
        if self.status == AutoUpdateStatus::Idle {
            self.status = AutoUpdateStatus::Checking;
            cx.notify();
        }
    }

    /// Return whether background checks are paused after recent failed downloads or installs.
    fn is_backing_off(&self) -> bool {
        self.failure_backoff
            .as_ref()
            .is_some_and(FailureBackoff::is_active)
    }

    /// Double the background check delay after a download or install failure, up to a maximum.
    fn record_install_failure(&mut self) {
        let failures = self
            .failure_backoff
            .as_ref()
            .map_or(1, |backoff| backoff.failures.saturating_add(1));
        self.failure_backoff = Some(FailureBackoff {
            failures,
            last_failure: Instant::now(),
        });
    }

    /// Apply one progress or completion message from the Tokio update worker.
    fn apply_worker_update(
        &mut self,
        update: WorkerUpdate,
        started_origin: CheckOrigin,
        previous_status: &AutoUpdateStatus,
        cx: &mut Context<Self>,
    ) {
        let effective_origin = self.active_origin.unwrap_or(started_origin);
        match update {
            WorkerUpdate::UpToDate { etag } => {
                self.last_etag = etag;
                self.failure_backoff = None;
                self.restore_idle_status(previous_status);
                if effective_origin == CheckOrigin::Manual
                    && matches!(self.status, AutoUpdateStatus::Idle)
                {
                    cx.emit(AutoUpdateEvent::UpToDate(self.current_version.clone()));
                }
                cx.notify();
            }
            WorkerUpdate::ExternalAvailable {
                version,
                release_url,
                etag,
            } => {
                self.last_etag = etag;
                self.failure_backoff = None;
                self.status = AutoUpdateStatus::Available {
                    version,
                    release_url,
                };
                cx.notify();
            }
            WorkerUpdate::Downloading { version, progress } => {
                self.status = AutoUpdateStatus::Downloading { version, progress };
                cx.notify();
            }
            WorkerUpdate::Installing { version } => {
                self.status = AutoUpdateStatus::Installing { version };
                cx.notify();
            }
            WorkerUpdate::Installed {
                version,
                restart_path,
                etag,
            } => {
                self.last_etag = etag;
                self.failure_backoff = None;
                self.staged_version = Some(version.clone());
                self.status = AutoUpdateStatus::Updated { version };
                cx.set_restart_path(restart_path);
                cx.notify();
            }
            WorkerUpdate::Failed(message) => {
                eprintln!("Auto-update failed: {message}");
                // Only failures after the download started are costly to repeat every poll.
                if matches!(
                    self.status,
                    AutoUpdateStatus::Downloading { .. } | AutoUpdateStatus::Installing { .. }
                ) {
                    self.record_install_failure();
                }
                self.restore_idle_status(previous_status);
                if effective_origin == CheckOrigin::Manual {
                    cx.emit(AutoUpdateEvent::Failed(message));
                }
                cx.notify();
            }
        }
    }

    /// Restore the pre-check status when no newer update replaced it.
    fn restore_idle_status(&mut self, previous_status: &AutoUpdateStatus) {
        self.status = match previous_status {
            AutoUpdateStatus::Updated { .. } | AutoUpdateStatus::Available { .. } => {
                previous_status.clone()
            }
            _ => AutoUpdateStatus::Idle,
        };
    }

    /// Spawn the startup + hourly background polling loop when automatic updates are active.
    fn start_polling(&mut self, cx: &Context<Self>) {
        if !should_poll_automatically(&self.install_location) {
            return;
        }
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(INITIAL_CHECK_DELAY).await;
            loop {
                let alive = this.update(cx, |updater, cx| {
                    updater.check_now(CheckOrigin::Background, cx);
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        }));
    }
}

/// Construct `AutoUpdater`, register actions, and start background update polling.
pub fn init_auto_updater(runtime: Handle, cx: &mut App) -> Entity<AutoUpdater> {
    let current_version = parse_current_version();
    let app_path = cx.app_path().ok();
    let install_location = detect_install_location(app_path.as_deref());

    let updater = cx.new(|cx| {
        let mut updater = AutoUpdater {
            current_version,
            staged_version: None,
            install_location,
            runtime,
            status: AutoUpdateStatus::Idle,
            active_origin: None,
            last_etag: None,
            failure_backoff: None,
            active_task: None,
            poll_task: None,
        };
        updater.start_polling(cx);
        updater
    });

    let check_updater = updater.clone();
    cx.on_action(move |_: &CheckForUpdates, cx| {
        check_updater.update(cx, |updater, cx| {
            updater.check_now(CheckOrigin::Manual, cx);
        });
    });

    let open_updater = updater.clone();
    cx.on_action(move |_: &OpenReleasePage, cx| {
        if let Some(url) = open_updater.read(cx).release_url().map(str::to_owned) {
            cx.open_url(&url);
        }
    });

    updater
}
