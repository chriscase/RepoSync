// GIT-TAG-LIFECYCLE (#416): the handler passes only when tags stay out of SVN
// by default and, with tag sync on, become, move and leave SVN as copies of
// trunk at the mapped revision without touching hand-made tags or holding
// commits. Each fault is one way a bridge could seem to do that and not.
import {test, expect} from "@playwright/test";
import {runCase} from "../../playwright/handlers.ts";
import {copyOrigin, type CopyOrigin, type Pair, type Snap} from "../../playwright/runtime.ts";
import catalog from "../../catalog/operations.json" with {type: "json"};

const pair: Pair = {id: "tagfixture", name: "tagfixture", svnUrl: "https://unused/svn/tagfixture", gitRepo: "lab/tagfixture"};
const commitSha = (n: number): string => n.toString(16).padStart(8, "0").repeat(5);

const refusals: Record<string, RegExp | null> = {
  "none": null,
  "on-by-default": /tag sync is on for a pair nobody turned it on for/,
  "default-writes": /toEqual/,
  "wrong-revision": /timed out/,
  "move-two-revisions": /was not replaced in one revision/,
  "delete-ignored": /timed out/,
  "collision-overwritten": /hand-made tags\/collide was changed/,
  "handmade-touched": /hand-made tags\/handmade was changed/,
  "held-blocks-commits": /git checkpoint not observed/,
};

type Node = {revision: number; action: string; from: string | null; fromRev: number | null; ours: boolean};

function model(fault: string) {
  let svnRev = 1, records = 1, on = fault === "on-by-default";
  const commits = [commitSha(1)];
  const mapped = new Map<string, number>([[commitSha(1), 1]]);
  const gitTags = new Map<string, string>();
  const svn = new Map<string, Node>();
  const rows = new Map<string, {state: string; reason: string | null}>();
  const tip = () => commits[commits.length - 1];
  const snap = (): Snap => ({svn: String(svnRev), git: tip(), maps: "1", records: String(records), watermark: "1", gitWatermark: tip(), gitColumn: tip()});
  const copy = (path: string, from: number, action: string) => {
    svn.set(path, {revision: ++svnRev, action, from: "/trunk", fromRev: from, ours: true});
  };
  // What a bridge does with the tags at one cycle.
  const cycle = () => {
    if (!on) {
      if (fault === "default-writes" && gitTags.has("labtag") && !svn.has("tags/labtag")) copy("tags/labtag", 1, "A");
      return;
    }
    for (const [name, sha] of gitTags) {
      const path = `tags/${name}`;
      const node = svn.get(path);
      if (node && !node.ours) {
        // A bridge that writes over the hand-made copy and still reports a hold.
        if (fault === "collision-overwritten" && rows.get(name)?.state !== "held") svn.set(path, {...node, revision: ++svnRev});
        rows.set(name, {state: "held", reason: "tag_exists_in_svn"});
        continue;
      }
      const from = mapped.get(sha)! - (fault === "wrong-revision" ? 1 : 0);
      if (!node) copy(path, from, "A");
      else if (node.fromRev !== from) {
        if (fault === "move-two-revisions") {
          svnRev++;
          copy(path, from, "A");
        } else copy(path, from, "R");
      }
      rows.set(name, {state: "created", reason: null});
    }
    for (const [path, node] of [...svn]) {
      const name = path.slice("tags/".length);
      if (node.ours && !gitTags.has(name) && fault !== "delete-ignored") {
        svn.delete(path);
        svnRev++;
        rows.delete(name);
      }
    }
    if (fault === "handmade-touched" && svn.has("tags/handmade")) {
      svn.set("tags/handmade", {...svn.get("tags/handmade")!, revision: ++svnRev});
    }
  };
  const held = () => [...rows.values()].some(row => row.state === "held");
  const view = () => ({
    sync_tags: on, svn_tags_path: null, effective_svn_tags_path: "tags",
    held_count: [...rows.values()].filter(row => row.state === "held").length,
    tags: [...rows].map(([name, row]) => ({name, ...row, svn_path: svn.get(`tags/${name}`)?.ours ? `tags/${name}` : null, svn_revision_created: null})),
  });
  const observed: Array<{name: string; data: unknown}> = [];
  const queries: string[] = [];
  let passed = "";
  const fake: any = {
    admin: async () => "token",
    api: async (method: string, path: string, body?: {sync_tags: boolean}) => {
      expect(path).toBe(`/api/repos/${pair.id}/tags`);
      if (method === "PUT") on = body!.sync_tags;
      return {status: 200, json: view(), text: ""};
    },
    snap: async () => snap(),
    triggerGit: async () => {cycle(); return 200;},
    commitGit: async (_pair: Pair, script: string) => {
      const created = script.match(/^git tag -f (?:-a )?(\w+)/);
      if (created) gitTags.set(created[1], tip());
      const deleted = script.match(/push origin :refs\/tags\/(\w+)/);
      if (deleted) gitTags.delete(deleted[1]);
      return tip();
    },
    expectNoWrite: async (_pair: Pair, action: () => Promise<void>) => {
      const before = snap();
      await action();
      expect(snap()).toEqual(before);
    },
    syncGitChange: async () => {
      if (fault === "held-blocks-commits" && held()) throw new Error("git checkpoint not observed");
      commits.push(commitSha(commits.length + 1));
      mapped.set(tip(), ++svnRev);
      records++;
      cycle();
      if (fault === "held-blocks-commits" && held()) {
        commits.pop();
        throw new Error("git checkpoint not observed");
      }
      return snap();
    },
    svnCopyByHand: async (_pair: Pair, _from: string, to: string) => {
      if (!svn.has(to)) svn.set(to, {revision: ++svnRev, action: "A", from: "/trunk", fromRev: svnRev - 1, ours: false});
    },
    svnCopyOrigin: async (_pair: Pair, path: string): Promise<CopyOrigin | null> => {
      const node = svn.get(path);
      return node ? {revision: String(node.revision), action: node.action, from: node.from, fromRev: node.fromRev === null ? null : String(node.fromRev)} : null;
    },
    svnLastChanged: async (_pair: Pair, path: string) => {
      const node = svn.get(path);
      return node ? String(node.revision) : null;
    },
    mappedSvnRevision: async (_pair: Pair, sha: string) => {
      const rev = mapped.get(sha);
      return rev === undefined ? null : String(rev);
    },
    waitUntil: async (read: () => Promise<boolean>) => {
      for (let i = 0; i < 3; i++) {
        if (await read()) return;
        cycle();
      }
      throw new Error("timed out");
    },
    sqlRows: async (sql: string) => {queries.push(sql); return [];},
    createPair: async () => pair,
    observation: (name: string, data: unknown) => {observed.push({name, data});},
    pass: (reason: string) => {passed = reason;},
    gap: () => {throw new Error("the tag row must not end in a gap");},
    mark: () => {throw new Error("the tag row must pass or fail");},
  };
  return {fake, observed, passed: () => passed, on: () => on, svn, gitTags, queries};
}

for (const fault of Object.keys(refusals)) {
  test(`a Git tag reaches SVN only with tag sync on, as a copy at the mapped revision, never over a hand-made tag: ${fault}`, async () => {
    const lab = model(fault);
    const run = runCase(lab.fake, {id: "GIT-TAG-LIFECYCLE", title: "fixture", suite: "full", contract: "SUPPORTED"});
    const refusal = refusals[fault];
    if (refusal === null) {
      await run;
      expect(lab.passed()).toContain("tags/labtag was copied from /trunk@1");
      expect(lab.observed.map(item => item.name)).toEqual(["git-tag-lifecycle"]);
      expect(lab.on()).toBe(false);
      expect(lab.svn.has("tags/labtag")).toBe(false);
      expect(lab.svn.get("tags/collide")?.ours).toBe(false);
      // The lab's Git tags are removed again.
      expect([...lab.gitTags.keys()]).toEqual([]);
      expect(lab.queries.some(sql => sql.includes(`repo_id='${pair.id}'`))).toBe(true);
    } else {
      await expect(run).rejects.toThrow(refusal);
      expect(lab.passed()).toBe("");
      // A run that turned tag sync on leaves it off, even when it fails.
      if (fault !== "on-by-default") expect(lab.on()).toBe(false);
    }
  });
}

test("the copy origin is the oldest add or replace of the path in a stop-on-copy log", () => {
  const xml = `<?xml version="1.0" encoding="UTF-8"?>
<log>
<logentry
   revision="9">
<paths>
<path text-mods="true" kind="file" action="M" prop-mods="false">/tags/v1/a.txt</path>
</paths>
</logentry>
<logentry
   revision="7">
<paths>
<path text-mods="false" kind="dir" copyfrom-path="/trunk" copyfrom-rev="6" action="R" prop-mods="false">/tags/v1</path>
</paths>
</logentry>
</log>`;
  expect(copyOrigin(xml, "/tags/v1")).toEqual({revision: "7", action: "R", from: "/trunk", fromRev: "6"});
  expect(copyOrigin(xml, "/tags/v2")).toBeNull();
});

test("the catalog states the decided contract of the tag row", () => {
  const rows = (catalog as {operations: Array<{id: string; contract: string; supports_workflow: boolean}>}).operations;
  expect(rows.find(row => row.id === "GIT-TAG-LIFECYCLE")).toMatchObject({contract: "SUPPORTED", supports_workflow: true});
});
