// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Measure macOS timing between `NSWindow::orderFront`, Accessibility APIs,
//! `CGWindowListCopyWindowInfo`, `SLSCopyWindowsWithOptionsAndTags`
//! (`get_windows_for_spaces`), `CGSCopySpacesForWindows` (`get_window`), and
//! SkyLight `kCGSWindowIsVisible` (815).
//!
//! Single-process queries share the app's own `SLSMainConnectionID()` and
//! serialize behind `orderFront`. Use `two-process` to measure visibility from
//! a separate connection, matching Glide's vantage point.
//!
//! Usage:
//!   `window_order_in [before-run|after-launch] [--defer]`
//!   `window_order_in two-process [--launches N] [--windows M] [--defer]`
//!
//! Observed on macOS 26.6.2 (25G83):
//! - Single-process (`before-run`/`after-launch`, `defer=false`/`true`): 0/4
//!   lag; queries share the app's own `SLSMainConnectionID()` and serialize
//!   behind `orderFront`. `kCGSWindowIsVisible` (815) fires reliably after
//!   `orderFront`.
//! - Cross-process `two-process` (`ax_trusted=true`, `defer=false`):
//!   - `pipe-after-order-front(before-run)`: 25/25 lag (65–97 ms, median
//!     74 ms; 75–139 ms in earlier runs).
//!   - `pipe-after-order-front(after-launch)`: 25/25 lag (40–84 ms, median
//!     44 ms).
//!   - `pipe-after-order-front(loop)`: 50/50 lag (15–42 ms, median 24 ms).
//!   - `ax-notify(WindowCreated)`: 50/50 lag (10–40 ms, median 20 ms) –
//!     outbound `kAXWindowCreatedNotification` arrives before WindowServer
//!     exposes the window.
//!   - `launch-poll(before-run)` and `launch-poll(after-launch)`: 0/25 lag –
//!     inbound `AXUIElement::windows()` RPCs wait on the child's main run loop.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use accessibility::{AXUIElement, AXUIElementAttributes};
use accessibility_sys::{
    AXIsProcessTrusted, kAXMainWindowChangedNotification, kAXWindowCreatedNotification, pid_t,
};
use glide_wm::sys::executor::Executor;
use glide_wm::sys::observer::Observer;
use glide_wm::sys::screen::{ScreenCache, SpaceId, get_ns_screens};
use glide_wm::sys::timer::Timer;
use glide_wm::sys::window_server::{self, SkylightConnection, WindowServerId, kCGSWindowIsVisible};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};

const LAG_POLL_INTERVAL: Duration = Duration::from_millis(1);
const LAG_TIMEOUT: Duration = Duration::from_millis(500);
const AX_POLL_INTERVAL: Duration = Duration::from_micros(100);
const AX_LAUNCH_TIMEOUT: Duration = Duration::from_secs(2);

enum Mode {
    SingleProcess {
        after_launch: bool,
        defer: bool,
    },
    TwoProcess {
        launches: usize,
        windows: usize,
        defer: bool,
    },
    ChildLaunch {
        after_launch: bool,
        defer: bool,
    },
    ChildLoop {
        defer: bool,
    },
}

fn parse_args() -> Mode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let mut two_process = false;
    let mut child_launch = false;
    let mut child_loop = false;
    let mut after_launch = false;
    let mut defer = false;
    let mut launches = 25usize;
    let mut windows = 50usize;

    while i < args.len() {
        match args[i].as_str() {
            "before-run" => after_launch = false,
            "after-launch" | "--after-launch" => after_launch = true,
            "two-process" => two_process = true,
            "--child-launch" => child_launch = true,
            "--child-loop" => child_loop = true,
            "--defer" => defer = true,
            "--launches" => {
                i += 1;
                launches = args
                    .get(i)
                    .expect("missing value for --launches")
                    .parse()
                    .expect("invalid --launches value");
            }
            "--windows" => {
                i += 1;
                windows = args
                    .get(i)
                    .expect("missing value for --windows")
                    .parse()
                    .expect("invalid --windows value");
            }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    if child_launch {
        Mode::ChildLaunch { after_launch, defer }
    } else if child_loop {
        Mode::ChildLoop { defer }
    } else if two_process {
        Mode::TwoProcess { launches, windows, defer }
    } else {
        Mode::SingleProcess { after_launch, defer }
    }
}

fn current_wsid(window: &NSWindow) -> Option<WindowServerId> {
    let number = window.windowNumber();
    u32::try_from(number).ok().filter(|&id| id > 0).map(WindowServerId::new)
}

fn snapshot(
    label: &str,
    start: Instant,
    app: &NSApplication,
    window: &NSWindow,
    active_spaces: &[SpaceId],
) {
    let wsid = current_wsid(window);
    let ax_windows: Option<Retained<NSArray<NSWindow>>> =
        unsafe { msg_send![app, accessibilityWindows] };
    let in_ax = ax_windows
        .as_deref()
        .is_some_and(|windows| windows.iter().any(|w| std::ptr::eq(Retained::as_ptr(&w), window)));
    let in_cg = wsid.is_some_and(|id| window_server::get_visible_window_ids().contains(&id));
    let in_sls = wsid.is_some_and(|id| {
        window_server::get_windows_for_spaces(active_spaces).iter().any(|w| w.id == id)
    });
    let spaces = wsid.and_then(window_server::get_window).map(|i| i.spaces);
    let wsid_str = wsid.map_or_else(|| "-".to_owned(), |id| id.as_u32().to_string());
    println!(
        "[{:>7.2}ms] {label:<22} wsid={wsid_str:<6} in_ax={in_ax:<5} in_cg={in_cg:<5} in_sls={in_sls:<5} spaces={spaces:?}",
        start.elapsed().as_secs_f64() * 1000.0,
    );
}

fn create_window(mtm: MainThreadMarker, frame: NSRect, defer: bool) -> Retained<NSWindow> {
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            style,
            NSBackingStoreType::Buffered,
            defer,
        )
    };
    window.setTitle(&NSString::from_str("window_order_in probe"));
    window
}

fn maybe_track(
    connection: &RefCell<SkylightConnection>,
    tracked_wsid: &Cell<Option<WindowServerId>>,
    window: &NSWindow,
) {
    if tracked_wsid.get().is_some() {
        return;
    }
    if let Some(wsid) = current_wsid(window) {
        connection
            .borrow_mut()
            .add_window(wsid)
            .expect("subscribing to window notifications");
        tracked_wsid.set(Some(wsid));
    }
}

fn run_single_process(after_launch: bool, defer: bool) {
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let mut screen_cache = ScreenCache::new();
    let ns_screens = get_ns_screens(mtm);
    let _ = screen_cache.update_screen_config(ns_screens);
    let active_spaces: Vec<SpaceId> =
        screen_cache.get_screen_spaces().into_iter().flatten().collect();
    println!(
        "mode={} defer={defer} active_spaces={active_spaces:?}",
        if after_launch {
            "after-launch"
        } else {
            "before-run"
        }
    );

    let frame = NSRect {
        origin: NSPoint { x: 200.0, y: 200.0 },
        size: NSSize { width: 400.0, height: 300.0 },
    };
    let window = create_window(mtm, frame, defer);
    let start = Instant::now();
    let connection = Rc::new(RefCell::new(SkylightConnection::new(mtm)));
    let tracked_wsid = Rc::new(Cell::new(None));
    let seen_visible = Rc::new(Cell::new(false));

    let _notifier = {
        let app = app.clone();
        let window = window.clone();
        let tracked_wsid = Rc::clone(&tracked_wsid);
        let seen_visible = Rc::clone(&seen_visible);
        let active_spaces = active_spaces.clone();
        connection
            .borrow_mut()
            .on_event(kCGSWindowIsVisible, move |event, data| {
                let Ok(bytes) = <[u8; 4]>::try_from(data) else {
                    return;
                };
                let wsid = WindowServerId::new(u32::from_ne_bytes(bytes));
                if event != kCGSWindowIsVisible || tracked_wsid.get() != Some(wsid) {
                    return;
                }
                seen_visible.set(true);
                snapshot("kCGSWindowIsVisible", start, &app, &window, &active_spaces);
            })
            .expect("registering kCGSWindowIsVisible notifier")
    };

    maybe_track(&connection, &tracked_wsid, &window);

    if !after_launch {
        snapshot("before orderFront", start, &app, &window, &active_spaces);
        window.orderFront(None);
        maybe_track(&connection, &tracked_wsid, &window);
        snapshot("after orderFront", start, &app, &window, &active_spaces);
    }

    Executor::run_main(mtm, async move {
        // Keep the connection, notifier, and window alive until the probe exits.
        let _keep_alive = (&connection, &_notifier, &window);

        if after_launch {
            Timer::sleep(Duration::from_millis(50)).await;
            snapshot("before orderFront", start, &app, &window, &active_spaces);
            window.orderFront(None);
            maybe_track(&connection, &tracked_wsid, &window);
            snapshot("after orderFront", start, &app, &window, &active_spaces);
        }

        for (label, delay) in [
            ("next turn (0ms)", Duration::ZERO),
            ("timer 50ms", Duration::from_millis(50)),
            ("timer 250ms", Duration::from_millis(200)),
        ] {
            Timer::sleep(delay).await;
            snapshot(label, start, &app, &window, &active_spaces);
        }

        if !seen_visible.get() {
            Timer::sleep(Duration::from_millis(250)).await;
            snapshot("timeout (500ms)", start, &app, &window, &active_spaces);
        }
        app.terminate(None);
    });
}

fn println_flush(line: impl AsRef<str>) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", line.as_ref());
    let _ = out.flush();
}

fn small_frame() -> NSRect {
    NSRect {
        origin: NSPoint { x: 50.0, y: 50.0 },
        size: NSSize { width: 120.0, height: 80.0 },
    }
}

fn run_child_launch(after_launch: bool, defer: bool) {
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let (eof_tx, eof_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut buf = String::new();
        let mut stdin = std::io::stdin().lock();
        let _ = stdin.read_line(&mut buf);
        let _ = eof_tx.send(());
    });

    let window = create_window(mtm, small_frame(), defer);
    if !after_launch {
        println_flush("BEFORE_ORDER_FRONT");
        window.orderFront(None);
        let wsid = current_wsid(&window).map_or(0, |id| id.as_u32());
        println_flush(format!("OPENED {wsid}"));
    }

    Executor::run_main(mtm, async move {
        let _keep_window = &window;
        if after_launch {
            Timer::sleep(Duration::ZERO).await;
            println_flush("BEFORE_ORDER_FRONT");
            window.orderFront(None);
            let wsid = current_wsid(&window).map_or(0, |id| id.as_u32());
            println_flush(format!("OPENED {wsid}"));
        }

        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if eof_rx.try_recv().is_ok() {
                break;
            }
            Timer::sleep(Duration::from_millis(10)).await;
        }
        window.orderOut(None);
        app.terminate(None);
    });
}

fn run_child_loop(defer: bool) {
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(cmd) => {
                    if cmd_tx.send(cmd).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = cmd_tx.send("QUIT".to_owned());
    });

    Executor::run_main(mtm, async move {
        // Wait until NSApp.run() is active so AXObserver registration succeeds.
        Timer::sleep(Duration::ZERO).await;
        println_flush(format!("READY {}", std::process::id()));

        let mut current: Option<Retained<NSWindow>> = None;
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => match cmd.trim() {
                    "OPEN" => {
                        let window = create_window(mtm, small_frame(), defer);
                        println_flush("BEFORE_ORDER_FRONT");
                        window.orderFront(None);
                        let wsid = current_wsid(&window).map_or(0, |id| id.as_u32());
                        println_flush(format!("OPENED {wsid}"));
                        current = Some(window);
                    }
                    "CLOSE" => {
                        if let Some(window) = current.take() {
                            window.orderOut(None);
                            drop(window);
                        }
                        println_flush("CLOSED");
                    }
                    "QUIT" => {
                        if let Some(window) = current.take() {
                            window.orderOut(None);
                            drop(window);
                        }
                        app.terminate(None);
                        break;
                    }
                    other => {
                        eprintln!("child-loop: unknown cmd: {other}");
                    }
                },
                Err(mpsc::TryRecvError::Empty) => {
                    Timer::sleep(Duration::from_millis(1)).await;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(window) = current.take() {
                        window.orderOut(None);
                        drop(window);
                    }
                    app.terminate(None);
                    break;
                }
            }
        }
    });
}

#[derive(Default)]
struct ScenarioStats {
    name: &'static str,
    total: usize,
    seen: usize,
    lag_sls: usize,
    lag_cg: usize,
    lag_spaces: usize,
    mid_order_front: usize,
    lag_durations_ms: Vec<f64>,
    lag_timeouts: usize,
}

impl ScenarioStats {
    fn new(name: &'static str, total: usize) -> Self {
        Self {
            name,
            total,
            ..Default::default()
        }
    }

    fn record(&mut self, sample: &ProbeSample) {
        self.seen += 1;
        if sample.lag_sls {
            self.lag_sls += 1;
        }
        if sample.lag_cg {
            self.lag_cg += 1;
        }
        if sample.lag_spaces {
            self.lag_spaces += 1;
        }
        if sample.mid_order_front {
            self.mid_order_front += 1;
        }
        if sample.any_lag() {
            match sample.lag_resolved_ms {
                Some(ms) => self.lag_durations_ms.push(ms),
                None => self.lag_timeouts += 1,
            }
        }
    }

    fn print_summary(&self) {
        let mut sorted = self.lag_durations_ms.clone();
        sorted.sort_by(f64::total_cmp);
        let lag_summary = if sorted.is_empty() && self.lag_timeouts == 0 {
            "none".to_owned()
        } else if sorted.is_empty() {
            format!("timeouts={}", self.lag_timeouts)
        } else {
            let min = sorted[0];
            let max = sorted[sorted.len() - 1];
            let median = sorted[sorted.len() / 2];
            if self.lag_timeouts > 0 {
                format!(
                    "min={min:.2}ms median={median:.2}ms max={max:.2}ms timeouts={}",
                    self.lag_timeouts
                )
            } else {
                format!("min={min:.2}ms median={median:.2}ms max={max:.2}ms")
            }
        };
        println!(
            "SUMMARY {:<34} total={:<3} seen={:<3} lag_sls={:<3} lag_cg={:<3} lag_spaces={:<3} mid_order_front={:<3} lag_ms={lag_summary}",
            self.name,
            self.total,
            self.seen,
            self.lag_sls,
            self.lag_cg,
            self.lag_spaces,
            self.mid_order_front,
        );
    }
}

struct ProbeSample {
    wsid: WindowServerId,
    in_sls: bool,
    in_cg: bool,
    spaces: Option<Vec<SpaceId>>,
    lag_sls: bool,
    lag_cg: bool,
    lag_spaces: bool,
    mid_order_front: bool,
    lag_resolved_ms: Option<f64>,
}

impl ProbeSample {
    fn any_lag(&self) -> bool {
        self.lag_sls || self.lag_cg || self.lag_spaces
    }
}

fn measure_visibility(
    wsid: WindowServerId,
    active_spaces: &[SpaceId],
    mid_order_front: bool,
) -> ProbeSample {
    let observed_at = Instant::now();
    let in_sls = window_server::get_windows_for_spaces(active_spaces)
        .iter()
        .any(|w| w.id == wsid);
    let in_cg = window_server::get_visible_window_ids().contains(&wsid);
    let spaces = window_server::get_window(wsid).map(|info| info.spaces);
    let lag_sls = !in_sls;
    let lag_cg = !in_cg;
    let lag_spaces = spaces.as_ref().is_none_or(Vec::is_empty);

    let lag_resolved_ms = if lag_sls || lag_cg || lag_spaces {
        let mut resolved = None;
        while observed_at.elapsed() < LAG_TIMEOUT {
            thread::sleep(LAG_POLL_INTERVAL);
            let now_sls = window_server::get_windows_for_spaces(active_spaces)
                .iter()
                .any(|w| w.id == wsid);
            let now_cg = window_server::get_visible_window_ids().contains(&wsid);
            let now_spaces_ok =
                window_server::get_window(wsid).is_some_and(|info| !info.spaces.is_empty());
            if now_sls && now_cg && now_spaces_ok {
                resolved = Some(observed_at.elapsed().as_secs_f64() * 1000.0);
                break;
            }
        }
        resolved
    } else {
        None
    };

    ProbeSample {
        wsid,
        in_sls,
        in_cg,
        spaces,
        lag_sls,
        lag_cg,
        lag_spaces,
        mid_order_front,
        lag_resolved_ms,
    }
}

fn log_lag(scenario: &str, iter: usize, sample: &ProbeSample) {
    if !sample.any_lag() && !sample.mid_order_front {
        return;
    }
    let resolved = sample
        .lag_resolved_ms
        .map_or_else(|| "none/timeout".to_owned(), |ms| format!("{ms:.2}ms"));
    println!(
        "  SAMPLE {scenario:<32} iter={iter:<3} wsid={:<6} in_sls={:<5} in_cg={:<5} spaces={:?} mid_order_front={} resolved={resolved}",
        sample.wsid.as_u32(),
        sample.in_sls,
        sample.in_cg,
        sample.spaces,
        sample.mid_order_front,
    );
}

fn cleanup_child(mut child: Child) {
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn run_launch_scenario(
    exe: &std::path::Path,
    after_launch: bool,
    defer: bool,
    launches: usize,
    active_spaces: &[SpaceId],
    ax_trusted: bool,
) -> (ScenarioStats, ScenarioStats) {
    let (name_ax, name_pipe) = if after_launch {
        (
            "launch-poll(after-launch)",
            "pipe-after-order-front(after-launch)",
        )
    } else {
        ("launch-poll(before-run)", "pipe-after-order-front(before-run)")
    };
    let mut ax_stats = ScenarioStats::new(name_ax, launches);
    let mut pipe_stats = ScenarioStats::new(name_pipe, launches);

    for iter in 0..launches {
        let mut cmd = Command::new(exe);
        cmd.arg("--child-launch");
        if after_launch {
            cmd.arg("--after-launch");
        }
        if defer {
            cmd.arg("--defer");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawning --child-launch");
        let child_pid = child.id() as pid_t;
        let stdout = child.stdout.take().expect("child stdout");

        let opened: Arc<Mutex<Option<(WindowServerId, Instant)>>> = Arc::new(Mutex::new(None));
        let opened_reader = Arc::clone(&opened);
        let pipe_sample = Arc::new(Mutex::new(None));
        let pipe_sample_reader = Arc::clone(&pipe_sample);
        let spaces_for_reader = active_spaces.to_vec();

        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(rest) = line.strip_prefix("OPENED ")
                    && let Ok(id) = rest.trim().parse::<u32>()
                    && id > 0
                {
                    let wsid = WindowServerId::new(id);
                    let at = Instant::now();
                    *opened_reader.lock().unwrap() = Some((wsid, at));
                    let sample = measure_visibility(wsid, &spaces_for_reader, false);
                    *pipe_sample_reader.lock().unwrap() = Some(sample);
                    break;
                }
            }
        });

        if ax_trusted {
            let app_elem = AXUIElement::application(child_pid);
            let deadline = Instant::now() + AX_LAUNCH_TIMEOUT;
            let mut found = None;
            while Instant::now() < deadline {
                if let Ok(windows) = app_elem.windows() {
                    for win in windows.iter() {
                        if let Ok(wsid) = WindowServerId::try_from(&*win)
                            && wsid.as_u32() > 0
                        {
                            found = Some(wsid);
                            break;
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
                thread::sleep(AX_POLL_INTERVAL);
            }

            if let Some(wsid) = found {
                let mid_order_front = opened.lock().unwrap().is_none();
                let sample = measure_visibility(wsid, active_spaces, mid_order_front);
                log_lag(name_ax, iter, &sample);
                ax_stats.record(&sample);
            }
        }

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while pipe_sample.lock().unwrap().is_none() && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(2));
        }
        if let Some(sample) = pipe_sample.lock().unwrap().take() {
            log_lag(name_pipe, iter, &sample);
            pipe_stats.record(&sample);
        }

        cleanup_child(child);
        let _ = reader.join();
    }

    (ax_stats, pipe_stats)
}

struct LoopShared {
    current_iter: usize,
    opened_for_iter: Option<(usize, WindowServerId)>,
    seen_notifs: HashSet<(usize, WindowServerId, &'static str)>,
    stats_created: ScenarioStats,
    stats_main: ScenarioStats,
    stats_pipe: ScenarioStats,
}

fn add_notification_with_retry(obs: &Observer, app_elem: &AXUIElement, notification: &'static str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match obs.add_notification(app_elem, notification) {
            Ok(()) => return,
            Err(accessibility::Error::Ax(accessibility::AXError::CannotComplete))
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("adding {notification}: {err:?}"),
        }
    }
}

fn run_loop_scenario(
    exe: &std::path::Path,
    defer: bool,
    windows: usize,
    active_spaces: &[SpaceId],
    ax_trusted: bool,
) -> (ScenarioStats, ScenarioStats, ScenarioStats) {
    let mut cmd = Command::new(exe);
    cmd.arg("--child-loop");
    if defer {
        cmd.arg("--defer");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawning --child-loop");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout_reader = BufReader::new(child.stdout.take().expect("child stdout"));

    let mut ready_line = String::new();
    stdout_reader.read_line(&mut ready_line).expect("reading READY");
    let child_pid: pid_t = ready_line
        .trim()
        .strip_prefix("READY ")
        .expect("expected READY <pid>")
        .parse()
        .expect("invalid READY pid");

    let shared = Arc::new(Mutex::new(LoopShared {
        current_iter: 0,
        opened_for_iter: None,
        seen_notifs: HashSet::new(),
        stats_created: ScenarioStats::new("ax-notify(WindowCreated)", windows),
        stats_main: ScenarioStats::new("ax-notify(MainWindowChanged)", windows),
        stats_pipe: ScenarioStats::new("pipe-after-order-front(loop)", windows),
    }));

    let observer = if ax_trusted {
        let app_elem = AXUIElement::application(child_pid);
        let shared_cb = Arc::clone(&shared);
        let spaces_cb = active_spaces.to_vec();
        let builder = Observer::new(child_pid).expect("creating AXObserver");
        let obs = builder.install(move |elem, name| {
            let static_name: &'static str = if name == kAXWindowCreatedNotification {
                kAXWindowCreatedNotification
            } else if name == kAXMainWindowChangedNotification {
                kAXMainWindowChangedNotification
            } else {
                return;
            };
            let Ok(wsid) = WindowServerId::try_from(&*elem) else {
                return;
            };
            if wsid.as_u32() == 0 {
                return;
            }
            let (iter, mid_order_front, already_seen) = {
                let mut st = shared_cb.lock().unwrap();
                let iter = st.current_iter;
                let mid = st.opened_for_iter.is_none_or(|(i, _)| i != iter);
                let inserted = st.seen_notifs.insert((iter, wsid, static_name));
                (iter, mid, !inserted)
            };
            if already_seen {
                return;
            }
            let sample = measure_visibility(wsid, &spaces_cb, mid_order_front);
            let label = if static_name == kAXWindowCreatedNotification {
                "ax-notify(WindowCreated)"
            } else {
                "ax-notify(MainWindowChanged)"
            };
            log_lag(label, iter, &sample);
            let mut st = shared_cb.lock().unwrap();
            if static_name == kAXWindowCreatedNotification {
                st.stats_created.record(&sample);
            } else {
                st.stats_main.record(&sample);
            }
        });
        add_notification_with_retry(&obs, &app_elem, kAXWindowCreatedNotification);
        add_notification_with_retry(&obs, &app_elem, kAXMainWindowChangedNotification);
        Some(obs)
    } else {
        None
    };

    let done = Arc::new(AtomicBool::new(false));
    let done_driver = Arc::clone(&done);
    let shared_driver = Arc::clone(&shared);
    let spaces_driver = active_spaces.to_vec();

    let driver = thread::spawn(move || {
        struct DoneGuard(Arc<AtomicBool>);
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _done_guard = DoneGuard(done_driver);

        let mut line = String::new();
        for iter in 0..windows {
            {
                let mut st = shared_driver.lock().unwrap();
                st.current_iter = iter;
            }
            writeln!(stdin, "OPEN").expect("writing OPEN");
            stdin.flush().expect("flushing OPEN");

            loop {
                line.clear();
                let n = stdout_reader.read_line(&mut line).expect("reading OPENED");
                assert!(n > 0, "child-loop exited unexpectedly during OPEN iter={iter}");
                if let Some(rest) = line.strip_prefix("OPENED ") {
                    let id: u32 = rest.trim().parse().expect("invalid wsid");
                    if id > 0 {
                        let wsid = WindowServerId::new(id);
                        shared_driver.lock().unwrap().opened_for_iter = Some((iter, wsid));
                        let sample = measure_visibility(wsid, &spaces_driver, false);
                        log_lag("pipe-after-order-front(loop)", iter, &sample);
                        shared_driver.lock().unwrap().stats_pipe.record(&sample);
                    }
                    break;
                }
            }

            // Give any in-flight AX notifications a moment to arrive before closing.
            thread::sleep(Duration::from_millis(20));

            writeln!(stdin, "CLOSE").expect("writing CLOSE");
            stdin.flush().expect("flushing CLOSE");
            loop {
                line.clear();
                let n = stdout_reader.read_line(&mut line).expect("reading CLOSED");
                assert!(n > 0, "child-loop exited unexpectedly during CLOSE iter={iter}");
                if line.trim() == "CLOSED" {
                    break;
                }
            }
        }
        let _ = writeln!(stdin, "QUIT");
        let _ = stdin.flush();
    });

    Executor::run(async move {
        let _keep_observer = &observer;
        while !done.load(Ordering::Acquire) {
            Timer::sleep(Duration::from_millis(5)).await;
        }
        // Let any final queued CFRunLoop observer callbacks drain.
        Timer::sleep(Duration::from_millis(20)).await;
    });

    let driver_result = driver.join();
    cleanup_child(child);
    if let Err(payload) = driver_result {
        std::panic::resume_unwind(payload);
    }

    let mut st = shared.lock().unwrap();
    (
        std::mem::take(&mut st.stats_created),
        std::mem::take(&mut st.stats_main),
        std::mem::take(&mut st.stats_pipe),
    )
}

fn run_two_process(launches: usize, windows: usize, defer: bool) {
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);

    let mut screen_cache = ScreenCache::new();
    let ns_screens = get_ns_screens(mtm);
    let _ = screen_cache.update_screen_config(ns_screens);
    let active_spaces: Vec<SpaceId> =
        screen_cache.get_screen_spaces().into_iter().flatten().collect();
    let ax_trusted = unsafe { AXIsProcessTrusted() };

    println!(
        "two-process defer={defer} launches={launches} windows={windows} active_spaces={active_spaces:?} ax_trusted={ax_trusted}"
    );

    let exe = std::env::current_exe().expect("current_exe");

    let (ax_before, pipe_before) =
        run_launch_scenario(&exe, false, defer, launches, &active_spaces, ax_trusted);
    ax_before.print_summary();
    pipe_before.print_summary();

    let (ax_after, pipe_after) =
        run_launch_scenario(&exe, true, defer, launches, &active_spaces, ax_trusted);
    ax_after.print_summary();
    pipe_after.print_summary();

    let (created_stats, main_stats, loop_pipe_stats) =
        run_loop_scenario(&exe, defer, windows, &active_spaces, ax_trusted);
    created_stats.print_summary();
    main_stats.print_summary();
    loop_pipe_stats.print_summary();
}

fn main() {
    match parse_args() {
        Mode::SingleProcess { after_launch, defer } => run_single_process(after_launch, defer),
        Mode::TwoProcess { launches, windows, defer } => {
            run_two_process(launches, windows, defer);
        }
        Mode::ChildLaunch { after_launch, defer } => run_child_launch(after_launch, defer),
        Mode::ChildLoop { defer } => run_child_loop(defer),
    }
}
