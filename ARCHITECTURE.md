# Architecture

This document describes the high-level architecture of Glide. It is intended to help new contributors orient themselves and to document the design principles that guide the codebase. For build and contribution instructions, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Layers

The codebase is organized into three layers: **sys**, **model**, and **actor**. The dependency rule flows upward:

```
actor → model → sys (geometry and ID types)
actor → sys
```

### sys

Thin wrappers around macOS system APIs built on the `objc2` crates, with no window management policy. This covers accessibility, the window server and private SkyLight APIs, screens and spaces, event taps, timers, and a single-threaded async executor integrated with `CFRunLoop`.

Types defined here, like `SpaceId`, `WindowId`, `WindowServerId`, and `CGRect`, are used throughout the codebase.

### model

Pure data structures and algorithms: the layout tree, weight-based sizing, selection tracking, and animation models. The model layer has no side effects: it does not perform I/O, call system APIs, or read the clock.

Time-dependent methods take an `Instant` from the caller, keeping the model deterministic and testable without sleeps or mocked clocks. The model uses `sys` for geometry and identifier types like `CGRect`, `CGPoint`, `WindowId`, and `pid_t`.

### actor

Event-driven actors that own resources and drive side effects. Each actor has a channel and processes events in a loop. The actor layer is the only place where time, I/O, and OS interaction happen.

### config

Configuration types, parsing, validation, and a layered merge system. Config is orthogonal to the three main layers and used by both `model` and `actor`.

### ui

Native AppKit UI components: group indicator bars, the status bar icon, and the accessibility permission flow.

## Actors

The main actors are:

| Actor | Thread | Role |
|-------|--------|------|
| **WmController** | main | Top-level orchestrator. Handles hotkey registration, app thread spawning, command dispatch, and config changes. |
| **Reactor** | reactor | Central event processor. Maintains coherence between system and model state. |
| **SpaceManager** | reactor | Tracks spaces and screens, space enable/disable state, and hotkey activation. |
| **WindowServer** | reactor | Mirrors the macOS window server. Owns `ScreenCache`, computes screen/space configuration, and snapshots visible windows. `SkylightWatcher` runs on the main thread for SkyLight notifications. |
| **App** (per-process) | dedicated | Manages one application via accessibility APIs. Reads and writes window frames and observes AX notifications. Cross-app raises share a lock so apps don't steal focus from each other. |
| **NotificationCenter** | main | Mirrors `NSNotificationCenter`. Observes NSWorkspace events and gathers `NSScreenInfo` on the main thread, routing screen/space events to `WindowServer` and app lifecycle events to `WmController`. |
| **Dock** | main | Mirrors the Dock process. Detects Mission Control (Exposé) entry and exit via accessibility observations on the Dock. |
| **Mouse** | main | CGEvent tap for mouse events: focus-follows-mouse, cursor warping and hiding, drag/resize, and scroll wheel. |
| **RaiseManager** | reactor task | Sequences window raise requests with ordering and timeouts. |
| **AnimationManager** | reactor task | Animates window-frame transitions. |
| **Status** | main | Menu bar status icon. |
| **GroupBars** | main | Tab/stack indicator overlay windows; sends tab events to `Reactor`. |
| **MessageServer** | main | CLI IPC via CFMessagePort. |
| **Saver** | background | Writes saved state to disk off the Reactor thread. |
| **Updater** | background | Checks for releases and coordinates self-updates. |

Several of these actors – `App`, `WindowServer`, `Dock` – correspond to external macOS processes or subsystems that have their own internal state and operate concurrently. Reflecting the operating system architecture in these actors allows us to reason more effectively about how data and events flow through the system.

Actors communicate via unbounded MPSC channels from tokio. A custom `Sender<Event>` wrapper attaches a `tracing::Span` to every message for distributed trace correlation across actor boundaries. Send errors are silently ignored – they only happen during shutdown.

### The Reactor

The Reactor is the central hub. Its doc comment captures its role well:

> The Reactor's job is to maintain coherence between the system and model state. It takes events from the rest of the system and builds a coherent picture of what is going on.

After processing most events, the Reactor calls into the LayoutManager to compute window frames and sends the results to app threads.

The name "reactor" is a play on "reactive". It is responsible for synchronizing an event stream on one side with a model state, owned by the LayoutManager, on the other. In reality there are elements of events and stateful on both sides of the reactor, but the picture is substantially cleaned up by the time it gets to the LayoutManager. The Reactor and the system-level actors feeding into it are responsible for managing the messy reality of our limited knowledge and lack of direct control. The LayoutManager gets to see a cleaned up picture and say precisely what it wants to happen: a list of desired window frames, top-level windows, and a focused window.

To keep the Reactor deterministic, the live loop reads `Instant::now()` at most once per active branch and passes that timestamp down to handlers. Attachments like `Record`, `Saver`, and outbound channels may observe the Reactor – tests and replay can omit `Saver` and optional channels – and any feedback from them must return as an event through `handle_event`.

#### Event flow

Events flow inward to the Reactor from all sources, and requests flow outward to app threads:

```
NotificationCenter ─(focused/terminated app)→ WmController → SpaceManager → Reactor
                   ─(launched app)─→ spawn App thread
                   ─(screen/space)─→ WindowServer ───→ SpaceManager ──→ Reactor
Dock ─────────────────────────────────────────────────→ SpaceManager ──→ Reactor
Mouse (CGEventTap) ─────────────────────────────────────────────────────→ Reactor
GroupBars ──────────────────────────────────────────────────────────────→ Reactor
App threads (per-process) ─────────→ WindowServer ───→ SpaceManager ──→ Reactor
Hotkeys ────────────────────────────→ WmController ──→ SpaceManager ──→ Reactor
CLI (CFMessagePort) ──→ Server ────→ WmController ──→ SpaceManager ──→ Reactor
SpaceManager ─(HotkeysActive)───────→ WmController
             ─(RequestSpaceRefresh)→ WindowServer
```

The Reactor produces a cleaned up stream of events for the LayoutManager, which returns desired window frames, raises, and UI state. The Reactor turns these into requests for the App threads, `RaiseManager`, `AnimationManager`, `GroupBars`, and `Status`.

#### Transaction-based consistency between Reactor and App threads

Each window has a `TransactionId` that tracks the last write. When the Reactor sends a frame update, it increments the transaction. Events from app threads carry the last transaction the app saw. Stale reads – events that arrived before the app processed our last write – and frames marked as responses to our own writes are ignored, preventing feedback loops caused by accessibility API delays. When a frame report indicates the mouse button is up, the Reactor also resumes writing to a window the user was resizing.

### LayoutManager

The LayoutManager is embedded in the Reactor, not a separate actor. This is only because it _responds_ to each event, and the actor pattern used in the rest of the application does not support that. It sits between the Reactor and the `LayoutTree` model: it receives cleaned-up events and commands, converts them into tree operations, and calculates the desired position and size of each window. It also manages floating windows.

Keep the `LayoutManager` API narrow – we expect to make it public eventually. Route layout operations through events and `handle_command` so the Reactor does not inspect tree selection internals. Persistent layout state belongs in `model/`; any `LayoutManager` field marked `#[serde(skip)]` must reset safely to its default on restore, and changes to serialized layout state must advance the generation so autosave notices them.

Window management policy belongs here. New exceptions for special-case windows should generally go through the LayoutManager's classification path instead of being scattered across the Reactor or app threads. Nonstandard, nonresizable, layered, or app-specific special cases often float or remain untracked.

## The layout tree

The `LayoutTree` is the central data structure. It wraps a generic `Tree<Components>` where `Components` bundles three data observers:

- **Size**: weight-based sizing info per node
- **Selection**: selected path through the tree
- **Window**: two-way mapping between leaf nodes and `WindowId`

### Generic N-ary tree

The underlying tree is backed by a single `SlotMap<NodeId, Node>` using slotmap indices with parent, child, and sibling links. This gives O(1) access, stable identifiers across mutations, and lets multiple components store parallel per-node data in `SecondaryMap<NodeId, _>`.

The tree uses an **observer pattern**: structural mutations fire lifecycle callbacks that each component handles independently. This avoids coupling between the sizing, selection, and window systems. A moved subtree keeps its node IDs and window mappings; if selection should follow it, update the selected path under the new parent.

When a child is removed and its parent becomes empty or has a single child, the observer automatically removes the empty parent or promotes the sole child, chain-reacting up the tree. Roots are an exception: an empty root resets, a sole leaf does not replace a root, and a scroll root stays even with one column.

**Ownership model.** `OwnedNode` is an RAII type that panics on drop if not explicitly removed, preventing accidental resource leaks. `UnattachedNode`, `DetachedNode`, and `ReattachedNode` use typestate to enforce the correct sequence of tree operations at compile time.

### Weight-based sizing

Each node has a `size: f32` weight and each parent tracks a `total: f32` sum of its children's weights. A node's proportion of available space is `size / parent.total`. Container kinds determine how space is distributed: `Horizontal` (left to right), `Vertical` (top to bottom), `Tabbed` (overlapping, horizontal indicator bar), and `Stacked` (overlapping, vertical indicator bar).

Layout calculation is performed by a `Visitor` that walks the tree recursively, distributing available space proportionally and emitting `(WindowId, CGRect)` pairs for each leaf.

### Layout mapping

`SpaceLayoutMapping` remembers layouts selected or marked for retention per screen size on each space, reusing the active layout when a screen size has no remembered layout. Call `prepare_modify()` before edits that should stick to the current screen size; it marks the layout for retention and clones it if another reference still uses the original. Reference counting drives garbage collection of unreferenced layouts.

## Configuration

Configuration uses a layered merge system:

1. **Defaults** are embedded at compile time from `glide.default.toml`.
2. **User config** is loaded from `~/.config/glide/glide.toml`, falling back to `~/.glide.toml`.
3. The user config is merged over defaults, and the result is validated.

A `PartialConfig` derive generates a partial counterpart of each config struct whose fields are `Option<T>`. Merging takes the higher-priority value when present and falls back to the lower one, and validation then ensures required fields are present and values are in range.

Config is wrapped in `Arc<Config>` and passed to actors at startup – clone the `Arc` to share it rather than deriving `Clone` on `Config`. Config changes propagate via `ConfigChanged` events.

Define defaults once in `glide.default.toml`. When a config type needs `Default`, delegate to `Config::default()` so code paths like tests, first run, and saved-state deserialization stay aligned with the embedded defaults.

## Testing

### Pure model tests

The model layer's determinism makes it straightforward to test. Layout tree tests construct a tree, perform operations, and check the resulting layout with a concrete `Config`. Prefer `Scene` relation assertions and `expect-test` snapshots – see [CONTRIBUTING.md](CONTRIBUTING.md#layout-assertions-and-snapshots) – and assert exact pixel frames only when pixels themselves are the point. No mocking or timing is needed.

### Reactor integration tests

The `Apps` test harness simulates app thread responses. `simulate_events()` processes requests and generates response events. `simulate_until_quiet()` runs until no more requests are produced. This makes reactor tests self-contained.

### System simulator

The simulator in `src/testing/sim/` runs `App` and `WindowServer` actors on separate threads against a fake Accessibility layer with deterministic clock and message scheduling. Use it to reproduce OS and actor interleavings, such as clicking another window mid-raise, without touching the live desktop.

### Record and replay

Events flowing through the Reactor can be recorded to RON files and replayed through a fresh Reactor for debugging. Replay calls `handle_event` with the live clock and skips live animation and raise tasks; use the simulator to test raise timeouts. In tests, a Reactor with a temporary recording replays it on `Drop` when the thread is not unwinding to catch replay errors and crashes, while verifying behavioral equivalence requires explicit assertions. See [CONTRIBUTING.md](CONTRIBUTING.md#record-and-replay) for usage details.

## Binaries

- `glide_server` (`src/bin/glide_server.rs`): Main window manager process (default `cargo run` target).
- `glide` (`src/bin/glide.rs`): CLI client communicating via `CFMessagePort` IPC.

## Design principles

These principles are not always perfectly upheld, but they guide how the codebase is meant to evolve.

### Keep the model pure

The model layer should have no side effects. It should not read the clock, perform I/O, or depend on actor-layer types. When time is needed, pass `Instant` as a parameter. When identifiers are needed, prefer generic type parameters over concrete actor types.

### Validate and bound external inputs

Validate configuration values and external inputs before they reach the model layer. Even after validation, cap loops whose iteration counts depend on external values so unexpected arithmetic cannot spin unboundedly.

When computing resize edges, drag thresholds, or hit testing, consider degenerate geometry. A window narrower than twice the resize threshold can have overlapping left and right edges.

### Config reload should preserve user state

When configuration is hot-reloaded, only default or unmodified values should be updated. If the user has interactively resized something, reloading config should not reset it. Treat config values as initial defaults for user state.

## Log levels and panics

Logging decisions depend on whether a condition is expected as part of normal operation:

- **Panic**: If this happens, it is a bug. Panics should be reserved for fundamental assumptions being violated that can't easily be recovered from.
- **Error**: An unexpected condition that might represent a bug, but that we can recover from, possibly with some misbehavior localized in a particular area, application, or time period. Eventually we should report these to the user so they can file a bug.
- **Warn**: Unexpected behavior or expected but "extreme" condition that could lead to misbehavior. Examples: An application that is normally responsive becoming unresponsive or a timeout firing. Warning logs add clues about why the window manager is behaving as it is. Logs that fire often or on common macOS installations should be downgraded.
- **Info**: Notable expected events that can assist in debugging the behavior of the window manager on a person's system. This includes apps being excluded from window tracking based on heuristics. Info logs help developers and users understand what the system is doing without implying a problem.
- **Debug**: Implementation details and fine-grained state changes useful for debugging the internals of Glide and understanding event flow.

## Scroll layout

The experimental scroll layout is an alternative to the default tree layout, inspired by niri and PaperWM. Columns extend in a horizontal strip and the user scrolls a viewport across them.

Both tree and scroll layouts share the same tree structure, weight-based sizing, and selection model. Scroll mode adds a `ViewportState` per layout and routes scroll-wheel and interactive drag events through the LayoutManager.

### Viewport and animation

`ViewportState` manages the horizontal scroll offset, either static or animating via a damped `SpringAnimation`. Retargeting mid-animation preserves position and velocity so rapid focus changes stay fluid. Centering settings control when the viewport scrolls to keep the focused column visible, and viewport layout shifts window positions by the scroll offset while moving off-screen windows out of view.

The Reactor drives scroll animation with a timer that runs only while a viewport is animating.

### Interactive resize and move

Dragging inside a window can swap it with another window; dragging its edge lets the app resize the window and updates weights in the layout tree from the resulting resize events.
