# RepoSync wave {{WAVE}}: run these stories one after another

You are working in Codex on the GitHub repository `chriscase/RepoSync`. This message holds **{{COUNT}} complete story prompts** for wave {{WAVE}} of the RepoSync Reliability playbook, each with the same house rules. Treat each story as its own job:

1. **Check the gate first.** Run the commands below. If any result differs from what is expected, stop, change nothing, and report what you saw.

```bash
{{GATE_CHECKS}}
```

2. **One story at a time, in the order given.** For each story: start from a clean checkout of a fresh `origin/<base>` (the story names its base), create its branch, build it, run every house-rule check, open its draft PR, and only then start the next story. Never carry uncommitted changes, commits or branches from one story into the next, and never open one PR for two stories.
3. **Stop rules apply per story.** If a story hits a stop rule (a test you cannot pass without weakening it, a file it may not edit, an unplanned migration, a conflict between the prompt and the code), publish that story's draft PR with the reason and go on to the next story.
4. **Never** merge a PR, push to a base branch, create tags or releases, change `.github/workflows/*`, or contact any real server.
5. **At the end**, reply with one table: story, PR link, head SHA, checks passed, checks not run and why, stop rule hit (if any), "Found, not fixed" items.

The story prompts follow, separated by lines of `=====`.
