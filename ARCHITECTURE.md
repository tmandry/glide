# Architecture

When a window changes size, did the user resize it, or did the app finally get around to doing what we asked it to do? If the user dragged an edge, the other windows should follow. If the app is replying to our own write, changing the layout again can start a feedback loop.

The [Reactor](src/actor/reactor.rs) and the system-level actors feeding into it deal with the messy reality of our limited knowledge and lack of direct control. The [LayoutManager](src/actor/layout.rs) gets to see a cleaned up picture and say precisely what it wants to happen – where the windows should go, which ones should be on top, and which one should have focus.

For build, testing, and debugging workflows, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Layers

The codebase is organized into three main layers: [`actor`](src/actor/), [`model`](src/model/), and [`sys`](src/sys/).

`actor` owns resources and drives side effects. Actors use `model` to compute layouts and `sys` to interact with macOS.

Keep `model` pure and independent of `actor`. Pass an `Instant` when a calculation depends on time, leaving clock reads, system calls, and I/O to the caller. Limit `model`'s use of `sys` to geometry helpers and identifiers. When a model calculation just carries a window ID through, make it generic over the ID; use concrete IDs where the data structure owns them.

`sys` wraps macOS APIs using `objc2` crates. Keep window management policy out of these wrappers.

Both actors and the model use [`config`](src/config.rs). Native AppKit components live in [`ui`](src/ui/).

## Actors

[`glide_server`](src/bin/glide_server.rs) starts the window manager and wires the actors together – it is the default `cargo run` target. The [`glide` CLI](src/bin/glide.rs) talks to the running server over `CFMessagePort`.

Several actors mirror parts of macOS that have their own state and run concurrently:

- **Per-app threads:** Each managed application gets its own [app thread](src/actor/app.rs) for Accessibility reads and writes. Other apps can keep handling requests while one app waits on Accessibility; raises across apps share a lock so they don't steal focus from each other.
- **Main thread ([startup](src/bin/glide_server.rs)):** `WmController` starts app threads, registers hotkeys, and dispatches commands; `NotificationCenter` sends it app lifecycle and activation events and sends display and space changes to `WindowServer`. `Mouse` and `GroupBars` send pointer, scroll, and tab events directly to the Reactor.
- **Reactor thread ([loop](src/actor/reactor.rs)):** `Reactor` shares its thread with `WindowServer`, `SpaceManager`, `RaiseManager`, and `AnimationManager`. `RaiseManager` sequences raises, and `AnimationManager` animates window-frame transitions. `WindowServer` tracks visible windows and spaces. `SpaceManager` filters out disabled spaces, tells `WmController` when hotkeys should be active, and asks `WindowServer` for a fresh list of visible windows when Mission Control closes or space enablement changes.
- **Background threads:** `Updater` checks for releases and coordinates self-updates, and `Saver` writes saved state to disk off the Reactor thread.

Actors communicate over unbounded channels. The [channel wrapper](src/actor.rs) attaches the current tracing span to each message so you can follow an event across threads.

### The Reactor

The name "reactor" is a play on "reactive". The Reactor keeps the model in sync with what we know about the system. Don't try to force a global view when that doesn't mesh with how the OS works – as each app reports its windows, we start working with them while waiting to hear from other apps.

A frame report takes this path through Glide:

```text
app thread → WindowServer → SpaceManager → Reactor
```

Each time the Reactor sends a new target frame for a window, it increments that window's `TransactionId`. The app thread tags frame changes with the last transaction it saw. When a frame report says the mouse button is up, the Reactor can resume writing to a window the user was resizing. It ignores the frame itself if the transaction IDs differ or the app marked it as a response to our own write.

For an ordinary tiled user resize, the Reactor passes the old and new frames to the LayoutManager, which adjusts the weights of the affected windows. The Reactor then asks for the new layout and sends frame updates to the app threads. While the user is dragging an edge we leave that window alone – otherwise we'd be fighting the mouse.

### Determinism

Keep the Reactor's decisions deterministic given the same starting state, events, and timestamps. The live Reactor loop reads `Instant::now()` at most once per active branch and passes that `Instant` down to the handlers so every decision in the iteration uses the same time. Recorded traces don't capture iteration timestamps, so replay calls `handle_event`, which reads `Instant::now()` for each event.

Tests and replay can omit the saver and some outgoing channels. Any feedback from recording, saving, or acting on a request must come back through the Reactor's event handler. For example, when a request to raise a window times out, `RaiseManager` sends the Reactor a timeout event, letting tests replay that event without raising a real window or waiting for a timer.

### LayoutManager

The LayoutManager lives inside the Reactor because it _responds_ to each event, while our usual actor channels are one-way. The Reactor can call the LayoutManager directly and use its response while handling the same event.

Window management policy belongs here. If certain windows should float or be ignored by default, add the exception in the LayoutManager's window-classification path in [`src/actor/layout.rs`](src/actor/layout.rs).

Keep the LayoutManager API narrow – we expect to make it public eventually. Use events and `handle_command` for layout operations so the Reactor doesn't have to inspect the tree's selection to implement a command.

Put persistent layout state in `model`. Any LayoutManager field marked `#[serde(skip)]` must be safe to reset to its default on restore. Advance the generation whenever serialized layout state may have changed so autosave knows to look for changes.

## The layout tree

[`LayoutTree`](src/model/layout_tree.rs) stores multiple layouts, each with its own root. A split divides available width or height among its children in proportion to their weights; tabbed and stacked groups place their children on top of one another.

The underlying [tree](src/model/tree.rs) gives each node a stable ID for its lifetime. Observers use these IDs to track sizes, selection, and the windows at the leaves. A moved subtree keeps its node IDs and window mappings; if the selection should follow it, update the selected path under the new parent.

When an ordinary container loses a child, empty containers are removed and redundant single-child containers collapse. Roots have exceptions: an empty root resets instead of being removed, a sole leaf doesn't replace a root, and a scroll root stays even with one column. Removing a root requires access to the tree, so you must remove it explicitly – dropping a live `OwnedNode` panics.

### Screen sizes

You might want a different layout on your laptop than on an external display. [`SpaceLayoutMapping`](src/model/layout_mapping.rs) remembers layouts selected or marked for retention at each screen size on a space, and reuses the active layout at a size with no remembered layout.

When an edit should stick to this screen size, call `prepare_modify` and edit the layout ID it returns. This marks the layout for retention and copies it if another reference still needs the original. Reference counting discards layouts that fall out of use.

### Scroll layout

The experimental scroll layout, inspired by niri and PaperWM, uses the same tree and selection model. The root's children form a horizontal strip of columns, and a [viewport](src/model/scroll_viewport.rs) per layout shifts their frames as you scroll and moves off-screen windows out of view.

When focus moves, the centering setting determines how far to scroll. If focus moves again mid-animation, the spring keeps its current position and velocity as it changes targets. The Reactor schedules scroll ticks while an animation is active and stops when no viewport is animating. Dragging inside a window can swap it with another window; dragging its edge starts the app's own resize.

## Configuration

[`Config::load`](src/config.rs) merges user settings over the defaults embedded from [`glide.default.toml`](glide.default.toml) and validates the result. Unless given an explicit path, it checks `~/.config/glide/glide.toml` first, then `~/.glide.toml`.

Define defaults once in `glide.default.toml`. When a config type needs `Default`, delegate to `Config::default()` so tests, first run, and saved-state deserialization agree. Pass `Arc<Config>` at construction, clone the `Arc` to share it, avoid deriving `Clone` on `Config`, and supply defaults in test helpers.

The Reactor receives updated config through a `ConfigChanged` event. Treat settings that initialize user state as defaults: reloading config shouldn't reset interactive changes like resized windows.

## External inputs

Validate external inputs before they reach the model – for example, clamp the visible column count and filter invalid width presets in config. Bound loops whose iteration counts depend on external values even after validation, since arithmetic deriving a count can still go wrong – one scroll event can move the selection only a limited number of steps.

Check degenerate geometry too: a window narrower than twice the resize threshold can have the pointer near both edges at once.

## Testing

For a layout calculation, exercise the model directly with a concrete config. For a sequence of events, the [`Apps` harness](src/actor/reactor/testing.rs) turns Reactor requests into simulated app responses, letting you inspect one batch or run until no requests remain.

When the order in which apps and macOS respond matters, use the [system simulator](src/testing/sim.rs). It runs app actors and `WindowServer` on separate threads against a simulated macOS with a [fake Accessibility API](src/sys/ax.rs), controlling the clock and choosing which process handles the next message so we can reproduce races like clicking another window mid-raise.

[Replay](src/actor/reactor/replay.rs) starts a fresh Reactor with the recorded config and layout and feeds it the recorded events. Replay reads the clock anew for each event and skips the live animation and raise tasks; use the simulator to test how a raise times out. In tests, a Reactor with a temporary recording replays it on drop unless the thread is panicking to catch replay errors and crashes; verifying behavioral equivalence requires explicit assertions.

The contributor guide shows how to [check a layout](CONTRIBUTING.md#layout-assertions-and-snapshots) and [record a trace](CONTRIBUTING.md#record-and-replay).

## Log levels and panics

Ask whether you would expect a condition in normal use:

- **Panic** – If this happens, it is a bug. Panic when a fundamental assumption fails and we can't easily recover.
- **Error** – Something unexpected happened, possibly a bug, that we can recover from (perhaps with localized misbehavior in one app). Eventually we should report these to the user so they can file a bug.
- **Warn** – Something unexpected or extreme that could explain misbehavior, such as a normally responsive app timing out. Downgrade logs that fire often or on common macOS installations.
- **Info** – Notable expected events that help explain what Glide is doing on someone's system, like excluding an app from window tracking.
- **Debug** – Fine-grained state changes and implementation details that help you follow events through Glide.
