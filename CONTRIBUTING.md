# Contributing

## Setup

You need a Rust toolchain (1.89 or newer). To run the tests that call a real agent, you also
need the `claude` CLI (or `kiro`) installed and logged in.

```bash
cargo build                 # debug build: target/debug/aptitude
cargo build --release       # release build: target/release/aptitude
cargo run -- lint           # run the CLI from source
cargo test                  # unit, golden and example-loading tests
cargo test test_name        # one test
```

Features (both on by default): `yaml` (the YAML test format) and `kiro` (the Kiro adapter).
`cargo build --no-default-features --features yaml` builds without Kiro.

[CLAUDE.md](CLAUDE.md) has the module map and the conventions the code follows. It is written
for Claude Code, but it is the most complete architecture overview for people too.

## Tests

- `cargo test` never calls an agent. Tests that do are marked `#[ignore]`; run them with
  `cargo test -- --ignored` when `claude` (or `kiro`) is installed and logged in. They spend
  tokens.
- Property tests use `proptest`; regressions live in `proptest-regressions/`.
- `cargo test` checks that every example under [`examples/`](examples/README.md) loads and
  that its fixture and `context:` paths exist. It does not run them. To run one for real:
  `aptitude run examples/pnpm/test.aptitude.yaml`, or `scripts/ab.sh <test> [N]` for both arms.
- One test reads the docs: the `--stats` label table in
  [docs/reference/yaml-api.md](docs/reference/yaml-api.md) must list every label with its
  meaning. When you add a test-file key, a test reminds you to update that reference too.

## Docs

- User docs: [README.md](README.md), [GUIDE.md](GUIDE.md), [FAQ.md](FAQ.md) and
  [docs/reference/](docs/reference/).
- Design notes, old plans and brainstorms live in [docs/internal/](docs/internal/), for
  example the [steering lint design](docs/internal/design/steering-lint.md). They are history,
  not the current behavior; the reference docs and the code win.
- User-visible changes go in [CHANGELOG.md](CHANGELOG.md) under `## Unreleased`.

## Release process

### One-time setup

1. Create a [crates.io API token](https://crates.io/settings/tokens) and add it as
   `CARGO_REGISTRY_TOKEN` in GitHub secrets.
2. Create a GitHub PAT with `repo` permissions and add it as `HOMEBREW_TAP_TOKEN`.
3. Create the Homebrew tap: `gh repo create tatimblin/homebrew-aptitude --public`.

### Creating a release

```bash
./release.sh patch  # 0.1.0 -> 0.1.1
./release.sh minor  # 0.1.0 -> 0.2.0
./release.sh major  # 0.1.0 -> 1.0.0
./release.sh 1.2.3  # an exact version
```

`release.sh` bumps the version in `Cargo.toml` and `aptitude.rb`, commits, and pushes a
`v<version>` tag. The tag starts the Release workflow, which builds binaries, creates a GitHub
release, publishes to crates.io, and updates the Homebrew formula.
