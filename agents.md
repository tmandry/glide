# agents.md

If present, see @agents.local.md for additional instructions.

Before non-trivial edits, read the relevant parts of [ARCHITECTURE.md](ARCHITECTURE.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

## Build and test

```sh
cargo build
cargo build --release
cargo test
cargo test --lib
cargo test model::layout_tree
cargo +nightly fmt --check
```

## Desktop safety

**Don't start the live window manager or run host-local end-to-end suites on an interactive desktop.** This includes `cargo run`, `cargo run --release`, and `glide launch`. If debugging needs a fresh trace, ask the user to [record it](CONTRIBUTING.md#record-and-replay).

Ask first before running a local probe that creates or manipulates windows. Read-only probes, unit and simulator tests, replaying a user-supplied trace (`$trace`, stored outside the repo), and work in an isolated VM don't require permission:

```sh
cargo run --example devtool -- --help
cargo run --example devtool -- list ax
cargo run --example devtool -- replay "$trace"
```

## Code and comments

Prefer `crate::collections` for types it exports inside the library.

Write code comments and doc comments in the imperative mood, even when nearby comments use the third person (for example, `/// Call f until...`). For simple getters and fields, describe the value directly instead of starting with "Return" (for example, `/// Whether tab labels are enabled.`); "Compute" is fine for non-trivial calculations.

Skip comments that just restate an obvious name or signature. When a comment is needed, say what the code does in plain, concrete terms, naming the actual types, fields, or methods involved (in backticks) rather than paraphrasing them. Explain why only when the reason isn't clear from the surrounding code and [ARCHITECTURE.md](ARCHITECTURE.md), or when the logic is subtle enough that a reader would otherwise assume it's wrong. When a type coordinates a multi-step lifecycle – such as callbacks, async updates, or timeouts – explain the protocol once on the type instead of scattering partial hints across methods.

Don't argue for a change in a comment. A comment is read by someone who has only ever seen the current code, so justifying it against what was there before, or against an alternative that was considered, is noise. Respect layer boundaries by keeping Reactor and layout internals out of comments in lower-level actors.

Explain local constraints in regular comments; put a constraint in a `///` doc comment only when it explains why the item exists or prevents misuse. Put `HACK:` on its own line after the summary for workaround caveats, and give each `TODO` an open issue or a concrete removal condition.

## Source control

Make small, atomic commits. Commit prerequisite refactors first. When you add a capability to a lower layer, such as a `sys` wrapper, commit it separately before its first use. Order commits so each builds and passes tests without temporary `Default` implementations.

Run `cargo +nightly fmt` before every commit. Avoid bare `git stash` because worktrees share the stash; use WIP commits to set work aside.

Before merging, squash each fix into the commit that introduced the problem – only a bug already on `main` gets its own `fix:` commit. [`scripts/check-each-commit.sh`](scripts/check-each-commit.sh) checks formatting, builds, and tests for each commit. The [`polish-branch` skill](.agents/skills/polish-branch/SKILL.md) includes these checks and an outside review.

### Commit messages

For user-facing changes, use a prefix like `feat`, `fix`, `docs`, `improve`, or `perf` to help categorize release candidates. For internal changes, use a prefix like `refactor`, `internal`, `chore`, or `test`, or skip it if none fits. Use GitHub conventions to reference issues:

```text
fix: Remember floating windows across space changes

Fixes #12345.
```

Keep the body short: what was wrong and what the change does. Wrap at 72 characters and avoid exceeding 80 except for URLs or things that really don't fit. Defend the change only when it reverses an earlier decision, or when it's subtle enough that a reviewer would otherwise think it's wrong. Weighing alternatives, restating what the diff plainly shows, and noting the absence of tests are all noise.

### Pull requests

Call out non-obvious decisions and design implications in the PR description. For interactive or OS behavior changes, say what you verified in daily use. For user-facing changes that belong in the next release, include the [release blurb](CONTRIBUTING.md#release-notes) (skip it for fixes to unreleased features and minor polish on experimental features), and follow the [release-note guidelines](docs/release-notes.md) when writing or reviewing release notes.
