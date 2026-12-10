// GIT-LFS-ONGOING: the handler passes only on real Git LFS support. Each fault
// below is one way a bridge could look as if it worked while it stored a fat
// blob, invented a pointer, lost an object, or wrote more than once.
import {test, expect} from "@playwright/test";
import {runCase} from "../../playwright/handlers.ts";
import {type Pair, type Snap} from "../../playwright/runtime.ts";
import catalog from "../../catalog/operations.json" with {type: "json"};

const RULE = "filter=lfs diff=lfs merge=lfs -text";
const MIB = 1024 * 1024;
const pair: Pair = {id: "lfsfixture", name: "lfsfixture", svnUrl: "https://unused/svn/lfsfixture", gitRepo: "lab/lfsfixture"};
const sha = (n: number): string => n.toString(16).padStart(8, "0").repeat(8);
const commit = (n: number): string => n.toString(16).padStart(8, "0").repeat(5);
const pointerText = (oid: string, size: number): string => `version https://git-lfs.github.com/spec/v1\noid sha256:${oid}\nsize ${size}\n`;

// Each fault and the words of the refusal it must end in.
const refusals: Record<string, RegExp | null> = {
  "none": null,
  "threshold-zero": /not registered with lfs_threshold_mb 1/,
  "git-add-pointer-text-in-svn": /Git adds the LFS file: SVN stores asset\.bin as \d+ bytes with sha256/,
  "git-add-fat-blob": /Git adds the LFS file: the Git tip stores asset\.bin as \d+ bytes that are not a pointer/,
  "git-add-partial-pointer": /Git adds the LFS file: the Git tip stores asset\.bin as \d+ bytes that are a partial pointer/,
  "git-add-size": /Git adds the LFS file: SVN stores asset\.bin as 2097151 bytes/,
  "git-add-object-missing": /git lfs pull: object [0-9a-f]{64} not found/,
  "git-add-clone-other-bytes": /Git adds the LFS file: a new clone did not get the object for asset\.bin/,
  "git-add-two-revisions": /Git adds the LFS file: expected one SVN revision, one Git commit and one mapping; observed 2, 1 and 1/,
  "git-add-no-mapping": /Git adds the LFS file: expected one SVN revision, one Git commit and one mapping; observed 1, 1 and 0/,
  "git-add-extra-commit": /Git adds the LFS file: expected one SVN revision, one Git commit and one mapping; observed 1, 2 and 1/,
  "git-add-echo": /toEqual/,
  "git-modify-stale-svn": /Git modifies the LFS file: SVN stores asset\.bin/,
  "git-modify-same-object": /the modified binary has the object of the added one/,
  "svn-edit-fat-blob": /SVN edits the LFS file: the Git tip stores asset\.bin as \d+ bytes that are not a pointer/,
  "svn-edit-stale-pointer": /SVN edits the LFS file: SVN stores asset\.bin/,
  "svn-edit-object-missing": /git lfs pull: object [0-9a-f]{64} not found/,
  "svn-edit-two-commits": /SVN edits the LFS file: expected one SVN revision, one Git commit and one mapping; observed 1, 2 and 1/,
  "svn-large-fat-blob": /SVN adds a large file: the Git tip stores big\.dat as \d+ bytes that are not a pointer/,
  "svn-large-object-missing": /git lfs pull: object [0-9a-f]{64} not found/,
  "svn-large-extension-rule": /must be SVN's plus one rule for \/big\.dat/,
  "svn-large-no-rule": /must be SVN's plus one rule for \/big\.dat/,
  "svn-small-converted": /Git stores these paths as pointers: \["asset\.bin","big\.dat","small\.dat"\]/,
  "svn-rule-lost": /must be SVN's plus one rule for \/big\.dat/,
  "final-extra-git-file": /SVN and the pulled clone differ: only-in-git\.txt/,
  "final-echo": /toEqual/,
};
const faults = Object.keys(refusals);

type GitFile = {blob: string; sha256: string};

function model(fault: string) {
  let content = 100, svnRev = 1, records = 1, triggers = 0;
  const commits = [commit(1)];
  const svn = new Map<string, {sha256: string; size: number}>([["README.txt", {sha256: sha(1), size: 12}]]);
  const git = new Map<string, GitFile>([["README.txt", {blob: "seed\n", sha256: sha(1)}]]);
  const store = new Set<string>();
  let svnAttributes = "", gitAttributes = "";
  const steps: string[] = [];
  const snap = (): Snap => ({svn: String(svnRev), git: commits[commits.length - 1], maps: "1", records: String(records),
    watermark: String(svnRev), gitWatermark: commits[commits.length - 1], gitColumn: commits[commits.length - 1]});
  const fresh = (): string => sha(content++);
  // What a correct bridge leaves for one large file after one step.
  const carry = (path: string, oid: string, size: number, step: string): void => {
    let blob = pointerText(oid, size), stored = true, svnEntry = {sha256: oid, size};
    if (fault === `${step}-fat-blob`) {blob = "\u0000raw bytes"; stored = false;}
    if (fault === `${step}-partial-pointer`) blob = blob.slice(0, -5);
    if (fault === `${step}-object-missing`) stored = false;
    if (fault === `${step}-pointer-text-in-svn`) svnEntry = {sha256: sha(9000), size: blob.length};
    if (fault === `${step}-size`) svnEntry = {sha256: oid, size: size - 1};
    if (fault === `${step}-stale-svn`) svnEntry = svn.get(path)!;
    if (fault === `${step}-stale-pointer`) blob = git.get(path)!.blob;
    git.set(path, {blob, sha256: oid});
    if (stored) store.add(oid);
    svn.set(path, svnEntry);
    svnRev += fault === `${step}-two-revisions` ? 2 : 1;
    records += fault === `${step}-no-mapping` ? 0 : 1;
    commits.push(commit(commits.length + 1));
    if (fault === `${step}-extra-commit` || fault === `${step}-two-commits`) commits.push(commit(commits.length + 1));
  };
  const fake: any = {
    createPair: async () => pair,
    sqlRows: async (sql: string) => {
      expect(sql).toContain("lfs_threshold_mb");
      expect(sql).toContain(`id='${pair.id}'`);
      return [{lfs_threshold_mb: fault === "threshold-zero" ? 0 : 1}];
    },
    snap: async () => snap(),
    syncGitChange: async (_pair: Pair, script: string) => {
      const step = script.includes("'lfs add'") ? "git-add" : script.includes("'lfs modify'") ? "git-modify" : "";
      if (!step) throw new Error(`unexpected Git script ${script}`);
      // The developer's clone must turn the filters on and upload its object.
      for (const line of ["git config filter.lfs.clean 'git-lfs clean -- %f'", "git config filter.lfs.required true", `head -c ${2 * MIB} /dev/urandom > asset.bin`, "git lfs push origin main"]) {
        expect(script).toContain(line);
      }
      if (step === "git-add") {
        expect(script).toContain("git lfs track '*.bin'");
        gitAttributes = `*.bin ${RULE}\n`;
        if (fault !== "svn-rule-lost") svnAttributes = gitAttributes;
      }
      steps.push(step);
      const oid = fault === "git-modify-same-object" && step === "git-modify" ? git.get("asset.bin")!.sha256 : fresh();
      carry("asset.bin", oid, 2 * MIB, step);
      return snap();
    },
    syncSvnChange: async (_pair: Pair, script: string) => {
      if (script.includes("big.dat")) {
        expect(script).toContain(`head -c ${MIB + MIB / 2} /dev/urandom > big.dat`);
        expect(script).toContain("head -c 1024 /dev/urandom > small.dat");
        expect(script).toContain("svn add big.dat small.dat");
        steps.push("svn-large");
        const small = fresh();
        svn.set("small.dat", {sha256: small, size: 1024});
        if (fault === "svn-small-converted") {git.set("small.dat", {blob: pointerText(small, 1024), sha256: small}); store.add(small);}
        else git.set("small.dat", {blob: "\u0000small", sha256: small});
        if (fault === "svn-large-extension-rule") gitAttributes += `*.dat ${RULE}\n`;
        else if (fault !== "svn-large-no-rule") gitAttributes += `/big.dat ${RULE}\n`;
        carry("big.dat", fresh(), MIB + MIB / 2, "svn-large");
      } else {
        expect(script).toBe(`head -c ${MIB + MIB / 2} /dev/urandom > asset.bin\n`);
        steps.push("svn-edit");
        carry("asset.bin", fresh(), MIB + MIB / 2, "svn-edit");
      }
      return snap();
    },
    gitCommitsSince: async (_pair: Pair, ancestor: string) => {
      const at = commits.indexOf(ancestor);
      if (at < 0) throw new Error("unknown ancestor");
      return commits.slice(at + 1);
    },
    gitBytes: async (_pair: Pair, path: string) => {
      if (path === ".gitattributes") return gitAttributes;
      const entry = git.get(path);
      if (!entry) throw new Error(`published Git path is absent: ${path}`);
      return entry.blob;
    },
    svnBytes: async (_pair: Pair, path: string) => {
      expect(path).toBe(".gitattributes");
      return svnAttributes;
    },
    svnDigest: async (_pair: Pair, path: string) => {
      const entry = svn.get(path);
      if (!entry) throw new Error(`published SVN path is absent: ${path}`);
      return {...entry};
    },
    lfsClone: async () => {
      const tree: Record<string, {mode: string; sha256: string; pointer: boolean}> = {};
      for (const [path, entry] of git) {
        const match = /^version https:\/\/git-lfs\.github\.com\/spec\/v1\noid sha256:([0-9a-f]{64})\nsize [0-9]+\n$/.exec(entry.blob);
        // `git lfs pull` fails when the host does not hold an object.
        if (match && !store.has(match[1])) throw new Error(`git lfs pull: object ${match[1]} not found`);
        const other = fault === "git-add-clone-other-bytes" && path === "asset.bin";
        tree[path] = {mode: "100644", sha256: other ? sha(9001) : match ? match[1] : entry.sha256, pointer: Boolean(match)};
      }
      if (gitAttributes) tree[".gitattributes"] = {mode: "100644", sha256: sha(9002), pointer: false};
      if (fault === "final-extra-git-file" && steps.includes("svn-large")) tree["only-in-git.txt"] = {mode: "100644", sha256: sha(9003), pointer: false};
      return tree;
    },
    svnTree: async () => {
      const tree: Record<string, string> = {};
      for (const [path, entry] of svn) tree[path] = `100644 ${entry.sha256}`;
      if (svnAttributes) tree[".gitattributes"] = `100644 ${sha(9004)}`;
      return tree;
    },
    triggerGit: async () => {
      triggers++;
      // An echo: the repeat trigger writes one more revision.
      if ((fault === "git-add-echo" && triggers === 1) || (fault === "final-echo" && triggers === 5)) svnRev++;
      return 200;
    },
    expectNoWrite: async (_pair: Pair, action: () => Promise<void>) => {
      const before = snap();
      await action();
      expect(snap()).toEqual(before);
    },
    commitSvn: async () => {throw new Error("the row must not write an unrelated SVN file");},
    observation: (name: string, data: unknown) => {observed.push({name, data});},
    pass: (reason: string) => {passed = reason;},
    gap: () => {throw new Error("the row must not end in a gap");},
    mark: () => {throw new Error("the row must pass or fail");},
  };
  const observed: Array<{name: string; data: any}> = [];
  let passed = "";
  return {fake, steps, observed, passed: () => passed, triggers: () => triggers, state: () => ({svnRev, records, commits: commits.length})};
}

for (const fault of faults) {
  test(`an ongoing Git LFS change passes only with a real pointer, its object on the host and one write per step: ${fault}`, async () => {
    const lab = model(fault);
    const run = runCase(lab.fake, {id: "GIT-LFS-ONGOING", title: "fixture", suite: "full", contract: "SUPPORTED"});
    if (fault === "none") {
      await run;
      expect(lab.passed()).toContain("git lfs fsck passed");
      expect(lab.steps).toEqual(["git-add", "git-modify", "svn-edit", "svn-large"]);
      // Four steps, each with one revision, one commit and one mapping; a
      // repeat trigger after each, and one at the end.
      expect(lab.state()).toEqual({svnRev: 5, records: 5, commits: 5});
      expect(lab.triggers()).toBe(5);
      expect(lab.observed).toHaveLength(1);
      expect(lab.observed[0].name).toBe("git-lfs-ongoing");
      expect(lab.observed[0].data.pointers).toEqual(["asset.bin", "big.dat"]);
      expect(lab.observed[0].data.engine_rules).toEqual([`/big.dat ${RULE}`]);
      expect(lab.observed[0].data.compared_paths).toEqual(["README.txt", "asset.bin", "big.dat", "small.dat"]);
    } else {
      await expect(run).rejects.toThrow(refusals[fault]!);
      expect(lab.passed()).toBe("");
      expect(lab.observed).toHaveLength(0);
    }
  });
}

test("the tag row keeps its own steps and its declared gap after the LFS row was split from it", async () => {
  let reason = "", tagged = false, triggered = false;
  const snap: Snap = {svn: "1", git: "a".repeat(40), maps: "1", records: "1", watermark: "1", gitWatermark: "a".repeat(40), gitColumn: "a".repeat(40)};
  const fake: any = {
    createPair: async () => pair,
    snap: async () => snap,
    commitGit: async (_pair: Pair, script: string) => {
      expect(script).toBe("git tag -a labtag -m tag\ngit push origin labtag || true\n");
      tagged = true;
      return snap.git;
    },
    triggerGit: async () => {triggered = true; return 200;},
    commitSvn: async () => {throw new Error("the tag row writes no SVN file");},
    gap: (text: string) => {reason = text; throw new Error(text);},
    pass: () => {throw new Error("the tag row must not PASS under this contract");},
  };
  await expect(runCase(fake, {id: "GIT-TAG-LIFECYCLE", title: "fixture", suite: "full", contract: "NOT_IMPLEMENTED"})).rejects.toThrow("contract is NOT_IMPLEMENTED");
  expect([tagged, triggered]).toEqual([true, true]);
  expect(reason).toContain("Observed unchanged=true");
});

test("the catalog states the decided contract of the ongoing Git LFS row", () => {
  const rows = (catalog as {operations: Array<{id: string; contract: string; supports_workflow: boolean}>}).operations;
  expect(rows.find(row => row.id === "GIT-LFS-ONGOING")).toMatchObject({contract: "SUPPORTED", supports_workflow: true});
  expect(rows.find(row => row.id === "GIT-TAG-LIFECYCLE")).toMatchObject({contract: "NOT_IMPLEMENTED", supports_workflow: false});
});
