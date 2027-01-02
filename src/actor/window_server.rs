// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::cell::RefCell;
use std::mem;
use std::rc::{Rc, Weak};
use std::time::Duration;

use objc2::MainThreadMarker;
use tracing::{debug, instrument, warn};

use crate::actor::app::{self, AppInfo, AppThreadHandle, Quiet, WindowInfo};
use crate::actor::{self, reactor, space_manager, wm_controller};
use crate::collections::HashMap;
pub use crate::sys::app::pid_t;
use crate::sys::event::MouseState;
use crate::sys::screen::{NSScreenInfo, ScreenCache, ScreenInfo, SpaceId};
use crate::sys::window_server::{
    self as sys_ws, SkylightConnection, SkylightNotifier, WindowId, WindowServerId,
    WindowsOnScreen, kCGSWindowIsTerminated, kCGSWindowIsVisible,
};

/// CGWindowLevel values for windows we care about. Everything else (e.g.
/// status bar items, screensavers, system overlays) is filtered out early.
const LAYER_NORMAL: i32 = 0; // kCGNormalWindowLevel
const LAYER_FLOATING: i32 = 3; // kCGFloatingWindowLevel
const LAYER_STATUS: i32 = 8; // kCGStatusWindowLevel (used by some panels)

// ---------------------------------------------------------------------------
// WindowServer – off main thread
// ---------------------------------------------------------------------------

/// Actor that takes events from app actors and adds information from the window
/// server before sending them on to the Reactor via the SpaceManager.
pub struct WindowServer {
    screen_cache: ScreenCache,
    /// Window server IDs and layers currently visible on screen.
    visible_windows: Vec<(WindowServerId, i32)>,
    sm_tx: space_manager::Sender,
    wm_tx: wm_controller::Sender,
    skylight_tx: SkylightSender,
    screen_config_retry_attempt: u8,
    screen_config_retry_pending: bool,
    /// The screen configuration last sent downstream.
    last_screen_config: Option<ScreenConfig>,
}

/// A screen configuration, along with the window order it was sent with.
#[derive(Clone, PartialEq)]
struct ScreenConfig {
    screens: Vec<ScreenInfo>,
    spaces: Vec<Option<SpaceId>>,
    visible: Vec<WindowServerId>,
}

#[derive(Debug)]
pub enum Event {
    // Sent by the NotificationCenter actor.
    /// Screen configuration changed. Carries NSScreenInfo gathered on the main thread.
    ScreenParametersChanged(Vec<NSScreenInfo>),
    /// A display snapshot requested after a transiently inconsistent update.
    RetryScreenParameters {
        attempt: u8,
        screens: Vec<NSScreenInfo>,
    },
    /// The active space changed.
    SpaceChanged,

    // Sent by the App actor.
    /// This is to work around a bug introduced in macOS Sequoia where
    /// kAXUIElementDestroyedNotification is not always sent correctly.
    ///
    /// See https://github.com/glide-wm/glide/issues/10.
    RegisterWindow(WindowServerId, WindowId, AppThreadHandle),
    /// A new window was created.
    WindowCreated(WindowId, WindowInfo, MouseState),
    /// The main window of an application changed.
    ApplicationMainWindowChanged(pid_t, Option<WindowId>, Quiet),
    /// A window was minimized or unminimized.
    WindowVisibilityChanged(WindowId),
    ApplicationLaunched {
        pid: pid_t,
        handle: AppThreadHandle,
        info: AppInfo,
        is_frontmost: bool,
        main_window: Option<WindowId>,
        visible_windows: Vec<(WindowId, WindowInfo)>,
    },
    /// Reactor event passthrough.
    ///
    /// All reactor events go through us so they reach the reactor in the
    /// correct order with respect to the other events above.
    ReactorEvent(reactor::Event),
    /// Sent by SkylightWatcher after subscribing to notifications for `wsid`.
    SkylightWindowTracked(WindowServerId, WindowId),
    /// Sent by SkylightWatcher when SkyLight reports `wsid` became visible.
    SkylightWindowVisible(WindowServerId, WindowId),
    /// Sent by SpaceManager when it needs a fresh window list (e.g. after
    /// toggling a space or exiting expose).
    RequestSpaceRefresh,
}

pub type Sender = actor::Sender<Event>;
pub type Receiver = actor::Receiver<Event>;

impl WindowServer {
    pub fn new(
        sm_tx: space_manager::Sender,
        wm_tx: wm_controller::Sender,
        skylight_tx: SkylightSender,
    ) -> Self {
        Self {
            screen_cache: ScreenCache::new(),
            visible_windows: vec![],
            sm_tx,
            wm_tx,
            skylight_tx,
            screen_config_retry_attempt: 0,
            screen_config_retry_pending: false,
            last_screen_config: None,
        }
    }

    pub async fn run(mut self, mut events_rx: Receiver) {
        while let Some((span, event)) = events_rx.recv().await {
            let _span = span.entered();
            self.on_event(event);
        }
    }

    #[instrument(skip(self))]
    pub(crate) fn on_event(&mut self, event: Event) {
        match event {
            Event::RegisterWindow(wsid, wid, tx) => {
                self.skylight_tx.send(SkylightRequest::TrackWindow(wsid, wid, tx));
            }
            Event::ScreenParametersChanged(ns_screens) => self.handle_screen_parameters(ns_screens),
            Event::RetryScreenParameters { attempt, screens } => {
                if !self.screen_config_retry_pending || attempt != self.screen_config_retry_attempt
                {
                    return;
                }
                self.screen_config_retry_pending = false;
                self.screen_config_retry_attempt += 1;
                self.handle_screen_parameters(screens);
            }
            Event::SpaceChanged | Event::RequestSpaceRefresh => {
                let spaces = self.screen_spaces();
                let on_screen = self.get_windows_for_spaces(&spaces);
                self.sm_tx.send(space_manager::Event::SpaceChanged(spaces, on_screen));
            }
            Event::WindowCreated(wid, info, mouse_state) => {
                let pid = wid.pid;
                let sys_id = info.sys_id;
                let server_info = sys_id.and_then(|wsid| self.get_window(wsid));
                self.send_reactor_event(reactor::Event::WindowCreated(
                    wid,
                    info,
                    mouse_state,
                    server_info,
                ));
                self.send_windows_on_screen_if_changed(Some(pid));
                // Wait for SkyLight visibility before telling the reactor about
                // a window the window server has not placed yet.
                if sys_id.is_none_or(|wsid| self.is_visible(wsid)) {
                    self.send_reactor_event(reactor::Event::WindowBecameVisible(wid));
                }
            }
            Event::SkylightWindowTracked(wsid, wid) => {
                if !self.is_visible(wsid) {
                    self.send_windows_on_screen_if_changed(Some(wid.pid));
                }
                if self.is_visible(wsid) {
                    self.send_reactor_event(reactor::Event::WindowBecameVisible(wid));
                }
            }
            Event::SkylightWindowVisible(wsid, wid) => {
                self.send_windows_on_screen_if_changed(Some(wid.pid));
                if self.is_visible(wsid) {
                    self.send_reactor_event(reactor::Event::WindowBecameVisible(wid));
                }
            }
            Event::ApplicationMainWindowChanged(pid, wid, quiet) => {
                self.send_windows_on_screen_if_changed(Some(pid));
                self.send_reactor_event(reactor::Event::ApplicationMainWindowChanged(
                    pid, wid, quiet,
                ));
            }
            Event::WindowVisibilityChanged(window_id) => {
                self.send_windows_on_screen_if_changed(Some(window_id.pid));
            }
            Event::ApplicationLaunched {
                pid,
                handle,
                info,
                is_frontmost,
                main_window,
                visible_windows,
            } => {
                let spaces = self.screen_spaces();
                let on_screen = self.get_windows_for_spaces(&spaces);
                self.send_reactor_event(reactor::Event::WindowsOnScreenUpdated {
                    pid: Some(pid),
                    on_screen,
                });
                self.send_reactor_event(reactor::Event::ApplicationLaunched {
                    pid,
                    handle,
                    info,
                    is_frontmost,
                    main_window,
                    visible_windows,
                });
            }
            Event::ReactorEvent(event) => {
                if let reactor::Event::ApplicationActivated(pid, _) = event {
                    self.send_windows_on_screen_if_changed(Some(pid));
                }
                self.send_reactor_event(event);
            }
        }
    }

    // Returns the screen spaces, leaving out native fullscreen spaces, which aren't managed.
    #[cfg(not(test))]
    fn screen_spaces(&self) -> Vec<Option<SpaceId>> {
        self.screen_cache
            .get_screen_spaces()
            .into_iter()
            .map(|space| {
                space.filter(|&space| !crate::sys::screen::is_native_fullscreen_space(space))
            })
            .collect()
    }

    #[cfg(test)]
    fn screen_spaces(&self) -> Vec<Option<SpaceId>> {
        with_mock_system(|sys| sys.screen_spaces())
            .unwrap_or_else(|| MOCK_SCREEN_SPACES.with(|s| s.borrow().clone()))
    }

    fn handle_screen_parameters(&mut self, ns_screens: Vec<NSScreenInfo>) {
        let Some((screens, converter)) = self.screen_cache.update_screen_config(ns_screens) else {
            self.schedule_screen_config_retry();
            return;
        };
        self.screen_config_retry_attempt = 0;
        self.screen_config_retry_pending = false;

        // The system has been observed to send long runs of this notification
        // with no actual change; drop them here so the rest of the system never
        // sees them. The windows on screen have to be unchanged too: an
        // identical configuration is also reported after the system restacks
        // windows, and that is our cue to put them back. Compare the order
        // alone, so windows that are merely moving don't count as a change.
        let spaces = self.screen_spaces();
        let on_screen = self.get_windows_for_spaces(&spaces);
        let config = ScreenConfig {
            screens,
            spaces,
            visible: on_screen.visible.clone(),
        };
        if self.last_screen_config.as_ref() == Some(&config) {
            debug!("Screen configuration is unchanged");
            return;
        }
        self.last_screen_config = Some(config.clone());
        let ScreenConfig { screens, spaces, .. } = config;

        self.sm_tx.send(space_manager::Event::ScreenParametersChanged {
            screens: screens.iter().map(|s| s.id).collect(),
            frames: screens.iter().map(|s| s.visible_frame).collect(),
            converter,
            spaces,
            scale_factors: screens.iter().map(|s| s.scale_factor).collect(),
            on_screen,
        });
    }

    fn schedule_screen_config_retry(&mut self) {
        const RETRY_DELAYS: [Duration; 3] = [
            Duration::from_millis(100),
            Duration::from_millis(250),
            Duration::from_millis(500),
        ];
        if self.screen_config_retry_pending {
            return;
        }
        let attempt = self.screen_config_retry_attempt;
        let Some(&delay) = RETRY_DELAYS.get(attempt as usize) else {
            warn!(attempt, "Giving up on inconsistent screen configuration");
            // Start over, so that the next inconsistent update gets its own
            // retries. Otherwise the counter stays exhausted until some later
            // update happens to succeed.
            self.screen_config_retry_attempt = 0;
            return;
        };
        self.screen_config_retry_pending = true;
        let wm_tx = self.wm_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            _ = wm_tx.send((
                tracing::Span::none(),
                wm_controller::WmEvent::RefreshScreenParameters(attempt),
            ));
        });
    }

    /// Queries the window server for visible windows and sends a
    /// `WindowsOnScreenUpdated` event if the list or any window's layer changed.
    fn send_windows_on_screen_if_changed(&mut self, pid: Option<pid_t>) {
        let prev = mem::take(&mut self.visible_windows);
        let spaces = self.screen_spaces();
        let on_screen = self.get_windows_for_spaces(&spaces);
        if self.visible_windows != prev {
            self.send_reactor_event(reactor::Event::WindowsOnScreenUpdated { pid, on_screen });
        }
    }

    fn get_windows_for_spaces(&mut self, spaces: &[Option<SpaceId>]) -> WindowsOnScreen {
        let space_ids: Vec<SpaceId> = spaces.iter().copied().flatten().collect();
        let windows: Vec<_> = self
            .query_windows_for_spaces(&space_ids)
            .into_iter()
            .filter(|w| matches!(w.layer, LAYER_NORMAL | LAYER_FLOATING | LAYER_STATUS))
            .collect();
        self.visible_windows = windows.iter().map(|w| (w.id, w.layer)).collect();
        WindowsOnScreen::new(windows)
    }

    #[cfg(not(test))]
    fn query_windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo> {
        sys_ws::get_windows_for_spaces(spaces)
    }

    #[cfg(test)]
    fn query_windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo> {
        with_mock_system(|sys| sys.windows_for_spaces(spaces)).unwrap_or_else(|| {
            MOCK_VISIBLE_WINDOWS.with(|w| {
                w.borrow()
                    .iter()
                    .filter(|win| win.spaces.iter().any(|s| spaces.contains(s)))
                    .cloned()
                    .collect()
            })
        })
    }

    #[cfg(not(test))]
    fn get_window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo> {
        sys_ws::get_window(wsid)
    }

    #[cfg(test)]
    fn get_window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo> {
        with_mock_system(|sys| sys.window(wsid)).unwrap_or_else(|| {
            MOCK_WINDOWS.with(|w| w.borrow().iter().find(|w| w.id == wsid).cloned())
        })
    }

    fn is_visible(&self, wsid: WindowServerId) -> bool {
        self.visible_windows.iter().any(|&(id, _)| id == wsid)
    }

    fn send_reactor_event(&self, event: reactor::Event) {
        self.sm_tx.send(space_manager::Event::ReactorEvent(event));
    }
}

// ---------------------------------------------------------------------------
// SkylightWatcher – main thread only
// ---------------------------------------------------------------------------

/// Watches for Skylight window-server events. Requires the main thread because
/// of `SkylightConnection`.
pub struct SkylightWatcher(Rc<RefCell<SkylightWatcherState>>);

struct SkylightWatcherState {
    connection: SkylightConnection,
    notifiers: Vec<SkylightNotifier>,
    weak_self: Weak<RefCell<Self>>,
    ws_tx: Sender,
    /// Registered windows (for SkyLight destruction and visibility tracking).
    registered_windows: HashMap<WindowServerId, (WindowId, AppThreadHandle)>,
}

/// Commands sent from the reactor-thread `WindowServer` to the main-thread
/// `SkylightWatcher`.
#[derive(Debug)]
pub enum SkylightRequest {
    TrackWindow(WindowServerId, WindowId, AppThreadHandle),
}

pub type SkylightSender = actor::Sender<SkylightRequest>;
pub type SkylightReceiver = actor::Receiver<SkylightRequest>;

impl SkylightWatcher {
    pub fn new(mtm: MainThreadMarker, ws_tx: Sender) -> Self {
        Self(Rc::new_cyclic(
            |weak_self: &Weak<RefCell<SkylightWatcherState>>| {
                let mut state = SkylightWatcherState {
                    connection: SkylightConnection::new(mtm),
                    notifiers: vec![],
                    weak_self: weak_self.clone(),
                    ws_tx,
                    registered_windows: HashMap::default(),
                };
                state.register_callbacks();
                RefCell::new(state)
            },
        ))
    }

    pub async fn run(self, mut commands_rx: SkylightReceiver) {
        while let Some((span, command)) = commands_rx.recv().await {
            let _span = span.entered();
            let mut state = self.0.borrow_mut();
            state.on_command(command);
        }
    }
}

impl SkylightWatcherState {
    fn register_callbacks(&mut self) {
        self.register_callback(kCGSWindowIsTerminated, |this, wsid| {
            this.on_window_destroyed(wsid)
        });
        self.register_callback(kCGSWindowIsVisible, |this, wsid| this.on_window_visible(wsid));
    }

    fn register_callback(&mut self, event: u32, callback: fn(&mut Self, WindowServerId)) {
        let weak_self = self.weak_self.clone();
        let expected_event = event;
        let notifier = self
            .connection
            .on_event(event, move |callback_event, data| {
                if callback_event != expected_event {
                    return;
                }
                let wsid = WindowServerId(u32::from_ne_bytes(
                    data.try_into().expect("data should be a CGWindowID"),
                ));
                let Some(state) = weak_self.upgrade() else {
                    warn!("could not upgrade state in callback");
                    return;
                };
                callback(&mut state.borrow_mut(), wsid);
            })
            .expect("Initializing SkylightNotifier");
        self.notifiers.push(notifier);
    }

    fn on_command(&mut self, command: SkylightRequest) {
        match command {
            SkylightRequest::TrackWindow(wsid, wid, tx) => {
                debug!("Window registered: {wsid:?}");
                self.registered_windows.insert(wsid, (wid, tx));
                if let Err(e) = self.connection.add_window(wsid) {
                    warn!("Failed to update SkylightConnection window list: {e:?}");
                }
                // Check once in case the window became visible before we
                // subscribed to notifications for it.
                self.ws_tx.send(Event::SkylightWindowTracked(wsid, wid));
            }
        }
    }

    fn on_window_visible(&mut self, wsid: WindowServerId) {
        let Some(&(wid, _)) = self.registered_windows.get(&wsid) else {
            return;
        };
        self.ws_tx.send(Event::SkylightWindowVisible(wsid, wid));
    }

    fn on_window_destroyed(&mut self, wsid: WindowServerId) {
        debug!("Window destroyed: {wsid:?}");
        let Some((wid, tx)) = self.registered_windows.remove(&wsid) else {
            return;
        };
        self.connection.on_window_destroyed(wsid);
        _ = tx.send(app::Request::WindowDestroyed(wid));
    }
}

#[cfg(test)]
pub(crate) trait MockWindowServer {
    fn screen_spaces(&self) -> Vec<Option<SpaceId>>;
    fn windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo>;
    fn window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo>;
}

#[cfg(test)]
thread_local! {
    static MOCK_SYSTEM: RefCell<Option<Rc<dyn MockWindowServer>>> = const { RefCell::new(None) };
    static MOCK_VISIBLE_WINDOWS: RefCell<Vec<sys_ws::WindowServerInfo>> = RefCell::new(vec![]);
    /// Windows returned by lookups by id, whether or not they are visible.
    static MOCK_WINDOWS: RefCell<Vec<sys_ws::WindowServerInfo>> = RefCell::new(vec![]);
    /// The space shown on each screen.
    static MOCK_SCREEN_SPACES: RefCell<Vec<Option<SpaceId>>> = RefCell::new(vec![]);
}

#[cfg(test)]
fn with_mock_system<R>(f: impl FnOnce(&dyn MockWindowServer) -> R) -> Option<R> {
    let sys = MOCK_SYSTEM.with(|s| s.borrow().clone())?;
    Some(f(&*sys))
}

#[cfg(test)]
pub(crate) struct MockGuard(Option<Rc<dyn MockWindowServer>>);

#[cfg(test)]
impl Drop for MockGuard {
    fn drop(&mut self) {
        MOCK_SYSTEM.with(|s| *s.borrow_mut() = self.0.take());
    }
}

/// Install a live window server mock on this thread until the returned guard is dropped.
#[cfg(test)]
#[must_use]
pub(crate) fn install_mock_window_server(mock: Rc<dyn MockWindowServer>) -> MockGuard {
    let prev = MOCK_SYSTEM.with(|s| s.borrow_mut().replace(mock));
    MockGuard(prev)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use test_log::test;

    use super::*;
    use crate::actor::{self, space_manager};
    use crate::sys::window_server::{WindowServerId, WindowServerInfo};

    fn wsid(id: u32) -> WindowServerId {
        WindowServerId::new(id)
    }

    fn make_window_on_space(id: u32, layer: i32, space: SpaceId) -> WindowServerInfo {
        WindowServerInfo {
            id: wsid(id),
            pid: 1,
            layer,
            frame: CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 100.0)),
            spaces: vec![space],
        }
    }

    fn make_window(id: u32, layer: i32) -> WindowServerInfo {
        make_window_on_space(id, layer, SpaceId::new(1))
    }

    fn set_mock_windows(windows: Vec<WindowServerInfo>) {
        MOCK_SCREEN_SPACES.with(|s| *s.borrow_mut() = vec![Some(SpaceId::new(1))]);
        MOCK_VISIBLE_WINDOWS.with(|w| *w.borrow_mut() = windows);
    }

    fn set_mock_lookup_windows(windows: Vec<WindowServerInfo>) {
        MOCK_WINDOWS.with(|w| *w.borrow_mut() = windows);
    }

    struct TestHarness {
        ws: WindowServer,
        sm_rx: space_manager::Receiver,
        #[expect(dead_code)]
        skylight_rx: SkylightReceiver,
    }

    impl TestHarness {
        fn new() -> Self {
            let (sm_tx, sm_rx) = actor::channel();
            let (wm_tx, _wm_rx) = tokio::sync::mpsc::unbounded_channel();
            let (skylight_tx, skylight_rx) = actor::channel();
            let ws = WindowServer::new(sm_tx, wm_tx, skylight_tx);
            Self { ws, sm_rx, skylight_rx }
        }

        fn on_event(&mut self, event: Event) {
            self.ws.on_event(event);
        }

        fn drain_sm(&mut self) -> Vec<space_manager::Event> {
            let mut events = vec![];
            while let Ok((_, event)) = self.sm_rx.try_recv() {
                events.push(event);
            }
            events
        }
    }

    fn find_reactor_events(sm_events: &[space_manager::Event]) -> Vec<&reactor::Event> {
        sm_events
            .iter()
            .filter_map(|e| match e {
                space_manager::Event::ReactorEvent(re) => Some(re),
                _ => None,
            })
            .collect()
    }

    fn find_windows_on_screen_updated<'a>(
        reactor_events: &'a [&'a reactor::Event],
    ) -> Vec<&'a WindowsOnScreen> {
        reactor_events
            .iter()
            .filter_map(|e| match e {
                reactor::Event::WindowsOnScreenUpdated { on_screen, .. } => Some(on_screen),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn giving_up_on_screen_config_resets_the_retry_counter() {
        let mut h = TestHarness::new();
        // Pretend the retries for one inconsistent update are exhausted. This
        // takes the give-up branch, so no retry is scheduled.
        h.ws.screen_config_retry_attempt = 3;
        h.ws.schedule_screen_config_retry();
        assert!(!h.ws.screen_config_retry_pending);
        // The next inconsistent update should get its own retries rather than
        // giving up immediately.
        assert_eq!(h.ws.screen_config_retry_attempt, 0);
    }

    #[test]
    fn filters_irrelevant_layers() {
        set_mock_windows(vec![
            make_window(1, LAYER_NORMAL),   // 0 – keep
            make_window(2, LAYER_FLOATING), // 3 – keep
            make_window(3, LAYER_STATUS),   // 8 – keep
            make_window(4, 25),             // screensaver – filter
            make_window(5, -1),             // desktop – filter
        ]);

        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);

        assert_eq!(updates.len(), 1);
        let visible_ids: Vec<u32> = updates[0].visible.iter().map(|id| id.as_u32()).collect();
        assert_eq!(visible_ids, vec![1, 2, 3]);
    }

    #[test]
    fn no_event_when_visible_windows_unchanged() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        // First call: visible_window_ids goes from [] to [1] – changed.
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);

        // Second call: visible_window_ids is still [1] – no change.
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 0);
    }

    #[test]
    fn event_sent_when_visible_windows_change() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();

        // Change the mock.
        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].visible.len(), 2);
    }

    #[test]
    fn window_created_sends_windows_on_screen_if_changed() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        let wid = WindowId::new(1, 1);
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: None,
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(wid, info, MouseState::Up));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);

        // Should have WindowCreated, WindowsOnScreenUpdated, WindowBecameVisible.
        assert!(reactor_events.iter().any(|e| matches!(e, reactor::Event::WindowCreated(..))));
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(_)))
        );
    }

    #[test]
    fn window_created_includes_server_info_for_offscreen_window() {
        set_mock_windows(vec![]);
        let mut server_info = make_window(5, LAYER_NORMAL);
        server_info.spaces = vec![SpaceId::new(2)];
        set_mock_lookup_windows(vec![server_info]);

        let mut h = TestHarness::new();
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: Some(wsid(5)),
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(WindowId::new(1, 1), info, MouseState::Up));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);

        assert!(
            reactor_events.iter().any(|e| matches!(
                e,
                reactor::Event::WindowCreated(_, _, _, Some(info))
                    if info.id == wsid(5) && info.spaces == vec![SpaceId::new(2)]
            )),
            "{reactor_events:?}"
        );
        assert!(
            !reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(_))),
            "{reactor_events:?}"
        );
    }

    #[test]
    fn unplaced_window_waits_for_skylight_visibility() {
        set_mock_windows(vec![]);
        set_mock_lookup_windows(vec![]);

        let mut h = TestHarness::new();
        let wid = WindowId::new(1, 7);
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: Some(wsid(7)),
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(wid, info, MouseState::Up));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert!(
            !reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(_)))
        );

        // Once the window server places the window, SkylightWindowVisible
        // refreshes visibility and emits WindowBecameVisible.
        set_mock_windows(vec![make_window(7, LAYER_NORMAL)]);
        h.on_event(Event::SkylightWindowVisible(wsid(7), wid));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(w) if *w == wid))
        );

        // SkylightWindowTracked skips a redundant window-server query when
        // the window is already visible, while still announcing it in case
        // another event refreshed visible_windows before TrackWindow ran.
        h.on_event(Event::SkylightWindowTracked(wsid(7), wid));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 0);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(w) if *w == wid))
        );
    }

    #[test]
    fn skylight_window_tracked_announces_window_made_visible_by_unrelated_refresh() {
        set_mock_windows(vec![]);
        set_mock_lookup_windows(vec![]);

        let mut h = TestHarness::new();
        let wid = WindowId::new(1, 9);
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: Some(wsid(9)),
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(wid, info, MouseState::Up));
        assert!(
            !find_reactor_events(&h.drain_sm())
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(_)))
        );

        // An unrelated event refreshes visible_windows to include wsid(9).
        set_mock_windows(vec![make_window(9, LAYER_NORMAL)]);
        h.on_event(Event::ApplicationMainWindowChanged(1, Some(wid), Quiet::No));
        h.drain_sm();

        // SkylightWindowTracked must still emit WindowBecameVisible.
        h.on_event(Event::SkylightWindowTracked(wsid(9), wid));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 0);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(w) if *w == wid))
        );
    }

    #[test]
    fn skylight_window_tracked_recovers_window_visible_before_subscription() {
        set_mock_windows(vec![make_window(8, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        let wid = WindowId::new(1, 8);
        h.on_event(Event::SkylightWindowTracked(wsid(8), wid));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(w) if *w == wid))
        );
    }

    #[test]
    fn layer_change_refreshes_on_main_window_change_and_activation() {
        let mut h = TestHarness::new();
        set_mock_windows(vec![make_window(1, -1)]);
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();

        // Layer -1 -> 0 is detected on ApplicationMainWindowChanged.
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        h.on_event(Event::ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 1)),
            Quiet::No,
        ));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].info[0].layer, LAYER_NORMAL);

        // Layer 0 -> 3 -> 0 without changing window IDs is detected on ApplicationActivated.
        set_mock_windows(vec![make_window(1, LAYER_FLOATING)]);
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationActivated(
            1,
            Quiet::No,
        )));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].info[0].layer, LAYER_FLOATING);
    }

    #[test]
    fn space_refresh_queries_windows_for_reported_spaces() {
        struct SwitchingMock {
            active_space: Cell<SpaceId>,
            windows: Vec<WindowServerInfo>,
        }
        impl MockWindowServer for SwitchingMock {
            fn screen_spaces(&self) -> Vec<Option<SpaceId>> {
                // Return space 1, then simulate macOS switching to space 2
                // before the window query runs.
                let space = self.active_space.replace(SpaceId::new(2));
                vec![Some(space)]
            }
            fn windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<WindowServerInfo> {
                self.windows
                    .iter()
                    .filter(|w| w.spaces.iter().any(|s| spaces.contains(s)))
                    .cloned()
                    .collect()
            }
            fn window(&self, wsid: WindowServerId) -> Option<WindowServerInfo> {
                self.windows.iter().find(|w| w.id == wsid).cloned()
            }
        }

        let mock = Rc::new(SwitchingMock {
            active_space: Cell::new(SpaceId::new(1)),
            windows: vec![
                make_window_on_space(10, LAYER_NORMAL, SpaceId::new(1)),
                make_window_on_space(20, LAYER_NORMAL, SpaceId::new(2)),
            ],
        });
        let _guard = install_mock_window_server(mock);

        let mut h = TestHarness::new();
        h.on_event(Event::RequestSpaceRefresh);
        let sm_events = h.drain_sm();
        let [space_manager::Event::SpaceChanged(spaces, on_screen)] = sm_events.as_slice() else {
            panic!("expected SpaceChanged, got {sm_events:?}");
        };
        assert_eq!(*spaces, vec![Some(SpaceId::new(1))]);
        assert_eq!(on_screen.visible, vec![wsid(10)]);
    }
}
