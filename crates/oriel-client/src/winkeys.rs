//! Windows: a low-level keyboard hook that takes every key while the remote
//! desktop has the keyboard, so Win, Alt+Tab, Ctrl+Esc and friends reach the
//! host instead of the local shell. (Ctrl+Alt+Del cannot be intercepted;
//! the menu sends it.)
//!
//! Windows calls the hook on the thread that installed it, from its message
//! loop, and silently removes a hook that does not answer within about a
//! second, for good. So the hook has a thread of its own that does nothing
//! else: on the UI thread, any stall (opening a window or a decoder) lost it.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
};

use parking_lot::Mutex;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::VK_PAUSE,
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT,
            LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
        },
    },
};

// Every viewer has a hook, of which one at a time takes keys: that of the
// window named here.
/// Keys taken by the hook: (HID usage, pressed).
static QUEUE: Mutex<Vec<(u16, bool)>> = Mutex::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static WAKE: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

fn set1_to_hid() -> &'static HashMap<u16, u16> {
    static TABLE: OnceLock<HashMap<u16, u16>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0u16..=0xE7)
            .filter_map(|usage| oriel_proto::keys::hid_to_set1(usage).map(|code| (code, usage)))
            .collect()
    })
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && ACTIVE.load(Ordering::Relaxed) {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.0 as isize == WINDOW.load(Ordering::Relaxed) {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let down = kb.flags.0 & LLKHF_UP.0 == 0;
            let usage = if kb.vkCode == VK_PAUSE.0 as u32 {
                Some(oriel_proto::keys::PAUSE)
            } else {
                let ext = if kb.flags.0 & LLKHF_EXTENDED.0 != 0 {
                    oriel_proto::keys::EXTENDED
                } else {
                    0
                };
                set1_to_hid().get(&(ext | kb.scanCode as u16)).copied()
            };
            if let Some(usage) = usage {
                QUEUE.lock().push((usage, down));
                if let Some(wake) = WAKE.lock().as_ref() {
                    wake();
                }
                // Swallow it: the app forwards it to the host.
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Installed while the viewer window exists.
pub struct KeyboardHook {
    /// The hook's thread, which ends on `WM_QUIT`.
    thread: Option<std::thread::JoinHandle<()>>,
    thread_id: u32,
    window: isize,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl KeyboardHook {
    /// `wake` is called (from the hook) when keys are queued.
    pub fn install(window: HWND, wake: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let window = window.0 as isize;
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("oriel-keyboard-hook".into())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: plain calls; `hook` stays valid for the program's
                // life, and the hook is removed on this thread before it ends.
                unsafe {
                    // Give the thread its message queue before anyone posts
                    // `WM_QUIT` to it.
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let installed = GetModuleHandleW(None).and_then(|module| {
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), Some(module.into()), 0)
                    });
                    let handle = match installed {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::warn!("cannot install the keyboard hook: {e}");
                            let _ = tx.send(None);
                            return;
                        }
                    };
                    let _ = tx.send(Some(GetCurrentThreadId()));
                    // Windows calls the hook from in here. 0 is WM_QUIT, -1
                    // an error.
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                    let _ = UnhookWindowsHookEx(handle);
                }
            })
            .ok()?;
        match rx.recv() {
            Ok(Some(thread_id)) => Some(Self {
                thread: Some(thread),
                thread_id,
                window,
                wake: Arc::new(wake),
            }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }

    /// Take keys only while they should go to the host.
    pub fn set_active(&self, active: bool) {
        if !active && !self.current() {
            return; // Another viewer has the keyboard already.
        }
        if active && !self.current() {
            ACTIVE.store(false, Ordering::Relaxed);
            QUEUE.lock().clear();
            *WAKE.lock() = Some(self.wake.clone());
            WINDOW.store(self.window, Ordering::Relaxed);
        }
        ACTIVE.store(active, Ordering::Relaxed);
        if !active {
            QUEUE.lock().clear();
        }
    }

    fn current(&self) -> bool {
        WINDOW.load(Ordering::Relaxed) == self.window
    }

    pub fn drain(&self) -> Vec<(u16, bool)> {
        if !self.current() {
            return Vec::new();
        }
        std::mem::take(&mut *QUEUE.lock())
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        if self.current() {
            ACTIVE.store(false, Ordering::Relaxed);
            WINDOW.store(0, Ordering::Relaxed);
            *WAKE.lock() = None;
        }
        // SAFETY: a plain call; the thread's queue exists (see `install`).
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
