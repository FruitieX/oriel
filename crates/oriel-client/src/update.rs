//! Updating the Windows app from Settings → App: look for a newer build
//! among the GitHub releases, download its installer and run it silently.
//! Like the hub account, the work runs on the runtime and wakes the UI,
//! which polls.

use std::{path::PathBuf, sync::Arc};

use oriel_net::release::{self, Installer, Release};
use parking_lot::Mutex;

use crate::hub::Wake;

/// What Settings → App shows.
#[derive(Clone, Default)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    /// With the percentage done.
    Downloading(u8),
    /// Waiting for the user to allow the installer.
    Installing,
    Failed(String),
}

#[derive(Clone)]
pub struct UpdateView {
    pub status: Status,
    /// Set up by the installer, which can then update it. Other copies
    /// (the portable ZIP) only get a link.
    pub installed: bool,
}

pub enum UpdateAction {
    Check,
    Install(Release),
    /// Open the release's page.
    Open(Release),
}

#[derive(Default)]
struct Shared {
    status: Status,
    /// Downloaded; run from `poll`, so that not in the middle of a session.
    ready: Option<(Release, Installer)>,
    /// The installer runs: quit, so it can replace this program.
    started: bool,
}

pub struct UpdateState {
    shared: Arc<Mutex<Shared>>,
    installed: bool,
    wake: Wake,
}

/// Only Windows has installers; `ORIEL_DEBUG_UPDATE=1` shows the section
/// elsewhere, for screenshots.
fn supported() -> bool {
    cfg!(windows) || std::env::var_os("ORIEL_DEBUG_UPDATE").is_some()
}

/// The number of this build (see [`Release::build`]), if known.
pub fn build() -> Option<u64> {
    env!("ORIEL_BUILD").parse().ok()
}

fn download_dir() -> PathBuf {
    std::env::temp_dir().join("oriel-update")
}

impl UpdateState {
    pub fn new() -> Self {
        Self {
            shared: Default::default(),
            installed: installed(),
            wake: Arc::new(|| {}),
        }
    }

    pub fn set_wake(&mut self, wake: Wake) {
        self.wake = wake;
    }

    /// `None` where oriel is updated some other way.
    pub fn view(&self) -> Option<UpdateView> {
        supported().then(|| UpdateView {
            status: self.shared.lock().status.clone(),
            installed: self.installed,
        })
    }

    /// Start a downloaded installer. Returns whether one is running, and
    /// the app should quit.
    pub fn poll(&mut self, rt: &tokio::runtime::Handle) -> bool {
        let mut s = self.shared.lock();
        if let Some((release, installer)) = s.ready.take() {
            s.status = Status::Installing;
            let (shared, wake) = (self.shared.clone(), self.wake.clone());
            rt.spawn_blocking(move || {
                let result = run_installer(&installer);
                let mut s = shared.lock();
                match result {
                    Ok(true) => s.started = true,
                    // The user said no: offer it again.
                    Ok(false) => s.status = Status::Available(release),
                    Err(e) => s.fail(e),
                }
                drop(s);
                wake();
            });
        }
        s.started
    }

    pub fn apply(&mut self, action: UpdateAction, rt: &tokio::runtime::Handle) {
        let (shared, wake) = (self.shared.clone(), self.wake.clone());
        match action {
            UpdateAction::Check => {
                shared.lock().status = Status::Checking;
                rt.spawn_blocking(move || {
                    // The installer of the last update.
                    release::clean(&download_dir());
                    let result = release::latest();
                    let mut s = shared.lock();
                    match result {
                        Ok(r) if is_newer(&r, build()) => s.status = Status::Available(r),
                        Ok(_) => s.status = Status::UpToDate,
                        Err(e) => s.fail(e),
                    }
                    drop(s);
                    wake();
                });
            }
            UpdateAction::Install(release) => {
                shared.lock().status = Status::Downloading(0);
                rt.spawn_blocking(move || {
                    let result = release::download(&release, &download_dir(), |percent| {
                        shared.lock().status = Status::Downloading(percent);
                        wake();
                    });
                    let mut s = shared.lock();
                    match result {
                        Ok(installer) => s.ready = Some((release, installer)),
                        Err(e) => s.fail(e),
                    }
                    drop(s);
                    wake();
                });
            }
            UpdateAction::Open(release) => crate::hub::open_url(&release.page),
        }
    }
}

impl Default for UpdateState {
    fn default() -> Self {
        Self::new()
    }
}

impl Shared {
    fn fail(&mut self, e: anyhow::Error) {
        tracing::warn!("update: {e:#}");
        self.status = Status::Failed(format!("{e:#}"));
    }
}

/// A build that does not know its number (from a shallow clone) is taken
/// for an old one.
fn is_newer(release: &Release, current: Option<u64>) -> bool {
    current.is_none_or(|b| release.build > b)
}

/// Whether this program is the copy the installer set up.
#[cfg(windows)]
fn installed() -> bool {
    use windows::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        core::w,
    };
    let mut buf = [0u16; 1024];
    let mut bytes = size_of_val(&buf) as u32;
    let found = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\FruitieX\oriel"),
            w!("InstallDir"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
        .is_ok()
    };
    if !found {
        return false;
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    let dir = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    let running = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent()?.canonicalize().ok());
    running.is_some() && dir.canonicalize().ok() == running
}

#[cfg(not(windows))]
fn installed() -> bool {
    std::env::var_os("ORIEL_DEBUG_UPDATE").is_some()
}

/// Run the installer as Administrator, without its pages; it closes oriel
/// and opens it again when done. Returns false if the user declined.
#[cfg(windows)]
fn run_installer(installer: &Installer) -> anyhow::Result<bool> {
    use anyhow::Context;
    use windows::{
        Win32::{
            Foundation::ERROR_CANCELLED,
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            UI::{
                Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::{HSTRING, PCWSTR, w},
    };
    let file = HSTRING::from(installer.path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: w!("/S /RESTART"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let result = unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = ShellExecuteExW(&mut info);
        if com.is_ok() {
            CoUninitialize();
        }
        result
    };
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(e) => Err(e).context("run the installer"),
    }
}

#[cfg(not(windows))]
fn run_installer(installer: &Installer) -> anyhow::Result<bool> {
    anyhow::bail!("{} only runs on Windows", installer.path.display())
}
