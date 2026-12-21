# Contributing to Glide

Thank you for helping make Glide better! We love to see new contributors join our community.

## How to contribute

We try to keep the codebase accessible to new contributors so you can dive in freely. Help with this is welcome. If something is unclear to you but you figure it out, please open a pull request to make it clearer. [ARCHITECTURE.md](ARCHITECTURE.md) is a good place to get your bearings.

Bug reports and feature requests are welcome in [issues]. If you're looking for something to work on, try [help wanted] or see what's on the [roadmap].

Most significant features should start as issues so we can discuss implementation strategy and track progress. Small fixes can go straight to a pull request.

[issues]: https://github.com/glide-wm/glide/issues
[help wanted]: https://github.com/glide-wm/glide/issues?q=is%3Aissue%20state%3Aopen%20label%3A%22help%20wanted%22
[roadmap]: https://github.com/glide-wm/glide/issues?q=is%3Aissue%20state%3Aopen%20label%3Aroadmap

### Contribution philosophy

If you aren't sure how to go about something, it's generally best to start discussion early, before you think a PR is "ready". Opening a draft PR is a great way to do this and can save time in the long run.

We believe *perfection is a process* and don't expect everything to be perfect in the first PR. We do prefer to keep the amount of code as small as reasonably possible. Features that aren't ready for broad use can go behind a flag in `[settings.experimental]`, which exempts them from the usual stability standards.

### Product values

- **Reliability.** This is the most important. The entire architecture is built around creating order from chaos. Avoid introducing new sources of nondeterminism, like timers, whenever possible.
- **Performance.** We the people demand a slick experience.

Those two goals lead us to [handle events incrementally](ARCHITECTURE.md#the-reactor).

### Release notes

For user-facing changes, include a short description in your PR of what changes for users and how to use the feature. The release-note automation uses this as input; related changes may be combined and the wording edited. You can also suggest wording or corrections on the open release PR, and the maintainer reviews the notes before release. See the [release-note guidelines](docs/release-notes.md).

## Building and running Glide

Glide is easy to build, run, and test with Cargo. On macOS, install [Rust](https://rustup.rs) and current Xcode Command Line Tools, then run the test suite:

```sh
git clone https://github.com/glide-wm/glide
cd glide
cargo test
```

Before starting Glide from source, note that enabling it on a space (toggled with `Alt+Z` by default, or automatically on restored spaces) will resize your windows. To launch it:

```sh
cargo run
```

The first time you do this, you may have to follow instructions to enable Accessibility permissions. Give them to whatever application your terminal is running in.

### Save and restore

Glide saves your layout and enabled spaces as they change, restoring them automatically when you relaunch it in the same login session unless `auto_restore` is turned off. To restart cleanly after an update, exit with `save_and_exit` (`Alt+Shift+E` by default). `--restore` overrides `auto_restore = false`; if Glide can't restore current state, that flag also lets it try a legacy layout saved since boot:

```sh
cargo run --release -- --restore
```

To keep a development build from overwriting your saved state, pass `--no-save`. `--one` restricts Glide to the space initially visible on the main display and implies `--no-save`. Neither flag disables restore. To start fresh and leave saved state untouched, combine `--no-save` with `--no-restore`:

```sh
cargo run -- --no-save --no-restore
```

## Testing

We prefer code changes that are tested, and may ask for tests before merging. Verify that the test fails before the behavior change and succeeds after. Where automated testing isn't feasible, try the change yourself and share logs or a screen capture.

Tests must be deterministic. Avoid sleeping, polling until a deadline, or anything else that depends on timing, since those tests flake on slow or busy machines. Give the test a way to wait for the work to finish, such as joining a background thread, or pass time in as a parameter. See [Testing in ARCHITECTURE.md](ARCHITECTURE.md#testing) for help choosing a test harness.

### Layout assertions and snapshots

Prefer [`Scene`](src/testing/scene.rs) assertions for relationships between windows and an inline snapshot for the whole layout. A `Scene` is a screen plus labelled windows:

```rust
scene.assert("a1").left_of("a2").same_size_as("a2");
scene.assert("b1").wider_than("b2", 300.0);
```

A failed assertion prints a drawing of the scene along with each window's frame. Use exact frames only when the pixels themselves are what the test is about.

When you want to check the whole drawing, use an inline [expect-test] snapshot. Here's one from the test for overlapping windows:

```rust
expect![[r#"
    ┌───────────┬───────────┐
    │ a1        │ a2        │
    │     ┌─────┴─────┐     │
    │     │ b1        │     │
    │     │           │     │
    │     └─────┬─────┘     │
    └───────────┴───────────┘
    front to back: b1, a1, a2, b2
    hidden: b2
"#]]
.assert_eq(&scene.draw());
```

Don't draw these by hand. Write `expect![[""]].assert_eq(&scene.draw());` and have the test fill it in:

```sh
UPDATE_EXPECT=1 cargo test name_of_the_test
```

The same command rewrites snapshots after an intended change. Read the diff before committing it, since updating accepts whatever the code produces. Each `expect!` can back only one `assert_eq`.

[expect-test]: https://docs.rs/expect-test

## Debugging

### Logging

Glide uses [tracing] to provide detailed, contextual logs. Set `RUST_LOG` to choose what you see in the terminal. For a tasteful amount of logs, start with `info`:

```sh
RUST_LOG=info cargo run
```

Often it makes sense to turn up debug logging for the module you're working on and leave the rest at `info`. For example, to debug the Reactor:

```sh
RUST_LOG=info,glide_wm::actor::reactor=debug cargo run
```

See the [EnvFilter docs] for the filter syntax and [Log levels and panics](ARCHITECTURE.md#log-levels-and-panics) when adding a log.

[tracing]: https://docs.rs/tracing/latest/tracing/
[EnvFilter docs]: https://docs.rs/tracing-subscriber/0.3.22/tracing_subscriber/filter/struct.EnvFilter.html

### devtool

Use [`devtool`](examples/devtool.rs) to explore macOS APIs. The `--` separates arguments to Cargo from arguments to `devtool`. Try listing the available commands, then list windows via Accessibility to see each app's bundle ID and window frame:

```sh
cargo run --example devtool -- --help
cargo run --example devtool -- list ax
```

### Record and replay

If you can reproduce a bug but don't know yet what to log, record a trace. Glide writes your starting config and layout followed by the events and commands the Reactor receives.

Traces can contain private information, including window titles and your configuration, so write them outside the repository and sanitize them before sharing. Include the exact commit you recorded with, since the trace format isn't stable, and pick a fresh file each time (`--record` overwrites an existing file):

```sh
trace_dir=$(mktemp -d) &&
  trace="$trace_dir/trace.ron" &&
  RUST_LOG=info cargo run -- --record "$trace"
```

After exiting Glide, replay the trace in the same shell. `devtool` logs outgoing app requests such as `SetWindowFrame` at `info`, and you can raise `RUST_LOG` on any component behind the Reactor – such as `glide_wm::actor::layout=debug` – even if debug logging was off during recording:

```sh
RUST_LOG=info,glide_wm::actor::layout=debug cargo run --example devtool -- replay "$trace"
```

See [Testing in ARCHITECTURE.md](ARCHITECTURE.md#testing) for what replay skips.

## Building an app bundle

Install the version of `cargo-packager` used in the [packaging workflow](.github/workflows/package.yml) with `cargo install cargo-packager@<VERSION>`.

To build an app bundle locally, temporarily comment out the line in [`Cargo.toml`](Cargo.toml) that begins with `macos.signingIdentity`, then run:

```sh
cargo build && cargo packager -f app
```

This workflow is obviously not ideal. I haven't worked out a better way yet.

## Website development

Most website and documentation changes can be made directly in Markdown under [`site/src/content/docs/`](site/src/content/docs/). Edit [`README.md`](README.md) for Getting Started and [`glide.default.toml`](glide.default.toml) for the default configuration shown on the site.

To preview the website locally you'll need Node.js and [npm]. I recommend installing nvm (`brew install nvm`, follow the instructions to enable it in your shell) and using that to install Node.js and npm:

```sh
cd site
npm install
npm run dev
```

Open the local URL it prints to see your changes reflected live. To preview a production build, run `npm run build` followed by `npm run preview`. See the [Starlight] and [Astro] docs for more.

[npm]: https://docs.npmjs.com/downloading-and-installing-node-js-and-npm
[Astro]: https://astro.build/
[Starlight]: https://starlight.astro.build/
