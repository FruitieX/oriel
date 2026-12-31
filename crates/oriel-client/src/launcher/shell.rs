//! The app's one event loop, which the start window and any number of
//! viewers share: each is written as if it had the loop to itself.
//!
//! One loop, rather than one after the other: winit closes every open
//! window when a loop ends (on macOS), and the start window can be used
//! while viewers are open.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy},
    window::WindowId,
};

use super::{Launcher, LauncherResult};
use crate::{
    app::{Viewer, ViewerExit},
    session::{AppEvent, UiEvent},
};

/// Android has one window, for the start window or a viewer in turn.
const ONE_WINDOW: bool = cfg!(target_os = "android");

struct Open {
    id: u64,
    viewer: Viewer,
    /// Something happened since its `about_to_wait`.
    stirred: bool,
}

pub(super) struct Shell {
    pub launcher: Launcher,
    launcher_stirred: bool,
    viewers: Vec<Open>,
    next_id: u64,
    proxy: EventLoopProxy<AppEvent>,
    /// Quit with the last viewer, unless the start window is open.
    quit_with_viewer: bool,
    /// Connections saying goodbye.
    closing: Vec<tokio::task::JoinHandle<()>>,
}

fn due(wake: Option<Instant>) -> bool {
    wake.is_some_and(|w| w <= Instant::now())
}

impl Shell {
    pub fn new(
        launcher: Launcher,
        proxy: EventLoopProxy<AppEvent>,
        quit_with_viewer: bool,
    ) -> Self {
        Self {
            launcher,
            launcher_stirred: true,
            viewers: Vec::new(),
            next_id: 1,
            proxy,
            quit_with_viewer,
            closing: Vec::new(),
        }
    }

    /// The start window gets no events while a viewer has the only window.
    fn launcher_active(&self) -> bool {
        !ONE_WINDOW || self.viewers.is_empty()
    }

    fn open_viewer(&mut self, event_loop: &ActiveEventLoop, result: LauncherResult) {
        let LauncherResult::Connected(connected, options, prepared) = result;
        let id = self.next_id;
        self.next_id += 1;
        // One frame notice at a time: the viewer takes the newest frame
        // anyway, and a main thread held up (a hidden window on macOS) must
        // not come back to a backlog of thousands.
        let frame_pending = Arc::new(AtomicBool::new(false));
        let pending = frame_pending.clone();
        let proxy = Mutex::new(self.proxy.clone());
        let sink: crate::session::Sink = Arc::new(move |event| {
            if matches!(event, UiEvent::FrameReady) && pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let _ = proxy.lock().send_event(AppEvent {
                viewer: Some(id),
                event,
            });
        });
        let target = options.target.clone();
        let mut viewer = Viewer::open(
            self.launcher.rt.handle(),
            &self.launcher.paths,
            connected,
            *options,
            prepared,
            sink,
            frame_pending,
        );
        if ONE_WINDOW {
            self.launcher.hide();
        }
        #[cfg(target_os = "android")]
        let shown = crate::android::app().native_window().is_some();
        #[cfg(not(target_os = "android"))]
        let shown = true;
        if shown {
            viewer.resumed(event_loop);
        }
        // After the viewer's window is there, or another app would come to
        // the front in between.
        self.launcher.hide();
        self.launcher.open.push(target);
        self.viewers.push(Open {
            id,
            viewer,
            stirred: true,
        });
    }

    /// A viewer is done: say goodbye to the host, and go on with whatever
    /// its end asks for.
    fn end_viewer(&mut self, event_loop: &ActiveEventLoop, mut viewer: Viewer) {
        viewer.exiting(event_loop);
        viewer.save();
        self.launcher.saved |= viewer.saved;
        self.share_settings();
        let target = viewer.target().to_string();
        let (exit, goodbye) = viewer.finish();
        tracing::info!(?exit, "viewer ended");
        let goodbye = self.launcher.rt.spawn(goodbye);
        if let Some(i) = self.launcher.open.iter().position(|t| *t == target) {
            self.launcher.open.remove(i);
        }
        self.launcher_stirred = true;
        let last = self.viewers.is_empty() && self.launcher.connecting.is_none();
        let quit = self.quit_with_viewer
            && last
            && !self.launcher.has_tray
            && self.launcher.gfx.is_none()
            && !matches!(exit, ViewerExit::Reconnect(_));
        if quit {
            self.closing.push(goodbye);
            event_loop.exit();
            return;
        }
        match exit {
            ViewerExit::Closed | ViewerExit::Back => {
                if last {
                    self.launcher.status.clear();
                    self.show_launcher(event_loop);
                }
                self.closing.push(goodbye);
            }
            ViewerExit::Lost { reason } => {
                self.launcher.status = format!("Disconnected from {target}: {reason}");
                self.show_launcher(event_loop);
                self.closing.push(goodbye);
            }
            ViewerExit::Reconnect(options) => {
                self.launcher.next_viewer = Some(*options);
                self.launcher.status.clear();
                self.launcher.connect_to = Some(target);
                self.launcher.connect_after = Some(goodbye);
                // If connecting takes long.
                self.launcher.window_wanted = true;
            }
        }
        self.closing.retain(|c| !c.is_finished());
    }

    /// Bring the start window up.
    fn show_launcher(&mut self, event_loop: &ActiveEventLoop) {
        self.launcher_stirred = true;
        #[cfg(target_os = "android")]
        {
            self.launcher.window_wanted = true;
            if crate::android::app().native_window().is_some() {
                self.launcher.resumed(event_loop);
            }
        }
        #[cfg(not(target_os = "android"))]
        self.launcher.open_window(event_loop);
    }

    /// Settings saved by one window reach the others.
    fn share_settings(&mut self) {
        let saved = self.viewers.iter().any(|o| o.viewer.saved) || self.launcher.saved;
        if !saved {
            return;
        }
        // Everyone's changes first, then everyone reads all of them.
        for o in &mut self.viewers {
            o.viewer.save();
        }
        for o in &mut self.viewers {
            o.viewer.reload_settings();
            o.viewer.saved = false;
            o.stirred = true;
        }
        self.launcher.saved = false;
        self.launcher.reload_settings();
    }

    /// The viewer an event of window `id` is for.
    fn owner(&mut self, id: WindowId) -> Option<&mut Open> {
        // All of Android's windows have the same id.
        self.viewers
            .iter_mut()
            .find(|o| ONE_WINDOW || o.viewer.owns(id))
    }

    /// Say goodbye to every host and wait for it, before the app quits.
    pub fn finish(mut self) -> Launcher {
        for o in self.viewers.drain(..) {
            let (_, goodbye) = o.viewer.finish();
            self.closing.push(self.launcher.rt.spawn(goodbye));
        }
        let closing = std::mem::take(&mut self.closing);
        self.launcher.rt.block_on(async {
            for c in closing {
                let _ = c.await;
            }
        });
        self.launcher
    }
}

impl ApplicationHandler<AppEvent> for Shell {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::Init) {
            self.launcher.new_events(event_loop, cause);
            self.launcher_stirred = true;
            return;
        }
        // Whatever woke the loop: events of one window must not hold up the
        // timers of another.
        let now = Instant::now();
        let timer = |at: Instant| StartCause::ResumeTimeReached {
            start: now,
            requested_resume: at,
        };
        for o in &mut self.viewers {
            if let Some(at) = o.viewer.wake.filter(|_| due(o.viewer.wake)) {
                o.viewer.new_events(event_loop, timer(at));
                o.stirred = true;
            }
        }
        if self.launcher_active()
            && let Some(at) = self.launcher.wake_at.filter(|at| *at <= now)
        {
            self.launcher.new_events(event_loop, timer(at));
            self.launcher_stirred = true;
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if ONE_WINDOW && let Some(o) = self.viewers.first_mut() {
            o.viewer.resumed(event_loop);
            o.stirred = true;
        } else {
            self.launcher.resumed(event_loop);
            self.launcher_stirred = true;
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        for o in &mut self.viewers {
            o.viewer.suspended(event_loop);
            o.stirred = true;
        }
        self.launcher.suspended(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(o) = self.owner(id) {
            o.viewer.window_event(event_loop, id, event);
            o.stirred = true;
        } else {
            self.launcher.window_event(event_loop, id, event);
            self.launcher_stirred = true;
        }
    }

    fn device_event(&mut self, event_loop: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        if let Some(o) = self.viewers.iter_mut().find(|o| o.viewer.focused()) {
            o.viewer.device_event(event_loop, id, event);
            o.stirred = true;
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let AppEvent { viewer, event } = event;
        let open = match viewer {
            // One that is gone may have a last word.
            Some(id) => match self.viewers.iter_mut().find(|o| o.id == id) {
                Some(o) => Some(o),
                None => return,
            },
            // Android's own events are for whichever has the window.
            None if ONE_WINDOW => self.viewers.first_mut(),
            None => None,
        };
        if let Some(o) = open {
            o.viewer.user_event(event_loop, event);
            o.stirred = true;
        } else {
            self.launcher.user_event(event_loop, event);
            self.launcher_stirred = true;
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // One may give another something to do: a click in the start window
        // opens a viewer.
        for pass in 0..4 {
            let first = pass == 0;
            if self.launcher_active()
                && (std::mem::take(&mut self.launcher_stirred)
                    || first && due(self.launcher.wake_at))
            {
                // Already connected: go there.
                if self.launcher.next_viewer.is_none()
                    && let Some(target) = &self.launcher.connect_to
                    && let Some(o) = self.viewers.iter().find(|o| o.viewer.target() == target)
                {
                    o.viewer.focus();
                    self.launcher.connect_to = None;
                }
                self.launcher.about_to_wait(event_loop);
                if let Some(result) = self.launcher.result.take() {
                    self.open_viewer(event_loop, result);
                }
            }
            for o in &mut self.viewers {
                if std::mem::take(&mut o.stirred) || first && due(o.viewer.wake) {
                    o.viewer.about_to_wait(event_loop);
                }
            }
            while let Some(i) = self.viewers.iter().position(|o| o.viewer.exit.is_some()) {
                let done = self.viewers.remove(i);
                self.end_viewer(event_loop, done.viewer);
            }
            self.share_settings();
            if self.viewers.iter_mut().fold(false, |any, o| {
                any | std::mem::take(&mut o.viewer.wants_launcher)
            }) {
                self.show_launcher(event_loop);
            }
            if !(self.launcher_active() && self.launcher_stirred)
                && !self.viewers.iter().any(|o| o.stirred)
            {
                break;
            }
        }
        let wake = self
            .viewers
            .iter()
            .map(|o| o.viewer.wake)
            .chain(self.launcher_active().then_some(self.launcher.wake_at))
            .flatten()
            .min();
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        for o in &mut self.viewers {
            o.viewer.exiting(event_loop);
            // Quitting from the Mac's menu may not get any further.
            o.viewer.save();
        }
        self.launcher.exiting(event_loop);
    }
}

/// How long to wait for a host to hear that a viewer is gone.
pub(crate) async fn goodbye(session: crate::session::Session, endpoint: quinn::Endpoint) {
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    drop(session);
}
