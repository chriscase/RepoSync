## The story: restart after `docker kill` with a fixed machine id, and release a stale writer lease safely (#418)

### Read this first: this is safety-critical code

`crates/core/src/writer_fence.rs` is the single-writer fence: it makes sure only one process writes a pair's database, SVN and Git at a time. A mistake here lets two writers run and corrupt a pair. Work slowly, keep every existing check, and prefer refusing to guessing. Read the whole file, its tests, `crates/core/tests/db_concurrent_writers.rs`, and #402 (the restart fix about PID reuse) before you change anything. If the safe design needs more than this story says, stop and publish the draft with your analysis.

### Background

Found while fixing restart (#402):

1. An image whose `/etc/machine-id` is fixed in the image (`Dockerfile.reliability`) cannot restart after `docker kill`: the next start fails with `native lease acquisition identity changed or became unknown` (two places in `writer_fence.rs`). After `docker kill` the old process is certainly gone, but the recorded native owner identity no longer matches anything the new process can prove.
2. No supported command clears a stuck writer lease; the only way is editing the database.

### Goal

1. After the container is killed and restarted, the daemon starts and takes the lease **only when it can prove the recorded holder is gone** (for example the recorded boot or container identity differs from the current one and the recorded PID is not a live process with the recorded start time in this namespace). If it cannot prove that, it refuses as today, with a message that names the operator command below.
2. A supported operator command, `reposync writer-lease release` (CLI) with a preview mode, that:
   - shows the recorded holder (host, PID, start time, epoch, native identity) and whether it can prove the holder is gone;
   - releases only when the holder is proven gone, **or** when the operator passes an explicit `--holder-is-stopped <epoch>` naming the exact epoch shown, after which it records who released which epoch in the audit log;
   - never releases a lease whose holder is the current process or a live process it can see;
   - bumps the epoch so a late write from the old holder is fenced off (`require_current` must refuse it).

### Files

- **You own:** `crates/core/src/writer_fence.rs`, new CLI file `crates/cli/src/writer_lease.rs`, `crates/cli/src/main.rs` (its registration; #411 adds its own subcommand there too: a `mod` line, an enum variant and a match arm), new test file `crates/core/tests/writer_lease_418.rs`, new `docs/writer-lease.md` ("Writer lease is stuck": what the refusal means, how to preview and release), `Dockerfile.reliability` only if a comment is needed.
- **Call-site change allowed:** one link line to `docs/writer-lease.md` in `docs/troubleshooting.md` (owned by #412 in this wave). Name it.
- **Do not edit:** every other file under `crates/core/src/` (except one-line call sites you name), `crates/daemon/` (except a refusal message that points to the command; name it), `.github/`, `scripts/`, the schema.

### Acceptance criteria

- A real process holds the lease and is killed with SIGKILL; a new process in a fresh "boot" (simulate with the existing identity seams, not a real reboot) takes the lease and the old epoch is fenced: a write carrying the old epoch is refused by `require_current`.
- With the old holder still alive, both the automatic path and `writer-lease release` without the flag refuse; with `--holder-is-stopped` naming a wrong epoch they refuse; with the right epoch they release, bump the epoch and write an audit row.
- The current process's own lease is never released.
- Preview writes nothing.
- Every test in `writer_fence.rs`, `db_concurrent_writers.rs` and the #402 restart tests still passes unchanged.
- If you can run Docker: build `Dockerfile.reliability`, start it, `docker kill`, start again; it comes back. If you cannot, say so; the reviewer will run it.

### Regression guards

`docs/reliability/regression-guards/418.json` lists the kill-and-restart test, the alive-holder refusal, the explicit-release test and the old-epoch fencing test.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #418`.
