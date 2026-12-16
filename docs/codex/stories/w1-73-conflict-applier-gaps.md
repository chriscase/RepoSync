## The story: close the conflict applier's remaining test gaps (#73)

### Goal

The Team conflict applier (decisions on held same-file conflicts, applied to both sides) is built and off by default. Four paths still have no end-to-end proof. Add real-engine tests for them, fix any defect they find, and write a closeout that maps #73's acceptance list to evidence.

### Background

Design as built, all on the base branch: setting `sync.apply_conflict_decisions` (default off); decision records in `kv_state` under `conflict_apply:<repo>:<conflict>` with states requested, applying, applied, failed, unverified, superseded; verification at the start of a later cycle; `svn:keywords` and `svn:eol-style` files refused; a property-read error fails the cycle; an edit against a delete is decided with an absence proof read from SVN at the conflict's revision. The engine side is `crates/core/src/sync_engine/conflict_apply.rs`; the record and CLI are described in `docs/reliability/73-conflict-decision-record.md` ("Applying a decision" and "Not handled"); real-engine tests live in `crates/core/tests/rs73_overlap_conflict/decision_apply.rs`.

Gaps to cover, each end to end with real SVN and Git:

1. **Absence proof end to end:** an edit-against-delete decision whose proof of absence is checked through the whole apply, including the refusal when the file is not absent at the conflict revision.
2. **A hold resumed after authorisation:** a pair held on a conflict, a decision recorded, then the next cycle applies it and the pair resumes, with the pending work after it syncing once.
3. **A property-read error:** the cycle fails as designed, the record stays `requested` (or the documented state), nothing is written, and a later cycle with the error gone applies it.
4. **A real `failed` outcome:** a write that really did not land (use a debug-only per-engine fault hook in the existing style, not a global toggle) ends in `failed` with both sides unchanged or reconciled as documented, and no duplicate write on retry.

### Files

- **You own:** `crates/core/src/sync_engine/conflict_apply.rs`, `crates/core/tests/rs73_overlap_conflict.rs`, `crates/core/tests/rs73_overlap_conflict/`, `docs/reliability/73-conflict-decision-record.md`, `docs/conflict-resolution.md`.
- **Do not edit:** `crates/core/src/sync_engine.rs` (owned by #405 this wave; if a fault hook must be called from there, stop and say so in the draft PR), `crates/core/src/import.rs`, `crates/web/`, `crates/daemon/`, `tests/acceptance-lab/`.

### Contracts and references

- `docs/reliability/73-conflict-decision-record.md`: the contract the tests assert.
- Issue #73 body, section "RS-07 · Hold conflicts and apply exact authorized content durably": the acceptance list for the closeout.
- `crates/web/tests/conflict_decision_record_73.rs`: API-side tests already in place.

### Acceptance criteria

- One real-engine test per gap above, asserting SVN contents and log, Git refs and trees, the decision record's state transitions, and the pair state. No `#[ignore]`.
- Any defect found is fixed in `conflict_apply.rs` with its test; if a fix would need `sync_engine.rs`, the test is left failing in the draft PR and the PR says why.
- A closeout section added to `docs/reliability/73-conflict-decision-record.md`: each RS-07 checkbox from #73 with PASS (test name), or NOT HANDLED with a one-line reason (for example binary and property conflicts, real auto-merge).
- Every existing test still passes.

### Done checks

All house-rule checks pass locally (or are reported as not run). Use `Refs #73` (not Closes) unless every RS-07 item is PASS; the reviewer decides whether #73 closes.
