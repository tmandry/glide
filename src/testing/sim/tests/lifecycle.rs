// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Windows and apps appearing, disappearing and moving between desktops.

use test_log::test;

use super::{Harness, TwoDesktops, screen};
use crate::testing::sim::{Action, Schedule};

#[test]
fn main_window_change_before_window_created() {
    Schedule::each(|schedule| {
        let TwoDesktops { mut sim, a, .. } = TwoDesktops::new(schedule);
        sim.open_window_main_first(a, "A3");
        sim.run();

        assert_eq!(sim.tiled(1), ["A1", "A2", "A3"], "{schedule:?}");
        let scene = sim.scene();
        scene.assert("A1").left_of("A2").same_size_as("A2");
        scene.assert("A2").left_of("A3").same_size_as("A3");
    });
}

#[test]
fn window_opens_and_closes_before_the_first_read() {
    Schedule::each(|schedule| {
        let TwoDesktops { mut sim, a, .. } = TwoDesktops::new(schedule);
        let before = sim.scene().draw();
        sim.open_window(a, "A3");
        sim.close_window("A3");
        sim.run();

        assert_eq!(sim.tiled(1), ["A1", "A2"], "{schedule:?}");
        assert_eq!(sim.scene().draw(), before, "{schedule:?}");
    });
}

#[test]
fn app_launches_during_startup() {
    Schedule::each(|schedule| {
        let mut sim = Harness::new(schedule, screen(), 1);
        let a = sim.launch_app("A");
        sim.open_window(a, "A1");
        sim.run();
        sim.start_glide();
        let b = sim.launch_app("B");
        sim.open_window(b, "B1");
        sim.run();

        assert_eq!(sim.tiled(1), ["A1", "B1"], "{schedule:?}");
        sim.scene().assert("A1").same_size_as("B1");
        let scene = sim.scene();
        let (a1, b1) = (scene.frame("A1"), scene.frame("B1"));
        assert!(
            a1.size.width + b1.size.width >= screen().size.width - 2.,
            "{schedule:?}: {}",
            scene.draw()
        );
    });
}

#[test]
fn desktop_round_trip_keeps_windows() {
    Schedule::each(|schedule| {
        let mut sim = Harness::new(schedule, screen(), 2);
        let a = sim.launch_app("A");
        sim.open_window(a, "A1");
        sim.open_window(a, "A2");
        sim.switch_desktop(2);
        sim.open_window(a, "A3");
        sim.open_window(a, "A4");
        sim.switch_desktop(1);
        sim.run();
        sim.start_glide();
        sim.run();

        let before = sim.scene().draw();
        assert_eq!(sim.tiled(1), ["A1", "A2"], "{schedule:?}");
        sim.clear_actions();

        sim.switch_desktop(2);
        sim.run();
        sim.switch_desktop(1);
        sim.run();

        assert_eq!(sim.scene().draw(), before, "{schedule:?}");
        assert_eq!(sim.tiled(1), ["A1", "A2"], "{schedule:?}");
        assert_eq!(sim.tiled(2), ["A3", "A4"], "{schedule:?}");
        // Only A3 and A4, which Glide has not laid out yet, need writes.
        for title in ["A1", "A2"] {
            let wrote = Action::Wrote(title.into());
            assert!(
                !sim.actions().contains(&wrote),
                "{schedule:?}: {:?}",
                sim.actions()
            );
        }
    });
}

#[test]
fn glide_starts_before_macos_has_caught_up() {
    Schedule::each(|schedule| {
        let mut sim = Harness::new(schedule, screen(), 1);
        let a = sim.launch_app("A");
        sim.open_window(a, "A1");
        sim.start_glide();
        sim.run();
        assert_eq!(sim.tiled(1), ["A1"], "{schedule:?}");
    });
}

// TODO: Fails under GlideFirst. Glide hears about A3 before the desktop
// switch, and the window server hasn't placed A3 when Glide lists the windows
// on the new desktop, so the switch takes A3 out of the layout. Nothing tells
// Glide once the window server places it. Fix by looking up the windows Glide
// knows but the window server hasn't placed when it lists a desktop's
// windows.
#[test]
#[ignore]
fn window_opened_during_a_desktop_switch_is_tiled() {
    Schedule::each(|schedule| {
        let TwoDesktops { mut sim, a, .. } = TwoDesktops::new(schedule);
        sim.switch_desktop(2);
        sim.open_window(a, "A3");
        sim.run();
        assert_eq!(sim.tiled(2), ["A3", "B1", "B2"], "{schedule:?}");
    });
}
