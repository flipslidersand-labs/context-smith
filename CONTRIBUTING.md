# Contributing

Thank you for your interest in contributing!

## Getting Started

1. Fork the repository and clone locally
2. Create a feature branch: `git checkout -b feat/your-feature`
3. Make your changes with tests
4. Commit using [Conventional Commits](https://www.conventionalcommits.org/): `feat:`, `fix:`, `docs:`, `chore:`
5. Open a Pull Request with a clear description of *why* the change is needed

## Development Setup

Rust 1.89 or later (`rust-version` in `Cargo.toml`) and a C compiler. Installation and usage are described in [README.md](README.md).

Run these before opening a pull request:

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI ([ci.yml](.github/workflows/ci.yml)) builds with `RUSTFLAGS="-D warnings"` and also runs:

```bash
cargo clippy --workspace --all-targets --features remote-embed
cargo test --workspace --features remote-embed
cargo test --all --no-default-features        # needs libsqlite3-dev and pkg-config
cargo build --no-default-features
cargo build --release
CONTEXTSMITH_BIN="$PWD/target/release/contextsmith" bash adapters/claude-code/test.sh
cargo package --locked
python3 -I -m unittest discover -s bench -p 'test_*.py'
```

## Pull Request Guidelines

- Keep PRs focused — one change per PR
- Include tests for new behaviour
- All CI checks must pass before merge
- Maintainer reviews within 7 days of opening

## Issue Reports

Please include:
- Steps to reproduce
- Expected vs actual behaviour
- Version / environment details

## Code of Conduct

Be respectful and constructive. We welcome contributors of all experience levels.
