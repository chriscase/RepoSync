import {execFileSync} from "node:child_process";
import {mkdtempSync, mkdirSync, rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {test, expect} from "@playwright/test";
import {Lab, type Pair, type Snap} from "../../playwright/runtime.ts";
import {runCase} from "../../playwright/handlers.ts";

// The handlers for ordinary SVN operations run here against a real `file://` SVN
// repository and a real bare Git repository, with every lab observer script executed
// as written. The daemon is replaced by a stand-in that copies one side's tree to
// the other, so this proves the fixtures and the observers: the svn commands are
// valid, the revisions are what the handler says they are, and the handler's
// comparisons read real bytes. It does not prove the product; the lab run does.
// The `fault` makes the stand-in misbehave, and the handler must then fail.

const pair: Pair = {id: "fixture", name: "fixture", svnUrl: "https://unused/svn/fixture", gitRepo: "lab/fixture"};

type Fault = "none" | "drop-svn-file" | "alter-git-bytes" | "no-outside-receipt" | "move-checkpoint-outside" | "ignore-externals"
  | "drop-git-change" | "strip-carriage-returns" | "keep-old-path" | "rewrite-git-history"
  | "snapshot-of-trunk" | "wrong-pin" | "import-refused" | "tag-pair-moves";

function standIn(fault: Fault) {
  const root = mkdtempSync(join(tmpdir(), "lab-ops-"));
  const svn = join(root, "svn"), bare = join(root, "bare"), work = join(root, "work");
  mkdirSync(work);
  const run = (tool: string, args: string[], cwd = root) => execFileSync(tool, args, {cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"],
    env: {...process.env, HOME: root, SVN_PASSWORD: "synthetic", GIT_USER: "fixture", GIT_TOKEN: "synthetic", LC_ALL: "C",
      GIT_AUTHOR_NAME: "Stand In", GIT_AUTHOR_EMAIL: "stand-in@lab.invalid", GIT_COMMITTER_NAME: "Stand In", GIT_COMMITTER_EMAIL: "stand-in@lab.invalid"}});
  const sh = (script: string) => run("sh", ["-c", `set -eu\n${script}`]);
  const trunk = `file://${svn}/trunk`;
  run("svnadmin", ["create", svn]);
  sh(`svn checkout -q file://${svn} seed-svn\nmkdir seed-svn/trunk seed-svn/branches seed-svn/tags\nprintf 'seed fixture\\n' > seed-svn/trunk/README.txt\nsvn add -q seed-svn/trunk seed-svn/branches seed-svn/tags\nsvn commit -q -m layout seed-svn\n`);
  run("git", ["init", "-q", "--bare", "--initial-branch=main", bare]);
  sh(`git clone -q ${bare} seed-git 2>/dev/null\ncd seed-git\nprintf 'seed fixture\\n' > README.txt\ngit add README.txt\ngit commit -q -m seed\ngit push -q origin main\n`);

  const head = () => run("svn", ["info", "--show-item", "revision", trunk]).trim();
  const lastChanged = () => run("svn", ["info", "--show-item", "last-changed-revision", trunk]).trim();
  const tip = () => run("git", ["rev-parse", "main"], bare).trim();
  let records = 1, watermark = head(), mapped = tip(), turn = 0;
  const audit: Array<{svn_rev: number; action: string; success: number; details: string}> = [];

  // SVN to Git: the stored form of the SVN tree becomes the next Git commit.
  const svnToGit = (): boolean => {
    const dir = join(root, `s2g-${turn += 1}`);
    const damage = fault === "drop-svn-file" ? "rm -f tree/after-*-svn.txt tree/srccopy/a.txt tree/moved/inner.txt tree/added.txt 2>/dev/null || true"
      : fault === "alter-git-bytes" ? "for f in tree/*.txt; do [ \"$f\" = tree/README.txt ] || printf 'x' >> \"$f\"; done"
      : fault === "strip-carriage-returns" ? "for f in tree/*.txt; do tr -d '\\r' < \"$f\" > \"$f.lf\"; mv \"$f.lf\" \"$f\"; done"
      : ":";
    const keep = fault === "keep-old-path" ? ":" : "git rm -r -q --ignore-unmatch .";
    const out = sh(`mkdir ${dir}\ncd ${dir}\nsvn export -q --ignore-externals --ignore-keywords --native-eol LF ${trunk} tree\n${damage}\n`
      + `git clone -q ${bare} clone\ncd clone\n${keep}\ncp -a ../tree/. .\ngit add -A\n`
      + (fault === "rewrite-git-history"
        ? "if git diff --cached --quiet; then echo SAME; else git commit -q --amend -m 'from svn'; git push -q -f origin main; echo CHANGED; fi\n"
        : "if git diff --cached --quiet; then echo SAME; else git commit -q -m 'from svn'; git push -q origin main; echo CHANGED; fi\n"));
    return out.includes("CHANGED");
  };
  // Git to SVN: the Git tree becomes the next SVN revision.
  const gitToSvn = (): void => {
    if (fault === "drop-git-change") return;
    const dir = join(root, `g2s-${turn += 1}`);
    sh(`svn checkout -q --ignore-externals ${trunk} ${dir}\ncd ${dir}\nfind . -mindepth 1 -maxdepth 1 ! -name .svn -exec rm -rf {} +\n`
      + `git --git-dir=${bare} --work-tree=. checkout -q -f main -- .\nsvn add -q --force .\n`
      + "svn status | awk '/^!/ {print $2}' | xargs -r svn rm -q\nsvn commit -q -m 'from git'\n");
  };
  // One daemon cycle over pending SVN revisions.
  const cycle = (): void => {
    const changed = lastChanged(), newest = head();
    if (Number(changed) > Number(watermark)) {
      const externals = sh(`svn propget -R svn:externals ${trunk}`).trim();
      if (externals && fault !== "ignore-externals") {
        if (!audit.some(row => row.action === "svn_to_git_externals_held")) {
          audit.push({svn_rev: Number(changed), action: "svn_to_git_externals_held", success: 0,
            details: `Stopped at r${changed}: svn_externals: SVN r${changed} sets svn:externals on '.'`});
        }
        return;
      }
      if (svnToGit()) { records += 1; mapped = tip(); }
      else if (!audit.some(row => row.svn_rev === Number(changed) && row.action === "svn_to_git_no_target")) {
        audit.push({svn_rev: Number(changed), action: "svn_to_git_no_target", success: 1, details: "No file-content delta under active SVN path"});
      }
      watermark = changed;
    }
    if (Number(newest) > Number(changed) && !audit.some(row => row.svn_rev === Number(newest))) {
      if (fault !== "no-outside-receipt") audit.push({svn_rev: Number(newest), action: "svn_to_git_no_target", success: 1, details: `No change under the pair's SVN path in r${newest}`});
      if (fault === "move-checkpoint-outside") watermark = newest;
    }
  };

  // A second registration: a snapshot import of another SVN path into its own bare repository.
  const mirror = {id: "", path: "", bare: join(root, "bare-tag"), pin: "", tip: ""};
  const snapshot = (source: string) => {
    const dir = join(root, `snap-${turn += 1}`);
    const damage = fault === "alter-git-bytes" ? "for f in tree/*.txt; do printf 'x' >> \"$f\"; done" : ":";
    sh(`mkdir ${dir}\ncd ${dir}\nsvn export -q --ignore-externals --ignore-keywords --native-eol LF ${source} tree\n${damage}\n`
      + `git clone -q ${mirror.bare} clone 2>/dev/null\ncd clone\ngit rm -r -q --ignore-unmatch . 2>/dev/null || true\ncp -a ../tree/. .\ngit add -A\ngit commit -q -m snapshot\ngit push -q origin HEAD:main\n`);
    mirror.tip = run("git", ["rev-parse", "main"], mirror.bare).trim();
  };
  const api = async (method: string, path: string, body?: any) => {
    const answer = (status: number, json: unknown) => ({status, json, text: JSON.stringify(json)});
    if (method === "POST" && path === "/api/repos") {
      expect(body).toMatchObject({svn_url: pair.svnUrl, git_repo: "lab/fixturetag", git_branch: "main", enabled: false});
      mirror.id = "fixturetag"; mirror.path = body.svn_branch;
      return answer(200, {id: mirror.id});
    }
    if (method === "POST" && path === `/api/repos/${mirror.id}/credentials`) return answer(200, {ok: true});
    if (method === "POST" && path === `/api/repos/${mirror.id}/import`) {
      if (fault === "import-refused") return answer(400, {error: "refused"});
      expect(body.import_mode).toBe("snapshot");
      const revision = String(body.svn_revision);
      snapshot(fault === "snapshot-of-trunk" ? `${trunk}@${head()}` : `file://${svn}/${mirror.path}@${revision}`);
      mirror.pin = fault === "wrong-pin" ? head() : revision;
      return answer(200, {ok: true, operation_id: "op-tag", import_mode: "snapshot", starting_revision: Number(revision)});
    }
    throw new Error(`unexpected API call ${method} ${path}`);
  };

  const real = <K extends keyof Lab>(name: K) => (...args: unknown[]) => (Lab.prototype[name] as (...a: unknown[]) => unknown).apply(fake, args);
  const fake: any = {
    createPair: async () => pair,
    observer: async (script: string) => sh(script.replaceAll("https://gitea:3000/lab/fixture.git", `file://${bare}`)
      .replaceAll("https://gitea:3000/lab/fixturetag.git", `file://${mirror.bare}`)
      .replaceAll(pair.svnUrl, `file://${svn}`).replaceAll("/work/", `${work}/`)),
    snap: async (p: Pair = pair): Promise<Snap> => p.id === mirror.id && mirror.id
      ? {svn: head(), git: mirror.tip, maps: "1", records: "1", watermark: mirror.pin, gitWatermark: mirror.tip, gitColumn: mirror.tip}
      : {svn: head(), git: tip(), maps: "1", records: String(records), watermark, gitWatermark: mapped, gitColumn: mapped},
    api, admin: async () => "token", svnPassword: "synthetic", gitToken: "synthetic", waitImport: async () => {},
    giteaApi: async (method: string, path: string, body: any) => {
      expect([method, path, body.name]).toEqual(["POST", "/api/v1/orgs/lab/repos", "fixturetag"]);
      run("git", ["init", "-q", "--bare", "--initial-branch=main", mirror.bare]);
      return {status: 201, json: {}};
    },
    gitBytesInHistory: real("gitBytesInHistory"),
    commitSvn: real("commitSvn"), commitGit: real("commitGit"),
    svnBytes: real("svnBytes"), svnBytesOrMissing: real("svnBytesOrMissing"), gitBytes: real("gitBytes"), gitBytesOrMissing: real("gitBytesOrMissing"),
    gitEntryMode: real("gitEntryMode"), svnProperty: real("svnProperty"), svnRevisionLog: real("svnRevisionLog"),
    svnTree: real("svnTree"), gitTree: real("gitTree"),
    syncSvnChange: async (p: Pair, script: string) => {
      await fake.commitSvn(p, script); cycle();
      if (fault === "tag-pair-moves" && mirror.tip) snapshot(trunk);
      return fake.snap();
    },
    syncGitChange: async (p: Pair, script: string) => {
      await fake.commitGit(p, script); gitToSvn();
      // The daemon's own revision is not carried back.
      if (fault !== "drop-git-change") { records += 1; mapped = tip(); watermark = lastChanged(); }
      return fake.snap();
    },
    triggerSvn: async () => cycle(), triggerGit: async () => 200,
    sqlRows: async (sql: string) => {
      if (sql.includes("FROM commit_map")) return mirror.tip && sql.includes(`repo_id='${mirror.id}'`) ? [{svn_rev: Number(mirror.pin), git_sha: mirror.tip}] : [];
      const revision = Number(sql.match(/svn_rev=([0-9]+)/)?.[1]), action = sql.match(/action='([a-z_]+)'/)?.[1], success = sql.match(/success=([01])/)?.[1];
      return audit.filter(row => row.svn_rev === revision && (!action || row.action === action) && (success === undefined || row.success === Number(success)));
    },
    assertSingleReceipt: async () => {},
    waitUntil: async (read: () => Promise<boolean>) => { for (let i = 0; i < 3; i += 1) { if (await read()) return; cycle(); } throw new Error("wait timed out"); },
    expectNoWrite: async (_p: Pair, action: () => Promise<void>) => { const before = await fake.snap(); await action(); expect(await fake.snap()).toEqual(before); },
    observation: () => {}, pass: (reason: string) => { fake.passed = reason; }, passed: "",
    gap: (message: string) => { throw new Error(message); },
  };
  return {fake, root, run, trunk};
}

const rows: Array<{id: string; contract: string; breaks: Fault[]}> = [
  {id: "SVN-COPY", contract: "SUPPORTED", breaks: ["drop-svn-file", "alter-git-bytes", "no-outside-receipt", "move-checkpoint-outside", "drop-git-change"]},
  {id: "SVN-MOVE", contract: "SUPPORTED", breaks: ["drop-svn-file", "alter-git-bytes", "keep-old-path", "drop-git-change"]},
  {id: "SVN-REPLACE", contract: "SUPPORTED", breaks: ["alter-git-bytes", "drop-git-change", "rewrite-git-history"]},
  {id: "SVN-TAG-COPY", contract: "SUPPORTED", breaks: ["snapshot-of-trunk", "wrong-pin", "import-refused", "tag-pair-moves", "alter-git-bytes",
    "no-outside-receipt", "move-checkpoint-outside", "drop-git-change"]},
  {id: "SVN-MERGE-NORMAL", contract: "SUPPORTED", breaks: ["drop-svn-file", "alter-git-bytes", "no-outside-receipt", "keep-old-path"]},
  {id: "SVN-MERGE-REVERSE", contract: "SUPPORTED", breaks: ["alter-git-bytes", "keep-old-path", "drop-git-change", "rewrite-git-history"]},
  {id: "SVN-MERGE-CHERRY", contract: "SUPPORTED", breaks: ["drop-svn-file", "alter-git-bytes", "keep-old-path"]},
  {id: "SVN-MERGEINFO-ONLY", contract: "SUPPORTED", breaks: ["no-outside-receipt", "alter-git-bytes", "drop-git-change"]},
  {id: "SVN-EXTERNALS", contract: "SAFE_REFUSAL_REQUIRED", breaks: ["ignore-externals", "alter-git-bytes", "drop-git-change"]},
  {id: "SVN-EMPTY-REV", contract: "SUPPORTED", breaks: ["no-outside-receipt", "move-checkpoint-outside", "alter-git-bytes"]},
  {id: "GIT-EOL", contract: "SUPPORTED", breaks: ["strip-carriage-returns", "drop-git-change"]},
];

for (const row of rows) {
  for (const fault of ["none", ...row.breaks] as Fault[]) {
    test(`${row.id} handler on real SVN and Git with a tree-copying stand-in: ${fault}`, async () => {
      test.setTimeout(180_000);
      const f = standIn(fault);
      const clock = Date.now; let time = 100_000;
      // The handler's quiet-interval polls end at once; nothing here waits on a daemon.
      Date.now = () => time += 13_000;
      try {
        const run = runCase(f.fake, {id: row.id, title: "fixture", suite: "full", contract: row.contract});
        if (fault === "none") {
          await run;
          expect(f.fake.passed).not.toBe("");
          // The stand-in left both sides equal, as a separate reading shows.
          expect(await Lab.prototype.gitTree.call(f.fake, pair)).toEqual(await Lab.prototype.svnTree.call(f.fake, pair));
          if (row.id === "SVN-TAG-COPY") {
            // The tag pair's Git tree is the tag as SVN holds it, which is no longer what trunk holds.
            const tag: Pair = {...pair, id: "fixturetag", gitRepo: "lab/fixturetag", svnBranch: "tags/1.0"};
            const tagTree = await Lab.prototype.svnTree.call(f.fake, tag);
            expect(Object.keys(tagTree).sort()).toEqual(["README.txt", "bin/run.sh", "release.txt"]);
            expect(await Lab.prototype.gitTree.call(f.fake, tag)).toEqual(tagTree);
            expect(tagTree).not.toEqual(await Lab.prototype.svnTree.call(f.fake, pair));
            expect(f.fake.passed).toContain("tags/1.0");
          }
        } else {
          await expect(run).rejects.toThrow();
          expect(f.fake.passed).toBe("");
        }
      } finally {
        Date.now = clock;
        rmSync(f.root, {recursive: true, force: true});
      }
    });
  }
}
