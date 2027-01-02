// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Simulator scenarios for raise requests, focus races, and `Cause` attribution.

use std::time::Duration;

use super::{Action, Harness, Schedule, screen};
use crate::actor::layout::LayoutCommand;
use crate::actor::raise;
use crate::model::Direction;
use crate::testing::sim::{Cause, FocusReport};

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

/// Return the tiled window titles on desktop 1, sorted left to right.
fn left_to_right(sim: &Harness) -> Vec<String> {
    let scene = sim.scene();
    let mut titles = sim.tiled(1);
    titles.sort_by(|a, b| {
        let (a, b) = (scene.frame(a.as_str()), scene.frame(b.as_str()));
        a.origin.x.total_cmp(&b.origin.x)
    });
    titles
}

/// Queue `LayoutCommand::MoveFocus` commands to move the selection to `title`,
/// without stepping the simulator in between.
fn focus_command_to(sim: &mut Harness, title: &str) {
    let order = left_to_right(sim);
    let position = |title: &str| order.iter().position(|t| t == title).unwrap();
    let from = position(&sim.selected().expect("nothing is selected"));
    let to = position(title);
    let direction = if to < from {
        Direction::Left
    } else {
        Direction::Right
    };
    for _ in 0..from.abs_diff(to) {
        sim.command(LayoutCommand::MoveFocus(direction));
    }
}

/// Return the titles from recorded `Action::Raised` actions, in order.
fn raised(sim: &Harness) -> Vec<String> {
    sim.actions()
        .into_iter()
        .filter_map(|action| match action {
            Action::Raised(title) => Some(title),
            Action::Wrote(_) => None,
        })
        .collect()
}

#[test]
fn focus_moves_to_a_window_of_a_background_app() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1"]), ("B", &["B1"])]);
        assert_eq!(sim.key_window().as_deref(), Some("B1"), "{schedule:?}");

        focus_command_to(&mut sim, "A1");
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(raised(&sim), ["A1"], "{schedule:?}");
    });
}

const THREE_APPS: &[(&str, &[&str])] = &[("A", &["A1"]), ("B", &["B1"]), ("C", &["C1"])];

/// Step the simulator until `title` is the key window or no messages remain.
fn step_until_key_window(sim: &mut Harness, title: &str) {
    while sim.key_window().as_deref() != Some(title) && sim.step() {}
}

/// Return the tiled window titles other than the key window, left to right.
fn others(sim: &Harness) -> Vec<String> {
    let key = sim.key_window().unwrap();
    left_to_right(sim).into_iter().filter(|t| *t != key).collect()
}

/// Queue a focus command to one app, wait until it becomes key plus `steps`
/// more steps, then click a window of another app and assert the click wins.
fn click_after_focus_is_requested(schedule: Schedule, steps: usize) {
    let mut sim = row(schedule, THREE_APPS);
    let [clicked, commanded] = others(&sim).try_into().unwrap();

    focus_command_to(&mut sim, &commanded);
    step_until_key_window(&mut sim, &commanded);
    for _ in 0..steps {
        sim.step();
    }
    sim.click_window(&clicked);
    sim.run();
    let context = format!("{schedule:?} after {steps} steps");
    assert_eq!(sim.key_window().as_deref(), Some(&*clicked), "{context}");
    assert_eq!(sim.selected().as_deref(), Some(&*clicked), "{context}");
}

#[test]
fn user_activation_during_a_raise_wins() {
    for steps in [0, 1, 3, 6, 12, 24] {
        Schedule::sample(|schedule| click_after_focus_is_requested(schedule, steps));
    }
}

/// The user clicks a window of one app after Glide was told to focus another,
/// possibly before Glide asked macOS for the focus. The focus command may then
/// land after the click, so either window can end up with the focus, but Glide
/// must agree with macOS about which.
#[test]
fn click_racing_a_raise_leaves_glide_and_macos_agreeing() {
    for steps in [0, 1, 3, 6, 12, 24] {
        Schedule::sample(|schedule| {
            let mut sim = row(schedule, THREE_APPS);
            let [clicked, commanded] = others(&sim).try_into().unwrap();
            focus_command_to(&mut sim, &commanded);
            for _ in 0..steps {
                sim.step();
            }
            sim.click_window(&clicked);
            sim.run();
            let context = format!("{schedule:?} after {steps} steps");
            let key = sim.key_window().unwrap();
            assert!(key == clicked || key == commanded, "{context}: {key}");
            assert_eq!(sim.selected(), Some(key), "{context}");
        });
    }
}

const FOCUS_SEQUENCES: [&[Direction]; 4] = [
    &[Direction::Left, Direction::Left],
    &[Direction::Left, Direction::Right],
    &[Direction::Right, Direction::Left, Direction::Right],
    &[
        Direction::Left,
        Direction::Right,
        Direction::Left,
        Direction::Left,
    ],
];

/// Send a `LayoutCommand::MoveFocus` for each direction with `gap` steps
/// between commands, then assert the final target is both key and selected.
/// Moving past either end does nothing.
fn focus_across_apps(schedule: Schedule, directions: &[Direction], gap: usize) {
    let mut sim = row(schedule, THREE_APPS);
    let order = left_to_right(&sim);
    let mut at = order.iter().position(|t| Some(t) == sim.key_window().as_ref()).unwrap();
    for &direction in directions {
        sim.command(LayoutCommand::MoveFocus(direction));
        at = match direction {
            Direction::Left => at.saturating_sub(1),
            _ => (at + 1).min(order.len() - 1),
        };
        for _ in 0..gap {
            sim.step();
        }
    }
    sim.run();
    let context = format!("{schedule:?} after {directions:?} with {gap} steps between");
    assert_eq!(sim.key_window().as_ref(), Some(&order[at]), "{context}");
    assert_eq!(sim.selected().as_ref(), Some(&order[at]), "{context}");
}

#[test]
fn raises_across_apps_end_on_the_last_one() {
    for directions in FOCUS_SEQUENCES {
        Schedule::sample(|schedule| focus_across_apps(schedule, directions, 0));
    }
}

#[test]
fn raises_across_apps_with_time_between_end_on_the_last_one() {
    for directions in FOCUS_SEQUENCES {
        for gap in [1, 3, 7, 15, 40] {
            Schedule::sample(|schedule| focus_across_apps(schedule, directions, gap));
        }
    }
}

/// Raising the tiled windows when focus leaves a floating window asks app A to
/// raise A1 and A2 in one request, with the selected one last.
#[test]
fn all_windows_of_a_raise_share_its_cause() {
    for selected in ["A1", "A2"] {
        Schedule::each(|schedule| {
            let mut sim = row(schedule, &[("A", &["A1", "A2"]), ("B", &["B1", "B2"])]);
            // Float B2, the window with the keyboard focus, then select a tiled
            // window of app A.
            sim.expect_floating("B2");
            sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
            sim.run();
            sim.click_window(selected);
            sim.run();
            // Focus the floating window, then go back to the tiled windows.
            sim.command(LayoutCommand::ToggleFocusFloating);
            sim.run();
            assert_eq!(sim.key_window().as_deref(), Some("B2"), "{schedule:?}");
            sim.clear_actions();
            let reports = sim.focus_reports_from_app_actors().len();
            let history_len = sim.selection_history().len();
            sim.command(LayoutCommand::ToggleFocusFloating);
            sim.run();

            let context = format!("{schedule:?} selecting {selected}");
            assert_eq!(sim.key_window().as_deref(), Some(selected), "{context}");
            assert_eq!(sim.selected().as_deref(), Some(selected), "{context}");
            assert!(
                sim.selection_history()[history_len..].iter().all(|t| t == selected),
                "{context}: {:?}",
                &sim.selection_history()[history_len..]
            );
            let raised = raised(&sim);
            let a_raises: Vec<_> = raised.iter().filter(|t| t.starts_with('A')).collect();
            assert_eq!(a_raises.len(), 2, "{context}: {raised:?}");
            assert_eq!(a_raises[1], selected, "{context}: {raised:?}");

            // Every report produced by the raise carries the same
            // `Cause::Raise(seq)`. The two apps' actors may report in either
            // order.
            let other = if selected == "A1" { "A2" } else { "A1" };
            let reports = &sim.focus_reports_from_app_actors()[reports..];
            let (from_a, from_b): (Vec<_>, Vec<_>) =
                reports.iter().cloned().partition(|report| match report {
                    FocusReport::App(name, _) | FocusReport::Window(name, _) => {
                        name.starts_with('A')
                    }
                });
            let [FocusReport::Window(b_title, Cause::Raise(seq))] = from_b.as_slice() else {
                panic!("{context}: expected single raise report for B1, got {from_b:?}");
            };
            assert_eq!(b_title, "B1", "{context}");
            let seq = *seq;
            assert_eq!(
                from_a,
                [
                    FocusReport::App("A".into(), Cause::Raise(seq)),
                    FocusReport::Window(other.into(), Cause::Raise(seq)),
                    FocusReport::Window(selected.into(), Cause::Raise(seq)),
                ],
                "{context}"
            );
        });
    }
}

#[test]
fn an_activation_after_its_deadline_has_cause_other() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1", "A2"]), ("B", &["B1", "B2"])]);
        sim.expect_floating("B2");
        sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
        sim.run();
        sim.click_window("A2");
        sim.run();
        sim.command(LayoutCommand::ToggleFocusFloating);
        sim.run();
        let reports = sim.focus_reports_from_app_actors().len();

        // Delay A enough that its activation arrives after the raise timeout
        // (reported with `Cause::Other`), but not so much that the raise times
        // out before requesting activation. Depending on the schedule, the
        // raise times out either before or after A raises A1 and A2.
        let delay = raise::TIMEOUT_DURATION * 3 / 10;
        assert!(delay * 3 < raise::TIMEOUT_DURATION);
        let a = sim.app("A");
        sim.set_app_delay(a, delay);
        sim.command(LayoutCommand::ToggleFocusFloating);
        sim.run();

        assert_eq!(sim.key_window().as_deref(), Some("A2"), "{schedule:?}");
        let reports = &sim.focus_reports_from_app_actors()[reports..];
        let FocusReport::Window(b_title, Cause::Raise(seq)) = &reports[0] else {
            panic!(
                "{schedule:?}: expected raise report for B1, got {:?}",
                reports[0]
            );
        };
        assert_eq!(b_title, "B1", "{schedule:?}");
        let seq = *seq;
        assert_eq!(
            reports[1],
            FocusReport::App("A".into(), Cause::Other),
            "{schedule:?}"
        );
        let raised = [
            FocusReport::Window("A1".into(), Cause::Raise(seq)),
            FocusReport::Window("A2".into(), Cause::Raise(seq)),
        ];
        assert!(
            reports[2..].is_empty() || reports[2..] == raised,
            "{schedule:?}: {reports:?}"
        );
    });
}

#[test]
fn the_user_activating_an_app_after_a_failed_activation_moves_the_selection() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1", "A2"]), ("B", &["B1", "B2"])]);
        sim.expect_floating("B2");
        sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
        sim.run();
        sim.click_window("A2");
        sim.run();
        sim.command(LayoutCommand::ToggleFocusFloating);
        sim.run();

        // Drop `Message::MakeKey` for A so the raise of A1 and A2 never
        // activates A.
        let a = sim.app("A");
        sim.set_ignores_make_key(a, true);
        sim.command(LayoutCommand::ToggleFocusFloating);
        // Call `sim.sim.run()` directly to skip `Harness::check_invariants`:
        // the raise times out, and Glide's selection and the key window
        // disagree until the user acts.
        sim.sim.run();
        sim.set_ignores_make_key(a, false);
        // Wait past the raise's activation window before the user clicks.
        sim.sim.wait(Duration::from_secs(2));

        sim.click_window("A1");
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("A1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("A1"), "{schedule:?}");
    });
}

#[test]
fn raise_of_a_closing_window_settles() {
    for steps in [0, 1, 3, 6, 12, 24, 48] {
        Schedule::sample(|schedule| {
            let mut sim = row(schedule, THREE_APPS);
            let [_, commanded] = others(&sim).try_into().unwrap();
            focus_command_to(&mut sim, &commanded);
            for _ in 0..steps {
                sim.step();
            }
            sim.close_window(&commanded);
            sim.run();
            let context = format!("{schedule:?} after {steps} steps");
            assert!(!sim.tiled(1).contains(&commanded), "{context}");
            let selected = sim.selected();
            assert!(
                selected.is_some() && selected.as_ref() != Some(&commanded),
                "{context}"
            );
        });
    }
}
/// Glide raises a window of one app and focuses a window of another, and the
/// first app is slow enough that Glide may give up on it.
#[test]
fn a_slow_app_in_a_raise_across_apps_does_not_take_the_focus() {
    for delay in [50, 150, 300, 1000] {
        Schedule::each(|schedule| {
            let mut sim = row(schedule, &[("A", &["A1"]), ("B", &["B1"]), ("C", &["C1"])]);
            sim.expect_floating("C1");
            sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
            sim.run();
            sim.click_window("B1");
            sim.run();
            sim.command(LayoutCommand::ToggleFocusFloating);
            sim.run();

            // Going back to the tiled windows raises A1 and focuses B1.
            let a = sim.app("A");
            sim.set_app_delay(a, Duration::from_millis(delay));
            sim.command(LayoutCommand::ToggleFocusFloating);
            sim.run();
            let context = format!("{schedule:?} with {delay}ms");
            assert_eq!(sim.key_window().as_deref(), Some("B1"), "{context}");
            assert_eq!(sim.selected().as_deref(), Some("B1"), "{context}");
        });
    }
}

#[test]
fn toggle_focus_floating_after_closing_last_focused_floating_window() {
    Schedule::each(|schedule| {
        let mut sim = row(schedule, &[("A", &["A1"]), ("B", &["B1"]), ("C", &["C1"])]);
        // Float B1 first, then A1 so last_floating_focus points to A1.
        sim.click_window("B1");
        sim.run();
        sim.expect_floating("B1");
        sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
        sim.run();

        sim.click_window("A1");
        sim.run();
        sim.expect_floating("A1");
        sim.command(LayoutCommand::ToggleWindowFloating(Default::default()));
        sim.run();

        // Close A1, focus the tiled window C1, then toggle to floating and back.
        sim.close_window("A1");
        sim.run();
        sim.click_window("C1");
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("C1"), "{schedule:?}");

        sim.command(LayoutCommand::ToggleFocusFloating);
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("B1"), "{schedule:?}");

        sim.command(LayoutCommand::ToggleFocusFloating);
        sim.run();
        assert_eq!(sim.key_window().as_deref(), Some("C1"), "{schedule:?}");
        assert_eq!(sim.selected().as_deref(), Some("C1"), "{schedule:?}");
    });
}
