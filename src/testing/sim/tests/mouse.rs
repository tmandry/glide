// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Simulator scenarios for focus driven by the mouse cursor.

use std::sync::Arc;
use std::time::Duration;

use super::{Action, Harness, Schedule, screen};
use crate::actor::layout::LayoutCommand;
use crate::config::Config;
use crate::model::Direction;
use crate::testing::sim::FocusReport;

/// Turn off warping the mouse to the focused window, so only the user's cursor
/// moves it.
fn without_mouse_warp(sim: &mut Harness) {
    let mut config = Config::default();
    config.settings.default_disable = false;
    config.settings.animate = false;
    config.settings.mouse_follows_focus = false;
    sim.update_config(Arc::new(config));
    sim.run();
}

/// Open each app with its windows, in order, then start Glide. The last app is
/// frontmost and its last window has the keyboard focus.
fn row(schedule: Schedule, apps: &[(&str, &[&str])]) -> Harness {
    let mut sim = Harness::new(schedule, screen(), 1);
    for &(name, windows) in apps {
        let pid = sim.launch_app(name);
        for window in windows {
            sim.open_window(pid, window);
        }
    }
    sim.run();
    sim.start_glide();
    sim.run();
    sim.clear_actions();
    sim
}

#[test]
fn moving_the_mouse_over_a_window_focuses_it() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1", "A2"])]);
        assert_eq!(sim.key_window().as_deref(), Some("A2"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A2"), "{schedule:?}");
        let reports = sim.focus_reports_from_app_actors().len();

        sim.move_mouse_to_window("A1");
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.actions(), [Action::Raised("A1".into())], "{schedule:?}");
        let reports = &sim.focus_reports_from_app_actors()[reports..];
        assert!(
            reports.iter().any(|r| matches!(
                r,
                FocusReport::Window(title, _) if title == "A1"
            )),
            "{schedule:?}: {reports:?}"
        );
    });
}

/// Hovering a window while it is moving defers focus until the window has
/// settled, then focuses the window under the cursor.
#[test]
fn it_defers_mouse_focus_until_moving_windows_settle() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1"]), ("B", &["B1"])]);
        assert_eq!(sim.key_window().as_deref(), Some("B1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("B1"), "{schedule:?}");
        let before = sim.scene();
        let direction = if before.frame("A1").origin.x < before.frame("B1").origin.x {
            Direction::Left
        } else {
            Direction::Right
        };

        without_mouse_warp(&mut sim);

        // Keep B1's frame in flight while the cursor moves over it.
        let b = sim.app("B");
        sim.set_app_delay(b, Duration::from_secs(1));

        // Moving B1 towards A1 swaps the two windows.
        sim.command(LayoutCommand::MoveNode(direction));
        // Before the frames arrive, B1 still occupies its old tile.
        sim.move_mouse_to_window("B1");
        sim.run();

        // The cursor ends over A1, so focus follows it there only once the
        // moving windows have settled.
        assert_eq!(sim.key_window().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A1"), "{schedule:?}");
        let raised: Vec<_> = sim
            .actions()
            .into_iter()
            .filter(|action| matches!(action, Action::Raised(_)))
            .collect();
        assert_eq!(raised, [Action::Raised("A1".into())], "{schedule:?}");
        if before.frame("A1").origin.x < before.frame("B1").origin.x {
            sim.scene().assert("B1").left_of("A1");
        } else {
            sim.scene().assert("A1").left_of("B1");
        }
    });
}

/// A still window under the cursor gets focus while other windows are moving.
#[test]
fn it_focuses_a_still_window_hovered_during_an_animation() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1", "A2"]), ("B", &["B1"])]);
        sim.click_window("A1");
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A1"), "{schedule:?}");
        without_mouse_warp(&mut sim);
        let before = sim.scene();
        let a1 = before.frame("A1");
        let a2 = before.frame("A2");
        let b1 = before.frame("B1");
        let direction = if a2.origin.x < a1.origin.x {
            Direction::Left
        } else {
            Direction::Right
        };

        // Keep A1 and A2's frames in flight while the cursor moves.
        let a = sim.app("A");
        sim.set_app_delay(a, Duration::from_secs(1));

        // Swapping A1 and A2 moves them while B1 stays settled.
        sim.command(LayoutCommand::MoveNode(direction));
        sim.move_mouse_to_window("B1");

        // B1 takes focus without waiting for A1 and A2 to move.
        let mut steps = 0;
        while sim.key_window().as_deref() != Some("B1")
            || !sim.actions().contains(&Action::Raised("B1".into()))
        {
            assert!(sim.step(), "{schedule:?} did not settle after {steps} steps");
            steps += 1;
            assert!(steps < 1000, "{schedule:?} did not focus B1");
        }
        assert_eq!(sim.scene().frame("A1"), a1, "{schedule:?}");
        assert_eq!(sim.scene().frame("A2"), a2, "{schedule:?}");

        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("B1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("B1"), "{schedule:?}");
        assert_eq!(sim.scene().frame("A1"), a2, "{schedule:?}");
        assert_eq!(sim.scene().frame("A2"), a1, "{schedule:?}");
        assert_eq!(sim.scene().frame("B1"), b1, "{schedule:?}");
    });
}
