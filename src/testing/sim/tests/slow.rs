// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Scenarios where macOS or an app takes a long time.

use std::time::Duration;

use super::{Harness, screen};
use crate::actor::layout::LayoutCommand;
use crate::model::Direction;
use crate::sys::app::pid_t;
use crate::testing::sim::Schedule;

/// Apps A and B have one window each, side by side. B1 has the keyboard
/// focus and Glide is running.
fn two_apps(schedule: Schedule) -> (Harness, pid_t, pid_t) {
    let mut sim = Harness::new(schedule, screen(), 1);
    let a = sim.launch_app("A");
    sim.open_window(a, "A1");
    let b = sim.launch_app("B");
    sim.open_window(b, "B1");
    sim.run();
    sim.start_glide();
    sim.run();
    sim.clear_actions();
    (sim, a, b)
}

/// The focus command that moves from B1 to A1.
fn focus_a1(sim: &Harness) -> LayoutCommand {
    let a1_is_left = sim.scene().frame("A1").origin.x < sim.scene().frame("B1").origin.x;
    LayoutCommand::MoveFocus(if a1_is_left {
        Direction::Left
    } else {
        Direction::Right
    })
}

#[test]
fn the_selection_returns_when_an_app_is_too_slow_to_raise() {
    Schedule::each(|schedule| {
        let (mut sim, a, _) = two_apps(schedule);
        // Glide gives up on raising A1 before A gets to it.
        sim.set_app_delay(a, Duration::from_secs(1));
        let command = focus_a1(&sim);
        sim.command(command);
        sim.run();

        assert_eq!(sim.key_window().as_deref(), Some("B1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("B1"), "{schedule:?}");
    });
}

#[test]
fn a_hung_app_does_not_hold_up_other_apps() {
    Schedule::each(|schedule| {
        let (mut sim, a, b) = two_apps(schedule);
        sim.set_app_hung(a, true);
        sim.open_window(b, "B2");
        sim.run();
        assert_eq!(sim.tiled(1), ["A1", "B1", "B2"], "{schedule:?}");
        sim.scene().assert("B1").same_size_as("B2");
        let third = screen().size.width / 3.0;
        assert!(
            (sim.scene().frame("B2").size.width - third).abs() < 1.0,
            "{schedule:?}"
        );
    });
}

#[test]
fn layout_recovers_after_an_app_stops_hanging() {
    Schedule::each(|schedule| {
        let (mut sim, a, b) = two_apps(schedule);
        sim.set_app_hung(a, true);
        sim.open_window(b, "B2");
        sim.run();
        sim.set_app_hung(a, false);
        sim.run();
        sim.scene().assert("A1").same_size_as("B1").same_size_as("B2");
    });
}

// TODO: Fails under most schedules. Glide writes size before position and skips
// the position write when the size write times out. After A recovers, applying
// the queued size is a no-op, so A1 never moves.
#[test]
#[ignore]
fn a_window_moved_while_its_app_hangs_moves_once_the_app_responds() {
    Schedule::each(|schedule| {
        let (mut sim, a, _) = two_apps(schedule);
        let a1_was_left = sim.scene().frame("A1").origin.x < sim.scene().frame("B1").origin.x;
        sim.set_app_hung(a, true);
        // Swap B1, which is selected, with A1. Neither changes size.
        sim.command(LayoutCommand::MoveNode(if a1_was_left {
            Direction::Left
        } else {
            Direction::Right
        }));
        sim.run();
        sim.set_app_hung(a, false);
        sim.run();
        let scene = sim.scene();
        let a1_is_left = scene.frame("A1").origin.x < scene.frame("B1").origin.x;
        assert_eq!(a1_is_left, !a1_was_left, "{schedule:?}: {}", scene.draw());
    });
}

#[test]
fn app_slow_to_respond_on_launch_is_tiled() {
    Schedule::each(|schedule| {
        let mut sim = Harness::new(schedule, screen(), 1);
        let a = sim.launch_app("A");
        sim.open_window(a, "A1");
        sim.run();
        sim.start_glide();
        sim.run();

        // Registering the four app notifications at 1s per AX request takes 4s
        // (past the 2s startup timeout, within the 10s post-startup timeout).
        let b = sim.launch_app("B");
        sim.set_app_delay(b, Duration::from_secs(1));
        sim.open_window(b, "B1");
        sim.run();
        assert_eq!(sim.tiled(1), ["A1", "B1"], "{schedule:?}");
        sim.scene().assert("A1").same_size_as("B1");
    });
}

#[test]
fn app_that_times_out_during_init_recovers_on_later_activation() {
    Schedule::each(|schedule| {
        let mut sim = Harness::new(schedule, screen(), 1);
        let a = sim.launch_app("A");
        sim.open_window(a, "A1");
        sim.run();
        sim.start_glide();
        sim.run();

        let b = sim.launch_app("B");
        sim.set_app_hung(b, true);
        sim.open_window(b, "B1");
        // Let B's initial AX registration time out and exit while B is hung.
        sim.sim.run();
        assert_eq!(sim.tiled(1), ["A1"], "{schedule:?}");

        // Once B responds and is activated again, Glide retries and tiles B1.
        sim.set_app_hung(b, false);
        sim.click_window("A1");
        sim.sim.run();
        sim.click_window("B1");
        sim.run();
        assert_eq!(sim.tiled(1), ["A1", "B1"], "{schedule:?}");
        sim.scene().assert("A1").same_size_as("B1");
    });
}
