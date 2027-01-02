// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The app actor manages messaging to an application using the system
//! accessibility APIs.
//!
//! These APIs support reading and writing window states like position and size.
//!
//! # Architecture
//!
//! This actor only contains code that requires fine-grained use of the
//! accessibility APIs to modify and track window state. Logic that does not
//! require this should go somewhere else, like the Reactor or one of its
//! subcomponents, which are easier to test.

use std::cell::{RefCell, RefMut};
use std::fmt::Debug;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

use accessibility::AXError;
use accessibility_sys::{
    kAXApplicationActivatedNotification, kAXApplicationDeactivatedNotification,
    kAXMainWindowChangedNotification, kAXStandardWindowSubrole, kAXTitleChangedNotification,
    kAXUIElementDestroyedNotification, kAXWindowCreatedNotification,
    kAXWindowDeminiaturizedNotification, kAXWindowMiniaturizedNotification,
    kAXWindowMovedNotification, kAXWindowResizedNotification, kAXWindowRole,
};
use objc2_core_foundation::{CFRunLoop, CFString, CGRect};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{
    UnboundedReceiver as Receiver, UnboundedSender as Sender, WeakUnboundedSender,
    unbounded_channel as channel,
};
use tokio::sync::oneshot;
use tokio::{join, select};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, debug, error, info, info_span, instrument, trace, warn};

use crate::actor::raise::SequenceId;
use crate::actor::reactor::{Event, Requested, TransactionId};
use crate::actor::{window_server, wm_controller};
use crate::collections::{HashMap, HashSet};
use crate::sys::app::pid_t;
pub use crate::sys::app::{AppInfo, WindowInfo};
use crate::sys::ax::{
    self, AXUIElement, AXUIElementActions as _, AXUIElementAttributes as _, AXUIElementExt as _,
    Element, Observer, RunningApp,
};
use crate::sys::executor::Executor;
use crate::sys::geometry::SameAs;
use crate::sys::window_server::{WindowId, WindowServerId};

#[derive(Clone)]
pub struct AppThreadHandle {
    requests_tx: Sender<(Span, Request)>,
}

impl AppThreadHandle {
    pub(crate) fn new_for_test(requests_tx: Sender<(Span, Request)>) -> Self {
        let this = AppThreadHandle { requests_tx };
        this
    }

    pub fn send(&self, req: Request) -> anyhow::Result<()> {
        self.requests_tx.send((Span::current(), req))?;
        Ok(())
    }
}

impl Debug for AppThreadHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadHandle").finish()
    }
}

#[derive(Debug)]
pub enum Request {
    Terminate,
    GetVisibleWindows,

    /// Set a window's frame outside of an animation. Toggles enhanced UI around
    /// the write and retries. See [`Request::AnimationFrame`] for the per-frame
    /// variant used during animations.
    SetWindowFrame(WindowId, CGRect, TransactionId),

    /// A single frame of an in-progress animation, sent between
    /// [`Request::BeginWindowAnimation`] and [`Request::EndWindowAnimation`].
    ///
    /// When `set_size` is false only the position is written, which is much
    /// cheaper than a resize; callers should set the size sparingly. No
    /// enhanced-UI toggle or retries are performed, since enhanced UI is already
    /// disabled for the duration of the animation.
    ///
    /// These are coalesced in the app thread: only the latest frame per window
    /// in a drained batch is applied, so a backlog that piled up while the app
    /// or AX API was slow collapses instead of writing each stale position.
    AnimationFrame {
        wid: WindowId,
        frame: CGRect,
        set_size: bool,
        txid: TransactionId,
    },

    /// Temporarily suspend position and size update events for this window.
    BeginWindowAnimation(WindowId),
    /// Resume position and size events for the window. One position and size
    /// event are sent immediately upon receiving the request.
    EndWindowAnimation(WindowId),

    /// Raise the windows on the screen, in the given order. All windows must be
    /// on the same screen, or they will not be raised correctly.
    ///
    /// Events attributed to this request will use the provided [`Quiet`]
    /// parameter for the last window only. Events for other windows will be
    /// marked `Quiet::Yes` automatically.
    Raise(Vec<WindowId>, CancellationToken, SequenceId, Quiet),

    /// Answered with [`Event::WindowSettled`] once the requests before it are
    /// handled.
    FrameWritesDone(WindowId, TransactionId),

    /// Close the window by pressing its close button, as if the user clicked it.
    CloseWindow(WindowId),
    /// Sent by WindowServer actor when a window is destroyed.
    /// See [`actor::window_server::Event::RegisterWindow`].
    WindowDestroyed(WindowId),
}

struct RaiseRequest(Vec<WindowId>, CancellationToken, SequenceId, Quiet);

/// How long after starting an activation we still attribute activation and main
/// window events to it. Activations can silently fail to happen, so we can't
/// wait indefinitely.
const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(1000);

/// How long we keep attributing an activation to a raise after the raise was
/// cancelled. The activation is already in flight at that point.
///
/// TODO: No simulator scenario fails with this set to zero. Find one that
/// shows it's needed, or remove it.
const CANCELLED_ACTIVATION_GRACE: Duration = Duration::from_millis(100);

/// Whether a change of the frontmost app or of an app's main window should
/// leave the layout selection alone.
///
/// The reactor selects the frontmost app's new main window unless the change
/// is quiet. Each raise request carries a `Quiet` value, and the app actor
/// gives it to the activation and main window changes it attributes to that
/// raise. Raising windows to put them in front, such as the windows a group
/// reveals, is quiet, and raising the window to focus is not. Changes the app
/// actor doesn't attribute to a raise, such as ones the user makes, are never
/// quiet.
#[derive(Debug, Copy, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Quiet {
    Yes,
    #[default]
    No,
}

/// Attribution for an activation or main-window change: either a Glide raise
/// sequence id or an external change.
#[derive(Debug, Copy, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Cause {
    Raise(SequenceId),
    #[default]
    Other,
}

pub fn spawn_app_thread(
    pid: pid_t,
    info: AppInfo,
    ws_tx: window_server::Sender,
    wm_tx: Option<wm_controller::Sender>,
    startup: Option<wm_controller::StartupToken>,
) {
    thread::Builder::new()
        .name(format!("{}({pid})", info.bundle_id.as_deref().unwrap_or("")))
        .spawn(move || app_thread_main(pid, info, ws_tx, wm_tx, startup))
        .unwrap();
}

/// Held by the one app actor that is raising windows, across all apps.
pub(crate) type RaiseLock = Arc<tokio::sync::Mutex<()>>;

/// Pending activation request awaiting an activation notification.
struct PendingActivation {
    deadline: Instant,
    quiet: Quiet,
    sequence_id: SequenceId,
    window: Option<WindowId>,
    done: oneshot::Sender<()>,
}

struct State {
    pid: pid_t,
    bundle_id: Option<String>,
    running_app: RunningApp,
    app: Element,
    observer: Observer,
    ws_tx: window_server::Sender,
    requests_tx: WeakUnboundedSender<(Span, Request)>,
    windows: HashMap<WindowId, WindowState>,
    last_window_idx: u32,
    main_window: Option<WindowId>,
    last_activated: Option<PendingActivation>,
    is_frontmost: bool,
    raises_tx: Sender<(Span, RaiseRequest)>,
    raise_lock: RaiseLock,
    active_window_animations: u32,
    restore_enhanced_ui_on_last_end: bool,
    /// Latest animation frame per window, awaiting a flush. See
    /// [`Request::AnimationFrame`].
    pending_frames: HashMap<WindowId, PendingFrame>,
}

struct WindowState {
    elem: Element,
    is_standard: bool,
    last_seen_txid: TransactionId,
    /// The last frame requested via [`Request::AnimationFrame`] with `set_size`.
    /// Used to apply a deferred full-frame fixup in [`Request::EndWindowAnimation`].
    last_animation_frame: Option<CGRect>,
}

/// A coalesced [`Request::AnimationFrame`], buffered in [`State::pending_frames`]
/// until it is flushed.
struct PendingFrame {
    span: Span,
    frame: CGRect,
    set_size: bool,
    txid: TransactionId,
}

const APP_NOTIFICATIONS: &[&str] = &[
    kAXApplicationActivatedNotification,
    kAXApplicationDeactivatedNotification,
    kAXMainWindowChangedNotification,
    kAXWindowCreatedNotification,
];

const WINDOW_NOTIFICATIONS: &[&str] = &[
    kAXUIElementDestroyedNotification,
    kAXWindowMovedNotification,
    kAXWindowResizedNotification,
    kAXWindowMiniaturizedNotification,
    kAXWindowDeminiaturizedNotification,
    kAXTitleChangedNotification,
];

const WINDOW_ANIMATION_NOTIFICATIONS: &[&str] =
    &[kAXWindowMovedNotification, kAXWindowResizedNotification];

#[derive(PartialEq, Eq)]
enum InitResult {
    Initialized,
    Ignored,
    Failed,
}

impl State {
    async fn run(
        mut self,
        info: AppInfo,
        requests_tx: Sender<(Span, Request)>,
        requests_rx: Receiver<(Span, Request)>,
        notifications_rx: Receiver<(Element, String)>,
        raises_rx: Receiver<(Span, RaiseRequest)>,
        wm_tx: Option<wm_controller::Sender>,
        startup: Option<wm_controller::StartupToken>,
    ) {
        let handle = AppThreadHandle { requests_tx };
        match self.init(handle, info, startup) {
            InitResult::Initialized => {}
            InitResult::Ignored => return,
            InitResult::Failed => {
                notify_init_failed(wm_tx.as_ref(), self.pid);
                return;
            }
        }

        let this = RefCell::new(self);
        join!(
            Self::handle_incoming(&this, requests_rx, notifications_rx),
            Self::handle_raises(&this, raises_rx),
        );
    }

    async fn handle_incoming(
        this: &RefCell<Self>,
        mut requests_rx: Receiver<(Span, Request)>,
        mut notifications_rx: Receiver<(Element, String)>,
    ) {
        loop {
            // Process requests in batches so we can coalesce stale animation
            // frames. Requests are biased over notifications because during an
            // animation notifications for the animated windows are suspended
            // anyway, and we want to drain the whole backlog at once.
            let batch = select! {
                biased;
                req = requests_rx.recv() => {
                    let Some(req) = req else { break };
                    let mut batch = vec![req];
                    // Drain everything else that is already queued without
                    // blocking, so a slow app's backlog can collapse.
                    while let Ok(req) = requests_rx.try_recv() {
                        batch.push(req);
                    }
                    batch
                }
                notif = notifications_rx.recv() => {
                    let Some((elem, notif)) = notif else { break };
                    this.borrow_mut().handle_notification(elem, &notif);
                    continue;
                }
            };
            if Self::handle_request_batch(this, batch) {
                break;
            }
        }
    }

    /// Handles a batch of requests, then applies any animation frames that
    /// weren't already flushed by an [`Request::EndWindowAnimation`]. Returns
    /// whether the actor should terminate.
    fn handle_request_batch(this: &RefCell<Self>, batch: Vec<(Span, Request)>) -> bool {
        for (span, mut request) in batch {
            let mut this = this.borrow_mut();
            let _guard = span.enter();
            debug!(?this.bundle_id, ?this.pid, ?request, "Got request");
            match this.handle_request(&mut request) {
                Ok(should_terminate) if should_terminate => return true,
                Ok(_) => (),
                Err(accessibility::Error::Ax(AXError::CannotComplete))
                    if this.running_app.isTerminated() =>
                {
                    // The app does not appear to be running anymore.
                    // Normally this would be noticed by notification_center,
                    // but the notification doesn't always happen.
                    warn!(?this.bundle_id, ?this.pid, "Application terminated without notification");
                    // End the thread immediately so we don't keep logging errors.
                    this.send_event(Event::ApplicationThreadTerminated(this.pid));
                    return true;
                }
                Err(err) => {
                    warn!(?this.bundle_id, ?this.pid, ?request, "Error handling request: {err}");
                }
            }
        }
        this.borrow_mut().flush_all_frames();
        false
    }

    /// Applies the latest pending animation frame for `wid`, if any. See
    /// [`Request::AnimationFrame`].
    fn flush_frames(&mut self, wid: WindowId) -> Result<(), accessibility::Error> {
        let Some(PendingFrame { span, frame, set_size, txid }) = self.pending_frames.remove(&wid)
        else {
            return Ok(());
        };
        let _guard = span.enter();
        // Enhanced UI is already disabled for the animation, so there is no toggle
        // here, and we write once without retries to keep each frame cheap. The
        // deferred fixup in EndWindowAnimation corrects the final frame.
        let window = self.window_mut(wid)?;
        window.last_seen_txid = txid;
        if set_size {
            window.last_animation_frame = Some(frame);
            set_window_frame_once(&window.elem, frame)?;
        } else {
            trace("set_position", &window.elem, || {
                window.elem.set_position(frame.origin)
            })?;
        }
        Ok(())
    }

    /// Applies all pending animation frames, e.g. at the end of a batch.
    fn flush_all_frames(&mut self) {
        let wids: Vec<WindowId> = self.pending_frames.keys().copied().collect();
        for wid in wids {
            if let Err(e) = self.flush_frames(wid) {
                warn!(?wid, "Failed to apply animation frame: {e}");
            }
        }
    }

    // Raise requests from the client are queued into a separate channel to be
    // handled asynchronously. We handle one raise request at a time. Each
    // request has a CancellationToken in case the request is cancelled before
    // we get to it.
    async fn handle_raises(this: &RefCell<Self>, mut rx: Receiver<(Span, RaiseRequest)>) {
        while let Some((span, raise)) = rx.recv().await {
            let RaiseRequest(wids, token, sequence_id, quiet) = raise;
            match Self::handle_raise_request(this, wids.clone(), &token, sequence_id, quiet)
                .instrument(span)
                .await
            {
                Ok(()) => {}
                Err(RaiseError::RaiseCancelled) => {
                    // Activation was never requested, so report failure via
                    // `RaiseRequestFailed`.
                    debug!("Raise request cancelled before activating");
                    this.borrow().send_event(Event::RaiseRequestFailed {
                        windows: wids,
                        sequence_id,
                        quiet,
                    });
                }
                Err(RaiseError::RaiseCancelledAfterActivating) => {
                    // Activation was already requested and may still arrive, so
                    // shorten its attribution window instead of sending
                    // `RaiseRequestFailed`.
                    debug!("Raise request cancelled after activating");
                    this.borrow_mut().expire_pending_activation();
                }
                Err(e) => {
                    debug!("Raise request failed: {e}");
                    // Windows we didn't get to will never report completion,
                    // and the events the raise would have produced are
                    // suppressed, so tell the reactor the request is over.
                    this.borrow().send_event(Event::RaiseRequestFailed {
                        windows: wids,
                        sequence_id,
                        quiet,
                    });
                }
            }
        }
    }

    #[must_use]
    fn init(
        &mut self,
        handle: AppThreadHandle,
        info: AppInfo,
        startup: Option<wm_controller::StartupToken>,
    ) -> InitResult {
        static IGNORE_APPS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
            const APPS: &[&str] = &[
                "com.apple.AuthenticationServicesCore.AuthenticationServicesAgent",
                "com.apple.WindowManager",
                "com.apple.chronod",
                "com.apple.dock",
                "com.apple.universalcontrol",
            ];
            let mut set = HashSet::default();
            for app in APPS {
                set.insert(*app);
            }
            set
        });
        if let Some(id) = info.bundle_id.as_deref()
            && IGNORE_APPS.contains(id)
        {
            debug!(?self.pid, ?info, "Ignoring known app");
            return InitResult::Ignored;
        }

        if !self.register_app_notifs(&info, startup.is_some()) {
            info!(?self.pid, ?info, "Failed to register app notifications");
            return InitResult::Failed;
        }

        let _span = info_span!("init", ?info).entered();

        // Now that we will observe new window events, read the list of windows.
        let initial_window_elements = match self.app.windows() {
            Ok(elems) => elems,
            Err(err) => {
                debug!(?self.pid, ?err, "Failed to read initial windows");
                return if self.running_app.isTerminated()
                    || matches!(err, accessibility::Error::Ax(AXError::CannotComplete))
                {
                    InitResult::Failed
                } else {
                    InitResult::Ignored
                };
            }
        };

        // Process the list and register notifications on all windows.
        self.windows.reserve(initial_window_elements.len() as usize);
        let mut windows = Vec::with_capacity(initial_window_elements.len() as usize);
        for elem in initial_window_elements.iter() {
            let elem = elem.clone();
            let Some((info, wid)) = self.register_window(elem) else {
                continue;
            };
            windows.push((wid, info));
        }
        self.main_window = self.app.main_window().ok().and_then(|w| self.id(&w).ok());
        self.is_frontmost = self.app.frontmost().map(|b| b.value()).unwrap_or(false);

        let pid = self.pid;
        if self
            .ws_tx
            .try_send(window_server::Event::ApplicationLaunched {
                pid,
                handle,
                info,
                is_frontmost: self.is_frontmost,
                main_window: self.main_window,
                visible_windows: windows,
            })
            .is_err()
        {
            debug!(?pid, "Failed to send ApplicationLaunched event, exiting thread");
            return InitResult::Failed;
        };

        debug!("Initialized");
        InitResult::Initialized
    }

    fn register_app_notifs(&mut self, info: &AppInfo, is_startup: bool) -> bool {
        // Some apps do not respond to AX requests on startup. For these we
        // implement exponential backoff with a timeout.
        const EXTENDED_TIMEOUT_PREFIXES: &[&str] = &[
            "com.apple.dt.Xcode",
            "com.google.android.studio",
            "com.jetbrains.",
            "com.microsoft.teams",
            "org.gnu.Emacs",
        ];
        let timeout = ax::now()
            + match info.bundle_id.as_deref() {
                Some(id)
                    if EXTENDED_TIMEOUT_PREFIXES.iter().any(|prefix| id.starts_with(prefix)) =>
                {
                    Duration::from_secs(60)
                }
                _ if is_startup => Duration::from_secs(2),
                _ => Duration::from_secs(10),
            };
        let mut sleep_dur = Duration::from_millis(20);
        let mut sleep = || {
            let now = ax::now();
            let Some(remaining) = timeout.checked_duration_since(now).filter(|d| !d.is_zero())
            else {
                return false;
            };
            ax::sleep(Duration::min(sleep_dur, remaining));
            sleep_dur = Duration::min(sleep_dur * 2, Duration::from_secs(1));
            true
        };
        for notif in APP_NOTIFICATIONS {
            loop {
                match self.observer.add_notification(&self.app, notif) {
                    Ok(()) => break,
                    Err(accessibility::Error::Ax(AXError::NotificationAlreadyRegistered)) => {
                        debug!(
                            pid = ?self.pid,
                            "Watching app for {notif} was already registered; continuing"
                        );
                        break;
                    }
                    Err(err) => {
                        if self.running_app.isTerminated() {
                            debug!(
                                pid = ?self.pid,
                                "App terminated while registering app notifications"
                            );
                            return false;
                        }
                        debug!(pid = ?self.pid, ?err, "Watching app for {notif} failed");
                        if !sleep() {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Handles a request. Returns whether the actor should terminate.
    #[instrument(skip_all, fields(app = ?self.app, ?request))]
    fn handle_request(&mut self, request: &mut Request) -> Result<bool, accessibility::Error> {
        /// Disables enhanced ui on the window's app element, if enabled, while
        /// calling `f`.
        ///
        /// See docs for [`AXUIElementExt::enhanced_user_interface`].
        fn without_enhanced<R>(
            app: &AXUIElement,
            f: impl FnOnce() -> Result<R, accessibility::Error>,
        ) -> Result<R, accessibility::Error> {
            if let Ok(true) = app.enhanced_user_interface() {
                _ = trace("set_enhanced_user_interface(false)", app, || {
                    app.set_enhanced_user_interface(false)
                });
                let result = f();
                _ = trace("set_enhanced_user_interface(true)", app, || {
                    app.set_enhanced_user_interface(true)
                });
                return result;
            } else {
                f()
            }
        }
        match request {
            Request::Terminate => {
                CFRunLoop::current().unwrap().stop();
                self.send_event(Event::ApplicationThreadTerminated(self.pid));
                return Ok(true);
            }
            Request::GetVisibleWindows => {
                let window_elems = match self.app.windows() {
                    Ok(elems) => elems,
                    Err(e) => {
                        // Send an empty event so that any previously known
                        // windows for this app are cleared.
                        self.send_event(Event::WindowsDiscovered {
                            pid: self.pid,
                            new: Default::default(),
                            known_visible: Default::default(),
                        });
                        return Err(e);
                    }
                };
                let mut new = Vec::with_capacity(window_elems.len() as usize);
                let mut known_visible = Vec::with_capacity(window_elems.len() as usize);
                for elem in window_elems.iter() {
                    let elem = elem.clone();
                    if let Ok(id) = self.id(&elem) {
                        known_visible.push(id);
                        continue;
                    }
                    let Some((info, wid)) = self.register_window(elem) else {
                        continue;
                    };
                    new.push((wid, info));
                }
                self.send_event(Event::WindowsDiscovered {
                    pid: self.pid,
                    new,
                    known_visible,
                });
            }
            &mut Request::AnimationFrame { wid, frame, set_size, txid } => {
                // Coalesce to the latest frame per window, overwriting any earlier
                // pending one. Applied by flush_frames on EndWindowAnimation or at
                // the end of the batch. This skips stale frames that piled up while
                // the app or AX API was slow to respond.
                self.pending_frames.insert(
                    wid,
                    PendingFrame {
                        span: Span::current(),
                        frame,
                        set_size,
                        txid,
                    },
                );
            }
            &mut Request::SetWindowFrame(wid, frame, txid) => {
                let app_elem = &self.app.clone();
                let window = self.window_mut(wid)?;
                window.last_seen_txid = txid;
                without_enhanced(app_elem, || set_window_frame_with_retries(&window.elem, frame))?;
                let frame = trace("frame", &window.elem, || window.elem.frame())?;
                self.send_event(Event::WindowFrameChanged(
                    wid,
                    frame,
                    txid,
                    Requested(true),
                    None,
                ));
            }
            &mut Request::BeginWindowAnimation(wid) => {
                self.active_window_animations += 1;
                if self.active_window_animations == 1 {
                    self.restore_enhanced_ui_on_last_end =
                        match trace("enhanced_user_interface", &self.app, || {
                            self.app.enhanced_user_interface()
                        }) {
                            Ok(enabled) => enabled,
                            Err(_) => false,
                        };
                    if self.restore_enhanced_ui_on_last_end {
                        _ = trace("set_enhanced_user_interface", &self.app, || {
                            self.app.set_enhanced_user_interface(false)
                        });
                    }
                }
                let window = self.window_mut(wid)?;
                window.last_animation_frame = None;
                let elem = window.elem.clone();
                self.stop_notifications_for_animation(&elem);
            }
            &mut Request::EndWindowAnimation(wid) => {
                // Apply the latest pending frame for this window before ending the
                // animation, so the fixup below targets the final frame.
                if let Err(e) = self.flush_frames(wid) {
                    warn!(?wid, "Failed to flush animation frame on end: {e}");
                }
                let remaining_animations = if self.active_window_animations == 0 {
                    warn!(?wid, "Got EndWindowAnimation without a matching begin");
                    0
                } else {
                    self.active_window_animations -= 1;
                    self.active_window_animations
                };
                let Ok(window) = self.window_mut(wid) else {
                    if remaining_animations == 0 && self.restore_enhanced_ui_on_last_end {
                        _ = trace("set_enhanced_user_interface", &self.app, || {
                            self.app.set_enhanced_user_interface(true)
                        });
                        self.restore_enhanced_ui_on_last_end = false;
                    }
                    return Ok(false);
                };
                let last_animation_frame = window.last_animation_frame.take();
                let elem = window.elem.clone();
                let last_seen_txid = window.last_seen_txid;
                // Apply the deferred full-frame fixup while enhanced UI is still
                // disabled and before restarting notifications.
                if let Some(frame) = last_animation_frame {
                    if let Err(e) = set_window_frame_with_retries(&elem, frame) {
                        warn!("Failed to apply frame fixup after animation: {e}");
                    }
                }
                if remaining_animations == 0 && self.restore_enhanced_ui_on_last_end {
                    _ = trace("set_enhanced_user_interface", &self.app, || {
                        self.app.set_enhanced_user_interface(true)
                    });
                    self.restore_enhanced_ui_on_last_end = false;
                }
                self.restart_notifications_after_animation(&elem);
                let frame = trace("frame", &elem, || elem.frame())?;
                self.send_event(Event::WindowFrameChanged(
                    wid,
                    frame,
                    last_seen_txid,
                    Requested(true),
                    None,
                ));
            }
            &mut Request::Raise(ref wids, ref token, sequence_id, quiet) => {
                self.raises_tx
                    .send((
                        Span::current(),
                        RaiseRequest(wids.clone(), token.clone(), sequence_id, quiet),
                    ))
                    .unwrap();
            }
            &mut Request::FrameWritesDone(wid, txid) => {
                self.send_event(Event::WindowSettled(wid, txid));
            }
            &mut Request::CloseWindow(wid) => {
                let window = self.window(wid)?;
                trace("close_button", &window.elem, || window.elem.close_button())?.press()?;
            }
            &mut Request::WindowDestroyed(wid) => {
                self.on_window_destroyed(wid);
            }
        }
        Ok(false)
    }

    #[instrument(skip_all, fields(app = ?self.app, ?notif))]
    fn handle_notification(&mut self, elem: Element, notif: &str) {
        trace!(?notif, ?elem, "Got notification");
        #[allow(non_upper_case_globals)]
        #[forbid(non_snake_case)]
        match notif {
            kAXApplicationActivatedNotification | kAXApplicationDeactivatedNotification => {
                _ = self.on_activation_changed();
            }
            kAXMainWindowChangedNotification => {
                // A raise we started may be waiting on the activation event
                // that goes with this change. The app can report the new main
                // window first, so use the marker the raise left behind.
                let raised = self.take_pending_window_change();
                self.on_main_window_changed(raised);
            }
            kAXWindowCreatedNotification => {
                if self.id(&elem).is_ok() {
                    // We already registered this window because of an earlier event.
                    return;
                }
                let Some((window, wid)) = self.register_window(elem) else {
                    return;
                };
                self.send_ws_request(window_server::Event::WindowCreated(
                    wid,
                    window,
                    ax::get_mouse_state(),
                ));
            }
            kAXUIElementDestroyedNotification => {
                if let Some((&wid, _)) = self.windows.iter().find(|(_, w)| w.elem == elem) {
                    self.on_window_destroyed(wid);
                }
            }
            kAXWindowMovedNotification | kAXWindowResizedNotification => {
                // The difference between these two events isn't very useful to
                // expose. Anytime there's a resize we'll want to check the
                // position to see which corner the window was resized from. So
                // we always read and send the full frame since it's a single
                // request anyway.
                let Ok(wid) = self.id(&elem) else {
                    return;
                };
                let last_seen = self.window(wid).unwrap().last_seen_txid;
                let Ok(frame) = elem.frame() else {
                    return;
                };
                self.send_event(Event::WindowFrameChanged(
                    wid,
                    frame,
                    last_seen,
                    Requested(false),
                    Some(ax::get_mouse_state()),
                ));
            }
            kAXWindowMiniaturizedNotification | kAXWindowDeminiaturizedNotification => {
                if let Ok(wid) = self.id(&elem) {
                    self.send_ws_request(window_server::Event::WindowVisibilityChanged(wid));
                }
            }
            kAXTitleChangedNotification => {
                let Ok(wid) = self.id(&elem) else { return };
                let Ok(title) = elem.title() else { return };
                self.send_event(Event::WindowTitleChanged(wid, title.to_string().into()));
            }
            _ => {
                error!("Unhandled notification {notif:?} on {elem:#?}");
            }
        }
    }

    fn on_window_destroyed(&mut self, wid: WindowId) {
        if self.windows.remove(&wid).is_some() {
            self.send_event(Event::WindowDestroyed(wid));
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[allow(dead_code, reason = "used by Debug impls")]
enum RaiseError {
    #[error("raise request cancelled")]
    RaiseCancelled,
    #[error("raise request cancelled after asking for the activation")]
    RaiseCancelledAfterActivating,
    #[error("accessibility error: {0}")]
    AXError(#[from] accessibility::Error),
}

impl State {
    async fn handle_raise_request(
        this_ref: &RefCell<Self>,
        wids: Vec<WindowId>,
        token: &CancellationToken,
        sequence_id: SequenceId,
        quiet: Quiet,
    ) -> Result<(), RaiseError> {
        // This request could be handled out of order with respect to
        // later requests sent to other apps by the reactor. To avoid
        // raising ourselves after a later request was processed to
        // raise a different app, we check the raise token for cancellation.
        let check_cancel = || {
            if token.is_cancelled() {
                return Err(RaiseError::RaiseCancelled);
            }
            Ok(())
        };
        check_cancel()?;

        // This read acts as a "warm up" to make sure the app is responsive
        // before we hold the mutex. If there are many raise requests triggered
        // at once they will queue up in the mutex in FIFO order, starting with
        // the fastest app to respond.
        let Some(&first) = wids.first() else {
            warn!("Got empty list of wids to raise; this might misbehave");
            return Ok(());
        };
        let is_standard = {
            let this = this_ref.borrow();
            let window = this.window(first)?;
            window
                .elem
                .subrole()
                .map(|s| s.to_string() == kAXStandardWindowSubrole)
                .unwrap_or(false)
        };
        // Check for cancellation again in case the request took too long.
        check_cancel()?;

        // Enforce exclusivity in the following section. This is needed because
        // the `raise` method is only effective when the app is actually
        // frontmost. The lock ensures that concurrent requests do not
        // steal focus from us until we complete the raise action.
        let raise_lock = Arc::clone(&this_ref.borrow().raise_lock);
        let mut mutex_guard = Some(raise_lock.lock_owned().await);
        // Check for cancellation again in case acquiring the mutex took too long.
        check_cancel()?;
        let mut this = this_ref.borrow_mut();

        // Check whether the app thinks it is frontmost. This tells us whether
        // to expect an activation event. We read the value directly instead of
        // using the cached value because it's possible the cache is outdated.
        //
        // Note that it is still possible for the app to be outdated since the
        // window server is the source of truth. If the app thinks it is frontmost
        // but it isn't, we won't wait for the activation event triggered by
        // make_key_window as we should, which would arrive after a deactivation
        // event the app hasn't seen yet. The activation event won't be marked
        // as quiet when it's sent to the reactor, and our raise action below
        // might be ineffective if it happens before the activation takes
        // effect.
        //
        // If the app thinks it isn't frontmost but it is, it will get a
        // notification soon and we'll match out against it, incorrectly marking
        // it as quiet. Otherwise nothing bad happens.
        let is_frontmost: bool = trace("is_frontmost", &this.app, || this.app.frontmost())?.value();
        // Check for cancellation before activating so a cancelled raise
        // releases `raise_lock` sooner.
        check_cancel()?;

        // Make this the key window. This ensures that the window has focus and
        // can receive keyboard events, and activates the app if it isn't
        // already. It does nothing to the window order.
        //
        // Note that this uses private APIs for multi-screen support. If those
        // stop working we would replace it with NSRunningApplication. We might
        // be able to make assumptions about the state after calling
        // make_key_window, but try to avoid that because we would not have the
        // same guarantees with NSRunningApplication, which dispatches a request
        // to the application and does not wait for it to complete.
        let wsid = WindowServerId::try_from(&*this.window(first)?.elem)?;
        // Check for cancellation again before calling `make_key_window`.
        check_cancel()?;
        let make_key_result = ax::make_key_window(this.pid, wsid);
        if make_key_result.is_err() {
            warn!(?this.pid, "Failed to activate app");
        }

        // We should be getting an activation event from make_key_window. Record
        // the activation so we can match against its notification and correctly
        // mark it as quiet, and wait for it so we know the raise action below
        // will be effective.
        //
        // Workaround: Don't expect activation events for non-standard windows
        // or we may time out waiting for them.
        if !is_frontmost && make_key_result.is_ok() && is_standard {
            // `quiet` only applies if the first window is also the last.
            // Windows before the last are always quiet.
            let quiet_first = if wids.len() == 1 { quiet } else { Quiet::Yes };
            Self::wait_for_activation(this, quiet_first, sequence_id, first, &token).await?;
            this = this_ref.borrow_mut();
        } else {
            // Don't expect an activation event; send the raise completion right
            // away.
            trace!(
                "Not awaiting activation event. is_frontmost={is_frontmost:?} \
                make_key_result={make_key_result:?} is_standard={is_standard:?}"
            )
        }

        // Raise each window to be on top. This only affects the global window
        // order if the app is already frontmost. Otherwise it affects the
        // order of windows within that app only.
        for (i, &wid) in wids.iter().enumerate() {
            debug_assert_eq!(wid.pid, this.pid);
            let window = this.window(wid)?;
            trace("raise", &window.elem, || window.elem.raise())?;

            // TODO: Check the frontmost (layer 0) window of the window server and retry if necessary.

            trace!("Sending completion");
            this.send_event(Event::RaiseCompleted { window_id: wid, sequence_id });

            let is_last = i + 1 == wids.len();
            let quiet_window = if is_last {
                // At this point we should be able to unlock the mutex and let
                // another app go. Other apps won't interfere with reading our
                // main window below, and if another raise request is queued for
                // this app, it won't be processed until we return.
                mutex_guard.take();
                quiet
            } else {
                // `quiet` only applies to the last window. The ones below it
                // should always be quiet.
                Quiet::Yes
            };

            // Observe the main window change and send the event if applicable.
            let main_window = this.on_main_window_changed(Some((wid, quiet_window, sequence_id)));
            if main_window != Some(wid) {
                let desired = this.window(wid).map(|w| &w.elem).ok();
                if let Some(id) = main_window
                    && let Ok(window) = this.window(id)
                    && !window.is_standard
                {
                    // For non-standard windows we normally suppress this log.
                    debug!(
                        "Raise request failed to raise {desired:?} (non-standard); \
                        instead got main_window={main_window:?}",
                    );
                } else {
                    warn!(
                        "Raise request failed to raise {desired:?}; \
                        instead got main_window={main_window:?}",
                    );
                };
            }
        }

        Ok(())
    }

    /// Take the expected main window, `Quiet` flag, and sequence id from an
    /// in-flight raise.
    ///
    /// Only applies to one main window change. A cancelled raise can leave this
    /// set with no activation event coming to consume it, and the user may
    /// focus the same window before it ages out.
    fn take_pending_window_change(&mut self) -> Option<(WindowId, Quiet, SequenceId)> {
        let pending = self.last_activated.as_mut()?;
        if ax::now() >= pending.deadline {
            return None;
        }
        Some((pending.window.take()?, pending.quiet, pending.sequence_id))
    }

    /// Shortens the window in which an activation is attributed to a raise that
    /// was cancelled.
    ///
    /// The activation we asked for is already on its way, so it arrives well
    /// within the grace period. If it never arrives, the app can still be
    /// activated by the user, and that activation is not ours to quiet.
    fn expire_pending_activation(&mut self) {
        let Some(pending) = self.last_activated.as_mut() else {
            return;
        };
        pending.deadline = pending.deadline.min(ax::now() + CANCELLED_ACTIVATION_GRACE);
    }

    /// Read the main window and report it if it changed. Attribute a match
    /// with `raised` to that raise sequence and `Quiet` flag.
    fn on_main_window_changed(
        &mut self,
        raised: Option<(WindowId, Quiet, SequenceId)>,
    ) -> Option<WindowId> {
        // Always read back the main window instead of getting it from an event,
        // in case the event is stale. This is necessary because we sometimes
        // manufacture events and don't want them to be incorrectly interleaved.
        let elem = match trace("main_window", &self.app, || optional(self.app.main_window())) {
            Ok(Some(elem)) => elem,
            Ok(None) => return None,
            Err(e) => {
                error!("Failed to read main window: {e}");
                return None;
            }
        };
        // Often we get this event for new windows before the WindowCreated
        // notification. If that happens, register it and send the corresponding
        // event here.
        let wid = match self.id(&elem).ok() {
            Some(wid) => wid,
            None => {
                let Some((info, wid)) = self.register_window(elem) else {
                    warn!(?self.pid, "Got MainWindowChanged on unknown window");
                    return None;
                };
                self.send_ws_request(window_server::Event::WindowCreated(
                    wid,
                    info,
                    ax::get_mouse_state(),
                ));
                wid
            }
        };
        // Suppress redundant events. This is so we don't repeat an event that
        // was manufactured as a quiet event before.
        if self.main_window == Some(wid) {
            return Some(wid);
        }
        self.main_window = Some(wid);
        let (quiet, cause) = match raised {
            Some((id, quiet, sequence_id)) if id == wid => (quiet, Cause::Raise(sequence_id)),
            _ => (Quiet::No, Cause::Other),
        };
        self.send_ws_request(window_server::Event::ApplicationMainWindowChanged(
            self.pid,
            Some(wid),
            quiet,
            cause,
        ));
        Some(wid)
    }

    fn on_activation_changed(&mut self) -> Result<(), accessibility::Error> {
        // Regardless of the notification we received, read the current activation
        // and base our event on that. This has the effect of "collapsing" old
        // stale events.
        //
        // TODO: I'm not sure this is necessary, for activation events at least.
        let is_frontmost: bool = trace("is_frontmost", &self.app, || self.app.frontmost())?.value();
        let old_frontmost = std::mem::replace(&mut self.is_frontmost, is_frontmost);
        debug!(
            "on_activation_changed, pid={:?}, is_frontmost={:?}, old_frontmost={:?}",
            self.pid, is_frontmost, old_frontmost
        );

        let event = if !is_frontmost {
            Event::ApplicationDeactivated(self.pid)
        } else {
            // Suppress events from our own activation by attempting to match up
            // the event with `self.last_activated`.
            //
            // It's important to do this even if the event is getting
            // "collapsed" anyway. If the raise action sets self.last_activated
            // it's because it observed the app not being frontmost, and even if
            // we haven't, we need to tell it that the app is activated again.
            let (quiet_activation, raised, cause) = match self.last_activated.take() {
                // Since it is possible for an activation to not happen for some
                // reason, we are stuck with using a timeout so we don't
                // suppress real events in the future.
                //
                // A cancelled raise only shortens the deadline. If
                // last_activated was set, it's because we initiated an
                // activation event, so we still want to mark it as quiet if
                // applicable.
                Some(pending) if ax::now() < pending.deadline => {
                    // Initiated by us.
                    trace!("by us");
                    _ = pending.done.send(());
                    let raised =
                        pending.window.map(|wid| (wid, pending.quiet, pending.sequence_id));
                    (pending.quiet, raised, Cause::Raise(pending.sequence_id))
                }
                _ => {
                    // Initiated by the user or system.
                    trace!("by user");
                    (Quiet::No, None, Cause::Other)
                }
            };

            // We often get this notification before getting the main window
            // changed notification. First read the main window and send a
            // notification if it changed.
            self.on_main_window_changed(raised);

            Event::ApplicationActivated(self.pid, quiet_activation, cause)
        };

        if old_frontmost != is_frontmost {
            self.send_event(event);
        }
        Ok(())
    }

    async fn wait_for_activation(
        mut this: RefMut<'_, Self>,
        quiet_activation: Quiet,
        sequence_id: SequenceId,
        window: WindowId,
        token: &CancellationToken,
    ) -> Result<(), RaiseError> {
        let (tx, rx) = oneshot::channel();
        this.last_activated = Some(PendingActivation {
            deadline: ax::now() + ACTIVATION_TIMEOUT,
            quiet: quiet_activation,
            sequence_id,
            window: Some(window),
            done: tx,
        });
        drop(this); // Don't use RefCell across await.
        trace!("Awaiting activation");
        select! {
            _ = rx => {}
            _ = token.cancelled() => {
                debug!("Raise cancelled while awaiting activation event");
                return Err(RaiseError::RaiseCancelledAfterActivating);
            }
        }
        trace!("Activation complete");
        Ok(())
    }

    #[must_use]
    fn register_window(&mut self, elem: Element) -> Option<(WindowInfo, WindowId)> {
        let Ok(info) = WindowInfo::try_from(&*elem) else {
            return None;
        };

        let wsid = WindowServerId::try_from(&*elem)
            .or_else(|e| {
                if self.bundle_id.as_deref() == Some("com.apple.finder")
                    && let Ok(role) = elem.role()
                    && role == CFString::from_static_str("AXScrollArea")
                {
                    // Finder has a weird window like this; maybe the desktop.
                    Err(e)
                } else {
                    info!("Could not get window server id for {elem:?}: {e}");
                    Err(e)
                }
            })
            .ok();
        if !register_notifs(&elem, self, wsid) {
            return None;
        }
        let wid = wsid.and_then(|id| WindowId::with_wsid(self.pid, id)).unwrap_or_else(|| {
            self.last_window_idx += 1;
            WindowId::with_manual_index(self.pid, self.last_window_idx)
        });
        let old = self.windows.insert(
            wid,
            WindowState {
                elem,
                last_seen_txid: TransactionId::default(),
                is_standard: info.is_standard,
                last_animation_frame: None,
            },
        );
        assert!(old.is_none(), "Duplicate window id {wid:?}");
        if let Some(wsid) = wsid
            && let Some(requests_tx) = self.requests_tx.upgrade()
        {
            _ = self.ws_tx.send(window_server::Event::RegisterWindow(
                wsid,
                wid,
                AppThreadHandle { requests_tx },
            ));
        }
        return Some((info, wid));

        fn register_notifs(win: &AXUIElement, state: &State, wsid: Option<WindowServerId>) -> bool {
            // Filter out elements that aren't regular windows.
            match win.role() {
                Ok(role) if role.to_string() == kAXWindowRole => (),
                _ => return false,
            }
            for notif in WINDOW_NOTIFICATIONS {
                let res = state.observer.add_notification(win, notif);
                if let Err(err) = res {
                    warn!(?wsid, ?win, "Watching window failed: {err}");
                    return false;
                }
            }
            true
        }
    }

    fn send_event(&self, event: Event) {
        self.ws_tx.send(window_server::Event::ReactorEvent(event));
    }

    fn send_ws_request(&self, event: window_server::Event) {
        _ = self.ws_tx.send(event);
    }

    fn window(&self, wid: WindowId) -> Result<&WindowState, accessibility::Error> {
        assert_eq!(wid.pid, self.pid);
        self.windows.get(&wid).ok_or(accessibility::Error::NotFound)
    }

    fn window_mut(&mut self, wid: WindowId) -> Result<&mut WindowState, accessibility::Error> {
        assert_eq!(wid.pid, self.pid);
        self.windows.get_mut(&wid).ok_or(accessibility::Error::NotFound)
    }

    fn id(&self, elem: &AXUIElement) -> Result<WindowId, accessibility::Error> {
        if let Ok(id) = WindowServerId::try_from(elem)
            && let Some(wid) = WindowId::with_wsid(self.pid, id)
        {
            if self.windows.contains_key(&wid) {
                return Ok(wid);
            }
        } else if let Some((&wid, _)) = self.windows.iter().find(|(_, w)| &*w.elem == elem) {
            return Ok(wid);
        }
        Err(accessibility::Error::NotFound)
    }

    fn stop_notifications_for_animation(&self, elem: &AXUIElement) {
        for notif in WINDOW_ANIMATION_NOTIFICATIONS {
            let res = self.observer.remove_notification(elem, notif);
            if let Err(err) = res {
                // There isn't much we can do here except log and keep going.
                debug!(?notif, ?elem, "Removing notification failed with error {err}");
            }
        }
    }

    fn restart_notifications_after_animation(&self, elem: &AXUIElement) {
        for notif in WINDOW_ANIMATION_NOTIFICATIONS {
            let res = self.observer.add_notification(elem, notif);
            if let Err(err) = res {
                // There isn't much we can do here except log and keep going.
                debug!(?notif, ?elem, "Adding notification failed with error {err}");
            }
        }
    }
}

fn notify_init_failed(wm_tx: Option<&wm_controller::Sender>, pid: pid_t) {
    if let Some(wm_tx) = wm_tx {
        _ = wm_tx.send((Span::current(), wm_controller::WmEvent::AppInitFailed(pid)));
    }
}

fn app_thread_main(
    pid: pid_t,
    info: AppInfo,
    ws_tx: window_server::Sender,
    wm_tx: Option<wm_controller::Sender>,
    startup: Option<wm_controller::StartupToken>,
) {
    static RAISE_LOCK: LazyLock<RaiseLock> = LazyLock::new(RaiseLock::default);
    if let Some(task) = app_task(pid, info, ws_tx, wm_tx, startup, Arc::clone(&RAISE_LOCK)) {
        Executor::run(task);
    }
}

/// Set up the actor for an app. Return the task that runs it, or `None` if
/// the app can't be managed.
///
/// The task must run on the thread this is called on.
pub(crate) fn app_task(
    pid: pid_t,
    info: AppInfo,
    ws_tx: window_server::Sender,
    wm_tx: Option<wm_controller::Sender>,
    startup: Option<wm_controller::StartupToken>,
    raise_lock: RaiseLock,
) -> Option<impl Future<Output = ()>> {
    let app = AXUIElement::application(pid);
    let Some(running_app) = ax::running_app(pid) else {
        info!(?pid, "Making NSRunningApplication failed; exiting app thread");
        notify_init_failed(wm_tx.as_ref(), pid);
        return None;
    };
    let bundle_id = running_app.bundleIdentifier();

    let Ok(is_xpc) = ax::is_xpc(pid) else {
        info!(?pid, ?bundle_id, "Could not get ProcessInfo; exiting app thread");
        notify_init_failed(wm_tx.as_ref(), pid);
        return None;
    };
    if is_xpc {
        // XPC processes are not supposed to have windows so at best they are
        // extra work and noise. Worse, Apple's QuickLookUIService reports
        // having standard windows (these seem to be for Finder previews), but
        // they are non-standard and unmanageable.
        debug!(?pid, ?bundle_id, "Filtering out XPC process");
        return None;
    }

    // Set up the observer callback.
    let Ok(observer) = Observer::new(pid) else {
        info!(?pid, ?bundle_id, "Making observer failed; exiting app thread");
        notify_init_failed(wm_tx.as_ref(), pid);
        return None;
    };
    let (notifications_tx, notifications_rx) = channel();
    let observer =
        observer.install(move |elem, notif| _ = notifications_tx.send((elem, notif.to_owned())));

    // Create our app state.
    let (raises_tx, raises_rx) = channel();
    let (requests_tx, requests_rx) = channel();
    let state = State {
        pid,
        running_app,
        bundle_id: info.bundle_id.clone(),
        app: app.clone(),
        observer,
        ws_tx,
        requests_tx: requests_tx.downgrade(),
        windows: HashMap::default(),
        last_window_idx: 0,
        main_window: None,
        last_activated: None,
        is_frontmost: false,
        raises_tx,
        raise_lock,
        active_window_animations: 0,
        restore_enhanced_ui_on_last_end: false,
        pending_frames: HashMap::default(),
    };

    Some(state.run(
        info,
        requests_tx,
        requests_rx,
        notifications_rx,
        raises_rx,
        wm_tx,
        startup,
    ))
}

pub(crate) const SET_WINDOW_FRAME_RETRIES: usize = 3;
const SET_WINDOW_FRAME_RETRY_DELAY: Duration = Duration::from_millis(5);

fn set_window_frame_once(window: &AXUIElement, frame: CGRect) -> Result<(), accessibility::Error> {
    trace("set_size", window, || window.set_size(frame.size))?;
    trace("set_position", window, || window.set_position(frame.origin))?;
    Ok(())
}

fn set_window_frame_with_retries(
    window: &AXUIElement,
    frame: CGRect,
) -> Result<(), accessibility::Error> {
    // macOS may reject a move or resize if not enough of the window is on the
    // screen (relative to its size). There have also been race conditions
    // observed. We just apply multiple retries to work around this.
    // See https://github.com/tmandry/glide/issues/166.
    //
    // We could skip this retry logic if the window remains on the same screen.
    let requested = frame;
    let mut observed = requested;
    for attempt in 1..=SET_WINDOW_FRAME_RETRIES {
        set_window_frame_once(window, frame)?;
        observed = trace("frame", window, || window.frame())?;
        if observed.same_as(requested) {
            return Ok(());
        }

        if attempt < SET_WINDOW_FRAME_RETRIES {
            debug!(
                attempt,
                retries = SET_WINDOW_FRAME_RETRIES,
                ?requested,
                ?observed,
                "Retrying window frame set because observed frame differs from requested frame"
            );
            ax::sleep(SET_WINDOW_FRAME_RETRY_DELAY);
        }
    }

    warn!(
        retries = SET_WINDOW_FRAME_RETRIES,
        ?requested,
        ?observed,
        "Window frame still differs from requested frame after retries"
    );
    Ok(())
}

fn trace<T>(
    desc: &'static str,
    elem: &AXUIElement,
    f: impl FnOnce() -> Result<T, accessibility::Error>,
) -> Result<T, accessibility::Error> {
    let start = Instant::now();
    let out = f();
    let end = Instant::now();
    // FIXME: ?elem here can change system behavior because it sends requests
    // to the app.
    trace!(time = ?(end - start), /*?elem,*/ "{desc:12}");
    if let Err(err) = &out {
        WARNINGS_SEEN.with_borrow_mut(|seen| {
            // TODO: Optimize this once upstream implements PartialEq, Hash.
            let err_str = err.to_string();
            if seen.insert((desc, err_str)) {
                warn!("{desc} failed with {err} for element {elem:?}. Future warnings will be surpressed.");
            }
        });
    }
    out
}

thread_local! {
    static WARNINGS_SEEN: RefCell<HashSet<(&'static str, String)>> = RefCell::new(Default::default());
}

/// Converts AXError::NoValue to None.
fn optional<T>(val: Result<T, accessibility::Error>) -> Result<Option<T>, accessibility::Error> {
    if let Err(accessibility::Error::Ax(AXError::NoValue)) = val {
        return Ok(None);
    }
    val.map(Some)
}
