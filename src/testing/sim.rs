// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Run Glide against a simulated macOS.
//!
//! The real system is a set of processes and threads with their own event
//! loops, sending each other messages. The simulation keeps that shape: every
//! [`Process`] has an inbox, and a step delivers one message to one process.
//! The [`Schedule`] picks which process goes next, so the same scenario can be
//! run under different interleavings.
//!
//! [`mac`] models the macOS processes and knows nothing about Glide. [`glide`]
//! runs Glide's actors against it, with each app actor on its own thread as in
//! Glide. This module moves messages between them and keeps the clock: when
//! nothing is ready, it moves the clock to the next deadline.

mod app_thread;
mod glide;
mod mac;
mod ws_thread;

#[cfg(test)]
mod tests;

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use objc2_core_foundation::{CGPoint, CGRect};

use self::glide::{Actor, Glide};
pub use self::mac::{Action, WindowTraits};
use self::mac::{Mac, MissionControl, Notification};
pub use crate::actor::app::Quiet;
use crate::actor::layout::LayoutCommand;
use crate::actor::{mouse, reactor, space_manager};
use crate::config::Config;
use crate::sys::app::pid_t;
use crate::sys::ax::fake;
use crate::testing::scene::Scene;

/// Something with an inbox and its own event loop.
///
/// The order here is the order [`Schedule::GlideFirst`] serves them in.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Process {
    Glide(Actor),
    Mac(mac::Process),
}

/// Which process handles its next message when several have one waiting.
#[derive(Debug, Copy, Clone)]
pub enum Schedule {
    /// Glide handles everything it has before macOS does anything more.
    GlideFirst,
    /// macOS finishes everything it has before Glide handles any of it.
    MacFirst,
    /// A pseudorandom order determined by the seed.
    Seeded(u64),
}

impl Schedule {
    /// Run `scenario` under both fixed schedules and 16 seeded ones, on
    /// several threads. Panic with the first schedule that failed.
    ///
    /// For a deeper sweep, set `GLIDE_SIM_SEED_FACTOR` to run that many times
    /// as many seeds, and `GLIDE_SIM_FIRST_SEED` to start from a seed other
    /// than 1.
    pub fn each(scenario: impl Fn(Schedule) + Sync) {
        Schedule::sweep(16, scenario);
    }

    /// Run `scenario` under the fixed schedules and 8 seeded schedules, for
    /// parameterized tests that also sweep another dimension (such as step
    /// counts).
    pub fn sample(scenario: impl Fn(Schedule) + Sync) {
        Schedule::sweep(8, scenario);
    }

    fn sweep(seeds: u64, scenario: impl Fn(Schedule) + Sync) {
        let first = env_u64("GLIDE_SIM_FIRST_SEED").unwrap_or(1);
        // A zero state never changes under xorshift.
        assert!(first > 0, "GLIDE_SIM_FIRST_SEED must be at least 1");
        let seeds = seeds * env_u64("GLIDE_SIM_SEED_FACTOR").unwrap_or(1);
        let schedules: Vec<Schedule> = [Schedule::GlideFirst, Schedule::MacFirst]
            .into_iter()
            .chain((first..first + seeds).map(Schedule::Seeded))
            .collect();
        let next = AtomicUsize::new(0);
        let failed = AtomicUsize::new(usize::MAX);
        let threads = thread::available_parallelism().map_or(1, |n| n.get());
        let panics: Vec<_> = thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            if index >= schedules.len() || index > failed.load(Ordering::Relaxed) {
                                return None;
                            }
                            let run = AssertUnwindSafe(|| scenario(schedules[index]));
                            if let Err(panic) = catch_unwind(run) {
                                failed.fetch_min(index, Ordering::Relaxed);
                                return Some((index, panic));
                            }
                        }
                    })
                })
                .collect();
            workers.into_iter().filter_map(|worker| worker.join().unwrap()).collect()
        });
        if let Some((index, panic)) = panics.into_iter().min_by_key(|&(index, _)| index) {
            eprintln!("failed under {:?}", schedules[index]);
            resume_unwind(panic);
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name} must be a number, not {value:?}")),
    )
}

/// A focus event sent by an app actor to the reactor (`ApplicationActivated` or
/// `ApplicationMainWindowChanged`), paired with its [`Quiet`] classification.
#[derive(Debug, Clone, PartialEq)]
pub enum FocusReport {
    App(String, Quiet),
    Window(String, Quiet),
}

pub struct Sim {
    mac: Rc<RefCell<Mac>>,
    glide: Glide,
    glide_running: bool,
    schedule: Schedule,
    /// Messages waiting for Glide's actors. Messages for the macOS processes
    /// wait in [`Mac`]'s inboxes.
    inboxes: BTreeMap<Actor, VecDeque<glide::Message>>,
    steps: usize,
    /// How many inputs the user has given.
    inputs: usize,
}

/// How many steps a scenario may take before it counts as never settling.
const MAX_STEPS: usize = 10_000;

impl Sim {
    /// Make a system with one screen and the given number of desktops. Glide
    /// isn't running yet.
    pub fn new(schedule: Schedule, screen: CGRect, desktops: usize) -> Sim {
        Sim {
            mac: Rc::new(RefCell::new(Mac::new(screen, desktops))),
            glide: Glide::new(),
            glide_running: false,
            schedule,
            inboxes: BTreeMap::new(),
            steps: 0,
            inputs: 0,
        }
    }

    // What the user does. One process handles each of these right away; call
    // `run` to let the rest of the system react.

    /// Count an input from the user and return macOS to act on it.
    fn user(&mut self) -> RefMut<'_, Mac> {
        self.inputs += 1;
        self.mac.borrow_mut()
    }

    pub fn launch_app(&mut self, name: &str) -> pid_t {
        self.user().launch_app(name)
    }

    pub fn open_window(&mut self, pid: pid_t, title: &str) {
        self.user().open_window(pid, title);
    }

    /// Open a window in `pid`, sending `kAXMainWindowChangedNotification`
    /// before `kAXWindowCreatedNotification`.
    pub fn open_window_main_first(&mut self, pid: pid_t, title: &str) {
        self.user().open_window_main_first(pid, title);
    }

    /// Open a window in `pid` configured with `traits`.
    pub fn open_window_with(&mut self, pid: pid_t, title: &str, traits: WindowTraits) {
        self.user().open_window_with(pid, title, traits);
    }

    pub fn open_window_at_layer(&mut self, pid: pid_t, title: &str, layer: i32) {
        self.user().open_window_at_layer(pid, title, layer);
    }

    pub fn set_window_layer(&mut self, title: &str, layer: i32) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.set_window_layer(wsid, layer);
    }
    pub fn close_window(&mut self, title: &str) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.close_window(wsid);
    }

    /// Minimize a window to the Dock.
    pub fn minimize_window(&mut self, title: &str) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.minimize_window(wsid);
    }

    /// Restore a minimized window from the Dock.
    pub fn restore_window(&mut self, title: &str) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.restore_window(wsid);
    }

    pub fn click_window(&mut self, title: &str) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.click_window(wsid);
    }

    /// Move the mouse cursor to `point` on the screen.
    pub fn move_mouse(&mut self, point: CGPoint) {
        self.user().move_mouse(point);
        if self.glide_running {
            let mac = Rc::clone(&self.mac);
            self.glide.mouse_moved(&mac);
        }
    }

    /// Move the mouse cursor to the center of the window titled `title`.
    pub fn move_mouse_to_window(&mut self, title: &str) {
        let point = {
            let mac = self.mac.borrow();
            let wsid = mac.window_titled(title);
            let frame = mac
                .window_server()
                .info(wsid)
                .unwrap_or_else(|| panic!("window {title:?} is not on screen"))
                .frame;
            frame.mid()
        };
        self.move_mouse(point);
    }

    /// Move or resize a window with the mouse.
    pub fn set_window_frame(&mut self, title: &str, frame: CGRect) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.set_window_frame(wsid, frame);
    }

    /// Give Glide a layout command, as a key binding would.
    pub fn command(&mut self, command: LayoutCommand) {
        assert!(self.glide_running);
        self.inputs += 1;
        let event = reactor::Event::Command(reactor::Command::Layout(command));
        self.send(Actor::Reactor, glide::Message::Reactor(event));
    }

    /// Make an app stop responding, or start again.
    pub fn set_app_hung(&mut self, pid: pid_t, hung: bool) {
        self.mac.borrow_mut().set_app_hung(pid, hung);
    }

    /// Make an app take `delay` to handle each message and accessibility
    /// request.
    pub fn set_app_delay(&mut self, pid: pid_t, delay: Duration) {
        self.mac.borrow_mut().set_app_delay(pid, delay);
    }

    /// Configure whether `Message::MakeKey` requests for `pid` are silently
    /// dropped by the simulated window server.
    pub fn set_ignores_make_key(&mut self, pid: pid_t, ignores: bool) {
        self.mac.borrow_mut().set_ignores_make_key(pid, ignores);
    }

    /// Run everything due as [`Sim::run`] does, advancing the clock by at least
    /// `duration`.
    pub fn wait(&mut self, duration: Duration) {
        let until = fake::now() + duration;
        self.run();
        if fake::now() < until {
            fake::set_clock(until);
            self.run();
        }
    }

    /// Return the pid of the simulated app named `name`.
    pub fn app(&self, name: &str) -> pid_t {
        self.mac.borrow().app_named(name)
    }

    pub fn open_mission_control(&mut self) {
        self.user().open_mission_control();
    }

    pub fn close_mission_control(&mut self) {
        self.user().close_mission_control();
    }

    pub fn switch_desktop(&mut self, number: usize) {
        self.user().switch_desktop(number);
    }

    pub fn drag_window_to_desktop(&mut self, title: &str, number: usize) {
        let mut mac = self.user();
        let wsid = mac.window_titled(title);
        mac.drag_window_to_desktop(wsid, number);
    }

    pub fn start_glide(&mut self) {
        assert!(!self.glide_running);
        self.glide_running = true;
        self.glide.start(&self.mac.borrow());
    }

    /// Replace Glide's configuration, as reloading the config file does.
    pub fn update_config(&mut self, config: Arc<Config>) {
        assert!(self.glide_running);
        self.send(
            Actor::SpaceManager,
            glide::Message::SpaceManager(space_manager::Event::ConfigUpdated(config.clone())),
        );
        self.send(
            Actor::Mouse,
            glide::Message::Mouse(mouse::Request::ConfigUpdated(config)),
        );
    }

    // Running the system.

    /// Deliver messages until every inbox is empty and nothing is waiting for
    /// a deadline, moving the clock forward to each deadline in turn.
    pub fn run(&mut self) {
        while self.step() {}
    }

    /// Let one process take a step. Return false if none has anything to do.
    pub fn step(&mut self) -> bool {
        self.collect();
        let mut ready: BTreeSet<Process> = BTreeSet::new();
        ready.extend(
            self.inboxes
                .iter()
                .filter(|(_, q)| !q.is_empty())
                .filter(|&(&a, _)| {
                    !matches!(a, Actor::WindowServer if self.glide.window_server_is_calling())
                        && !matches!(a, Actor::App(pid) if self.glide.app_is_calling(pid))
                })
                .map(|(&a, _)| Process::Glide(a)),
        );
        if self.glide.window_server_is_calling() {
            ready.insert(Process::Glide(Actor::WindowServer));
        }
        ready.extend(self.glide.woken_apps(&self.mac.borrow()).map(Process::Glide));
        if self.glide.time_to_raise_timeout() == Some(Duration::ZERO) {
            ready.insert(Process::Glide(Actor::RaiseManager));
        }
        ready.extend(self.mac.borrow().ready().map(Process::Mac));
        if ready.is_empty() {
            // Nothing happens until the next deadline.
            let now = fake::now();
            let deadlines = [
                self.glide.time_to_raise_timeout().map(|wait| now + wait),
                self.glide.next_call_due(),
                self.mac.borrow().next_deadline(),
            ];
            let Some(next) = deadlines.into_iter().flatten().min() else {
                return false;
            };
            fake::set_clock(next);
            return true;
        }
        let ready: Vec<Process> = ready.into_iter().collect();
        self.steps += 1;
        assert!(self.steps < MAX_STEPS, "the system did not settle");
        let process = match &mut self.schedule {
            Schedule::GlideFirst => ready[0],
            Schedule::MacFirst => ready[ready.len() - 1],
            Schedule::Seeded(state) => {
                // xorshift64
                *state ^= *state << 13;
                *state ^= *state >> 7;
                *state ^= *state << 17;
                ready[(*state % ready.len() as u64) as usize]
            }
        };
        match process {
            Process::Glide(actor) => {
                // An actor waiting on a call gets the reply before its next inbox message.
                let calling = matches!(
                    actor,
                    Actor::WindowServer if self.glide.window_server_is_calling()
                ) || matches!(actor, Actor::App(pid) if self.glide.app_is_calling(pid));
                let message = match calling {
                    true => None,
                    false => self.inboxes.get_mut(&actor).and_then(|inbox| inbox.pop_front()),
                };
                self.glide.deliver(actor, message, &self.mac);
            }
            Process::Mac(process) => {
                self.mac.borrow_mut().step(process);
            }
        }
        true
    }

    fn send(&mut self, actor: Actor, message: glide::Message) {
        self.inboxes.entry(actor).or_default().push_back(message);
    }

    /// Move what was sent to Glide's actors into their inboxes.
    fn collect(&mut self) {
        while let Some(n) = self.mac.borrow_mut().next_notification() {
            let actor = match n {
                // Nothing observes macOS until Glide starts.
                _ if !self.glide_running => continue,
                Notification::Ax { pid, .. } => Actor::App(pid),
                Notification::MissionControl(_) => Actor::Dock,
                Notification::Workspace(_) => Actor::WmController,
            };
            let message = glide::Message::Notification(n);
            self.inboxes.entry(actor).or_default().push_back(message);
        }
        for (actor, m) in self.glide.take_sent() {
            self.send(actor, m);
        }
    }

    // What a test can observe.

    /// The titles of the windows Glide has tiled on a desktop, sorted.
    pub fn tiled(&self, desktop: usize) -> Vec<String> {
        let mac = self.mac.borrow();
        let mut titles: Vec<_> = self
            .glide
            .tiled_windows(mac.window_server().desktop(desktop))
            .into_iter()
            .filter_map(|wid| Some(mac.title(wid.wsid()?)?.to_owned()))
            .collect();
        titles.sort();
        titles
    }

    /// The windows on screen as the window server has them, labelled by
    /// title.
    pub fn scene(&self) -> Scene {
        let mac = self.mac.borrow();
        let window_server = mac.window_server();
        let on_screen = window_server.windows_on_screen();
        let title = |wsid| mac.title(wsid).unwrap().to_owned();
        let scene = on_screen.iter().fold(Scene::new(window_server.screen()), |scene, w| {
            scene.window(title(w.id), w.frame)
        });
        scene.front_to_back(on_screen.iter().map(|w| title(w.id)))
    }

    /// The title of the window Glide has selected on the desktop being
    /// shown.
    pub fn selected(&mut self) -> Option<String> {
        let mac = self.mac.borrow();
        let space = mac.window_server().current_desktop();
        // Glide has no layout to select in until it has tiled a window there.
        if self.glide.tiled_windows(space).is_empty() {
            return None;
        }
        let wid = self.glide.selected_window(space)?;
        Some(mac.title(wid.wsid()?)?.to_owned())
    }

    /// Return the `ApplicationActivated` and `ApplicationMainWindowChanged`
    /// events received by the reactor, in arrival order.
    pub fn focus_reports_from_app_actors(&self) -> &[FocusReport] {
        self.glide.reported_focus()
    }

    /// Each window Glide's selection moved to, in order, on whichever desktop
    /// was being shown.
    pub fn selection_history(&self) -> &[String] {
        self.glide.selection_history()
    }

    /// How many inputs the user has given so far.
    pub fn inputs(&self) -> usize {
        self.inputs
    }

    /// The title of the frontmost app's main window, which stands in for the
    /// window with the keyboard focus.
    pub fn key_window(&self) -> Option<String> {
        self.mac.borrow().key_window().map(str::to_owned)
    }

    /// The desktop being shown, counting from 1.
    pub fn current_desktop(&self) -> usize {
        self.mac.borrow().window_server().current_desktop_number()
    }

    /// What Glide did to windows while Mission Control was open.
    pub fn actions_during_mission_control(&self) -> Vec<Action> {
        self.mac
            .borrow()
            .ax_actions()
            .iter()
            .filter(|(_, mc)| *mc == MissionControl::Open)
            .map(|(a, _)| a.clone())
            .collect()
    }

    /// Forget what Glide has done so far.
    pub fn clear_actions(&mut self) {
        self.mac.borrow_mut().clear_ax_actions();
    }

    pub fn actions(&self) -> Vec<Action> {
        self.mac.borrow().ax_actions().iter().map(|(a, _)| a.clone()).collect()
    }
}
