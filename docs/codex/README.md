# Codex playbook

Copy-paste prompts that hand the rest of the Reliability epic to Codex (GPT-6.3 Astra) in dependency-ordered waves, and the single self-contained HTML playbook that shows them: setup steps, gate checks, one prompt per story, one prompt per wave, the regression-guard catalog and the review protocol.

- `plan.json`: the goal, the defaults taken, the lanes, the waves with their gates, and every story with its owner (Codex, Claude or a decision), issue, branch, status and the files it owns. Edit this to move a story's status or open a gate.
- `house-rules.md`: the rules pasted at the top of every Codex prompt. `{{BASE}}`, `{{BRANCH}}` and `{{ISSUE}}` are filled per story. A story may set `"base"` in `plan.json` to target another branch (the legacy hotfix #426 does).
- `wave-runner.md`: the preamble of the "Copy whole wave" prompt, for running a wave's stories one after another in a single Codex task. `{{WAVE}}`, `{{COUNT}}` and `{{GATE_CHECKS}}` are filled per wave.
- `stories/*.md`: one self-contained prompt per Codex story, written only for waves marked `"prompts": true`. Later waves are mapped in `plan.json` and get prompts once the earlier waves land, so they match what merged.
- `build.py`: checks the plan and writes `handoff.html` (not committed). The page has no external fonts, scripts or images.

Regression guards: every story adds `docs/reliability/regression-guards/<issue>.json`; `python3 scripts/regression_guards.py --check` keeps the listed tests from being deleted or ignored.

```bash
python3 docs/codex/build.py            # check, then write docs/codex/handoff.html
python3 docs/codex/build.py --check    # check only
python3 docs/codex/build.py --prompt 405   # print one story's full prompt
```

The check fails when a written story has no prompt file or a branch that is not `codex/<issue>-<slug>`, when its prompt does not name its issue, or when two Codex stories in the same wave and on the same base own the same file or folder.

Status values: `waiting` (gate not open), `ready` (paste it), `pr-open`, `in-review`, `merged`, `planned` (Claude), `mapped` (prompt later), `decision` (needs the owner). A wave's `gate_state` is `waiting`, `open` or `decision`.

After each Codex PR: review it in place on its branch (no duplicate PRs), flag overlaps with files another story owns, fix gaps in one push, merge after green hosted checks and an independent review on the exact head, record the landing on #61, then set the story to `merged` here and rebuild. The next wave starts only when the owner confirms.
