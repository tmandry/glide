// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::Event;
use crate::actor::app::Cause;
use crate::collections::HashMap;
use crate::sys::app::pid_t;
use crate::sys::window_server::WindowId;

/// Keeps track of the main window.
#[derive(Default)]
pub(crate) struct MainWindowTracker {
    apps: HashMap<pid_t, AppState>,
    global_frontmost: Option<pid_t>,
}

struct AppState {
    is_frontmost: bool,
    frontmost_cause: Cause,
    main_window: Option<WindowId>,
}

impl MainWindowTracker {
    /// Return the focused window and its [`Cause`] if a `WindowFocused` layout
    /// event should be evaluated.
    #[must_use]
    pub fn handle_event(&mut self, event: &Event) -> Option<(WindowId, Cause)> {
        // There are two kinds of edges that can transition from one main window
        // state to another: an app main window change and a frontmost app
        // change. App events carry a `Cause`; global frontmost changes carry
        // none, so they inherit the app's most recent `frontmost_cause`. The
        // reactor decides which `Cause::Raise` reports update the layout.
        let (event_pid, cause) = match event {
            &Event::ApplicationLaunched {
                pid, is_frontmost, main_window, ..
            } => {
                self.apps.insert(
                    pid,
                    AppState {
                        is_frontmost,
                        frontmost_cause: Cause::Other,
                        main_window,
                    },
                );
                (pid, Cause::Other)
            }
            &Event::ApplicationThreadTerminated(pid) => {
                self.apps.remove(&pid);
                return None;
            }
            &Event::ApplicationActivated(pid, _, cause) => {
                let app = self.apps.get_mut(&pid)?;
                app.is_frontmost = true;
                app.frontmost_cause = cause;
                (pid, cause)
            }
            &Event::ApplicationDeactivated(pid) => {
                let app = self.apps.get_mut(&pid)?;
                app.is_frontmost = false;
                return None;
            }
            &Event::ApplicationGloballyActivated(pid) => {
                // See the comment in main_window() for the difference between
                // this and the ApplicationActivated event.
                self.global_frontmost = Some(pid);
                let Some(app) = self.apps.get(&pid) else { return None };
                (pid, app.frontmost_cause)
            }
            &Event::ApplicationGloballyDeactivated(pid) => {
                if self.global_frontmost == Some(pid) {
                    self.global_frontmost = None;
                }
                // The app can reactivate without its actor seeing a
                // deactivation, so the earlier raise no longer explains
                // subsequent activations.
                if let Some(app) = self.apps.get_mut(&pid) {
                    app.frontmost_cause = Cause::Other;
                }
                return None;
            }
            &Event::ApplicationMainWindowChanged(pid, wid, _, cause) => {
                let app = self.apps.get_mut(&pid)?;
                app.main_window = wid;
                // A later raise or user action can change the main window
                // before the earlier global activation arrives; attribute that
                // activation to the newer change.
                let later = match (app.frontmost_cause, cause) {
                    (Cause::Raise(_), Cause::Other) => true,
                    (Cause::Raise(earlier), Cause::Raise(now)) => now > earlier,
                    _ => false,
                };
                if app.is_frontmost && later {
                    app.frontmost_cause = cause;
                }
                (pid, cause)
            }
            Event::ApplicationTerminated(..)
            | Event::StartupComplete
            | Event::WindowsDiscovered { .. }
            | Event::WindowCreated(..)
            | Event::WindowBecameVisible(..)
            | Event::WindowDestroyed(..)
            | Event::WindowTitleChanged(..)
            | Event::WindowFrameChanged(..)
            | Event::WindowSettled(..)
            | Event::ScreenParametersChanged { .. }
            | Event::SpaceChanged(..)
            | Event::MouseUp
            | Event::MouseMovedOverWindow(..)
            | Event::GroupBarTabClicked(..)
            | Event::GroupBarTabCloseClicked(..)
            | Event::GroupBarTabMoved { .. }
            | Event::RaiseCompleted { .. }
            | Event::RaiseRequestFailed { .. }
            | Event::RaiseTimeout { .. }
            | Event::ScrollWheel { .. }
            | Event::LeftMouseDown(_)
            | Event::LeftMouseDragged(_)
            | Event::Command(..)
            | Event::ConfigChanged(_)
            | Event::SaveAndExit(_)
            | Event::SpaceStateChanged(_)
            | Event::WindowsOnScreenUpdated { .. } => return None,
        };
        if Some(event_pid) == self.global_frontmost {
            if let Some(wid) = self.main_window() {
                return Some((wid, cause));
            }
        }
        None
    }

    /// The main window of the active app, if any.
    pub fn main_window(&self) -> Option<WindowId> {
        // Because apps self-report this event from their respective
        // threads, they can appear out of order. To mitigate this, we
        // require that the "global" view from NSNotificationCenter
        // agrees with the app about which is frontmost. This guarantees
        // eventual consistency.
        //
        // Since the global events provide an authoritative ordering, why
        // care about this event at all? The reason is that we want to
        // know what the main window of the app is upon activation. This
        // is important when the user clicks on a window of the app
        // that was not previously the main window: The frontmost app
        // and its main window can switch at the same time. In that case
        // we don't want to record the old main window as having focus,
        // since it never did. So we wait until both events are received.
        let Some(pid) = self.global_frontmost else {
            return None;
        };
        match self.apps.get(&pid) {
            Some(&AppState {
                is_frontmost: true,
                main_window: Some(window),
                ..
            }) => Some(window),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use test_log::test;

    use super::super::testing::{Apps, make_windows};
    use super::super::{
        Cause, Event, ExposeActive, LayoutManager, Quiet, Reactor, SpaceId, WindowId,
    };
    use crate::actor::raise::SequenceId;
    use crate::sys::screen::CoordinateConverter;
    use crate::sys::window_server::{WindowServerInfo, WindowsOnScreen};

    #[test]
    fn a_global_activation_takes_the_cause_of_the_main_window_change_before_it() {
        use Event::*;
        let mut tracker = super::MainWindowTracker::default();
        let a1 = WindowId::new(1, 1);
        let a2 = WindowId::new(1, 2);
        let launched = |pid, main_window| ApplicationLaunched {
            pid,
            info: Default::default(),
            handle: crate::actor::app::AppThreadHandle::new_for_test(
                tokio::sync::mpsc::unbounded_channel().0,
            ),
            is_frontmost: false,
            main_window,
            visible_windows: vec![],
        };
        let _ = tracker.handle_event(&launched(1, Some(a1)));
        let _ = tracker.handle_event(&ApplicationActivated(
            1,
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        let _ = tracker.handle_event(&ApplicationMainWindowChanged(
            1,
            Some(a2),
            Quiet::No,
            Cause::Raise(SequenceId::new(2)),
        ));
        assert_eq!(
            tracker.handle_event(&ApplicationGloballyActivated(1)),
            Some((a2, Cause::Raise(SequenceId::new(2))))
        );
    }

    #[test]
    fn a_global_activation_inherits_a_later_raise_cause_but_not_over_a_user_activation() {
        use Event::*;
        let launched = |pid, main_window| ApplicationLaunched {
            pid,
            info: Default::default(),
            handle: crate::actor::app::AppThreadHandle::new_for_test(
                tokio::sync::mpsc::unbounded_channel().0,
            ),
            is_frontmost: false,
            main_window,
            visible_windows: vec![],
        };
        let a1 = WindowId::new(1, 1);
        let a2 = WindowId::new(1, 2);

        let mut tracker = super::MainWindowTracker::default();
        let _ = tracker.handle_event(&launched(1, Some(a1)));
        let _ = tracker.handle_event(&ApplicationActivated(
            1,
            Quiet::No,
            Cause::Raise(SequenceId::new(1)),
        ));
        let _ = tracker.handle_event(&ApplicationMainWindowChanged(
            1,
            Some(a2),
            Quiet::Yes,
            Cause::Raise(SequenceId::new(2)),
        ));
        assert_eq!(
            tracker.handle_event(&ApplicationGloballyActivated(1)),
            Some((a2, Cause::Raise(SequenceId::new(2))))
        );

        let mut tracker = super::MainWindowTracker::default();
        let _ = tracker.handle_event(&launched(1, Some(a1)));
        let _ = tracker.handle_event(&ApplicationActivated(1, Quiet::No, Cause::Other));
        let _ = tracker.handle_event(&ApplicationMainWindowChanged(
            1,
            Some(a2),
            Quiet::Yes,
            Cause::Raise(SequenceId::new(2)),
        ));
        assert_eq!(
            tracker.handle_event(&ApplicationGloballyActivated(1)),
            Some((a2, Cause::Other))
        );
    }

    #[test]
    fn global_deactivation_resets_frontmost_cause_to_other() {
        use Event::*;
        let a1 = WindowId::new(1, 1);
        let mut tracker = super::MainWindowTracker::default();
        let _ = tracker.handle_event(&ApplicationLaunched {
            pid: 1,
            info: Default::default(),
            handle: crate::actor::app::AppThreadHandle::new_for_test(
                tokio::sync::mpsc::unbounded_channel().0,
            ),
            is_frontmost: false,
            main_window: Some(a1),
            visible_windows: vec![],
        });
        let _ = tracker.handle_event(&ApplicationActivated(
            1,
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        assert_eq!(tracker.handle_event(&ApplicationGloballyDeactivated(1)), None);
        assert_eq!(
            tracker.handle_event(&ApplicationGloballyActivated(1)),
            Some((a1, Cause::Other))
        );
    }

    #[test]
    fn it_tracks_frontmost_app_and_main_window_correctly() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutManager::new_for_test());
        let space = SpaceId::new(1);
        reactor.handle_event(ScreenParametersChanged {
            frames: vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
            spaces: vec![Some(space)],

            converter: CoordinateConverter::default(),
            scale_factors: vec![2.0],
            on_screen: Default::default(),
        });
        assert_eq!(None, reactor.main_window());

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(2),
            Some(WindowId::new(1, 1)),
            true,
        ));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(2), None, false));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 1)));

        reactor.handle_event(ApplicationGloballyDeactivated(1));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationActivated(2, Quiet::No, Cause::Other));
        reactor.handle_event(ApplicationGloballyActivated(2));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 2)),
            Quiet::No,
            Cause::Other,
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(2, 2)));
        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
            Cause::Other,
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        reactor.handle_event(ApplicationDeactivated(1));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        reactor.handle_event(ApplicationDeactivated(2));
        assert_eq!(None, reactor.main_window());

        reactor.handle_event(ApplicationGloballyActivated(3));
        assert_eq!(None, reactor.main_window());

        reactor.handle_events(apps.make_app_with_opts(
            3,
            make_windows(2),
            Some(WindowId::new(3, 1)),
            true,
        ));
        assert_eq!(Some(WindowId::new(3, 1)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(3, 1)));
    }

    #[test]
    fn it_does_not_update_layout_for_quiet_raises() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutManager::new_for_test());
        let space = SpaceId::new(1);
        reactor.handle_event(ScreenParametersChanged {
            frames: vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
            spaces: vec![Some(space)],

            converter: CoordinateConverter::default(),
            scale_factors: vec![2.0],
            on_screen: Default::default(),
        });

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(2),
            Some(WindowId::new(1, 1)),
            true,
        ));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(2), None, false));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 1)));

        reactor.handle_event(ApplicationGloballyDeactivated(1));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationGloballyActivated(2));
        reactor.handle_event(ApplicationActivated(
            2,
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 2)),
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 1)));

        reactor.handle_event(ApplicationActivated(2, Quiet::No, Cause::Other));
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(2, 2)));

        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 1)),
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        assert_eq!(Some(WindowId::new(2, 1)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(2, 2)));

        reactor.handle_event(ApplicationActivated(
            1,
            Quiet::Yes,
            Cause::Raise(SequenceId::new(1)),
        ));
        reactor.handle_event(ApplicationGloballyActivated(1));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(2, 2)));

        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
            Cause::Other,
        ));
        assert_eq!(Some(WindowId::new(1, 2)), reactor.main_window());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
    }

    #[test]
    fn it_restores_the_layout_selection_when_a_focus_raise_fails() {
        use Event::*;
        use objc2_core_foundation::{CGPoint, CGSize};

        use super::super::Command;
        use crate::actor::layout::LayoutCommand;
        use crate::model::Direction;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutManager::new_for_test());
        let space = SpaceId::new(1);
        reactor.handle_event(ScreenParametersChanged {
            frames: vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
            spaces: vec![Some(space)],

            converter: CoordinateConverter::default(),
            scale_factors: vec![2.0],
            on_screen: Default::default(),
        });

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(3),
            Some(WindowId::new(1, 1)),
            true,
        ));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());

        reactor.handle_event(Event::Command(Command::Layout(LayoutCommand::MoveFocus(
            Direction::Right,
        ))));
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
        let (_, Some(sequence_id)) = reactor.last_focused_per_space[&space] else {
            panic!("expected focus request for space");
        };

        // Failures for a different window or an earlier sequence id leave the
        // selection and latest focus raise unchanged.
        reactor.handle_event(RaiseRequestFailed {
            windows: vec![WindowId::new(1, 3)],
            sequence_id,
            quiet: Quiet::No,
        });
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
        assert_eq!(
            reactor.latest_focus_raise,
            Some((WindowId::new(1, 2), sequence_id))
        );
        reactor.handle_event(RaiseRequestFailed {
            windows: vec![WindowId::new(1, 2)],
            sequence_id: SequenceId::new(sequence_id.as_u64() - 1),
            quiet: Quiet::No,
        });
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
        assert_eq!(
            reactor.latest_focus_raise,
            Some((WindowId::new(1, 2), sequence_id))
        );

        reactor.handle_event(RaiseRequestFailed {
            windows: vec![WindowId::new(1, 2)],
            sequence_id,
            quiet: Quiet::No,
        });
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 1)));
        assert_eq!(reactor.latest_focus_raise, None);
    }

    #[test]
    fn it_ignores_the_focus_from_a_raise_a_later_focus_command_replaced() {
        use Event::*;
        use objc2_core_foundation::{CGPoint, CGSize};

        use super::super::Command;
        use crate::actor::layout::LayoutCommand;
        use crate::model::Direction;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutManager::new_for_test());
        let space = SpaceId::new(1);
        reactor.handle_event(ScreenParametersChanged {
            frames: vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
            spaces: vec![Some(space)],

            converter: CoordinateConverter::default(),
            scale_factors: vec![2.0],
            on_screen: Default::default(),
        });

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(3),
            Some(WindowId::new(1, 1)),
            true,
        ));
        let move_right =
            || Event::Command(Command::Layout(LayoutCommand::MoveFocus(Direction::Right)));
        reactor.handle_event(move_right());
        reactor.handle_event(move_right());
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 3)));

        // The raise for the first command arrives after the second command.
        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
            Cause::Raise(SequenceId::new(1)),
        ));
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 3)));

        // The user focuses the same window.
        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
            Cause::Other,
        ));
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));

        // Earlier raises and newer non-focus raises are ignored.
        reactor.handle_event(move_right());
        let move_left = Event::Command(Command::Layout(LayoutCommand::MoveFocus(Direction::Left)));
        reactor.handle_event(move_left);
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
        let (_, last) = reactor.latest_focus_raise.unwrap();
        for (idx, sequence_id) in [
            (2, SequenceId::new(last.as_u64() - 3)),
            (3, SequenceId::new(last.as_u64() - 1)),
            (3, SequenceId::new(last.as_u64() + 1)),
        ] {
            reactor.handle_event(ApplicationMainWindowChanged(
                1,
                Some(WindowId::new(1, idx)),
                Quiet::No,
                Cause::Raise(sequence_id),
            ));
        }
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(1, 2)));
    }

    #[test]
    fn it_selects_main_window_when_space_is_enabled() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutManager::new_for_test());
        let pid = 3;
        let windows = make_windows(2);
        let on_screen = windows
            .iter()
            .map(|info| WindowServerInfo {
                id: info.sys_id.unwrap(),
                pid,
                layer: 0,
                frame: info.frame,
                spaces: vec![],
            })
            .collect::<Vec<_>>();
        let space = SpaceId::new(1);
        reactor.handle_event(ScreenParametersChanged {
            frames: vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
            spaces: vec![Some(space)],

            converter: CoordinateConverter::default(),
            scale_factors: vec![2.0],
            on_screen: Default::default(),
        });

        reactor.handle_events(apps.make_app_with_opts(
            pid,
            windows,
            Some(WindowId::new(3, 1)),
            false,
        ));

        reactor.handle_event(SpaceChanged(
            vec![None],
            WindowsOnScreen::new(vec![]),
            ExposeActive(false),
        ));
        reactor.handle_event(ApplicationActivated(3, Quiet::No, Cause::Other));
        reactor.handle_event(ApplicationGloballyActivated(3));
        reactor.handle_event(WindowsDiscovered {
            pid,
            new: vec![],
            known_visible: vec![WindowId::new(3, 1), WindowId::new(3, 2)],
        });
        assert_eq!(Some(WindowId::new(3, 1)), reactor.main_window());

        reactor.handle_event(SpaceChanged(
            vec![Some(space)],
            WindowsOnScreen::new(on_screen),
            ExposeActive(false),
        ));
        assert_eq!(reactor.layout.selected_window(space), Some(WindowId::new(3, 1)));
    }
}
