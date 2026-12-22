// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deterministic model of the macOS processes that Glide talks to.
//!
//! [`Mac`] models the macOS side of the simulator: [`WindowServer`], [`Dock`],
//! and each running [`App`]. Every process owns its own state, and only that
//! process changes it. Processes affect one another only by sending a
//! [`Message`], which enters the recipient's inbox (keyed by [`Process`]) and
//! is handled later in the order chosen by the caller with [`Mac::step`].
//!
//! Three operations take effect immediately with no queued message:
//!
//! - User actions such as [`Mac::launch_app`], [`Mac::open_window`], and
//!   [`Mac::switch_desktop`] are handled right away by one process.
//! - Queries on [`WindowServer`] (through [`Mac::window_server`]) read its
//!   state directly.
//! - An app learns a new window's id directly from the window server in
//!   [`WindowServer::new_window`].
//!
//! An app handles messages one at a time, taking its configured delay for each
//! message. An accessibility request is a message too, so the app gets to it
//! after everything already in its inbox, and its caller blocks until the reply
//! comes or the request times out. An app still handles a request that timed
//! out.
//!
//! A [`Notification`] is what an observer outside macOS (such as Glide) sees.
//! This module has no knowledge of Glide. Choose which process steps next with
//! [`Mac::step`] (inspect waiting processes with [`Mac::ready`]), and drain
//! notifications with [`Mac::next_notification`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use accessibility::AXError;
use accessibility_sys::{
    kAXApplicationActivatedNotification, kAXApplicationDeactivatedNotification,
    kAXCloseButtonAttribute, kAXFrontmostAttribute, kAXMainWindowAttribute,
    kAXMainWindowChangedNotification, kAXMinimizedAttribute, kAXPositionAttribute, kAXPressAction,
    kAXRaiseAction, kAXRoleAttribute, kAXSizeAttribute, kAXStandardWindowSubrole,
    kAXSubroleAttribute, kAXTitleAttribute, kAXUIElementDestroyedNotification,
    kAXWindowCreatedNotification, kAXWindowDeminiaturizedNotification,
    kAXWindowMiniaturizedNotification, kAXWindowMovedNotification, kAXWindowResizedNotification,
    kAXWindowRole, kAXWindowsAttribute,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use crate::sys::app::pid_t;
use crate::sys::ax::fake::{
    self, ENHANCED_USER_INTERFACE_ATTRIBUTE, ElementId, FRAME_ATTRIBUTE, ObserverId, Request, Value,
};
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{WindowServerId, WindowServerInfo};

/// How long an accessibility request waits for a reply: macOS's default
/// messaging timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

/// A macOS process that is sent messages.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Process {
    App(pid_t),
    WindowServer,
}

/// A message from one macOS process to another.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    // To the window server.
    /// From an app: put a new window on screen with this frame.
    OrderIn(WindowServerId, CGRect),
    /// From an app: the window is gone.
    DestroyWindow(WindowServerId),
    /// From an app: the window has this frame now.
    SetFrame(WindowServerId, CGRect),
    /// From an app: the window is on this layer now.
    SetLayer(WindowServerId, i32),
    /// From an app: move the window in front of all windows if the flag is
    /// `true`, or only in front of the app's other on-screen windows if
    /// `false`.
    OrderFront(WindowServerId, bool),
    /// From an app: the window was minimized to the Dock, or restored from it.
    /// A restored window comes to the front, its app is activated, and its
    /// desktop is shown.
    SetMinimized(WindowServerId, bool),
    /// Give the window the keyboard focus, activating its app.
    MakeKey(WindowServerId),
    /// From the user: click the window. It comes to the front and takes the
    /// keyboard focus.
    Click(WindowServerId),
    /// From the Dock: show another desktop, counting from 1.
    ShowDesktop(usize),
    /// From the Dock: put the window on another desktop, counting from 1.
    MoveToDesktop(WindowServerId, usize),
    /// From the Dock: give the keyboard focus to the front window on the
    /// desktop being shown.
    FocusFrontWindow,

    /// To an app, from a process outside macOS: an accessibility request.
    Ax(AxRequestId, Request),

    // To an app, from the window server.
    Activate,
    Deactivate,
    /// One of the app's windows took the keyboard focus.
    BecomeMain(WindowServerId),
    /// One of the app's windows is now on the desktop being shown, or no
    /// longer is.
    WindowShown(WindowServerId, bool),
}

/// Names an accessibility request sent with [`Mac::ax_request`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AxRequestId(u64);

/// Something a process observing macOS is told.
#[derive(Debug, Clone, PartialEq)]
pub enum Notification {
    /// Accessibility, from an app to one of its observers: the notification
    /// `name` about `element`.
    Ax {
        pid: pid_t,
        observer: ObserverId,
        element: ElementId,
        name: &'static str,
    },
    /// Accessibility, from the Dock: Mission Control opened or closed.
    MissionControl(bool),
    /// From the workspace notification center.
    Workspace(WorkspaceNotification),
    /// SkyLight `kCGSWindowIsVisible` (815) for a tracked window.
    SkylightVisible(WindowServerId),
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceNotification {
    AppLaunched(pid_t),
    AppActivated(pid_t),
    AppDeactivated(pid_t),
    ActiveSpaceChanged,
}

/// Per-window size constraints and accessibility attributes.
#[derive(Debug, Clone, Default)]
pub struct WindowTraits {
    /// Minimum window size enforced by the app.
    pub min_size: Option<CGSize>,
    /// Size step enforced by the app (for example, character cell size in a
    /// terminal).
    pub size_increment: Option<CGSize>,
    /// Accessibility subrole for `kAXSubroleAttribute` (for example,
    /// `kAXDialogSubrole`). Defaults to `kAXStandardWindowSubrole` when `None`.
    pub subrole: Option<&'static str>,
}

impl WindowTraits {
    /// Clamp `size` to `min_size` and round each dimension down to a multiple
    /// of `size_increment` (rounding up by one step if rounding down would go
    /// below `min_size`).
    fn adjust_size(&self, size: CGSize) -> CGSize {
        let min = self.min_size.unwrap_or(CGSize::new(0.0, 0.0));
        let size = CGSize::new(size.width.max(min.width), size.height.max(min.height));
        let Some(step) = self.size_increment else {
            return size;
        };
        let round = |length: f64, step: f64, min: f64| {
            if step <= 0.0 {
                return length;
            }
            let rounded = (length / step).floor() * step;
            if rounded < min {
                rounded + step
            } else {
                rounded
            }
        };
        CGSize::new(
            round(size.width, step.width, min.width),
            round(size.height, step.height, min.height),
        )
    }
}

/// Something a process was asked to do to a window through accessibility.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Wrote(String),
    Raised(String),
}

/// Whether Mission Control was open when an [`Action`] was asked for.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MissionControl {
    Open,
    Closed,
}

/// Something a process sent while handling a message or a request.
#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Message(Process, Message),
    Notification(Notification),
    AxReply(AxRequestId, Result<Option<Value>, AXError>),
}

#[derive(Default)]
struct Outbox(VecDeque<Sent>);

impl Outbox {
    fn send(&mut self, to: Process, message: Message) {
        self.0.push_back(Sent::Message(to, message));
    }

    fn notify(&mut self, notification: Notification) {
        self.0.push_back(Sent::Notification(notification));
    }

    fn reply(&mut self, id: AxRequestId, reply: Result<Option<Value>, AXError>) {
        self.0.push_back(Sent::AxReply(id, reply));
    }
}

/// The window server. It also stands for the system services that track the
/// frontmost app and post workspace notifications.
pub struct WindowServer {
    screen: CGRect,
    desktops: Vec<SpaceId>,
    current: usize,
    windows: BTreeMap<WindowServerId, ServerWindow>,
    /// The windows that have been put on screen, front to back.
    order: Vec<WindowServerId>,
    frontmost: Option<pid_t>,
    next_wsid: u32,
    /// Apps for which `Message::MakeKey` is silently ignored.
    ignores_make_key: BTreeSet<pid_t>,
    /// Windows subscribed to SkyLight notifications via `TrackWindow`.
    skylight_tracked: BTreeSet<WindowServerId>,
}

struct ServerWindow {
    pid: pid_t,
    layer: i32,
    frame: CGRect,
    /// Unset until the window's app puts it on screen.
    desktop: Option<SpaceId>,
    /// Whether the window is minimized to the Dock (omitted from
    /// `windows_on_screen`).
    minimized: bool,
}

impl WindowServer {
    fn new(screen: CGRect, desktops: usize) -> WindowServer {
        WindowServer {
            screen,
            desktops: (1..=desktops as u64).map(SpaceId::new).collect(),
            current: 0,
            windows: BTreeMap::new(),
            order: Vec::new(),
            frontmost: None,
            next_wsid: 1,
            ignores_make_key: BTreeSet::new(),
            skylight_tracked: BTreeSet::new(),
        }
    }

    /// Make a window for `pid`. It has no desktop or frame until the app puts
    /// it on screen.
    fn new_window(&mut self, pid: pid_t, layer: i32) -> WindowServerId {
        let wsid = WindowServerId::new(self.next_wsid);
        self.next_wsid += 1;
        self.windows.insert(
            wsid,
            ServerWindow {
                pid,
                layer,
                frame: CGRect::ZERO,
                desktop: None,
                minimized: false,
            },
        );
        wsid
    }

    fn launch(&mut self, pid: pid_t, out: &mut Outbox) {
        out.notify(Notification::Workspace(WorkspaceNotification::AppLaunched(pid)));
        self.activate(pid, out);
    }

    fn activate(&mut self, pid: pid_t, out: &mut Outbox) {
        use WorkspaceNotification::*;
        if self.frontmost == Some(pid) {
            return;
        }
        if let Some(old) = self.frontmost.replace(pid) {
            out.send(Process::App(old), Message::Deactivate);
            out.notify(Notification::Workspace(AppDeactivated(old)));
        }
        out.send(Process::App(pid), Message::Activate);
        out.notify(Notification::Workspace(AppActivated(pid)));
    }

    fn show_desktop(&mut self, index: usize, out: &mut Outbox) {
        if index != self.current {
            let (old, new) = (self.desktops[self.current], self.desktops[index]);
            self.current = index;
            for (&wsid, window) in &self.windows {
                if window.desktop == Some(old) {
                    out.send(Process::App(window.pid), Message::WindowShown(wsid, false));
                } else if window.desktop == Some(new) {
                    out.send(Process::App(window.pid), Message::WindowShown(wsid, true));
                }
            }
            out.notify(Notification::Workspace(
                WorkspaceNotification::ActiveSpaceChanged,
            ));
        }
    }

    fn handle(&mut self, message: Message, out: &mut Outbox) {
        match message {
            // On macOS, a separate process does not see a window on WindowServer
            // immediately after `orderFront` – `kAXWindowCreatedNotification`
            // arrives before WindowServer places it (see `crates/probes`
            // `window_order_in`). Once placed, SkyLight posts
            // `kCGSWindowIsVisible` (815) for tracked windows.
            Message::OrderIn(wsid, frame) => {
                let desktop = self.current_desktop();
                let Some(window) = self.windows.get_mut(&wsid) else {
                    return;
                };
                window.frame = frame;
                window.desktop = Some(desktop);
                out.send(Process::App(window.pid), Message::WindowShown(wsid, true));
                self.order.insert(0, wsid);
                if self.skylight_tracked.contains(&wsid) {
                    out.notify(Notification::SkylightVisible(wsid));
                }
            }
            Message::DestroyWindow(wsid) => {
                self.windows.remove(&wsid);
                self.order.retain(|&w| w != wsid);
                self.skylight_tracked.remove(&wsid);
            }
            Message::SetFrame(wsid, frame) => {
                if let Some(window) = self.windows.get_mut(&wsid) {
                    window.frame = frame;
                }
            }
            Message::SetLayer(wsid, layer) => {
                if let Some(window) = self.windows.get_mut(&wsid) {
                    window.layer = layer;
                }
            }
            Message::OrderFront(wsid, in_front_of_all) => {
                let Some(window) = self.windows.get(&wsid) else {
                    return;
                };
                let Some(at) = self.order.iter().position(|&w| w == wsid) else {
                    return;
                };
                let (pid, desktop) = (window.pid, window.desktop);
                self.order.remove(at);
                let to = if in_front_of_all {
                    0
                } else {
                    let on_screen =
                        |w: &ServerWindow| w.pid == pid && w.desktop == desktop && !w.minimized;
                    self.order.iter().position(|w| on_screen(&self.windows[w])).unwrap_or(at)
                };
                self.order.insert(to, wsid);
            }
            Message::SetMinimized(wsid, minimized) => {
                let Some(window) = self.windows.get_mut(&wsid) else {
                    return;
                };
                window.minimized = minimized;
                let (pid, desktop) = (window.pid, window.desktop);
                if !minimized {
                    if let Some(at) = self.order.iter().position(|&w| w == wsid) {
                        self.order.remove(at);
                        self.order.insert(0, wsid);
                    }
                    self.activate(pid, out);
                    if let Some(index) = self.desktops.iter().position(|&d| Some(d) == desktop) {
                        self.show_desktop(index, out);
                    }
                    if self.skylight_tracked.contains(&wsid) {
                        out.notify(Notification::SkylightVisible(wsid));
                    }
                }
            }
            Message::MakeKey(wsid) => {
                let Some(window) = self.windows.get(&wsid) else {
                    return;
                };
                if self.ignores_make_key.contains(&window.pid) {
                    return;
                }
                let (pid, desktop) = (window.pid, window.desktop);
                self.activate(pid, out);
                // The desktop of the window with the keyboard focus is shown.
                if let Some(index) = self.desktops.iter().position(|&d| Some(d) == desktop) {
                    self.show_desktop(index, out);
                }
            }
            Message::Click(wsid) => {
                let Some(window) = self.windows.get(&wsid) else {
                    return;
                };
                let pid = window.pid;
                self.activate(pid, out);
                out.send(Process::App(pid), Message::BecomeMain(wsid));
                if let Some(at) = self.order.iter().position(|&w| w == wsid) {
                    self.order.remove(at);
                    self.order.insert(0, wsid);
                }
            }
            Message::ShowDesktop(number) => self.show_desktop(number - 1, out),
            Message::MoveToDesktop(wsid, number) => {
                let desktop = self.desktops[number - 1];
                let shown = desktop == self.current_desktop();
                if let Some(window) = self.windows.get_mut(&wsid) {
                    window.desktop = Some(desktop);
                    out.send(Process::App(window.pid), Message::WindowShown(wsid, shown));
                }
            }
            Message::FocusFrontWindow => {
                let desktop = Some(self.current_desktop());
                let shown = |w: &&WindowServerId| {
                    self.windows[*w].desktop == desktop && !self.windows[*w].minimized
                };
                let Some(&front) = self.order.iter().find(shown) else {
                    return;
                };
                let pid = self.windows[&front].pid;
                self.activate(pid, out);
                out.send(Process::App(pid), Message::BecomeMain(front));
            }
            Message::Ax(..)
            | Message::Activate
            | Message::Deactivate
            | Message::BecomeMain(_)
            | Message::WindowShown(..) => {
                unreachable!("{message:?} is for an app")
            }
        }
    }

    // What other processes can ask the window server.

    pub fn screen(&self) -> CGRect {
        self.screen
    }

    pub fn frontmost_app(&self) -> Option<pid_t> {
        self.frontmost
    }

    pub fn current_desktop(&self) -> SpaceId {
        self.desktops[self.current]
    }

    /// The desktop being shown, counting from 1.
    pub fn current_desktop_number(&self) -> usize {
        self.current + 1
    }

    pub fn desktop(&self, number: usize) -> SpaceId {
        self.desktops[number - 1]
    }

    pub fn info(&self, wsid: WindowServerId) -> Option<WindowServerInfo> {
        let window = self.windows.get(&wsid)?;
        Some(WindowServerInfo {
            id: wsid,
            pid: window.pid,
            layer: window.layer,
            frame: window.frame,
            spaces: window.desktop.into_iter().collect(),
        })
    }

    /// The visible (non-minimized) windows on any of `spaces`, front to back.
    pub fn windows_on_spaces(&self, spaces: &[SpaceId]) -> Vec<WindowServerInfo> {
        self.order
            .iter()
            .filter(|w| {
                let win = &self.windows[w];
                win.desktop.is_some_and(|d| spaces.contains(&d)) && !win.minimized
            })
            .filter_map(|&w| self.info(w))
            .collect()
    }

    /// The windows on the desktop being shown, front to back.
    ///
    /// TODO: While Mission Control is open the real window server can list
    /// windows from every desktop here. The model doesn't, because the window
    /// server doesn't know Mission Control is open; only the Dock does.
    pub fn windows_on_screen(&self) -> Vec<WindowServerInfo> {
        self.windows_on_spaces(&[self.current_desktop()])
    }
}

/// The Dock, which runs Mission Control and switches desktops. It only acts on
/// what the user does, so it has no inbox.
#[derive(Default)]
pub struct Dock {
    mission_control: bool,
}

pub struct App {
    pid: pid_t,
    name: String,
    /// The app's windows on every desktop, oldest first.
    windows: Vec<AppWindow>,
    main_window: Option<WindowServerId>,
    /// Whether the app has been told it is frontmost.
    active: bool,
    enhanced_user_interface: bool,
    /// The notifications observers asked for, each on one element.
    observers: Vec<(ObserverId, ElementId, &'static str)>,
    /// Whether the app has stopped handling messages and requests.
    hung: bool,
    /// How long the app takes to handle each message and request.
    delay: Duration,
    /// When the app finishes handling the message at the front of its inbox.
    front_done: Option<Instant>,
}

struct AppWindow {
    id: WindowServerId,
    title: String,
    frame: CGRect,
    traits: WindowTraits,
    minimized: bool,
    /// Whether the app has been told the window is on the desktop being
    /// shown. Accessibility only lists the app's windows that are.
    shown: bool,
}

fn element(wsid: WindowServerId) -> ElementId {
    ElementId::Window(wsid.0)
}

impl App {
    /// Send `name` about `subject` to the observers that asked for it on
    /// `registered_on`.
    fn notify(
        &self,
        registered_on: ElementId,
        name: &'static str,
        subject: ElementId,
        out: &mut Outbox,
    ) {
        for &(observer, on, wanted) in &self.observers {
            if on == registered_on && wanted == name {
                out.notify(Notification::Ax {
                    pid: self.pid,
                    observer,
                    element: subject,
                    name,
                });
            }
        }
    }

    fn set_main_window(&mut self, wsid: Option<WindowServerId>, out: &mut Outbox) {
        if self.main_window != wsid {
            self.main_window = wsid;
            let subject = wsid.map_or(ElementId::Application, element);
            self.notify(
                ElementId::Application,
                kAXMainWindowChangedNotification,
                subject,
                out,
            );
        }
    }

    /// Open a new window and make it the app's main window. If `main_first` is
    /// true, send `kAXMainWindowChangedNotification` before
    /// `kAXWindowCreatedNotification`.
    ///
    /// Mirrors macOS: accessibility exposes the window while
    /// `Message::OrderIn` becomes visible to other processes on WindowServer
    /// asynchronously (see `crates/probes` `window_order_in two-process`).
    fn open_window(
        &mut self,
        id: WindowServerId,
        title: &str,
        traits: WindowTraits,
        main_first: bool,
        out: &mut Outbox,
    ) {
        let offset = 30.0 * f64::from(id.0);
        let size = traits.adjust_size(CGSize::new(400.0, 300.0));
        let frame = CGRect::new(CGPoint::new(offset, offset), size);
        self.windows.push(AppWindow {
            id,
            title: title.to_owned(),
            frame,
            traits,
            minimized: false,
            // The app puts the window on the desktop it believes is shown.
            // When the window server handles the `OrderIn`, it tells the app
            // with `WindowShown` where the window really went.
            shown: true,
        });
        if main_first {
            self.set_main_window(Some(id), out);
        }
        self.notify(
            ElementId::Application,
            kAXWindowCreatedNotification,
            element(id),
            out,
        );
        self.set_main_window(Some(id), out);
        out.send(Process::WindowServer, Message::OrderIn(id, frame));
    }

    fn set_frame(&mut self, wsid: WindowServerId, frame: CGRect, out: &mut Outbox) {
        let Some(window) = self.windows.iter_mut().find(|w| w.id == wsid) else {
            return;
        };
        let old = std::mem::replace(&mut window.frame, frame);
        if old == frame {
            return;
        }
        out.send(Process::WindowServer, Message::SetFrame(wsid, frame));
        if old.origin != frame.origin {
            self.notify(element(wsid), kAXWindowMovedNotification, element(wsid), out);
        }
        if old.size != frame.size {
            self.notify(element(wsid), kAXWindowResizedNotification, element(wsid), out);
        }
    }

    /// Minimize a window to the Dock, or restore it. Minimizing the main
    /// window makes the most recent window that isn't minimized the main
    /// window, and a restored window becomes the main window.
    fn set_minimized(&mut self, wsid: WindowServerId, minimized: bool, out: &mut Outbox) {
        let Some(window) = self.windows.iter_mut().find(|w| w.id == wsid) else {
            return;
        };
        if window.minimized == minimized {
            return;
        }
        window.minimized = minimized;
        let name = if minimized {
            kAXWindowMiniaturizedNotification
        } else {
            kAXWindowDeminiaturizedNotification
        };
        self.notify(element(wsid), name, element(wsid), out);
        out.send(Process::WindowServer, Message::SetMinimized(wsid, minimized));
        if !minimized {
            self.set_main_window(Some(wsid), out);
        } else if self.main_window == Some(wsid) {
            let next = self.windows.iter().rev().find(|w| !w.minimized);
            self.set_main_window(next.map(|w| w.id), out);
        }
    }

    /// Close a window. The most recent remaining window that isn't minimized
    /// becomes the main window.
    fn close_window(&mut self, wsid: WindowServerId, out: &mut Outbox) {
        self.windows.retain(|w| w.id != wsid);
        self.notify(
            element(wsid),
            kAXUIElementDestroyedNotification,
            element(wsid),
            out,
        );
        self.observers.retain(|&(_, on, _)| on != element(wsid));
        if self.main_window == Some(wsid) {
            let next = self.windows.iter().rev().find(|w| !w.minimized);
            self.set_main_window(next.map(|w| w.id), out);
        }
        out.send(Process::WindowServer, Message::DestroyWindow(wsid));
    }

    fn handle(&mut self, message: Message, out: &mut Outbox) {
        let app = ElementId::Application;
        match message {
            Message::Activate => {
                self.active = true;
                self.notify(app, kAXApplicationActivatedNotification, app, out);
            }
            Message::Deactivate => {
                self.active = false;
                self.notify(app, kAXApplicationDeactivatedNotification, app, out);
            }
            Message::BecomeMain(wsid) => {
                if self.windows.iter().any(|w| w.id == wsid) {
                    self.set_main_window(Some(wsid), out);
                }
            }
            Message::WindowShown(wsid, shown) => {
                if let Some(window) = self.windows.iter_mut().find(|w| w.id == wsid) {
                    window.shown = shown;
                }
            }
            Message::Ax(id, request) => {
                let reply = self.ax(request, out);
                out.reply(id, reply);
            }
            _ => unreachable!("{message:?} is for the window server"),
        }
    }

    fn window_mut(&mut self, id: u32) -> Result<&mut AppWindow, AXError> {
        self.windows.iter_mut().find(|w| w.id.0 == id).ok_or(AXError::InvalidUIElement)
    }

    /// Answer an accessibility request. `Ok(None)` is an attribute with no
    /// value.
    #[allow(non_upper_case_globals)]
    fn ax(&mut self, request: Request, out: &mut Outbox) -> Result<Option<Value>, AXError> {
        use ElementId::{Application, CloseButton, Window};
        let value = match request {
            Request::Attribute(Application, name) => match &*name {
                kAXRoleAttribute => Value::String("AXApplication".into()),
                kAXWindowsAttribute => {
                    let shown = self.windows.iter().filter(|w| w.shown);
                    Value::Elements(shown.map(|w| element(w.id)).collect())
                }
                kAXMainWindowAttribute => {
                    return Ok(self.main_window.map(element).map(Value::Element));
                }
                kAXFrontmostAttribute => Value::Bool(self.active),
                ENHANCED_USER_INTERFACE_ATTRIBUTE => Value::Bool(self.enhanced_user_interface),
                _ => return Err(AXError::AttributeUnsupported),
            },
            Request::Attribute(Window(id), name) => {
                let window = self.window_mut(id)?;
                match &*name {
                    kAXRoleAttribute => Value::String(kAXWindowRole.into()),
                    kAXSubroleAttribute => Value::String(
                        window.traits.subrole.unwrap_or(kAXStandardWindowSubrole).into(),
                    ),
                    kAXTitleAttribute => Value::String(window.title.clone()),
                    kAXMinimizedAttribute => Value::Bool(window.minimized),
                    kAXPositionAttribute => Value::Point(window.frame.origin),
                    kAXSizeAttribute => Value::Size(window.frame.size),
                    FRAME_ATTRIBUTE => Value::Rect(window.frame),
                    kAXCloseButtonAttribute => Value::Element(CloseButton(id)),
                    _ => return Err(AXError::AttributeUnsupported),
                }
            }
            Request::Attribute(CloseButton(_), _) => return Err(AXError::AttributeUnsupported),
            Request::SetAttribute(Application, name, Value::Bool(enabled))
                if name == ENHANCED_USER_INTERFACE_ATTRIBUTE =>
            {
                self.enhanced_user_interface = enabled;
                return Ok(None);
            }
            Request::SetAttribute(Window(id), name, value) => {
                let window = self.window_mut(id)?;
                let old = window.frame;
                let notification = match (&*name, value) {
                    (kAXPositionAttribute, Value::Point(origin)) => {
                        window.frame.origin = origin;
                        kAXWindowMovedNotification
                    }
                    (kAXSizeAttribute, Value::Size(size)) => {
                        window.frame.size = window.traits.adjust_size(size);
                        kAXWindowResizedNotification
                    }
                    _ => return Err(AXError::AttributeUnsupported),
                };
                let (wsid, frame) = (window.id, window.frame);
                if frame != old {
                    out.send(Process::WindowServer, Message::SetFrame(wsid, frame));
                    self.notify(Window(id), notification, Window(id), out);
                }
                return Ok(None);
            }
            Request::SetAttribute(..) => return Err(AXError::AttributeUnsupported),
            Request::IsSettable(Window(id), name) => {
                self.window_mut(id)?;
                Value::Bool(matches!(&*name, kAXPositionAttribute | kAXSizeAttribute))
            }
            Request::IsSettable(..) => return Err(AXError::AttributeUnsupported),
            Request::PerformAction(Window(id), name) if name == kAXRaiseAction => {
                let wsid = self.window_mut(id)?.id;
                self.set_main_window(Some(wsid), out);
                // Order in front of other apps' windows only after this app has
                // received `Message::AppActivated` (`self.active`). This
                // assumption has not been verified on real macOS.
                out.send(Process::WindowServer, Message::OrderFront(wsid, self.active));
                return Ok(None);
            }
            Request::PerformAction(CloseButton(id), name) if name == kAXPressAction => {
                let wsid = self.window_mut(id)?.id;
                self.close_window(wsid, out);
                return Ok(None);
            }
            Request::PerformAction(..) => return Err(AXError::ActionUnsupported),
            Request::WindowId(Window(id)) => Value::Number(self.window_mut(id)?.id.0),
            Request::WindowId(Application | CloseButton(_)) => {
                return Err(AXError::IllegalArgument);
            }
            Request::AddNotification(observer, on, name) => {
                if let Window(id) = on {
                    self.window_mut(id)?;
                }
                if self.observers.contains(&(observer, on, name)) {
                    return Err(AXError::NotificationAlreadyRegistered);
                }
                self.observers.push((observer, on, name));
                return Ok(None);
            }
            Request::RemoveNotification(observer, on, name) => {
                let before = self.observers.len();
                self.observers.retain(|&registered| registered != (observer, on, name));
                if self.observers.len() == before {
                    return Err(AXError::NotificationNotRegistered);
                }
                return Ok(None);
            }
        };
        Ok(Some(value))
    }
}

pub struct Mac {
    window_server: WindowServer,
    dock: Dock,
    apps: BTreeMap<pid_t, App>,
    next_pid: pid_t,
    out: Outbox,
    inboxes: BTreeMap<Process, VecDeque<Message>>,
    notifications: VecDeque<Notification>,
    /// What apps were asked to do to windows through accessibility, with
    /// whether Mission Control was open at the time.
    ax_actions: Vec<(Action, MissionControl)>,
    next_request: u64,
    /// The replies to accessibility requests the apps have handled.
    ax_replies: BTreeMap<AxRequestId, Result<Option<Value>, AXError>>,
    /// Timed-out accessibility requests still queued in an app's inbox whose
    /// replies should be discarded.
    cancelled_requests: BTreeSet<AxRequestId>,
}

impl Mac {
    pub fn new(screen: CGRect, desktops: usize) -> Mac {
        Mac {
            window_server: WindowServer::new(screen, desktops),
            dock: Dock::default(),
            apps: BTreeMap::new(),
            next_pid: 1,
            out: Outbox::default(),
            inboxes: BTreeMap::new(),
            notifications: VecDeque::new(),
            ax_actions: Vec::new(),
            next_request: 0,
            ax_replies: BTreeMap::new(),
            cancelled_requests: BTreeSet::new(),
        }
    }

    // What the user does.

    /// Subscribe `wsid` to SkyLight notifications, as `SkylightConnection::add_window` does.
    pub fn track_skylight_window(&mut self, wsid: WindowServerId) {
        self.window_server.skylight_tracked.insert(wsid);
    }

    /// Launch an app and make it frontmost.
    pub fn launch_app(&mut self, name: &str) -> pid_t {
        let pid = self.next_pid;
        self.next_pid += 1;
        self.apps.insert(
            pid,
            App {
                pid,
                name: name.to_owned(),
                windows: Vec::new(),
                main_window: None,
                active: false,
                enhanced_user_interface: false,
                observers: Vec::new(),
                hung: false,
                delay: Duration::ZERO,
                front_done: None,
            },
        );
        self.window_server.launch(pid, &mut self.out);
        self.route();
        pid
    }

    /// Have an app open a window.
    pub fn open_window(&mut self, pid: pid_t, title: &str) -> WindowServerId {
        self.open_window_ordered(pid, title, WindowTraits::default(), false, 0)
    }

    /// Open a window in `pid`, sending `kAXMainWindowChangedNotification`
    /// before `kAXWindowCreatedNotification`.
    pub fn open_window_main_first(&mut self, pid: pid_t, title: &str) -> WindowServerId {
        self.open_window_ordered(pid, title, WindowTraits::default(), true, 0)
    }

    /// Open a window in `pid` configured with `traits`.
    pub fn open_window_with(
        &mut self,
        pid: pid_t,
        title: &str,
        traits: WindowTraits,
    ) -> WindowServerId {
        self.open_window_ordered(pid, title, traits, false, 0)
    }

    /// Have an app open a window at a specific window server layer.
    pub fn open_window_at_layer(&mut self, pid: pid_t, title: &str, layer: i32) -> WindowServerId {
        self.open_window_ordered(pid, title, WindowTraits::default(), false, layer)
    }

    fn open_window_ordered(
        &mut self,
        pid: pid_t,
        title: &str,
        traits: WindowTraits,
        main_first: bool,
        layer: i32,
    ) -> WindowServerId {
        let wsid = self.window_server.new_window(pid, layer);
        let app = self.apps.get_mut(&pid).expect("app is not running");
        app.open_window(wsid, title, traits, main_first, &mut self.out);
        self.route();
        wsid
    }

    /// Change a window's window server layer.
    pub fn set_window_layer(&mut self, wsid: WindowServerId, layer: i32) {
        self.out.send(Process::WindowServer, Message::SetLayer(wsid, layer));
        self.route();
    }

    pub fn close_window(&mut self, wsid: WindowServerId) {
        let app = self
            .apps
            .values_mut()
            .find(|app| app.windows.iter().any(|w| w.id == wsid))
            .expect("window does not exist");
        app.close_window(wsid, &mut self.out);
        self.route();
    }

    /// Minimize a window to the Dock.
    pub fn minimize_window(&mut self, wsid: WindowServerId) {
        let app = Self::app_of(&mut self.apps, wsid);
        app.set_minimized(wsid, true, &mut self.out);
        self.route();
    }

    /// Restore a minimized window from the Dock.
    pub fn restore_window(&mut self, wsid: WindowServerId) {
        let app = Self::app_of(&mut self.apps, wsid);
        app.set_minimized(wsid, false, &mut self.out);
        self.route();
    }

    fn app_of(apps: &mut BTreeMap<pid_t, App>, wsid: WindowServerId) -> &mut App {
        apps.values_mut()
            .find(|app| app.windows.iter().any(|w| w.id == wsid))
            .expect("window does not exist")
    }

    /// Click a window on screen.
    pub fn click_window(&mut self, wsid: WindowServerId) {
        let on_screen = self.window_server.windows_on_screen();
        assert!(
            on_screen.iter().any(|w| w.id == wsid),
            "{wsid:?} is not on screen"
        );
        self.out.send(Process::WindowServer, Message::Click(wsid));
        self.route();
    }

    /// Move or resize a window with the mouse, which is released by the time
    /// anything else sees the new frame.
    // TODO: Send the mouse events of the drag too.
    pub fn set_window_frame(&mut self, wsid: WindowServerId, frame: CGRect) {
        let app = self
            .apps
            .values_mut()
            .find(|app| app.windows.iter().any(|w| w.id == wsid))
            .expect("window does not exist");
        app.set_frame(wsid, frame, &mut self.out);
        self.route();
    }

    /// Make an app stop handling messages and accessibility requests, as it
    /// does when it beachballs, or start again.
    pub fn set_app_hung(&mut self, pid: pid_t, hung: bool) {
        let app = self.apps.get_mut(&pid).expect("app is not running");
        if std::mem::replace(&mut app.hung, hung) != hung {
            self.start_front(Process::App(pid));
        }
    }

    /// Configure whether `Message::MakeKey` requests for `pid` are silently
    /// ignored by the window server.
    pub fn set_ignores_make_key(&mut self, pid: pid_t, ignores: bool) {
        if ignores {
            self.window_server.ignores_make_key.insert(pid);
        } else {
            self.window_server.ignores_make_key.remove(&pid);
        }
    }

    /// Make an app take `delay` to handle each message and accessibility
    /// request, as a busy app does.
    pub fn set_app_delay(&mut self, pid: pid_t, delay: Duration) {
        self.apps.get_mut(&pid).expect("app is not running").delay = delay;
        // The message the app is on starts again with the new delay.
        self.start_front(Process::App(pid));
    }

    pub fn open_mission_control(&mut self) {
        assert!(!self.dock.mission_control, "Mission Control is already open");
        self.dock.mission_control = true;
        self.out.notify(Notification::MissionControl(true));
        self.route();
    }

    pub fn close_mission_control(&mut self) {
        assert!(self.dock.mission_control, "Mission Control is not open");
        self.dock.mission_control = false;
        self.out.notify(Notification::MissionControl(false));
        self.out.send(Process::WindowServer, Message::FocusFrontWindow);
        self.route();
    }

    /// Show another desktop, counting from 1. Outside Mission Control this
    /// gives the keyboard focus to the front window there.
    pub fn switch_desktop(&mut self, number: usize) {
        self.out.send(Process::WindowServer, Message::ShowDesktop(number));
        if !self.dock.mission_control {
            self.out.send(Process::WindowServer, Message::FocusFrontWindow);
        }
        self.route();
    }

    /// Drag a window onto another desktop in Mission Control.
    pub fn drag_window_to_desktop(&mut self, wsid: WindowServerId, number: usize) {
        assert!(self.dock.mission_control, "Mission Control is not open");
        self.out.send(Process::WindowServer, Message::MoveToDesktop(wsid, number));
        self.route();
    }

    // Delivery.

    /// Put what was sent where it goes.
    fn route(&mut self) {
        while let Some(sent) = self.out.0.pop_front() {
            match sent {
                Sent::Message(to, message) => {
                    let inbox = self.inboxes.entry(to).or_default();
                    inbox.push_back(message);
                    if inbox.len() == 1 {
                        self.start_front(to);
                    }
                }
                Sent::Notification(notification) => self.notifications.push_back(notification),
                Sent::AxReply(id, reply) => {
                    if !self.cancelled_requests.remove(&id) {
                        self.ax_replies.insert(id, reply);
                    }
                }
            }
        }
    }

    /// Have an app start on the message at the front of its inbox, which it
    /// finishes after its delay. A hung app doesn't start.
    fn start_front(&mut self, process: Process) {
        let Process::App(pid) = process else { return };
        let waiting = self.inboxes.get(&process).is_some_and(|inbox| !inbox.is_empty());
        if let Some(app) = self.apps.get_mut(&pid) {
            app.front_done = (waiting && !app.hung).then(|| fake::now() + app.delay);
        }
    }

    /// When a process finishes the message at the front of its inbox, if it
    /// has started on it.
    fn front_done(&self, process: Process) -> Option<Instant> {
        match process {
            Process::App(pid) => self.apps.get(&pid)?.front_done,
            Process::WindowServer => Some(fake::now()),
        }
    }

    /// Return processes whose front inbox message has finished its delay.
    pub fn ready(&self) -> impl Iterator<Item = Process> + '_ {
        let now = fake::now();
        self.inboxes
            .iter()
            .filter(|(_, inbox)| !inbox.is_empty())
            .map(|(&p, _)| p)
            .filter(move |&p| self.front_done(p).is_some_and(|done| done <= now))
    }

    /// Return the earliest time an app finishes handling its front message.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.inboxes
            .iter()
            .filter(|(_, inbox)| !inbox.is_empty())
            .filter_map(|(&p, _)| self.front_done(p))
            .filter(|&t| t > fake::now())
            .min()
    }

    /// Have `process` handle its next message. Return false if it has none.
    pub fn step(&mut self, process: Process) -> bool {
        if !self.ready().any(|p| p == process) {
            return false;
        }
        let message = self.inboxes.get_mut(&process).unwrap().pop_front().unwrap();
        match process {
            Process::WindowServer => self.window_server.handle(message, &mut self.out),
            Process::App(pid) => {
                if let Some(app) = self.apps.get_mut(&pid) {
                    app.handle(message, &mut self.out);
                }
            }
        }
        self.start_front(process);
        self.route();
        true
    }

    /// Take the next notification for a process outside macOS.
    pub fn next_notification(&mut self) -> Option<Notification> {
        self.notifications.pop_front()
    }

    // What a process outside macOS can do.

    pub fn window_server(&self) -> &WindowServer {
        &self.window_server
    }

    /// Send the window server a message.
    pub fn send_window_server(&mut self, message: Message) {
        self.out.send(Process::WindowServer, message);
        self.route();
    }

    /// Send an app an accessibility request, which it handles after what is
    /// already in its inbox. Take the reply with [`Mac::take_ax_reply`] once
    /// the app has finished with it.
    pub fn ax_request(&mut self, pid: pid_t, request: Request) -> AxRequestId {
        let id = AxRequestId(self.next_request);
        self.next_request += 1;
        let Some(app) = self.apps.get(&pid) else {
            self.ax_replies.insert(id, Err(AXError::CannotComplete));
            return id;
        };
        let action: Option<(fn(String) -> Action, u32)> = match &request {
            Request::SetAttribute(ElementId::Window(id), ..) => Some((Action::Wrote, *id)),
            Request::PerformAction(ElementId::Window(id), _) => Some((Action::Raised, *id)),
            _ => None,
        };
        if let Some((action, id)) = action
            && let Some(window) = app.windows.iter().find(|w| w.id.0 == id)
        {
            let mission_control = if self.dock.mission_control {
                MissionControl::Open
            } else {
                MissionControl::Closed
            };
            self.ax_actions.push((action(window.title.clone()), mission_control));
        }
        self.out.send(Process::App(pid), Message::Ax(id, request));
        self.route();
        id
    }

    /// Take the reply to a request once the app has finished with it.
    pub fn take_ax_reply(&mut self, id: AxRequestId) -> Option<Result<Option<Value>, AXError>> {
        self.ax_replies.remove(&id)
    }

    /// Return whether a reply for `id` is ready to be taken.
    pub fn has_ax_reply(&self, id: AxRequestId) -> bool {
        self.ax_replies.contains_key(&id)
    }

    /// Discard any pending or future reply for `id`. The app still processes
    /// the request once it reaches it.
    pub fn cancel_ax_request(&mut self, id: AxRequestId) {
        if self.ax_replies.remove(&id).is_none() {
            self.cancelled_requests.insert(id);
        }
    }

    pub fn bundle_id(&self, pid: pid_t) -> Option<String> {
        self.apps.get(&pid).map(|app| format!("com.example.{}", app.name))
    }

    pub fn app_named(&self, name: &str) -> pid_t {
        let mut apps = self.apps.values().filter(|app| app.name == name);
        let app = apps.next().unwrap_or_else(|| panic!("no app named {name}"));
        assert!(apps.next().is_none(), "more than one app named {name}");
        app.pid
    }

    pub fn app_name(&self, pid: pid_t) -> Option<&str> {
        self.apps.get(&pid).map(|app| &*app.name)
    }

    pub fn apps(&self) -> impl Iterator<Item = pid_t> + '_ {
        self.apps.keys().copied()
    }

    // What a test can see. Nothing in the system has this view.

    /// The title of the main window of the app the window server has
    /// frontmost, which stands in for the window with the keyboard focus.
    // TODO: Model the key window apart from the main window. On macOS a sheet
    // or panel can be key while another window of its app is main.
    pub fn key_window(&self) -> Option<&str> {
        let app = self.apps.get(&self.window_server.frontmost?)?;
        self.title(app.main_window?)
    }

    pub fn any_app_hung(&self) -> bool {
        self.apps.values().any(|app| app.hung)
    }

    pub fn mission_control_open(&self) -> bool {
        self.dock.mission_control
    }

    pub fn ax_actions(&self) -> &[(Action, MissionControl)] {
        &self.ax_actions
    }

    pub fn clear_ax_actions(&mut self) {
        self.ax_actions.clear();
    }

    pub fn title(&self, wsid: WindowServerId) -> Option<&str> {
        let mut windows = self.apps.values().flat_map(|app| &app.windows);
        windows.find(|w| w.id == wsid).map(|w| &*w.title)
    }

    pub fn window_titled(&self, title: &str) -> WindowServerId {
        let mut matches =
            self.apps.values().flat_map(|app| &app.windows).filter(|w| w.title == title);
        let window = matches.next().unwrap_or_else(|| panic!("no window titled {title}"));
        assert!(matches.next().is_none(), "more than one window titled {title}");
        window.id
    }
}
