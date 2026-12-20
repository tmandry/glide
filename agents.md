# agents.md

This file provides agent-specific guidance when working in this repository.

If present, see @agents.local.md for additional instructions.

## Project & Shared Docs

Glide is a tiling window manager for macOS, written in Rust (`aarch64` and `x86_64` Apple Darwin).

Most architecture, testing, and contribution details live in shared docs read by both humans and agents – read the relevant doc before non-trivial edits rather than assuming conventions:

- [ARCHITECTURE.md](ARCHITECTURE.md) – layer dependency rules, actors, `Reactor` / `LayoutManager` / `Config` invariants, `LayoutTree`, testing harnesses (`Apps`, `src/testing/sim/`), design principles, log levels, and binaries.
- [CONTRIBUTING.md](CONTRIBUTING.md) – contribution philosophy (`[settings.experimental]` flags, deterministic & fail-before-fix tests), `Scene` relation assertions & `expect-test` (`UPDATE_EXPECT=1`), `devtool`, record/replay, and website dev.
- [docs/release-notes.md](docs/release-notes.md) – user-facing changelog guidelines.

## Build, Test & Agent Safety Constraints

```bash
cargo build                    # Debug build
cargo build --release          # Release build
cargo test                     # Run all tests
cargo test --lib               # Run library tests only
cargo test model::layout_tree  # Run tests in a specific module
cargo +nightly fmt --check     # Check formatting
cargo +nightly fmt             # Format code
```

**Do not launch the live window manager on an interactive desktop:** Avoid running `cargo run`, `cargo run --release`, `glide launch`, or host-local E2E suites on an interactive desktop; ask the user first before running a local probe that creates or manipulates windows. Read-only probes (such as `devtool` inspection commands), unit/simulator tests, user-supplied record/replay traces, and isolated VMs do not need permission:

```bash
cargo run --example devtool                           # List devtool commands
cargo run --example devtool -- list ax                # List windows via accessibility
cargo run --example devtool -- replay traces/foo.ron  # Replay a recorded trace
```

Logging uses `RUST_LOG` via `tracing` (e.g., `RUST_LOG=info,glide_wm::actor::reactor=debug`). If debugging the Reactor needs a fresh trace, ask the user to run `RUST_LOG=info cargo run -- --record traces/trace-$(date +%Y%m%d-%H%M%S).ron`.

## Code & Comments

Prefer `crate::collections` for types it exports inside the library.

Write code comments and doc comments in imperative mood (`/// Call f until...`,
not `/// Calls f until...`); do not copy third-person style from nearby legacy
comments. Comments say what the code does. Explain why only when the reason
isn't clear from the surrounding code and [ARCHITECTURE.md](ARCHITECTURE.md), or
when the logic is subtle enough that a reader would otherwise assume it's wrong.

Don't argue for a change in a comment. A comment is read by someone who has only
ever seen the current code, so justifying it against what was there before, or
against an alternative that was considered, is noise. Respect layer boundaries
(lower-level actors should not document `Reactor` or `Layout` internals). Explain
local constraints in regular comments; put a constraint in a `///` doc comment only
when it explains why the item exists or prevents misuse. Tag workaround caveats with
`HACK:` on its own line after the summary, and give `TODO`s an open issue or a
concrete removal condition.

## Source Control

Break changes into small and atomic commits. When a feature requires a refactor, do the refactor first in a commit that builds with passing tests. Always run `cargo +nightly fmt` before committing. Avoid bare `git stash` (stashes are shared across worktrees; use WIP commits instead).

If a commit both adds a capability to a lower layer, e.g. a new `sys` wrapper,
and uses it, split the capability into its own commit first. Sequence commits
cleanly rather than adding temporary `Default` impls to make intermediate
commits compile. Before a branch is merged, squash each fix into the commit that
introduced the problem; only a bug that's already on `main` gets its own `fix:`
commit. Every commit should build and pass tests; `scripts/check-each-commit.sh`
checks this. The `polish-branch` skill does all of this, along with an outside
review.

For user-facing changes, use commit message prefixes like `feat`, `fix`, `docs`, `improve`, and `perf` to help categorize release candidates (see [docs/release-notes.md](docs/release-notes.md) for what belongs in published release notes). Use GitHub conventions to reference issues. For example:

```
fix: Fix a bug where floating windows were forgotten on space change

Fixes #12345.
```

Features should include a short user-facing blurb for the release notes summarizing the feature and how to use it. In PR descriptions, explicitly surface non-obvious decision points or design implications (and note daily-use verification for interactive/OS behavior changes).

When writing or reviewing release notes, follow [docs/release-notes.md](docs/release-notes.md).

Keep the body short: what was wrong and what the change does. Wrap commit body lines at 72 characters (avoid exceeding 80, except for URLs or things that really don't fit). Defend the change only when it reverses an earlier decision, or when it's subtle enough that a reviewer would otherwise think it's wrong. Weighing alternatives, restating what the diff plainly shows, and noting the absence of tests are all noise.

Non user-facing changes can use `refactor`, `internal`, `chore`, `build`, `ci`, `style`, `test`, or skip the prefix if none apply.
