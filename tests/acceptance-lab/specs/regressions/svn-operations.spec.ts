import {execFileSync} from "node:child_process";
import {mkdtempSync, mkdirSync, rmSync, symlinkSync, writeFileSync, chmodSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {test, expect} from "@playwright/test";
import {Lab, parseTree, type Pair, type Snap} from "../../playwright/runtime.ts";
import {requireKeepsSyncing, requireOutsideRevisionPassed, requireSidesEqual, runCase} from "../../playwright/handlers.ts";
import catalog from "../../catalog/operations.json" with {type: "json"};

// The rows for ordinary SVN operations pass only when the whole tree was compared on
// both sides, or the exact named hold was observed. These fakes break one fact at a time.

const initial: Snap = {svn: "1", git: "a".repeat(40), maps: "1", records: "1", watermark: "1", gitWatermark: "a".repeat(40), gitColumn: "a".repeat(40)};
const pair: Pair = {id: "fixture", name: "fixture", svnUrl: "https://unused/svn/fixture", gitRepo: "lab/fixture"};
const digest = (text: string) => text.charCodeAt(0).toString(16).padStart(2, "0").repeat(32);
const file = (text: string, mode = "100644") => `${mode} ${digest(text)}`;

test("tree observations are parsed strictly", () => {
  expect(parseTree(`100644 ${"a".repeat(64)} dir/a b.txt\n120000 ${"b".repeat(64)} link\n`)).toEqual({
    "dir/a b.txt": `100644 ${"a".repeat(64)}`, link: `120000 ${"b".repeat(64)}`,
  });
  expect(parseTree("")).toEqual({});
  for (const bad of [`100644 ${"a".repeat(63)} x\n`, `040000 ${"a".repeat(64)} x\n`, `160000 ${"a".repeat(64)} sub\n`, "garbage\n",
    `100644 ${"a".repeat(64)} x\n100644 ${"a".repeat(64)} x\n`]) expect(() => parseTree(bad)).toThrow();
});

test("real tree observers read both sides in the same form: bytes, executable bit, links, stored keywords", async () => {
  const root = mkdtempSync(join(tmpdir(), "lab-tree-"));
  try {
    const svn = join(root, "svn"), bare = join(root, "bare"), source = join(root, "source"), work = join(root, "svn-source");
    mkdirSync(join(root, "work"));
    const command = (tool: string, args: string[], cwd = root) => execFileSync(tool, args, {cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"]});
    command("svnadmin", ["create", svn]);
    command("svn", ["mkdir", `file://${svn}/trunk`, "-m", "trunk"]);
    command("git", ["init", "--bare", "--initial-branch=main", bare]);
    command("git", ["clone", bare, source]);
    command("git", ["config", "user.email", "fixture@lab.invalid"], source);
    command("git", ["config", "user.name", "Fixture"], source);
    command("svn", ["checkout", `file://${svn}/trunk`, work]);
    const write = (dir: string) => {
      mkdirSync(join(dir, "sub dir"), {recursive: true});
      writeFileSync(join(dir, "crlf.txt"), "one\r\ntwo\r\n");
      writeFileSync(join(dir, "sub dir", "bin.dat"), Buffer.from([0, 1, 2, 255, 13, 10]));
      writeFileSync(join(dir, "keyword.txt"), "$Id$\nbody\n");
      writeFileSync(join(dir, "run.sh"), "#!/bin/sh\n"); chmodSync(join(dir, "run.sh"), 0o755);
      symlinkSync("crlf.txt", join(dir, "link"));
    };
    write(work);
    command("svn", ["add", "--force", "."], work);
    command("svn", ["propset", "svn:keywords", "Id", "keyword.txt"], work);
    command("svn", ["commit", "-m", "tree"], work);
    write(source);
    command("git", ["add", "."], source); command("git", ["commit", "-m", "tree"], source); command("git", ["push", "origin", "main"], source);
    const pair: Pair = {id: "fixture", name: "fixture", gitRepo: "lab/fixture", svnUrl: `file://${svn}`};
    const fake = {observer: async (script: string) => command("sh", ["-c",
      `export HOME='${root}' SVN_PASSWORD=synthetic GIT_USER=fixture GIT_TOKEN=synthetic\n${script}`
        .replaceAll("https://gitea:3000/lab/fixture.git", `file://${bare}`).replaceAll("/work/", `${root}/work/`)], root)} as unknown as Lab;
    const svnSide = await Lab.prototype.svnTree.call(fake, pair);
    expect(Object.keys(svnSide).sort()).toEqual(["crlf.txt", "keyword.txt", "link", "run.sh", "sub dir/bin.dat"]);
    expect(svnSide["run.sh"]).toMatch(/^100755 /);
    expect(svnSide.link).toMatch(/^120000 /);
    expect(svnSide["crlf.txt"]).toMatch(/^100644 /);
    expect(await Lab.prototype.gitTree.call(fake, pair)).toEqual(svnSide);
    await requireSidesEqual({svnTree: () => Lab.prototype.svnTree.call(fake, pair), gitTree: () => Lab.prototype.gitTree.call(fake, pair)} as unknown as Lab, pair, "real observers");

    // One byte, the executable bit and a link target each show as a difference.
    writeFileSync(join(source, "crlf.txt"), "one\ntwo\r\n"); chmodSync(join(source, "run.sh"), 0o644);
    rmSync(join(source, "link")); symlinkSync("run.sh", join(source, "link"));
    command("git", ["add", "."], source); command("git", ["commit", "-m", "differ"], source); command("git", ["push", "origin", "main"], source);
    const gitSide = await Lab.prototype.gitTree.call(fake, pair);
    for (const path of ["crlf.txt", "run.sh", "link"]) expect(gitSide[path], path).not.toBe(svnSide[path]);
    for (const path of ["keyword.txt", "sub dir/bin.dat"]) expect(gitSide[path], path).toBe(svnSide[path]);
  } finally {rmSync(root, {recursive: true, force: true});}
});

for (const fault of ["none", "bytes", "mode", "link-as-file", "only-svn", "only-git", "empty"]) {
  test(`both-sides equality compares every path, its bytes and its type: ${fault}`, async () => {
    const svn: Record<string, string> = fault === "empty" ? {} : {"a.txt": file("a"), "run.sh": file("r", "100755"), link: file("l", "120000")};
    const git: Record<string, string> = {...svn};
    if (fault === "bytes") git["a.txt"] = file("b");
    if (fault === "mode") git["run.sh"] = file("r");
    if (fault === "link-as-file") git.link = file("l");
    if (fault === "only-svn") delete git["a.txt"];
    if (fault === "only-git") git["extra.txt"] = file("e");
    const fake: any = {svnTree: async () => svn, gitTree: async () => git};
    const run = requireSidesEqual(fake, pair, "fixture");
    if (fault === "none") await run;
    else await expect(run).rejects.toThrow(fault === "empty" ? "both sides are empty" : "SVN and Git differ");
  });
}

// A fake pair whose two sides are one map each. An SVN change reaches Git and a Git
// change reaches SVN unless the fault says otherwise.
function world(fault: string) {
  let state = {...initial}, revision = 1, commits = 0;
  const svn: Record<string, string> = {"README.txt": "readme\n"}, git: Record<string, string> = {"README.txt": "readme\n"};
  const audit: Array<Record<string, unknown>> = [];
  const tree = (side: Record<string, string>) => Object.fromEntries(Object.entries(side).map(([path, text]) => [path, file(text)]));
  const next = () => String(++revision);
  const advanceGit = () => { commits += 1; state = {...state, git: commits.toString(16).padStart(40, "0"), gitWatermark: commits.toString(16).padStart(40, "0"), gitColumn: commits.toString(16).padStart(40, "0"), records: String(Number(state.records) + 1)}; };
  const fake: any = {
    audit, svn, git,
    createPair: async () => pair, snap: async () => ({...state}),
    syncSvnChange: async (_p: Pair, script: string) => {
      const added = script.match(/> ([a-z0-9.-]+)\n/)?.[1] || "changed.txt";
      const text = script.match(/printf '([^']*)'/)?.[1].replaceAll("\\n", "\n") || "";
      svn[added] = text;
      if (!(fault === "svn-change-lost" && added.startsWith("after-"))) git[added] = text;
      state = {...state, svn: next(), watermark: String(revision)}; advanceGit();
      return {...state};
    },
    syncGitChange: async (_p: Pair, script: string) => {
      const added = script.match(/> ([a-z0-9.-]+)\n/)?.[1] || "changed.txt";
      const text = script.match(/printf '([^']*)'/)?.[1].replaceAll("\\n", "\n") || "";
      git[added] = text; svn[added] = fault === "git-change-differs" ? text + "x" : text;
      state = {...state, svn: next(), watermark: String(revision)}; advanceGit();
      return {...state};
    },
    svnTree: async () => tree(svn), gitTree: async () => tree(git),
    svnBytes: async (_p: Pair, path: string) => svn[path], gitBytes: async (_p: Pair, path: string) => git[path],
    gitBytesOrMissing: async (_p: Pair, path: string) => git[path] ?? null,
    svnRevisionLog: async () => fault === "inside-path" ? "<path>/trunk/x.txt</path>" : '<path copyfrom-path="/trunk">/tags/v1</path>',
    triggerSvn: async (requested: string) => {
      if (fault === "echo") return;
      for (const row of audit) if (row.pending && String(row.svn_rev) === requested) { row.pending = false; if (fault === "checkpoint-moved") state.watermark = requested; }
    },
    triggerGit: async () => 200,
    sqlRows: async (sql: string) => audit.filter(row => !row.pending && sql.includes(`svn_rev=${row.svn_rev}`) && sql.includes(`action='${row.action}'`)),
    expectNoWrite: async (_p: Pair, action: () => Promise<void>) => { const before = {...state}; await action(); expect(state).toEqual(before); },
    waitUntil: async (read: () => Promise<boolean>) => { for (let i = 0; i < 3; i += 1) if (await read()) return; throw new Error("wait timed out"); },
    observer: async () => {
      state = {...state, svn: next()};
      if (fault !== "no-receipt") audit.push({svn_rev: revision, action: "svn_to_git_no_target", details: "no change", pending: true});
      if (fault === "two-receipts") audit.push({svn_rev: revision, action: "svn_to_git_no_target", details: "no change", pending: true});
      if (fault === "tag-in-git") git["tags/v1/release.txt"] = "release\n";
      return `Committing transaction...\nCommitted revision ${revision}.\n`;
    },
    observation: () => {},
  };
  return fake;
}

for (const fault of ["none", "svn-change-lost", "git-change-differs"]) {
  test(`the pair must keep syncing in both directions afterwards: ${fault}`, async () => {
    const run = requireKeepsSyncing(world(fault), pair, "fixture");
    if (fault === "none") await run; else await expect(run).rejects.toThrow();
  });
}

for (const fault of ["none", "no-receipt", "two-receipts", "checkpoint-moved", "inside-path"]) {
  test(`an outside-path revision needs exactly one no-target audit row and unchanged checkpoints: ${fault}`, async () => {
    const fake = world(fault);
    await fake.observer();
    const run = requireOutsideRevisionPassed(fake, pair, "2");
    if (fault === "none") await run; else await expect(run).rejects.toThrow();
  });
}

for (const fault of ["none", "no-receipt", "two-receipts", "checkpoint-moved", "tag-in-git", "svn-change-lost", "git-change-differs"]) {
  test(`actual tag-copy handler passes only on the audit row and equal sides: ${fault}`, async () => {
    let passed = "";
    const fake = world(fault);
    fake.pass = (reason: string) => { passed = reason; };
    const run = runCase(fake, {id: "SVN-TAG-COPY", title: "fixture", suite: "full", contract: "SUPPORTED"});
    if (fault === "none") { await run; expect(passed).toContain("svn_to_git_no_target"); }
    else { await expect(run).rejects.toThrow(); expect(passed).toBe(""); }
  });
}

for (const fault of ["none", "no-hold", "other-hold", "wrote-git", "moved-checkpoint", "never-released", "file-lost"]) {
  test(`actual externals handler passes only on the named hold and a clean release: ${fault}`, async () => {
    let passed = "";
    const fake = world(fault === "file-lost" ? "none" : fault);
    const holds: Array<Record<string, unknown>> = [];
    let held = "";
    fake.pass = (reason: string) => { passed = reason; };
    fake.commitSvn = async (_p: Pair, script: string) => {
      const before = await fake.snap();
      const revision = String(Number(before.svn) + 1);
      await fake.syncSvnChange(pair, "printf '' > ignored.txt\n");
      delete fake.svn["ignored.txt"]; delete fake.git["ignored.txt"];
      if (script.includes("propset svn:externals")) {
        held = revision;
        fake.svn["beside.txt"] = "with the external\n";
        if (fault === "wrote-git") fake.git["beside.txt"] = "with the external\n";
        // The held revision writes nothing: restore every checkpoint but the SVN head.
        Object.assign(fake, {snap: async () => ({...before, svn: revision, watermark: fault === "moved-checkpoint" ? revision : before.watermark})});
        if (fault !== "no-hold") holds.push({details: fault === "other-hold" ? `Stopped at r${revision}: something else` : `Stopped at r${revision}: svn_externals: SVN r${revision} sets svn:externals on '.'`});
      } else {
        if (fault !== "file-lost") fake.git["beside.txt"] = "with the external\n";
        const released = {...before, svn: revision, watermark: fault === "never-released" ? before.watermark : revision};
        let state = released;
        Object.assign(fake, {
          snap: async () => ({...state}),
          syncSvnChange: async (_q: Pair, text: string) => { const name = text.match(/> ([a-z0-9.-]+)\n/)![1]; const body = text.match(/printf '([^']*)'/)![1].replaceAll("\\n", "\n"); fake.svn[name] = body; fake.git[name] = body; state = {...state, svn: String(Number(state.svn) + 1)}; return {...state}; },
          syncGitChange: async (_q: Pair, text: string) => { const name = text.match(/> ([a-z0-9.-]+)\n/)![1]; const body = text.match(/printf '([^']*)'/)![1].replaceAll("\\n", "\n"); fake.svn[name] = body; fake.git[name] = body; state = {...state, svn: String(Number(state.svn) + 1)}; return {...state}; },
          expectNoWrite: async (_q: Pair, action: () => Promise<void>) => { const now = {...state}; await action(); expect(state).toEqual(now); },
        });
      }
      return revision;
    };
    fake.triggerSvn = async () => {};
    fake.sqlRows = async (sql: string) => sql.includes("svn_to_git_externals_held") && sql.includes(`svn_rev=${held}`) ? holds : [];
    const run = runCase(fake, {id: "SVN-EXTERNALS", title: "fixture", suite: "full", contract: "SAFE_REFUSAL_REQUIRED"});
    if (fault === "none") { await run; expect(passed).toContain("svn_externals"); }
    else { await expect(run).rejects.toThrow(); expect(passed).toBe(""); }
  });
}

test("the catalog states the decided contract of every ordinary SVN operation row", () => {
  const rows = new Map((catalog as {operations: Array<{id: string; contract: string; supports_workflow: boolean}>}).operations.map(row => [row.id, row]));
  for (const id of ["SVN-COPY", "SVN-MOVE", "SVN-REPLACE", "SVN-TAG-COPY", "SVN-MERGE-NORMAL", "SVN-MERGE-REVERSE", "SVN-MERGE-CHERRY",
    "SVN-MERGEINFO-ONLY", "SVN-EMPTY-REV", "GIT-EOL"]) {
    expect(rows.get(id), id).toMatchObject({contract: "SUPPORTED", supports_workflow: true});
  }
  // Externals do not cross: the row proves the named hold and its release, not a sync of external content.
  expect(rows.get("SVN-EXTERNALS")).toMatchObject({contract: "SAFE_REFUSAL_REQUIRED", supports_workflow: false});
});
