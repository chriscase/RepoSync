# Contributing to RepoSync

Thank you for your interest in contributing! This guide will help you get started.

## Development Setup

### Prerequisites

- Rust 1.75+ (`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`)
- Node.js 20+ (for the React frontend)
- Docker & Docker Compose (for the test environment)
- SVN client (`apt install subversion` or `brew install svn`)

### Building

```bash
git clone https://github.com/chriscase/RepoSync.git
cd RepoSync
cargo build
```

### Running Tests

Run the fast test tier locally before every push. It is formatting, lint, and the workspace tests. It does not start Docker, the E2E environment, or the acceptance lab.

```bash
make test-fast
```

That target runs `make lint` and then `make test`:

```bash
cargo clippy --workspace -- -D warnings
cargo fmt --check
cargo test --workspace
```

The full test environment is separate, and it is not part of the fast tier:

```bash
make test-env-up
make test-e2e
make test-env-down
```

### Frontend Development

```bash
cd web-ui
npm install
npm run dev    # Start Vite dev server with hot reload
```

## Project Structure

```
crates/
  core/       # Shared library — sync engine, SVN/Git clients, identity, conflicts, DB
  daemon/     # Daemon binary — entry point, scheduler, signals
  web/        # Web server — Axum, REST API, WebSocket
  cli/        # CLI tool — management commands
web-ui/       # React frontend — dashboard, conflict resolution, config
tests/        # E2E tests and Docker Compose environment
docs/         # Documentation
scripts/      # Install scripts, systemd unit
```

## Making Changes

1. **Fork** the repository
2. **Create a branch** from `main`: `git checkout -b feature/my-feature`
3. **Make your changes** with clear, focused commits
4. **Write tests** for new functionality
5. **Run the fast test tier before every push**: `make test-fast`
6. **Submit a pull request** whose body includes a `Local test receipt` block for the commit you are asking to merge:

```markdown
## Local test receipt

- Commit: <full sha you pushed>
- Fast tier: pass
- Command: make test-fast
```

A pull request that omits that heading gets a non-blocking warning. The check stays green so a missing receipt does not fail CI. Put the receipt in before asking for review.

The acceptance lab does not run on a draft, and it does not run on an ordinary pull request. It runs when the pull request is ready and labeled `ready-for-merge` or `run-heavy`, and it runs on the default branch. The lab's head gate has to succeed on the current head before merge when that commit contains the lab.

## Code Style

- Follow standard Rust conventions (`cargo fmt`)
- Use `tracing` for logging (not `println!`)
- Use `thiserror` for error types
- Add doc comments to public APIs
- Keep functions focused and small

## Commit Messages

Follow conventional commits:
- `feat: add branch sync support`
- `fix: handle unicode filenames in SVN diff`
- `test: add E2E test for concurrent commits`
- `docs: update deployment guide`

## Reporting Issues

Use the GitHub issue templates:
- **Bug report**: Include steps to reproduce, expected vs actual behavior, logs
- **Feature request**: Describe the use case and proposed solution

## License

By contributing, you agree that your contributions will be licensed under the MIT License.
