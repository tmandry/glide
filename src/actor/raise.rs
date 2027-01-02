// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Manages raise requests.
//!
//! This actor sits behind the Reactor and is responsible for managing raise requests.
//! It ensures that windows are raised in the correct order and handles timeouts.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

use accessibility_sys::pid_t;
use objc2_core_foundation::CGPoint;
use rustc_hash::FxHashMap as HashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{Span, debug, trace, warn};

use crate::actor::app::{AppThreadHandle, Quiet, Request};
use crate::actor::{mouse, reactor};
use crate::sys::ax;
use crate::sys::timer::Timer;
use crate::sys::window_server::WindowId;

/// Identifies a raise sequence issued by the reactor.
#[derive(
    Default, Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct SequenceId(u64);

impl SequenceId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Advance and return the next sequence id.
    pub fn next(&mut self) -> Self {
        self.0 += 1;
        *self
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SequenceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Messages that can be sent to the raise manager
#[derive(Debug)]
pub enum Event {
    RaiseRequest(RaiseRequest),
    RaiseCompleted {
        window_id: WindowId,
        sequence_id: SequenceId,
    },
    RaiseRequestFailed {
        windows: Vec<WindowId>,
        sequence_id: SequenceId,
    },
    RaiseTimeout {
        sequence_id: SequenceId,
    },
}

/// A queued layout response waiting to be processed.
#[derive(Debug)]
pub struct RaiseRequest {
    /// A set of windows to raise concurrently. Each inner vec should contain a
    /// set of windows from the same app and on the same screen.
    pub raise_windows: Vec<Vec<WindowId>>,
    /// The window to raise and focus last.
    pub focus_window: Option<(WindowId, Option<CGPoint>)>,
    /// Sequence id assigned by the reactor for this request.
    pub sequence_id: SequenceId,
    pub app_handles: HashMap<i32, AppThreadHandle>,
}

impl RaiseRequest {
    /// Whether this request asks for the same thing as `other`. App handles
    /// aren't compared; they don't affect what the request does.
    fn matches(&self, other: &RaiseRequest) -> bool {
        self.raise_windows == other.raise_windows && self.focus_window == other.focus_window
    }
}

pub struct RaiseManager {
    /// The currently active sequence, if any
    active_sequence: Option<ActiveSequence>,
    /// Queued sequences waiting to be processed
    queued_sequences: VecDeque<RaiseRequest>,
    events_tx: Option<reactor::Sender>,
    mouse_tx: Option<mouse::Sender>,
}

/// Tracks an executing sequence of raises.
#[derive(Debug)]
struct ActiveSequence {
    sequence_id: SequenceId,
    pending_raises: HashSet<WindowId>,
    focus_batch: Option<(pid_t, Vec<WindowId>, Option<CGPoint>)>,
    app_handles: HashMap<i32, AppThreadHandle>,
    raise_token: CancellationToken,
    started_at: Instant,
    timed_out: bool,
}

pub type Sender = mpsc::UnboundedSender<(Span, Event)>;
type Receiver = mpsc::UnboundedReceiver<(Span, Event)>;

pub(crate) const TIMEOUT_DURATION: Duration = Duration::from_millis(250);

impl RaiseManager {
    /// Run the raise manager task.
    pub async fn run(
        mut rx: Receiver,
        events_tx: reactor::Sender,
        mouse_tx: Option<mouse::Sender>,
    ) {
        let mut raise_manager = RaiseManager::new().with_events_tx(events_tx.clone());
        raise_manager.mouse_tx = mouse_tx;
        let mut timeout_timer = Timer::manual();

        loop {
            timeout_timer.set_next_fire(raise_manager.time_to_timeout());

            tokio::select! {
                // Handle messages from reactor
                Some((span, msg)) = rx.recv() => {
                    let _guard = span.enter();
                    raise_manager.handle_message(msg);
                }

                // Handle timeout - send timeout event to reactor
                _ = timeout_timer.next() => {
                    if let Some(sequence_id) = raise_manager.take_timeout() {
                        // Send timeout event to reactor; this will get relayed
                        // back to us. We send these events through the reactor
                        // so that we can record/replay them.
                        events_tx.send(reactor::Event::RaiseTimeout { sequence_id });
                    }
                }
            }
        }
    }

    pub(crate) fn new() -> Self {
        Self {
            active_sequence: None,
            queued_sequences: VecDeque::new(),
            events_tx: None,
            mouse_tx: None,
        }
    }

    pub(crate) fn with_events_tx(mut self, events_tx: reactor::Sender) -> Self {
        self.events_tx = Some(events_tx);
        self
    }

    /// How long until the active sequence times out, or `Duration::MAX` if
    /// there is none to time out.
    pub(crate) fn time_to_timeout(&self) -> Duration {
        match &self.active_sequence {
            Some(sequence) if !sequence.timed_out => {
                let elapsed = ax::now().saturating_duration_since(sequence.started_at);
                TIMEOUT_DURATION.saturating_sub(elapsed)
            }
            _ => Duration::MAX,
        }
    }

    /// Mark the active sequence as timed out if its time is up, and return its
    /// id.
    pub(crate) fn take_timeout(&mut self) -> Option<SequenceId> {
        if self.time_to_timeout() > Duration::ZERO {
            return None;
        }
        let sequence = self.active_sequence.as_mut()?;
        sequence.timed_out = true;
        Some(sequence.sequence_id)
    }

    pub(crate) fn handle_message(&mut self, msg: Event) {
        match msg {
            Event::RaiseRequest(request) => {
                debug!(
                    "Processing layout response with {} raise_windows",
                    request.raise_windows.len()
                );

                // Drop duplicate requests that have no effect, keeping the
                // newer sequence id.
                if let Some(last) = self.queued_sequences.back_mut()
                    && last.matches(&request)
                {
                    debug!("Dropping raise request identical to the queued one");
                    last.sequence_id = request.sequence_id;
                } else {
                    self.queued_sequences.push_back(request);
                }
            }
            Event::RaiseCompleted { window_id, sequence_id } => {
                trace!("Raise completed for {:?} in sequence {}", window_id, sequence_id);

                // Remove this window from the active sequence's pending raises
                if let Some(sequence) = &mut self.active_sequence {
                    if sequence.sequence_id == sequence_id {
                        sequence.pending_raises.remove(&window_id);
                    }
                }
            }
            Event::RaiseRequestFailed { windows, sequence_id } => {
                debug!("Raise request failed for {windows:?} in sequence {sequence_id}");

                // The app won't report completion for these, so stop waiting on
                // them instead of holding the sequence until it times out.
                if let Some(sequence) = &mut self.active_sequence {
                    if sequence.sequence_id == sequence_id {
                        for window_id in windows {
                            sequence.pending_raises.remove(&window_id);
                        }
                    }
                }
            }
            Event::RaiseTimeout { sequence_id } => {
                trace!("Raise sequence {} timed out", sequence_id);

                // Clear pending raises for the active sequence if it matches
                if let Some(sequence) = &mut self.active_sequence {
                    if sequence.sequence_id == sequence_id {
                        warn!(
                            "Sequence {} timed out, clearing pending raises: {:?}",
                            sequence_id, sequence.pending_raises
                        );
                        sequence.pending_raises.clear();
                        // Cancel the raises that hung, then install a fresh
                        // token. The focus raise is sent next (in
                        // process_active_sequence) and must use a live token, or
                        // the app gives up on it before raising anything.
                        sequence.raise_token.cancel();
                        sequence.raise_token = CancellationToken::new();
                        // Restart the timeout window so the focus phase gets its
                        // own timeout. Otherwise a hung focus raise could never
                        // time out again and would block all future raises.
                        sequence.started_at = ax::now();
                        sequence.timed_out = false;
                    }
                }
            }
        }

        // Process sequences until no more progress can be made (fixed-point iteration)
        loop {
            let mut changed = false;
            changed |= self.process_active_sequence();
            changed |= self.process_queued_responses();
            if !changed {
                break;
            }
        }
    }

    fn process_queued_responses(&mut self) -> bool {
        if self.active_sequence.is_none() {
            if let Some(queued) = self.queued_sequences.pop_front() {
                self.start_new_sequence(queued);
                return true;
            }
        }
        false
    }

    fn start_new_sequence(
        &mut self,
        RaiseRequest {
            raise_windows,
            focus_window,
            app_handles,
            sequence_id,
        }: RaiseRequest,
    ) {
        // Send all raise requests with completion notification
        let mut pending_raises = HashSet::default();
        let raise_token = CancellationToken::new();

        let mut focus_batch = None;
        for mut wids in raise_windows {
            let Some(&WindowId { pid, .. }) = wids.first() else {
                continue;
            };
            if let Some((focus_wid, warp)) = focus_window
                && wids.contains(&focus_wid)
            {
                wids.retain(|&wid| wid != focus_wid);
                if focus_batch.is_none() {
                    wids.push(focus_wid);
                    focus_batch = Some((pid, wids, warp));
                    continue;
                }
                if wids.is_empty() {
                    continue;
                }
            }
            let Some(app_handle) = app_handles.get(&pid) else {
                warn!("App not found for pid {:?}", pid);
                continue;
            };
            if app_handle
                .send(Request::Raise(
                    wids.clone(),
                    raise_token.clone(),
                    sequence_id,
                    Quiet::Yes,
                ))
                .is_ok()
            {
                pending_raises.extend(wids);
            }
        }
        if let Some((wid, warp)) = focus_window
            && focus_batch.is_none()
        {
            focus_batch = Some((wid.pid, vec![wid], warp));
        }

        if !pending_raises.is_empty() || focus_batch.is_some() {
            self.active_sequence = Some(ActiveSequence {
                sequence_id,
                pending_raises,
                focus_batch,
                app_handles,
                raise_token,
                started_at: ax::now(),
                timed_out: false,
            });
        }
    }

    /// Process the active sequence, handling completed raises and focus windows.
    pub fn process_active_sequence(&mut self) -> bool {
        let Some(sequence) = &mut self.active_sequence else {
            return false;
        };
        let mut changed = false;

        // If all regular raises are complete but we have a focus window, send
        // the focus request.
        if sequence.pending_raises.is_empty()
            && let Some((pid, wids, warp)) = sequence.focus_batch.take()
        {
            changed = true;
            debug!(focus_window = ?wids);
            let sent = if let Some(handle) = sequence.app_handles.get(&pid) {
                if handle
                    .send(Request::Raise(
                        wids.clone(),
                        sequence.raise_token.clone(),
                        sequence.sequence_id, // Use proper sequence ID for tracking
                        Quiet::No,
                    ))
                    .is_ok()
                {
                    // Add focus window to pending raises so we wait for completion.
                    sequence.pending_raises.extend(wids.iter().copied());
                    trace!("Focus window request sent and added to pending raises");
                    true
                } else {
                    warn!("Failed to send focus window request");
                    false
                }
            } else {
                warn!("App not found for focus window pid {:?}", pid);
                false
            };

            if sent {
                if let Some(warp) = warp
                    && let Some(mouse_tx) = &self.mouse_tx
                {
                    // For now we don't wait for the last window to be raised;
                    // send the warp as soon as we send the raise request.
                    mouse_tx.send(mouse::Request::Warp(warp));
                }
            } else if let Some(events_tx) = &self.events_tx {
                events_tx.send(reactor::Event::RaiseRequestFailed {
                    windows: wids,
                    sequence_id: sequence.sequence_id,
                    quiet: Quiet::No,
                });
            }
        }

        // If all raises (including focus) are complete, remove the active sequence.
        if sequence.pending_raises.is_empty() && sequence.focus_batch.is_none() {
            trace!(
                "Raise sequence completed after {:?}",
                ax::now().saturating_duration_since(sequence.started_at),
            );
            self.active_sequence = None;
            changed = true;
        }

        changed
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;
    use crate::actor;
    use crate::actor::app::AppThreadHandle;
    use crate::sys::executor::Executor;
    use crate::sys::window_server::WindowId;

    fn create_test_app_handles() -> (
        HashMap<i32, AppThreadHandle>,
        mpsc::UnboundedReceiver<(Span, Request)>,
    ) {
        let mut app_handles = HashMap::default();
        let (app_tx, app_rx) = mpsc::unbounded_channel();
        let app_handle = AppThreadHandle::new_for_test(app_tx);
        app_handles.insert(1, app_handle);
        (app_handles, app_rx)
    }

    fn seq(id: u64) -> SequenceId {
        SequenceId::new(id)
    }

    fn create_layout_response(
        sequence_id: u64,
        raise_windows: Vec<WindowId>,
        focus_window: Option<(WindowId, Option<CGPoint>)>,
        app_handles: HashMap<i32, AppThreadHandle>,
    ) -> Event {
        Event::RaiseRequest(RaiseRequest {
            raise_windows: raise_windows.into_iter().map(|w| vec![w]).collect(),
            focus_window,
            app_handles,
            sequence_id: seq(sequence_id),
        })
    }

    /// What each queued request will do, oldest first.
    fn queued(raise_manager: &RaiseManager) -> Vec<(Vec<Vec<WindowId>>, Option<WindowId>)> {
        raise_manager
            .queued_sequences
            .iter()
            .map(|request| {
                (
                    request.raise_windows.clone(),
                    request.focus_window.map(|(wid, _)| wid),
                )
            })
            .collect()
    }

    fn collect_requests(app_rx: &mut mpsc::UnboundedReceiver<(Span, Request)>) -> Vec<Request> {
        let mut requests = Vec::new();
        while let Ok((_, request)) = app_rx.try_recv() {
            requests.push(request);
        }
        requests
    }

    #[track_caller]
    fn assert_raise_request(
        request: &Request,
        expected_wid: WindowId,
        expected_seq_id: u64,
        expected_quiet: Quiet,
    ) {
        if let Request::Raise(wid, _, seq_id, quiet) = request {
            assert_eq!(*wid, vec![expected_wid]);
            assert_eq!(*seq_id, seq(expected_seq_id));
            assert_eq!(*quiet, expected_quiet);
        } else {
            panic!("Expected raise request, got: {:?}", request);
        }
    }

    fn find_raise_request(requests: &[Request], expected_wid: WindowId) -> bool {
        requests.iter().any(|r| {
            if let Request::Raise(wid, _, _, quiet) = r {
                *wid == vec![expected_wid] && *quiet == Quiet::No
            } else {
                false
            }
        })
    }

    #[test]
    fn test_raise_manager_handles_layout_response() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, _app_rx) = create_test_app_handles();

            let msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                Some((WindowId::new(1, 3), None)),
                app_handles,
            );

            // Handle the message synchronously
            raise_manager.handle_message(msg);
            // Verify that an active sequence was created
            assert!(raise_manager.active_sequence.is_some());
            let sequence = raise_manager.active_sequence.as_ref().unwrap();
            assert_eq!(sequence.sequence_id, seq(1));
            assert_eq!(sequence.pending_raises.len(), 2);
            assert!(sequence.focus_batch.is_some());
        });
    }

    #[test]
    fn test_raise_completion_removes_pending_window() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, _app_rx) = create_test_app_handles();

            let layout_msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                Some((WindowId::new(1, 3), None)),
                app_handles,
            );

            raise_manager.handle_message(layout_msg);

            // Verify initial state
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().pending_raises.len(),
                2
            );

            // Send completion for one window
            let completion_msg = Event::RaiseCompleted {
                window_id: WindowId::new(1, 1),
                sequence_id: seq(1),
            };

            raise_manager.handle_message(completion_msg);

            // Verify that one window was removed from pending
            assert!(raise_manager.active_sequence.is_some());
            let sequence = raise_manager.active_sequence.as_ref().unwrap();
            assert_eq!(sequence.pending_raises.len(), 1);
            assert!(!sequence.pending_raises.contains(&WindowId::new(1, 1)));
            assert!(sequence.pending_raises.contains(&WindowId::new(1, 2)));
        });
    }

    #[test]
    fn test_timeout_clears_pending_raises() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, _app_rx) = create_test_app_handles();

            let layout_msg =
                create_layout_response(1, vec![WindowId::new(1, 1)], None, app_handles);

            raise_manager.handle_message(layout_msg);

            // Verify initial state
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().pending_raises.len(),
                1
            );

            // Send timeout directly
            raise_manager.handle_message(Event::RaiseTimeout { sequence_id: seq(1) });

            // Verify that the sequence was completed
            assert!(raise_manager.active_sequence.is_none());
        });
    }

    #[test]
    fn test_all_raises_complete_triggers_focus() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (mouse_tx, mut mouse_rx) = actor::channel();
            raise_manager.mouse_tx = Some(mouse_tx);

            let (app_handles, mut app_rx) = create_test_app_handles();

            let layout_msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                Some((WindowId::new(1, 3), Some(CGPoint::new(100.0, 200.0)))),
                app_handles,
            );

            raise_manager.handle_message(layout_msg);

            // Verify initial state
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().pending_raises.len(),
                2
            );

            // Send completions for both raise windows
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 1),
                sequence_id: seq(1),
            });

            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 2),
                sequence_id: seq(1),
            });

            // Check that focus window request was sent
            let requests = collect_requests(&mut app_rx);
            assert!(
                find_raise_request(&requests, WindowId::new(1, 3)),
                "Focus window request should have been sent"
            );

            // Check that warp request was sent
            let warp_request = mouse_rx.try_recv().expect("Warp request should have been sent");
            let mouse::Request::Warp(warp) = warp_request.1 else {
                panic!("Unexpected mouse request sent: {:?}", warp_request.1)
            };
            assert_eq!(warp, CGPoint::new(100.0, 200.0));

            // Complete the focus window raise
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 3),
                sequence_id: seq(1),
            });

            // Verify that the sequence was completed and removed
            assert!(raise_manager.active_sequence.is_none());
        });
    }

    #[test]
    fn test_timeout_clears_pending_and_triggers_focus() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            let layout_msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                Some((WindowId::new(1, 3), None)),
                app_handles,
            );

            raise_manager.handle_message(layout_msg);

            // Verify initial state
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().pending_raises.len(),
                2
            );

            // Send timeout for the sequence
            raise_manager.handle_message(Event::RaiseTimeout { sequence_id: seq(1) });

            // Check that focus window request was sent after timeout
            let requests = collect_requests(&mut app_rx);
            assert!(
                find_raise_request(&requests, WindowId::new(1, 3)),
                "Focus window request should have been sent after timeout"
            );

            // Complete the focus window raise
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 3),
                sequence_id: seq(1),
            });

            // Verify that the sequence was completed and removed
            assert!(raise_manager.active_sequence.is_none());
        });
    }

    #[test]
    fn test_timeout_focus_raise_uses_live_token() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            let layout_msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1)],
                Some((WindowId::new(1, 2), None)),
                app_handles,
            );
            raise_manager.handle_message(layout_msg);

            // Time out the regular raise. This cancels the sequence's token, but
            // the focus raise sent afterward must use a live token; otherwise the
            // app gives up on it before raising anything.
            raise_manager.handle_message(Event::RaiseTimeout { sequence_id: seq(1) });

            let requests = collect_requests(&mut app_rx);
            let focus_token = requests
                .iter()
                .find_map(|r| match r {
                    Request::Raise(wids, token, _, Quiet::No)
                        if *wids == vec![WindowId::new(1, 2)] =>
                    {
                        Some(token.clone())
                    }
                    _ => None,
                })
                .expect("focus raise should have been sent after timeout");
            assert!(
                !focus_token.is_cancelled(),
                "focus raise must use a live token after a timeout"
            );

            // The sequence should still be waiting on the focus raise so it can
            // complete normally.
            assert!(raise_manager.active_sequence.is_some());
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 2),
                sequence_id: seq(1),
            });
            assert!(raise_manager.active_sequence.is_none());
        });
    }

    #[test]
    fn test_identical_requests_collapse_to_one_queued() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, _app_rx) = create_test_app_handles();
            let request = || {
                create_layout_response(
                    1,
                    vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                    Some((WindowId::new(1, 3), None)),
                    app_handles.clone(),
                )
            };

            // The first becomes active; the rest would pile up behind it.
            for _ in 0..10 {
                raise_manager.handle_message(request());
            }

            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().sequence_id,
                seq(1)
            );
            assert_eq!(
                queued(&raise_manager),
                vec![(
                    vec![vec![WindowId::new(1, 1)], vec![WindowId::new(1, 2)]],
                    Some(WindowId::new(1, 3))
                )]
            );
        });
    }

    #[test]
    fn test_multiple_layout_responses_wait_for_focus_completion() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            // Send two layout responses - second should be queued
            let msg1 = create_layout_response(
                1,
                vec![WindowId::new(1, 1)],
                Some((WindowId::new(1, 2), None)),
                app_handles.clone(),
            );
            let msg2 = create_layout_response(
                2,
                vec![WindowId::new(1, 3)],
                Some((WindowId::new(1, 4), None)),
                app_handles.clone(),
            );

            raise_manager.handle_message(msg1);
            raise_manager.handle_message(msg2);

            // Verify sequential processing: first active, second queued
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().sequence_id,
                seq(1)
            );
            assert_eq!(raise_manager.queued_sequences.len(), 1);

            // Complete first sequence's regular raise
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 1),
                sequence_id: seq(1),
            });

            // Verify first sequence now has focus pending, second still queued
            let sequence = raise_manager.active_sequence.as_ref().unwrap();
            assert_eq!(sequence.pending_raises.len(), 1);
            assert!(sequence.pending_raises.contains(&WindowId::new(1, 2)));
            assert_eq!(raise_manager.queued_sequences.len(), 1);

            // Verify only first sequence requests sent (regular + focus)
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 2);
            assert_raise_request(&requests[0], WindowId::new(1, 1), 1, Quiet::Yes);
            assert_raise_request(&requests[1], WindowId::new(1, 2), 1, Quiet::No);

            // Complete first sequence's focus window
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 2),
                sequence_id: seq(1),
            });

            // Verify second sequence now active
            let sequence = raise_manager.active_sequence.as_ref().unwrap();
            assert_eq!(sequence.sequence_id, seq(2));
            assert_eq!(sequence.pending_raises.len(), 1);
            assert!(sequence.pending_raises.contains(&WindowId::new(1, 3)));
            assert_eq!(raise_manager.queued_sequences.len(), 0);

            // Verify second sequence's regular raise sent
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert_raise_request(&requests[0], WindowId::new(1, 3), 2, Quiet::Yes);

            // Complete second sequence's regular raise
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 3),
                sequence_id: seq(2),
            });

            // Verify second sequence's focus window sent
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert_raise_request(&requests[0], WindowId::new(1, 4), 2, Quiet::No);

            // Complete second sequence's focus window
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 4),
                sequence_id: seq(2),
            });

            // Verify all sequences completed
            assert!(raise_manager.active_sequence.is_none());
            assert!(collect_requests(&mut app_rx).is_empty());
        });
    }

    #[test]
    fn test_failed_raise_does_not_block_the_sequence() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            let msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1)],
                Some((WindowId::new(1, 2), None)),
                app_handles.clone(),
            );
            raise_manager.handle_message(msg);

            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert_raise_request(&requests[0], WindowId::new(1, 1), 1, Quiet::Yes);

            // The regular raise fails, so the focus raise goes out anyway.
            raise_manager.handle_message(Event::RaiseRequestFailed {
                windows: vec![WindowId::new(1, 1)],
                sequence_id: seq(1),
            });
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert_raise_request(&requests[0], WindowId::new(1, 2), 1, Quiet::No);

            // The focus raise fails too, ending the sequence.
            raise_manager.handle_message(Event::RaiseRequestFailed {
                windows: vec![WindowId::new(1, 2)],
                sequence_id: seq(1),
            });
            assert!(raise_manager.active_sequence.is_none());
        });
    }

    #[test]
    fn test_failed_raise_from_an_old_sequence_is_ignored() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            let msg = create_layout_response(
                1,
                vec![WindowId::new(1, 1)],
                Some((WindowId::new(1, 2), None)),
                app_handles.clone(),
            );
            raise_manager.handle_message(msg);
            _ = collect_requests(&mut app_rx);

            raise_manager.handle_message(Event::RaiseRequestFailed {
                windows: vec![WindowId::new(1, 1)],
                sequence_id: seq(0),
            });

            let sequence = raise_manager.active_sequence.as_ref().unwrap();
            assert_eq!(sequence.sequence_id, seq(1));
            assert!(sequence.pending_raises.contains(&WindowId::new(1, 1)));
        });
    }

    #[test]
    fn test_multiple_iterations_required_for_chained_completions() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            // Send three layout responses:
            // 1. First has one regular raise + focus
            // 2. Second has no regular raises, only focus (will start immediately when first completes)
            // 3. Third has one regular raise + focus
            let msg1 = create_layout_response(
                1,
                vec![WindowId::new(1, 1)],
                Some((WindowId::new(1, 2), None)),
                app_handles.clone(),
            );
            let msg2 = create_layout_response(
                2,
                vec![],
                Some((WindowId::new(1, 3), None)),
                app_handles.clone(),
            );
            let msg3 = create_layout_response(
                3,
                vec![WindowId::new(1, 4)],
                Some((WindowId::new(1, 5), None)),
                app_handles.clone(),
            );

            // Queue all three sequences
            raise_manager.handle_message(msg1);
            raise_manager.handle_message(msg2);
            raise_manager.handle_message(msg3);

            // Verify first sequence is active, others queued
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().sequence_id,
                seq(1)
            );
            assert_eq!(raise_manager.queued_sequences.len(), 2);

            // Complete first sequence's regular raise
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 1),
                sequence_id: seq(1),
            });

            // First sequence should now have focus pending
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().sequence_id,
                seq(1)
            );
            assert!(
                raise_manager
                    .active_sequence
                    .as_ref()
                    .unwrap()
                    .pending_raises
                    .contains(&WindowId::new(1, 2))
            );

            // Complete first sequence's focus window - this should trigger multiple iterations:
            // 1. First sequence completes
            // 2. Second sequence starts (no regular raises, immediately sends focus)
            // 3. Focus window is sent and tracked
            // Without multiple iterations, the second sequence's focus wouldn't be sent
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 2),
                sequence_id: seq(1),
            });

            // After the completion, we should have:
            // - Second sequence active with focus window pending
            // - Third sequence still queued
            // - Focus request for second sequence should have been sent
            assert!(raise_manager.active_sequence.is_some());
            assert_eq!(
                raise_manager.active_sequence.as_ref().unwrap().sequence_id,
                seq(2)
            );
            assert!(
                raise_manager
                    .active_sequence
                    .as_ref()
                    .unwrap()
                    .pending_raises
                    .contains(&WindowId::new(1, 3))
            );
            assert_eq!(raise_manager.queued_sequences.len(), 1);

            // Verify the focus request for second sequence was sent
            // This would fail with single iteration because the second sequence
            // wouldn't have a chance to send its focus request
            let requests = collect_requests(&mut app_rx);
            let second_focus_sent = requests.iter().any(|r| {
                if let Request::Raise(wid, _, seq_id, quiet) = r {
                    *wid == vec![WindowId::new(1, 3)] && *seq_id == seq(2) && *quiet == Quiet::No
                } else {
                    false
                }
            });
            assert!(
                second_focus_sent,
                "Second sequence's focus request should have been sent immediately after first sequence completed"
            );
        });
    }

    #[test]
    fn test_concurrent_window_raising_with_batched_windows() {
        // Test that the raise manager correctly handles batched windows
        // by sending multiple windows from the same app/screen as a single request
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();

            // Create a raise request with batched windows from the same app
            let batched_windows = vec![
                // First batch: Contains the focus window, so it should be
                // processed last.
                vec![
                    WindowId::new(1, 1),
                    WindowId::new(1, 7), // focus window
                    WindowId::new(1, 2),
                ],
                // Second batch
                vec![WindowId::new(1, 3), WindowId::new(1, 4)],
                // Third batch
                vec![WindowId::new(1, 5), WindowId::new(1, 6)],
            ];
            let raise_request = Event::RaiseRequest(RaiseRequest {
                raise_windows: batched_windows,
                focus_window: Some((WindowId::new(1, 7), None)),
                app_handles,
                sequence_id: seq(1),
            });

            // Handle the batched raise request
            raise_manager.handle_message(raise_request);

            // Verify that both batches were sent as separate requests
            let requests = collect_requests(&mut app_rx);

            // Verify second and third batches are processed first.
            if let Request::Raise(wids, _, seq_id, quiet) = &requests[0] {
                assert_eq!(*wids, vec![WindowId::new(1, 3), WindowId::new(1, 4)]);
                assert_eq!(*seq_id, seq(1));
                assert_eq!(*quiet, Quiet::Yes);
            } else {
                panic!("Expected Raise request for second batch");
            }
            if let Request::Raise(wids, _, seq_id, quiet) = &requests[1] {
                assert_eq!(*wids, vec![WindowId::new(1, 5), WindowId::new(1, 6)]);
                assert_eq!(*seq_id, seq(1));
                assert_eq!(*quiet, Quiet::Yes);
            } else {
                panic!("Expected Raise request for third batch");
            }

            // Complete all raises from both batches.
            for wid in [
                WindowId::new(1, 3),
                WindowId::new(1, 4),
                WindowId::new(1, 5),
                WindowId::new(1, 6),
            ] {
                let completion_msg = Event::RaiseCompleted {
                    window_id: wid,
                    sequence_id: seq(1),
                };
                raise_manager.handle_message(completion_msg);
            }

            // Process the sequence to trigger focus batch.
            raise_manager.process_active_sequence();
            let requests = collect_requests(&mut app_rx);

            // Verify first batch is processed last.
            // The focus_window should have been moved to the end.
            assert_eq!(requests.len(), 1);
            if let Request::Raise(wids, _, seq_id, quiet) = &requests[0] {
                assert_eq!(
                    *wids,
                    vec![
                        WindowId::new(1, 1),
                        WindowId::new(1, 2),
                        WindowId::new(1, 7),
                    ]
                );
                assert_eq!(*seq_id, seq(1));
                assert_eq!(*quiet, Quiet::No);
            } else {
                panic!("Expected Raise request for first batch");
            }
        });
    }

    #[test]
    fn test_missing_focus_app_handle_reports_raise_request_failed() {
        Executor::run(async {
            let (events_tx, mut events_rx) = crate::actor::channel();
            let (mouse_tx, mut mouse_rx) = crate::actor::channel();
            let mut raise_manager = RaiseManager::new().with_events_tx(events_tx);
            raise_manager.mouse_tx = Some(mouse_tx);

            let (app_handles, mut app_rx) = create_test_app_handles();
            let dead_focus = WindowId::new(2, 1);
            let request = Event::RaiseRequest(RaiseRequest {
                raise_windows: vec![vec![WindowId::new(1, 1)]],
                focus_window: Some((dead_focus, Some(CGPoint::new(10.0, 20.0)))),
                app_handles,
                sequence_id: seq(7),
            });
            raise_manager.handle_message(request);

            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert!(events_rx.try_recv().is_err());

            // Completing the quiet raise advances to the focus batch, whose app
            // handle is missing. RaiseManager should report RaiseRequestFailed
            // and skip warping the mouse.
            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 1),
                sequence_id: seq(7),
            });
            assert!(mouse_rx.try_recv().is_err());
            let (_, event) = events_rx.try_recv().expect("expected RaiseRequestFailed");
            match event {
                reactor::Event::RaiseRequestFailed { windows, sequence_id, quiet } => {
                    assert_eq!(windows, vec![dead_focus]);
                    assert_eq!(sequence_id, seq(7));
                    assert_eq!(quiet, Quiet::No);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        });
    }

    #[test]
    fn test_duplicate_focus_window_is_skipped_from_non_focus_batches() {
        Executor::run(async {
            let mut raise_manager = RaiseManager::new();
            let (app_handles, mut app_rx) = create_test_app_handles();
            let focus = WindowId::new(1, 2);
            let request = Event::RaiseRequest(RaiseRequest {
                raise_windows: vec![
                    vec![focus, WindowId::new(1, 1), focus],
                    vec![WindowId::new(1, 3), focus],
                    vec![focus],
                ],
                focus_window: Some((focus, None)),
                app_handles,
                sequence_id: seq(1),
            });
            raise_manager.handle_message(request);

            // Only the non-focus window from the second batch is sent first;
            // duplicate occurrences of the focus window are skipped.
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            assert_raise_request(&requests[0], WindowId::new(1, 3), 1, Quiet::Yes);

            raise_manager.handle_message(Event::RaiseCompleted {
                window_id: WindowId::new(1, 3),
                sequence_id: seq(1),
            });

            // The focus batch contains the focus window once, at the end.
            let requests = collect_requests(&mut app_rx);
            assert_eq!(requests.len(), 1);
            if let Request::Raise(wids, _, seq_id, quiet) = &requests[0] {
                assert_eq!(*wids, vec![WindowId::new(1, 1), focus]);
                assert_eq!(*seq_id, seq(1));
                assert_eq!(*quiet, Quiet::No);
            } else {
                panic!("Expected focus batch raise request, got {:?}", requests[0]);
            }
        });
    }
}
