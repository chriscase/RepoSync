import {execFileSync} from "node:child_process";
import {mkdtempSync, mkdirSync, rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {test, expect} from "@playwright/test";
import {linearReceiptEvidence} from "../../playwright/oracles.ts";
import {assertCompletedPublishRefusal, assertReplayEndpoints, Lab, loginError, type Pair, type Snap} from "../../playwright/runtime.ts";
import {labPairKey, requireMergeDagPublished, requireRepeatIdle, runCase} from "../../playwright/handlers.ts";
import catalog from "../../catalog/operations.json" with {type: "json"};

const initial: Snap = {svn: "1", git: "a".repeat(40), maps: "1", records: "1", watermark: "1", gitWatermark: "a".repeat(40), gitColumn: "a".repeat(40)};
const pair: Pair = {id: "fixture", name: "fixture", svnUrl: "https://unused/svn/fixture", gitRepo: "lab/fixture"};

test("cycle endpoints allow a two-commit drain without substituting for per-commit receipts", () => {
  const commits = ["b".repeat(40), "c".repeat(40)];
  assertReplayEndpoints([commits[1]], commits);
  assertReplayEndpoints(commits, commits);
  assertReplayEndpoints([], []);
  for (const endpoints of [[], [commits[0]], ["d".repeat(40), commits[1]], [commits[0], commits[0], commits[1]], [commits[1], commits[0], commits[1]], null]) {
    expect(() => assertReplayEndpoints(endpoints, commits)).toThrow();
  }
});

for (const fault of ["none", "missing-first-receipt", "wrong-intermediate-tree", "baseline-read-cursor"]) {
  test(`actual publish accepts a per-cycle endpoint but still requires individual replay proof: ${fault}`, async () => {
    const commits = ["b".repeat(40), "c".repeat(40)], branch = "pairlatepublish";
    let seeded = false, writes = 0, published = false, disposition = "";
    const child = {id: "child", parent_id: pair.id, svn_url: pair.svnUrl, git_repo: pair.gitRepo, svn_branch: `branches/${branch}`, git_branch: branch};
    const journal = {state: "completed", parent_repo_id: pair.id, git_branch: branch, child_repo_id: "child", baseline_git_sha: initial.git,
      baseline_svn_rev: 1, svn_copy_source_rev: 1, pinned_git_tip: commits[1], replayed_git_shas: [commits[1]]};
    const plan = {parent_id: pair.id, git_tip: commits[1], verified_baseline: {git_sha: initial.git, svn_revision: 1}, pending_git: {count: 2},
      proposed_svn_copy_source_revision: 1, existing_svn_target: {exists: false}, scheduler_active: false, published: false};
    const fake: any = {
      createPair: async () => pair,
      snap: async (p: Pair) => p.id === "child" ? {...initial, svn: "4", git: commits[1], watermark: fault === "baseline-read-cursor" ? "2" : "4", gitWatermark: commits[1], gitColumn: commits[1]} : {...initial, svn: published ? "4" : "1"},
      commitGit: async () => {if (!seeded) {seeded = true; return initial.git;} return commits[writes++];},
      repos: async () => published ? [child] : [],
      sqlRows: async (sql: string) => sql.includes("late_pair_publish_v1") ? published ? [{value: JSON.stringify(journal)}] : [] : commits.map((git_sha, i) => ({git_sha, svn_rev: i + 3})),
      api: async (_m: string, _p: string, body: any) => {
        if (body.dry_run) return {status: 200, json: plan};
        if (published) return {status: 400, json: {error: `a branch pair with git_branch '${branch}' already exists`}};
        published = true; return {status: 200, json: {...plan, published: true, scheduler_active: true}};
      },
      observer: async (script: string) => script.includes("ls-remote") ? commits[1] : '<path copyfrom-rev="1" copyfrom-path="/trunk"/>',
      svnBytesOrMissing: async (_p: Pair, path: string, revision?: string) => fault === "wrong-intermediate-tree" && path === "child2.txt" && revision === "3" ? "child2\n" : null,
      svnBytes: async (_p: Pair, path: string) => path === "child1.txt" ? "child1\n" : "child2\n",
      svnBytesAtRevision: async () => "child1\n",
      sh: async (_service: string, sql: string) => fault === "missing-first-receipt" && sql.includes(commits[0]) ? "0" : "1",
      assertSingleReceipt: (p: Pair, d: "svn_to_git" | "git_to_svn", sha: string) => Lab.prototype.assertSingleReceipt.call(fake, p, d, sha),
      expectNoWrite: async (p: Pair, action: () => Promise<void>) => {const before = await fake.snap(p); await action(); expect(await fake.snap(p)).toEqual(before);},
      observation: () => {}, mark: (status: string) => {disposition = status;}, pass: () => {throw new Error("crash qualification must remain partial");},
    };
    const run = runCase(fake, {id: "PAIR-LATE-PUBLISH", title: "fixture", suite: "full"});
    if (fault === "none" || fault === "baseline-read-cursor") {await run; expect(disposition).toBe("PARTIAL");}
    else {await expect(run).rejects.toThrow(); expect(disposition).toBe("");}
  });
}

test("completed-publish repeat accepts only the exact existing-child refusal", () => {
  const error = "a branch pair with git_branch 'feature' already exists";
  assertCompletedPublishRefusal({status: 400, json: {error}}, "feature");
  for (const result of [
    {status: 200, json: {}}, {status: 422, json: {error}}, {status: 500, json: {error}},
    {status: 400, json: {error: "missing_git_ref"}}, {status: 400, json: {error: "existing_svn_target_blocks_publish"}},
    {status: 400, json: null}, {status: 400, json: {error: error.replace("feature", "other")}},
  ]) expect(() => assertCompletedPublishRefusal(result, "feature")).toThrow("completed-child refusal");
});

for (const fault of ["none", "trunk-fixture", "outside-published", "missing-no-target", "cursor-overrun", "duplicate", "sides-differ"]) {
  test(`actual empty-to-project handler requires an outside revision and explicit outcome: ${fault}`, async () => {
    let state = {...initial}, contents = 0, passed = false, outsideCommitted = false;
    const fake: any = {
      createPair: async () => pair, snap: async () => ({...state}),
      syncSvnChange: async () => {contents++; state = {...state, svn: contents === 1 ? "2" : "4", git: (contents === 1 ? "b" : "c").repeat(40), watermark: contents === 1 ? "2" : "4", records: String(contents + 1)}; return {...state};},
      commitSvn: async (p: Pair, script: string) => {expect(p.svnBranch).toBe("branches"); expect(script).toContain("outside.txt"); outsideCommitted = true; state.svn = "3"; return "3";},
      svnRevisionLog: async () => fault === "trunk-fixture" ? "/trunk/outside.txt" : "/branches/outside.txt",
      // An outside-path revision leaves the checkpoint on the last revision that changed the pair path.
      triggerSvn: async (revision: string) => {if (revision === "3" && fault === "cursor-overrun") state.watermark = "3";},
      svnTree: async () => ({"first.txt": `100644 ${"1".repeat(64)}`, "second.txt": `100644 ${"2".repeat(64)}`}),
      gitTree: async () => ({"first.txt": `100644 ${"1".repeat(64)}`, "second.txt": `100644 ${(fault === "sides-differ" ? "3" : "2").repeat(64)}`}),
      gitBytes: async (_p: Pair, path: string) => path === "first.txt" ? "first\n" : "second\n",
      gitBytesOrMissing: async () => fault === "outside-published" ? "outside\n" : null,
      assertSingleReceipt: async () => {if (fault === "duplicate") throw new Error("duplicate receipt");},
      sqlRows: async () => fault === "missing-no-target" ? [] : [{action: "svn_to_git_no_target", svn_rev: 3}],
      expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {const before = {...state}; await action(); expect(state).toEqual(before);},
      observation: () => {}, pass: () => {passed = true;}, gap: (message: string) => {throw new Error(message);},
    };
    const clock = Date.now; let time = 100_000;
    Date.now = () => time += 13_000;
    try {
      const run = runCase(fake, {id: "SVN-EMPTY-REV", title: "fixture", suite: "full"});
      if (fault === "none") {await run; expect(passed).toBe(true); expect(outsideCommitted).toBe(true); expect(contents).toBe(2);}
      else {await expect(run).rejects.toThrow(); expect(passed).toBe(false);}
    } finally {Date.now = clock;}
  });
}

for (const fault of ["none", "missing-ref", "wrong-tip", "wrong-baseline", "pending", "target", "child-row", "journal", "cursor"]) {
  test(`actual late-pair preview requires derived pins and leaves no writes: ${fault}`, async () => {
    let seeded = false, count = 0, previewed = false, passed = false;
    const fake: any = {
      createPair: async () => pair,
      snap: async () => ({...initial, watermark: previewed && fault === "cursor" ? "2" : "1"}),
      commitGit: async (_p: Pair, script: string) => {
        if (!seeded) {expect(script).toContain("git push origin refs/heads/pairlatepreview:refs/heads/pairlatepreview"); seeded = true; return initial.git;}
        count++; return (count === 1 ? "b" : "c").repeat(40);
      },
      repos: async () => previewed && fault === "child-row" ? [{id: "premature-child"}] : [],
      sqlRows: async () => previewed && fault === "journal" ? [{value: JSON.stringify({parent_repo_id: pair.id, git_branch: "pairlatepreview"})}] : [],
      api: async (_m: string, _path: string, body: any) => {
        expect(seeded).toBe(true); expect(count).toBe(2); expect(body.dry_run).toBe(true); expect(body.auto_create_git_branch).toBe(false);
        previewed = true;
        return {status: fault === "missing-ref" ? 400 : 200, text: "missing_git_ref", json: {
          parent_id: pair.id, git_tip: (fault === "wrong-tip" ? "a" : "c").repeat(40),
          verified_baseline: {git_sha: initial.git, svn_revision: fault === "wrong-baseline" ? 2 : 1},
          pending_git: {count: fault === "pending" ? 0 : 2}, proposed_svn_copy_source_revision: 1,
          existing_svn_target: {exists: fault === "target"}, scheduler_active: false, published: false,
        }};
      },
      expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {
        const before = await fake.snap(); await action(); expect(await fake.snap()).toEqual(before);
      },
      observer: async () => "c".repeat(40), svnBytesOrMissing: async () => null,
      observation: () => {}, pass: () => {passed = true;},
    };
    const run = runCase(fake, {id: "PAIR-LATE-PREVIEW", title: "fixture", suite: "full"});
    if (fault === "none") {await run; expect(passed).toBe(true);}
    else {await expect(run).rejects.toThrow(); expect(passed).toBe(false);}
  });
}

for (const fault of ["none", "git", "maps", "watermark", "gitWatermark", "gitColumn", "source", "missing-receipt", "observer", "trigger"]) {
  test(`actual SVN refusal oracle permits only the intentional source commit: ${fault}`, async () => {
    let observations = 0, triggered = false;
    const now: Snap = {...initial, svn: "2"};
    if (["git", "maps", "watermark", "gitWatermark", "gitColumn"].includes(fault)) (now as any)[fault] = "changed";
    if (fault === "source") now.svn = "3";
    const fake: any = {
      snap: async () => {if (fault === "observer") throw new Error("observer unavailable"); return now;},
      observation: () => {observations++;},
      triggerSvn: async () => {triggered = true; if (fault === "trigger") throw new Error("webhook unavailable");},
      sqlRows: async () => fault === "missing-receipt" ? [] : [{action: "svn_to_git_apply_failed", svn_rev: 2, repo_id: pair.id, success: 0}],
      waitUntil: async (read: () => Promise<boolean>) => {if (!await read()) throw new Error("no daemon refusal receipt");},
    };
    const clock = Date.now; let time = 100_000;
    Date.now = () => time += 13_000;
    try {
      const result = Lab.prototype.expectSvnRefusal.call(fake, pair, initial, "2");
      if (fault === "none") {await result; expect(triggered).toBe(true); expect(observations).toBe(2);}
      else await expect(result).rejects.toThrow();
    } finally {Date.now = clock;}
  });
}

test("actual SVN fixtures distinguish sibling-only revision, scoped content and pure property change", async () => {
  const root = mkdtempSync(join(tmpdir(), "lab-gap-"));
  const repository = join(root, "svn");
  mkdirSync(join(root, "work"));
  const command = (tool: string, args: string[]) => execFileSync(tool, args, {cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"]});
  try {
    command("svnadmin", ["create", repository]);
    command("svn", ["mkdir", `file://${repository}/trunk`, `file://${repository}/branches`, "-m", "layout"]);
    const p = {...pair, svnUrl: `file://${repository}`};
    const fake: any = {observer: async (script: string) => command("sh", ["-c", `export HOME='${root}' SVN_PASSWORD=synthetic\n${script.replaceAll("/work/", `${root}/work/`)}`])};
    const commit = (p: Pair, script: string) => Lab.prototype.commitSvn.call(fake, p, script);
    const first = await commit(p, "printf 'first\\n' > README.txt\nsvn add README.txt\n");
    const outside = await commit({...p, svnBranch: "branches"}, "printf 'outside\\n' > outside.txt\nsvn add outside.txt\n");
    const log = await Lab.prototype.svnRevisionLog.call(fake, p, outside);
    expect(log).toContain("/branches/outside.txt"); expect(log).not.toContain("/trunk/");
    const scopedLog = command("svn", ["log", "--xml", `${p.svnUrl}/trunk`]);
    expect(scopedLog).not.toContain(`revision="${outside}"`);
    const second = await commit(p, "printf 'second\\n' > second.txt\nsvn add second.txt\n");
    expect(Number(second)).toBe(Number(first) + 2);
    const property = await commit(p, "svn propset svn:eol-style LF README.txt\n");
    expect(command("svn", ["cat", "-r", property, `${p.svnUrl}/trunk/README.txt`])).toBe("first\n");
    const diff = command("svn", ["diff", "--ignore-properties", "-c", property, `${p.svnUrl}/trunk`]);
    expect(diff.trim()).toBe("");
    expect(command("svn", ["propget", "svn:eol-style", `${p.svnUrl}/trunk/README.txt`]).trim()).toBe("LF");
  } finally {rmSync(root, {recursive: true, force: true});}
});

for (const fault of ["none", "schema", "auth", "role", "login"]) {
  test(`group-role uses an admin-accepted schema and remains unqualified: ${fault}`, async () => {
    let disposition = "", enabled = false;
    const config = {enabled: true, url: "ldaps://ldap:636", base_dn: "dc=lab,dc=invalid", search_filter: "(uid={0})",
      display_name_attr: "cn", email_attr: "mail", group_attr: "memberOf", bind_dn: "synthetic", bind_password: "synthetic", tls_verify: true};
    const fake: any = {
      alicePassword: "synthetic", enableLdap: async () => {enabled = true;}, ldapConfig: () => config,
      login: async () => ({status: fault === "login" ? 401 : 200, json: {token: "synthetic-token", user: {username: "alice", role: fault === "role" ? "admin" : "user"}}}),
      api: async (method: string, path: string, body: unknown, token: string) => {
        expect(enabled).toBe(true); expect([method, path, token]).toEqual(["PUT", "/api/admin/ldap", "synthetic-token"]); expect(body).toEqual(config);
        return {status: fault === "schema" ? 422 : fault === "auth" ? 200 : 401};
      }, observation: () => {}, mark: (status: string) => {disposition = status;}, pass: () => {throw new Error("group mapping must not PASS");},
    };
    const run = runCase(fake, {id: "LDAP-GROUP-ROLE", title: "fixture", suite: "full"});
    if (fault === "none") {await run; expect(disposition).toBe("PARTIAL");}
    else {await expect(run).rejects.toThrow(); expect(disposition).toBe("");}
  });
}

for (const fault of ["none", "second-user", "flip", "foreign", "role", "case-row", "case-refused", "nomail-refused", "nomail-empty", "nomail-synthesized",
  "lookup-twomail", "lookup-nomail", "no-audit", "audit-chosen", "late-second-user"]) {
  test(`duplicate or missing LDAP attributes pass only with one user, one stable email and an agreeing identity: ${fault}`, async () => {
    let passed = false, enabled = false, reads = 0;
    const observed: Array<{name: string; data: any}> = [];
    const users = new Map<string, Array<{id: string; username: string; email: string; role: string}>>();
    const audit = new Map<string, Array<Record<string, unknown>>>();
    const typed: string[] = [];
    const mail = (name: string, attempt: number): string => {
      if (name === "nomail") return fault === "nomail-empty" ? "" : fault === "nomail-synthesized" ? "nomail@other.invalid" : "nomail@lab.invalid";
      if (fault === "foreign") return "twomail@other.invalid";
      return fault === "flip" && attempt === 2 ? "twomail.b@lab.invalid" : "twomail.a@lab.invalid";
    };
    const fake: any = {
      twomailPassword: "synthetic-twomail", nomailPassword: "synthetic-nomail",
      enableLdap: async () => {enabled = true;},
      login: async (username: string, password: string) => {
        expect(enabled).toBe(true);
        typed.push(username);
        const name = username.toLowerCase();
        expect(password).toBe(name === "twomail" ? "synthetic-twomail" : "synthetic-nomail");
        if (fault === "nomail-refused" && name === "nomail") return {status: 401, json: {error: "fixture refusal"}};
        if (fault === "case-refused" && username === "TWOMAIL") return {status: 401, json: {error: "fixture refusal"}};
        const rows = users.get(name) || [];
        const attempt = typed.filter(item => item.toLowerCase() === name).length;
        const email = mail(name, attempt);
        const split = fault === "case-row" && username !== name;
        let row = split ? undefined : rows[0];
        if (!row) {
          row = {id: `id-${username}`, username: split ? username : name, email, role: fault === "role" ? "admin" : "user"};
          rows.push(row);
        } else row.email = email;
        if (fault === "second-user" && attempt === 2) rows.push({id: "id-extra", username: "TwoMail", email, role: "user"});
        users.set(name, rows);
        const entries = audit.get(name) || [];
        if (fault !== "no-audit") {
          entries.push(name === "nomail"
            ? {attribute: "email", values: 0, chosen: email, reason: "email_domain_fallback"}
            : {attribute: "email", values: 2, chosen: fault === "audit-chosen" ? "twomail.b@lab.invalid" : email, reason: attempt === 1 ? "lowest_value" : "kept_stored"});
        }
        audit.set(name, entries);
        return {status: 200, json: {token: `synthetic-token-${typed.length}`, user: {...row}}};
      },
      sqlRows: async (sql: string) => {
        const name = /='(twomail|nomail)'/.exec(sql)?.[1];
        if (!name) throw new Error(`unexpected query ${sql}`);
        if (sql.includes("FROM users")) {
          expect(sql).toContain(`lower(username)='${name}'`);
          reads++;
          const rows = (users.get(name) || []).map(row => ({...row}));
          // The last two reads are the closing count of both names.
          if (fault === "late-second-user" && name === "twomail" && reads > 4) rows.push({id: "id-late", username: "Twomail", email: "", role: "user"});
          return rows;
        }
        expect(sql).toContain("FROM sign_in_audit WHERE action='ldap_attribute_choice'");
        expect(sql).toContain(`author='${name}'`);
        return (audit.get(name) || []).map(entry => ({details: JSON.stringify(entry)}));
      },
      sh: async (service: string, script: string, user: string) => {
        expect([service, user]).toEqual(["reposync", "reposync"]);
        const name = /identity lookup (twomail|nomail)$/.exec(script)?.[1];
        if (!name) throw new Error(`unexpected command ${script}`);
        const email = fault === `lookup-${name}` ? "someone.else@lab.invalid" : name === "nomail" ? "nomail@lab.invalid" : "twomail.a@lab.invalid";
        return `SVN user: ${name}\nGit name: ${name}\nGit email: ${email}\n`;
      },
      observation: (name: string, data: unknown) => {observed.push({name, data});},
      pass: () => {passed = true;},
      gap: () => {throw new Error("the row must not end in a gap");},
      mark: () => {throw new Error("the row must pass or fail");},
    };
    const run = runCase(fake, {id: "LDAP-DUP-OR-MISSING-ATTR", title: "fixture", suite: "full", contract: "SUPPORTED"});
    if (fault === "none") {
      await run;
      expect(passed).toBe(true);
      expect(typed).toEqual(["twomail", "twomail", "TWOMAIL", "nomail"]);
      expect(observed).toHaveLength(1);
      expect(observed[0].name).toBe("ldap-dup-or-missing-attr");
      expect(observed[0].data.twomail.chosen_email).toBe("twomail.a@lab.invalid");
      expect(observed[0].data.nomail.chosen_email).toBe("nomail@lab.invalid");
    } else {
      await expect(run).rejects.toThrow();
      expect(passed).toBe(false);
      expect(observed).toHaveLength(0);
    }
  });
}

for (const fault of ["none", "rerun", "fallthrough", "fallthrough-after", "admin-refused", "outage-admin", "outage-directory", "outage-local", "empty", "body",
  "second-row", "no-flip", "no-change-audit", "create", "reset", "no-audit", "secret-audit", "no-fallback-audit", "after-outage"]) {
  test(`a directory user signs in only with the directory password, local accounts keep theirs: ${fault}`, async () => {
    let passed = false, url = "ldaps://ldap:636", enables = 0;
    const observed: Array<{name: string; data: any}> = [];
    const reference = {error: "invalid username or password"};
    const directory = new Map([["alice", "synthetic-alice"], ["samename", "synthetic-samename"]]);
    type Row = {id: string; username: string; auth_source: string; password: string; created: number};
    const rows: Row[] = [{id: "id-admin", username: "admin", auth_source: "local", password: "synthetic-admin", created: 0}];
    // A later run on the same lab: samename is a directory account already.
    if (fault === "rerun" || fault === "reset") rows.push({id: "id-samename-old", username: "samename", auth_source: "ldap", password: "an-old-local", created: 1});
    const audit: Array<{id: number; action: string; author: string; details: string}> = [];
    const typed: Array<[string, string]> = [];
    const record = (action: string, author: string, details: Record<string, unknown>) => audit.push({id: audit.length + 1, action, author, details: JSON.stringify(details)});
    const ok = (row: Row) => ({status: 200, json: {token: `synthetic-token-${typed.length}`, user: {id: row.id, username: row.username, auth_source: row.auth_source}}});
    const refuse = (body: unknown = reference) => ({status: 401, json: body});
    const fake: any = {
      adminUser: "admin", adminPassword: "synthetic-admin", alicePassword: "synthetic-alice", samenamePassword: "synthetic-samename", localPassword: "synthetic-local",
      ldapConfig: () => ({enabled: true, url: "ldaps://ldap:636", bind_dn: "uid=svc-bind,ou=services,dc=lab,dc=invalid"}),
      enableLdap: async () => {url = "ldaps://ldap:636"; enables++;},
      login: async (username: string, password: string) => {
        typed.push([username, url]);
        if (password === "") return fault === "empty" ? ok(rows[0]) : refuse();
        const up = url === "ldaps://ldap:636";
        const person = directory.get(username);
        const row = rows.find(item => item.username === username);
        if (fault === "after-outage" && enables > 1 && up && username === "alice") return refuse();
        if (up && person !== undefined) {
          if (password === person) {
            if (!row || fault === "second-row") {
              const created = {id: `id-${username}-${rows.length}`, username, auth_source: "ldap", password: "", created: rows.length};
              rows.push(created);
              return ok(created);
            }
            row.auth_source = "ldap";
            return ok(row);
          }
          if (row && row.password === password) {
            if (fault === "fallthrough" || (fault === "fallthrough-after" && row.auth_source === "ldap")) return ok(row);
            if (fault === "body") return refuse({error: "the directory refused this account"});
          }
          // The directory has the name: the account is a directory one now.
          if (row && row.auth_source === "local" && fault !== "no-flip") {
            row.auth_source = "ldap";
            if (fault !== "no-change-audit") record("login_source_changed", username, {from: "local", to: "ldap", cause: "directory_rejected"});
          }
          if (fault !== "no-audit") record("login_refused_directory", username, {reason: "directory_rejected", directory: "rejected", ...(fault === "secret-audit" ? {tried: password} : {})});
          return refuse();
        }
        const state = up ? "not_found" : "unavailable";
        if (row?.auth_source === "local") {
          if ((fault === "admin-refused" && up) || (fault === "outage-admin" && !up)) return refuse();
          if (row.password !== password) return refuse();
          if (fault !== "no-fallback-audit") record("login_local_fallback", username, {directory: state});
          return ok(row);
        }
        if (row?.auth_source === "ldap") {
          if (fault === "outage-directory" && password === person) return ok(row);
          if (fault === "outage-local" && password === row.password) return ok(row);
          if (fault !== "no-audit") record("login_refused_directory", username, {reason: "directory_unavailable", directory: state});
        }
        return refuse();
      },
      api: async (method: string, path: string, body: any) => {
        if (method === "POST" && path === "/api/users") {
          expect(fault).not.toBe("rerun");
          expect(body).toMatchObject({username: "samename", password: "synthetic-local", role: "user"});
          if (fault === "create") return {status: 409, json: {error: "exists"}};
          const row = {id: "id-samename-local", username: "samename", auth_source: "local", password: body.password, created: rows.length};
          rows.push(row);
          return {status: 200, json: {id: row.id, username: row.username, auth_source: "local"}};
        }
        if (method === "PUT" && path === "/api/users/id-samename-old") {
          expect(body).toEqual({auth_source: "local", password: "synthetic-local", enabled: true});
          if (fault === "reset") return {status: 409, json: {error: "refused"}};
          const row = rows.find(item => item.id === "id-samename-old");
          if (!row) throw new Error("no such row");
          row.auth_source = "local";
          row.password = body.password;
          return {status: 200, json: {id: row.id, username: row.username, auth_source: "local"}};
        }
        expect([method, path]).toEqual(["PUT", "/api/admin/ldap"]);
        expect(body.url).toBe("ldaps://ldap:639");
        expect(body.bind_dn).toBe("uid=svc-bind,ou=services,dc=lab,dc=invalid");
        url = body.url;
        return {status: 200, json: {ok: true}};
      },
      sqlRows: async (sql: string) => {
        if (sql.includes("MAX(id)")) return [{id: audit.length}];
        if (sql.includes("FROM users")) {
          const name = /lower\(username\)='([a-z]+)'/.exec(sql)?.[1];
          if (!name) throw new Error(`unexpected query ${sql}`);
          return rows.filter(row => row.username.toLowerCase() === name).map(({id, username, auth_source}) => ({id, username, auth_source}));
        }
        const since = Number(/id>([0-9]+)/.exec(sql)?.[1]);
        if (!sql.includes("FROM sign_in_audit") || !Number.isFinite(since)) throw new Error(`unexpected query ${sql}`);
        return audit.filter(entry => entry.id > since).map(({action, author, details}) => ({action, author, details}));
      },
      observation: (name: string, data: unknown) => {observed.push({name, data});},
      pass: () => {passed = true;},
      gap: () => {throw new Error("the row must not end in a gap");},
      mark: () => {throw new Error("the row must pass or fail");},
    };
    const run = runCase(fake, {id: "LDAP-FALLTHROUGH", title: "fixture", suite: "full", contract: "SUPPORTED"});
    if (fault === "none" || fault === "rerun") {
      await run;
      expect(passed).toBe(true);
      expect(enables).toBe(2);
      expect(url).toBe("ldaps://ldap:636");
      // The reference refusal is a plain wrong password of the local administrator.
      expect(typed[0]).toEqual(["admin", "ldaps://ldap:636"]);
      // The unreachable directory saw the administrator, samename twice and alice.
      expect(typed.filter(([, at]) => at === "ldaps://ldap:639").map(([name]) => name)).toEqual(["admin", "samename", "samename", "alice"]);
      const id = fault === "rerun" ? "id-samename-old" : "id-samename-local";
      expect(rows.filter(row => row.username === "samename")).toEqual([expect.objectContaining({id, auth_source: "ldap"})]);
      expect(observed).toHaveLength(1);
      expect(observed[0].name).toBe("ldap-fallthrough");
      expect(observed[0].data.same_name).toMatchObject({before: "local", after: "ldap", reused: fault === "rerun"});
    } else {
      await expect(run).rejects.toThrow();
      expect(passed).toBe(false);
      expect(observed).toHaveLength(0);
      // A failed outage step still puts the working directory back.
      expect(url).toBe("ldaps://ldap:636");
    }
  });
}

test("the fallthrough row reports a gap, not a failure, on a run prepared before samename existed", async () => {
  let reason = "";
  const fake: any = {
    samenamePassword: "",
    enableLdap: async () => {},
    gap: (text: string) => {reason = text;},
    pass: () => {throw new Error("must not PASS");},
    login: async () => {throw new Error("nothing is tried without the secret");},
  };
  await runCase(fake, {id: "LDAP-FALLTHROUGH", title: "fixture", suite: "full", contract: "SUPPORTED"});
  expect(reason).toContain("SAMENAME_PASSWORD");
});

test("the catalog states the decided contracts of the duplicate or missing LDAP attribute and fallthrough rows", () => {
  const rows = (catalog as {operations: Array<{id: string; contract: string; supports_workflow: boolean}>}).operations;
  expect(rows.find(row => row.id === "LDAP-DUP-OR-MISSING-ATTR")).toMatchObject({contract: "SUPPORTED", supports_workflow: true});
  expect(rows.find(row => row.id === "LDAP-FALLTHROUGH")).toMatchObject({contract: "SUPPORTED", supports_workflow: true});
});

for (const fault of ["none", "login", "fresh", "logout", "reuse"]) {
  test(`logout sends the issued token and proves revocation without qualifying expiry: ${fault}`, async () => {
    let disposition = "", reads = 0;
    const fake: any = {
      alicePassword: "synthetic", enableLdap: async () => {},
      login: async () => ({status: fault === "login" ? 401 : 200, json: {token: "synthetic-token", user: {username: "alice"}}}),
      api: async (method: string, path: string, body: unknown, token: string) => {
        expect(token).toBe("synthetic-token");
        if (method === "POST") {expect(path).toBe("/api/auth/logout"); expect(body).toEqual({token}); return {status: fault === "logout" ? 422 : 200, json: {ok: true}};}
        expect(path).toBe("/api/auth/me"); reads++; return {status: reads === 1 ? fault === "fresh" ? 401 : 200 : fault === "reuse" ? 200 : 401};
      }, observation: () => {}, mark: (status: string) => {disposition = status;}, pass: () => {throw new Error("expiry must not PASS");},
    };
    const run = runCase(fake, {id: "LDAP-SESSION-EXPIRY-LOGOUT", title: "fixture", suite: "full"});
    if (fault === "none") {await run; expect(disposition).toBe("PARTIAL"); expect(reads).toBe(2);}
    else {await expect(run).rejects.toThrow(); expect(disposition).toBe("");}
  });
}

for (const fault of ["delayed", "duplicate"]) {
  test(`revert idle baseline waits for every outbound receipt: ${fault}`, async () => {
    const ancestor = "a".repeat(40);
    const commits = [1, 2, 3].map(n => n.toString(16).repeat(40));
    const tip = commits[2];
    const beforeSnap: Snap = {...initial, git: ancestor, gitWatermark: ancestor, gitColumn: ancestor};
    let phase = "before";
    let triggers = 0;
    let passed = false;
    const snap = (): Snap => {
      if (phase === "before") return {...beforeSnap};
      if (phase === "duplicated") return {svn: "9", git: tip, maps: "1", records: "9", watermark: "1", gitWatermark: tip, gitColumn: tip};
      if (phase === "first-svn") return {svn: "2", git: tip, maps: "1", records: "2", watermark: "1", gitWatermark: ancestor, gitColumn: ancestor};
      return {svn: "4", git: tip, maps: "1", records: "4", watermark: "1", gitWatermark: tip, gitColumn: tip};
    };
    const fake: any = {
      createPair: async () => pair,
      snap: async () => snap(),
      commitGit: async () => {phase = fault === "duplicate" ? "settled" : "first-svn"; return tip;},
      gitCommitsSince: async (_p: Pair, ancestorSha: string) => {expect(ancestorSha).toBe(ancestor); return commits;},
      triggerGit: async () => {triggers++; if (fault === "duplicate" && triggers > 1) phase = "duplicated"; return 200;},
      svnBytesOrMissing: async () => phase === "first-svn" ? "v2\n" : "v1\n",
      sh: async (_service: string, sql: string) => {
        const sha = commits.find(item => sql.includes(item));
        if (!sha) return "0";
        if (phase === "settled" || phase === "duplicated") return "1";
        if (phase === "tip-without-receipts") return sha === tip ? "1" : "0";
        return sha === commits[0] ? "1" : "0";
      },
      waitUntil: async (read: () => Promise<boolean>) => {
        const stages = fault === "duplicate" ? ["settled"] : ["first-svn", "tip-without-receipts", "settled"];
        for (const stage of stages) {
          phase = stage;
          expect(await read()).toBe(stage === "settled");
        }
      },
      expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {
        expect(phase).toBe("settled");
        const baseline = snap();
        await action();
        expect(snap()).toEqual(baseline);
      },
      pass: () => {passed = true;},
    };
    fake.appliedReceiptCount = (...args: unknown[]) => Lab.prototype.appliedReceiptCount.call(fake, ...(args as [Pair, "git_to_svn", string]));
    fake.waitOutboundGitHistory = (...args: unknown[]) => Lab.prototype.waitOutboundGitHistory.call(fake, ...(args as [Pair, Snap, string[], string, string]));
    const run = runCase(fake, {id: "GIT-REVERT-NEW", title: "fixture", suite: "full"});
    if (fault === "delayed") {await run; expect(passed).toBe(true); expect(triggers).toBe(2);}
    else {await expect(run).rejects.toThrow(); expect(passed).toBe(false);}
  });
}

test("observed and unobserved rebase ids get different repositories", () => {
  const observed = labPairKey("GIT-PUBLISHED-REBASE-UNSYNCED-OBSERVED");
  const unobserved = labPairKey("GIT-PUBLISHED-REBASE-UNSYNCED-UNOBSERVED");
  expect(observed).not.toBe(unobserved);
  expect(observed).not.toBe("pgitpublishedrebaseunsync");
  expect(unobserved).not.toBe("pgitpublishedrebaseunsync");
  expect(labPairKey("GIT-REVERT-NEW")).toBe("pgitrevertnew");
});

for (const fault of ["none", "observed-tip", "late-b"]) {
  test(`unobserved rebase stays disabled until both tips and rejects ${fault}`, async () => {
    const ancestor = "a".repeat(40);
    const tipB = "b".repeat(40);
    const tipB2 = "d".repeat(40);
    const published = "c".repeat(40);
    const fresh: Snap = {...initial, git: ancestor, gitWatermark: ancestor, gitColumn: ancestor};
    let phase = "fresh";
    let passed = false;
    let enabled = false;
    let afterIdle = false;
    const snap = (): Snap => {
      if (phase === "remote-b") return {...fresh, git: tipB};
      if (phase === "remote-b2" || phase === "paused") return {...fresh, git: tipB2};
      if (phase === "already-published") return {svn: "5", git: published, maps: "1", records: "4", watermark: "5", gitWatermark: published, gitColumn: published};
      if (phase === "settled") return {svn: "2", git: tipB2, maps: "1", records: "2", watermark: "1", gitWatermark: tipB2, gitColumn: tipB2};
      return {...fresh};
    };
    const fake: any = {
      createPair: async (name: string, options?: {enable?: boolean}) => {
        expect(options).toEqual({enable: false});
        expect(enabled).toBe(false);
        return {...pair, name, gitRepo: `lab/${name}`, svnUrl: `https://svn:8443/svn/${name}`};
      },
      api: async (method: string) => method === "GET" ? {status: 200, json: {enabled: false}} : {status: 200, json: {}},
      observedInspectionTip: async () => fault === "observed-tip" && (phase === "remote-b" || phase === "remote-b2") ? tipB : "absent",
      enableFixturePair: async () => {expect(phase).toBe("remote-b2"); enabled = true;},
      snap: async () => snap(),
      commitGit: async (_p: Pair, script: string) => {expect(enabled).toBe(false); expect(script).not.toContain("--amend"); phase = "remote-b"; return tipB;},
      commitGitLocal: async (_p: Pair, script: string) => {expect(enabled).toBe(false); expect(script).toContain("--amend"); phase = "remote-b2"; return tipB2;},
      gitCommitsSince: async (_p: Pair, ancestorSha: string) => {expect(ancestorSha).toBe(ancestor); return [tipB2];},
      triggerGit: async () => {expect(enabled).toBe(true); return 200;},
      svnBytes: async () => phase === "settled" ? "B\n" : "other\n",
      svnBytesOrMissing: async () => phase === "settled" ? "B\n" : null,
      sh: async (_service: string, sql: string) => {
        if (sql.includes(tipB) && !sql.includes(tipB2)) return fault === "late-b" && afterIdle ? "1" : "0";
        return phase === "settled" && sql.includes(tipB2) ? "1" : "0";
      },
      waitUntil: async (read: () => Promise<boolean>) => {
        phase = "paused";
        expect(await read()).toBe(false);
        phase = "already-published";
        expect(await read()).toBe(false);
        phase = "settled";
        expect(await read()).toBe(true);
      },
      expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {
        expect(phase).toBe("settled");
        await action();
        afterIdle = true;
      },
      pass: () => {passed = true;},
    };
    fake.appliedReceiptCount = (...args: unknown[]) => Lab.prototype.appliedReceiptCount.call(fake, ...(args as [Pair, "git_to_svn", string]));
    fake.waitOutboundGitHistory = (...args: unknown[]) => Lab.prototype.waitOutboundGitHistory.call(fake, ...(args as [Pair, Snap, string[], string, string]));
    const run = runCase(fake, {id: "GIT-PUBLISHED-REBASE-UNSYNCED-UNOBSERVED", title: "fixture", suite: "full"});
    if (fault === "none") {await run; expect(passed).toBe(true); expect(enabled).toBe(true);}
    else {await expect(run).rejects.toThrow(fault === "observed-tip" ? /inspection tip/ : /late receipt/); expect(passed).toBe(false);}
  });
}

test("cherry-pick publishes the descendant on the tracked branch", async () => {
  const ancestor = "a".repeat(40);
  const baseTip = "b".repeat(40);
  const later = "c".repeat(40);
  const descendant = "d".repeat(40);
  const fresh: Snap = {...initial, git: ancestor, gitWatermark: ancestor, gitColumn: ancestor};
  let phase = "fresh";
  let passed = false;
  const scripts: string[] = [];
  const snap = (): Snap => {
    if (phase === "base-synced") return {svn: "2", git: baseTip, maps: "1", records: "2", watermark: "1", gitWatermark: baseTip, gitColumn: baseTip};
    if (phase === "descendant-synced") return {svn: "4", git: descendant, maps: "1", records: "4", watermark: "1", gitWatermark: descendant, gitColumn: descendant};
    return {...fresh};
  };
  const fake: any = {
    createPair: async () => pair,
    snap: async () => snap(),
    commitGit: async (_p: Pair, script: string) => {
      scripts.push(script);
      if (script.includes("cherry-pick")) {
        expect(script).not.toContain("checkout -b pick");
        phase = "descendant-remote";
        return descendant;
      }
      phase = "base-remote";
      return baseTip;
    },
    gitCommitsSince: async (_p: Pair, ancestorSha: string) => ancestorSha === ancestor ? [baseTip] : [later, descendant],
    triggerGit: async () => 200,
    svnBytesOrMissing: async () => "picked\n",
    sh: async (_service: string, sql: string) => (phase === "base-synced" && sql.includes(baseTip)) || (phase === "descendant-synced" && (sql.includes(later) || sql.includes(descendant))) ? "1" : "0",
    waitUntil: async (read: () => Promise<boolean>) => {
      if (phase === "base-remote") {
        phase = "unchanged-main";
        expect(await read()).toBe(false);
        phase = "base-synced";
      } else {
        phase = "unchanged-main";
        expect(await read()).toBe(false);
        phase = "descendant-synced";
      }
      expect(await read()).toBe(true);
    },
    expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {await action();},
    pass: () => {passed = true;},
  };
  fake.appliedReceiptCount = (...args: unknown[]) => Lab.prototype.appliedReceiptCount.call(fake, ...(args as [Pair, "git_to_svn", string]));
  fake.waitOutboundGitHistory = (...args: unknown[]) => Lab.prototype.waitOutboundGitHistory.call(fake, ...(args as [Pair, Snap, string[], string, string]));
  await runCase(fake, {id: "GIT-CHERRY-PICK-NEW", title: "fixture", suite: "full"});
  expect(passed).toBe(true);
  expect(scripts.some(script => script.includes("cherry-pick") && script.includes("HEAD~1"))).toBe(true);
});

test("an unchanged tracked branch is not a cherry-pick publication", async () => {
  const ancestor = "a".repeat(40);
  const baseTip = "b".repeat(40);
  const fresh: Snap = {...initial, git: ancestor, gitWatermark: ancestor, gitColumn: ancestor};
  let passed = false;
  let calls = 0;
  const fake: any = {
    createPair: async () => pair,
    snap: async () => calls < 2 ? {...fresh, svn: "2", git: baseTip, records: "2", gitWatermark: baseTip, gitColumn: baseTip} : {...fresh, git: baseTip, svn: "2", records: "2", gitWatermark: baseTip, gitColumn: baseTip},
    commitGit: async () => {calls++; return baseTip;},
    gitCommitsSince: async () => [baseTip],
    triggerGit: async () => 200,
    svnBytesOrMissing: async () => "picked\n",
    sh: async () => "1",
    waitUntil: async (read: () => Promise<boolean>) => {expect(await read()).toBe(true);},
    pass: () => {passed = true;},
  };
  fake.appliedReceiptCount = (...args: unknown[]) => Lab.prototype.appliedReceiptCount.call(fake, ...(args as [Pair, "git_to_svn", string]));
  fake.waitOutboundGitHistory = async () => fake.snap();
  await expect(runCase(fake, {id: "GIT-CHERRY-PICK-NEW", title: "fixture", suite: "full"})).rejects.toThrow(/did not advance/);
  expect(passed).toBe(false);
});

test("rejected repeat webhook is not an idle result", async () => {
  await expect(requireRepeatIdle({triggerGit: async () => 500, expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {await action();}} as unknown as Lab, pair)).rejects.toThrow(/repeat webhook 500/);
  let status = 0;
  await requireRepeatIdle({triggerGit: async () => {status = 200; return 200;}, expectNoWrite: async (_p: Pair, action: () => Promise<void>) => {await action();}} as unknown as Lab, pair);
  expect(status).toBe(200);
});

test("an already-published pair cannot start the unobserved rebase", async () => {
  const published = "c".repeat(40);
  let waited = false;
  let passed = false;
  const fake: any = {
    createPair: async (name: string) => ({...pair, name}),
    snap: async () => ({svn: "5", git: published, maps: "1", records: "4", watermark: "5", gitWatermark: published, gitColumn: published}),
    commitGit: async () => {throw new Error("commit on a reused pair");},
    waitUntil: async () => {waited = true;},
    pass: () => {passed = true;},
  };
  await expect(runCase(fake, {id: "GIT-PUBLISHED-REBASE-UNSYNCED-UNOBSERVED", title: "fixture", suite: "full"})).rejects.toThrow(/fresh import/);
  expect(waited).toBe(false);
  expect(passed).toBe(false);
});

for (const id of ["PAIR-CANCEL-IMPORT", "PAIR-CANCEL-RESTART-GENERATION"]) {
  for (const fault of ["none", "missing-operation", "mismatch", "terminal", "retained-message", "http", "restart-started", "restart-unexpected-success", "restart-server-error", "restart-baseline", "restart-missing-hold", "restart-changed-operation", "restart-completed", "restart-hold-moved"]) {
    test(`${id} cancels only its started operation: ${fault}`, async () => {
      const calls: string[] = [];
      let passed = "";
      let marked = "";
      const fake: any = {
        createPair: async (name: string, options: unknown) => {
          expect(name).toBe(labPairKey(id));
          expect(options).toEqual({enable: false, settle: false});
          return fault === "missing-operation" ? {...pair, name} : {...pair, name, importOperationId: "op-live"};
        },
        api: async (method: string, path: string) => {
          calls.push(`${method} ${path}`);
          if (path === `/api/repos/${pair.id}/import/op-live/cancel`) {
            if (fault === "mismatch") return {status: 200, text: "", json: {ok: true, operation_id: "op-other", lifecycle: "cancel_requested", message: "cancellation durably requested; worker still stopping"}};
            if (fault === "terminal") return {status: 200, text: "", json: {ok: true, operation_id: "op-live", lifecycle: "completed", message: "terminal outcome retained"}};
            if (fault === "retained-message") return {status: 200, text: "", json: {ok: true, operation_id: "op-live", lifecycle: "cancel_requested", message: "terminal outcome retained"}};
            if (fault === "http") return {status: 400, text: "exact operation ID required", json: {error: "exact operation ID required"}};
            return {status: 200, text: "", json: {ok: true, operation_id: "op-live", lifecycle: "cancel_requested", message: "cancellation durably requested; worker still stopping"}};
          }
          if (method === "GET" && path === `/api/repos/${pair.id}/import/status`) {
            const afterRestart = calls.some(call => call === `POST /api/repos/${pair.id}/import`);
            if (!afterRestart && fault === "restart-missing-hold") return {status: 200, text: "", json: {lifecycle: "cancel_requested"}};
            if (!afterRestart && fault === "restart-changed-operation") return {status: 200, text: "", json: {operation_id: "op-other", lifecycle: "cancel_requested"}};
            if (!afterRestart && fault === "restart-completed") return {status: 200, text: "", json: {operation_id: "op-live", lifecycle: "completed"}};
            if (afterRestart && fault === "restart-hold-moved") return {status: 200, text: "", json: {operation_id: "op-other", lifecycle: "cancel_requested"}};
            return {status: 200, text: "", json: {operation_id: "op-live", lifecycle: "cancel_requested"}};
          }
          if (path === `/api/repos/${pair.id}/import`) {
            if (fault === "restart-started") return {status: 200, text: "", json: {operation_id: "op-new", lifecycle: "queued"}};
            if (fault === "restart-unexpected-success") return {status: 200, text: "repository import is active or held for reconciliation", json: {error: "repository import is active or held for reconciliation"}};
            if (fault === "restart-server-error") return {status: 500, text: "repository import is active or held for reconciliation", json: {error: "repository import is active or held for reconciliation"}};
            if (fault === "restart-baseline") return {status: 400, text: "repository import baseline is not pending", json: {error: "repository import baseline is not pending"}};
            return {status: 400, text: "repository import is active or held for reconciliation", json: {error: "repository import is active or held for reconciliation"}};
          }
          return {status: 400, text: "exact operation ID required", json: {error: "exact operation ID required"}};
        },
        pass: (reason: string) => {passed = reason;},
        mark: (status: string, reason: string, qualification = "") => {marked = `${status} ${qualification} ${reason}`;},
      };
      const run = runCase(fake, {id, title: "fixture", suite: "full"});
      if (fault === "missing-operation") {
        await expect(run).rejects.toThrow(/no import operation id/);
        expect(calls).toEqual([]);
        expect(passed).toBe("");
        expect(marked).toBe("");
      } else if (fault === "none" && id === "PAIR-CANCEL-IMPORT") {
        await run;
        expect(calls).toEqual([`POST /api/repos/${pair.id}/import/op-live/cancel`]);
        expect(passed).toBe("");
        expect(marked).toContain("PARTIAL");
        expect(marked).toContain("UNQUALIFIED");
        expect(marked).not.toContain("PASS");
      } else if (fault === "none" && id === "PAIR-CANCEL-RESTART-GENERATION") {
        await run;
        expect(calls).toEqual([
          `POST /api/repos/${pair.id}/import/op-live/cancel`,
          `GET /api/repos/${pair.id}/import/status`,
          `POST /api/repos/${pair.id}/import`,
          `GET /api/repos/${pair.id}/import/status`,
        ]);
        expect(passed).toBe("");
        expect(marked).toContain("PARTIAL");
        expect(marked).toContain("UNQUALIFIED");
        expect(marked).toContain("op-live");
        expect(marked).toContain("400");
        expect(marked).not.toContain("PASS");
      } else if (id === "PAIR-CANCEL-IMPORT" && fault.startsWith("restart-")) {
        await run;
        expect(calls).toEqual([`POST /api/repos/${pair.id}/import/op-live/cancel`]);
        expect(passed).toBe("");
        expect(marked).toContain("PARTIAL");
        expect(marked).toContain("UNQUALIFIED");
        expect(marked).not.toContain("PASS");
      } else {
        await expect(run).rejects.toThrow();
        expect(passed).toBe("");
        expect(marked).toBe("");
        expect(calls[0]).toBe(`POST /api/repos/${pair.id}/import/op-live/cancel`);
      }
      expect(calls.some(call => /\/import\/cancel$/.test(call))).toBe(false);
    });
  }
}

for (const fault of ["ordered", "duplicate-receipt", "unordered-revisions", "current-bytes-after-repeat", "checkpoints-after-repeat"]) {
  test(`linear publication runCase ${fault}`, async () => {
    const shas = ["b".repeat(40), "c".repeat(40), "d".repeat(40)];
    const tip = shas[2];
    let phase = "publish";
    let passed = "";
    const rows = fault === "duplicate-receipt"
      ? [{git_sha: shas[0], svn_rev: "2"}, {git_sha: shas[0], svn_rev: "3"}, {git_sha: shas[1], svn_rev: "4"}, {git_sha: shas[2], svn_rev: "5"}]
      : fault === "unordered-revisions"
        ? [{git_sha: shas[0], svn_rev: "5"}, {git_sha: shas[1], svn_rev: "4"}, {git_sha: shas[2], svn_rev: "6"}]
        : [{git_sha: shas[0], svn_rev: "2"}, {git_sha: shas[1], svn_rev: "3"}, {git_sha: shas[2], svn_rev: "4"}];
    const settled = {svn: "4", git: tip, maps: "1", records: "4", watermark: "1", gitWatermark: tip, gitColumn: tip};
    const fake: any = {
      createPair: async () => pair,
      snap: async () => phase === "after" && fault === "checkpoints-after-repeat" ? {...settled, gitWatermark: "e".repeat(40)} : settled,
      commitGit: async () => tip,
      gitCommitsSince: async () => shas,
      triggerGit: async () => 200,
      appliedGitToSvn: async () => rows,
      svnBytesForRevisions: async () => ["A\n", "B\n", "C\n"],
      svnBytes: async () => phase === "after" && fault === "current-bytes-after-repeat" ? "CORRUPT\n" : "C\n",
      expectNoWrite: async (_ignored: Pair, action: () => Promise<void>) => { await action(); phase = "after"; },
      waitUntil: async (read: () => Promise<boolean>) => { if (!await read()) throw new Error("publication did not settle"); },
      pass: (reason: string) => { passed = reason; },
      mark: () => { throw new Error("linear publication must not mark over a failed oracle"); },
    };
    const run = runCase(fake, {id: "GIT-MULTI-COMMIT-LINEAR", title: "fixture", suite: "full"});
    if (fault === "ordered") {
      await run;
      expect(passed).toMatch(/receipt/);
      expect(passed).not.toMatch(/CORRUPT/);
    } else {
      await expect(run).rejects.toThrow(/duplicate revision mappings|unordered revision mappings|final bytes|final directional checkpoints/);
      expect(passed).toBe("");
    }
  });
}

function linearLab(fault: "progress" | "incomplete" | "duplicate-receipt" | "unordered-revisions") {
  const shas = ["b".repeat(40), "c".repeat(40), "d".repeat(40)];
  const tip = shas[2];
  const settled = {svn: "4", git: tip, maps: "1", records: "4", watermark: "1", gitWatermark: tip, gitColumn: tip};
  const early = {...settled, git: "a".repeat(40), gitWatermark: "a".repeat(40), gitColumn: "a".repeat(40)};
  const complete = [
    {git_sha: shas[0], svn_rev: "2"},
    {git_sha: shas[1], svn_rev: "3"},
    {git_sha: shas[2], svn_rev: "4"},
  ];
  let reads = 0;
  let passed = "";
  const fake: any = {
    createPair: async () => pair,
    publicationWaitTimeout: fault === "incomplete" ? 1_200 : fault === "progress" ? undefined : 5_000,
    snap: async () => fault === "progress" && reads < 2 ? early : settled,
    commitGit: async () => tip,
    gitCommitsSince: async () => shas,
    triggerGit: async () => 200,
    appliedGitToSvn: async () => {
      reads += 1;
      if (fault === "duplicate-receipt") return [complete[0], {git_sha: shas[0], svn_rev: "3"}, complete[1], complete[2]];
      if (fault === "unordered-revisions") return [{git_sha: shas[0], svn_rev: "5"}, {git_sha: shas[1], svn_rev: "4"}, {git_sha: shas[2], svn_rev: "6"}];
      if (fault === "incomplete") return reads === 1 ? [] : [complete[0]];
      if (reads === 1) return [];
      if (reads === 2) return [complete[0]];
      return complete;
    },
    svnBytesForRevisions: async () => ["A\n", "B\n", "C\n"],
    svnBytes: async () => "C\n",
    expectNoWrite: async (_ignored: Pair, action: () => Promise<void>) => { await action(); },
    waitUntil: (read: () => Promise<boolean>, timeout?: number) => Lab.prototype.waitUntil.call(fake, read, timeout),
    pass: (reason: string) => { passed = reason; },
    mark: () => { throw new Error("linear publication must not mark over a failed oracle"); },
    reads: () => reads,
    passed: () => passed,
  };
  return fake;
}

test("real waitUntil retries a pending receipt predicate until it completes", async () => {
  const shas = ["b".repeat(40), "c".repeat(40), "d".repeat(40)];
  let reads = 0;
  await Lab.prototype.waitUntil.call({}, async () => {
    reads += 1;
    const rows = reads === 1 ? [] : reads === 2 ? [{git_sha: shas[0], svn_rev: "2"}] : [
      {git_sha: shas[0], svn_rev: "2"},
      {git_sha: shas[1], svn_rev: "3"},
      {git_sha: shas[2], svn_rev: "4"},
    ];
    const evidence = linearReceiptEvidence(shas, rows);
    if (evidence.duplicate) throw new Error("duplicate revision mappings");
    if (evidence.unordered) throw new Error("unordered revision mappings");
    return reads >= 3 && shas.every(sha => evidence.receipts[sha] === 1);
  }, 8_000);
  expect(reads).toBe(3);
});

test("real waitUntil timeout on a permanently pending receipt is not success", async () => {
  let reads = 0;
  const shas = ["b".repeat(40), "c".repeat(40), "d".repeat(40)];
  await expect(Lab.prototype.waitUntil.call({}, async () => {
    reads += 1;
    const evidence = linearReceiptEvidence(shas, []);
    if (evidence.duplicate) throw new Error("duplicate revision mappings");
    if (evidence.unordered) throw new Error("unordered revision mappings");
    return false;
  }, 1_200)).rejects.toThrow(/Timeout 1200ms exceeded/);
  expect(reads).toBeGreaterThan(1);
});

test("linear publication runCase polls empty, then a prefix, then the complete tree", async () => {
  test.setTimeout(20_000);
  const fake = linearLab("progress");
  await runCase(fake, {id: "GIT-MULTI-COMMIT-LINEAR", title: "fixture", suite: "full"});
  expect(fake.passed()).toMatch(/receipt/);
  expect(fake.reads()).toBeGreaterThanOrEqual(3);
});

test("linear publication runCase timeout on a pending prefix is not a PASS", async () => {
  test.setTimeout(15_000);
  const fake = linearLab("incomplete");
  await expect(runCase(fake, {id: "GIT-MULTI-COMMIT-LINEAR", title: "fixture", suite: "full"})).rejects.toThrow(/Timeout 1200ms exceeded/);
  expect(fake.passed()).toBe("");
  expect(fake.reads()).toBeGreaterThan(1);
});

for (const fault of ["duplicate-receipt", "unordered-revisions"] as const) {
  test(`linear publication real wait rejects ${fault} immediately`, async () => {
    const started = Date.now();
    const fake = linearLab(fault);
    await expect(runCase(fake, {id: "GIT-MULTI-COMMIT-LINEAR", title: "fixture", suite: "full"})).rejects.toThrow(
      fault === "duplicate-receipt" ? /duplicate revision mappings/ : /unordered revision mappings/,
    );
    expect(fake.passed()).toBe("");
    expect(Date.now() - started).toBeLessThan(4_000);
  });
}

test("login error locator excludes the LDAP domain and requires an actual form error", async ({page}) => {
  await page.setContent(`<div><span>(lab.invalid)</span></div><form><div class="border-red-700"><div><svg></svg><span>invalid username or password</span></div></div><input name="username"><input type="password"><button>Sign in</button></form>`);
  await expect(page.getByText(/invalid|failed|unauthorized|incorrect/i)).toHaveCount(2);
  await expect(loginError(page)).toHaveCount(1);
  await expect(loginError(page)).toHaveText("invalid username or password");
  await page.locator("form .border-red-700").evaluate(node => node.remove());
  await expect(loginError(page)).toHaveCount(0);
  await expect(page.getByText("(lab.invalid)", {exact: true})).toBeVisible();
});

// Pair refresh: the harness accepts only the documented refusal, and only a
// complete read-only preview bound to the observed remote tips.
test("refresh refusal oracle accepts the exact documented 400 and nothing else", async () => {
  const {expectRefreshRefusal, REFRESH_REFUSES_NETWORK_SVN, REANCHOR_NEEDS_APPROVAL} = await import("../../playwright/handlers.ts");
  expect(REFRESH_REFUSES_NETWORK_SVN).toBe("refresh refuses a non-local SVN URL");
  expect(REANCHOR_NEEDS_APPROVAL).toBe("reanchor requires an explicit approval digest");
  const child: Pair = {...pair, id: "child", parentId: pair.id, gitBranch: "feature", svnBranch: "branches/feature"};
  const lab = (status: number, json: unknown) => ({
    observation: () => undefined,
    api: async (method: string, path: string) => {
      expect(`${method} ${path}`).toBe("POST /api/repos/child/refresh");
      return {status, json, text: JSON.stringify(json)};
    },
  }) as unknown as Lab;
  const body = {operation: "update_pair_from_parent", execute: true};
  await expectRefreshRefusal(lab(400, {error: REFRESH_REFUSES_NETWORK_SVN}), child, body, REFRESH_REFUSES_NETWORK_SVN);
  await expectRefreshRefusal(lab(400, {error: "unknown_refresh_operation: merge"}), child, body, /^unknown_refresh_operation: /);
  for (const [status, json] of [
    [200, {mode: "executed"}], [202, {error: REFRESH_REFUSES_NETWORK_SVN}], [500, {error: REFRESH_REFUSES_NETWORK_SVN}],
    [400, {error: "some other refusal"}], [400, {}], [400, null], [409, {error: REFRESH_REFUSES_NETWORK_SVN}],
  ] as Array<[number, unknown]>) {
    await expect(expectRefreshRefusal(lab(status, json), child, body, REFRESH_REFUSES_NETWORK_SVN), `${status} ${JSON.stringify(json)}`).rejects.toThrow();
  }
});

test("refresh preview oracle rejects an executed, unpinned or misdirected plan", async () => {
  const {assertRefreshPreview} = await import("../../playwright/handlers.ts");
  const parent: Pair = {...pair, id: "parent", svnUrl: "https://svn/svn/fixture"};
  const child: Pair = {...parent, id: "child", parentId: parent.id, gitBranch: "feature", svnBranch: "branches/feature"};
  const heads = {"refs/heads/main": "a".repeat(40), "refs/heads/feature": "b".repeat(40)};
  const digest = "d".repeat(64);
  const plan = () => ({
    mode: "preview", operation: "update_pair_from_parent", executed: false, published: false, durable_job_started: false,
    pair_id: "child", parent_id: "parent", plan_digest: digest, plan_id: digest,
    approval: {eligible: false, reason: "preview_is_not_an_approval", binds_to: "plan_digest"},
    git: {pair_branch: "feature", parent_branch: "main", pair_tip: heads["refs/heads/feature"], parent_tip: heads["refs/heads/main"]},
    svn: {pair_path: "branches/feature", parent_path: "trunk", pair_url: "https://svn/svn/fixture/branches/feature",
      parent_url: "https://svn/svn/fixture/trunk", uuid: "uuid-1", pair_uuid: "uuid-1"},
    intended_result: {operation: "update_pair_from_parent", executed: false, preserves_published_git_commits: true,
      preserves_published_svn_revisions: true, discards_unsynced_work: false, rewrites_svn_revisions: false, force_push_auto_rebase: false},
    inspection: {external_git_writes: false, external_svn_writes: false, checkpoint_mutation: false, durable_job_started: false},
    execute_status: "refresh_service", reanchor_status: "refresh_service",
  });
  assertRefreshPreview(plan(), child, parent, heads);
  const faults: Array<[string, (value: any) => void]> = [
    ["executed", value => { value.executed = true; }],
    ["published", value => { value.published = true; }],
    ["job-started", value => { value.durable_job_started = true; }],
    ["approval-eligible", value => { value.approval.eligible = true; }],
    ["other-pair", value => { value.pair_id = "parent"; }],
    ["stale-pair-tip", value => { value.git.pair_tip = "c".repeat(40); }],
    ["stale-parent-tip", value => { value.git.parent_tip = "c".repeat(40); }],
    ["wrong-svn-path", value => { value.svn.pair_url = "https://svn/svn/fixture/trunk"; }],
    ["short-digest", value => { value.plan_digest = "d".repeat(40); value.plan_id = value.plan_digest; }],
    ["id-not-digest", value => { value.plan_id = "e".repeat(64); }],
    ["no-uuid", value => { value.svn.uuid = ""; value.svn.pair_uuid = ""; }],
    ["foreign-uuid", value => { value.svn.pair_uuid = "uuid-2"; }],
    ["git-write", value => { value.inspection.external_git_writes = true; }],
    ["svn-write", value => { value.inspection.external_svn_writes = true; }],
    ["checkpoint-write", value => { value.inspection.checkpoint_mutation = true; }],
    ["discards-work", value => { value.intended_result.discards_unsynced_work = true; }],
    ["rewrites-svn", value => { value.intended_result.rewrites_svn_revisions = true; }],
    ["force-push", value => { value.intended_result.force_push_auto_rebase = true; }],
  ];
  for (const [name, change] of faults) {
    const value = plan(); change(value);
    expect(() => assertRefreshPreview(value, child, parent, heads), name).toThrow();
  }
});

test("profile rows are run by the profile invocation only, and the catalog marks exactly the archive cases", async () => {
  const {readFileSync} = await import("node:fs");
  const lab = join(process.cwd(), "tests/acceptance-lab");
  const catalog = JSON.parse(readFileSync(join(lab, "catalog/operations.json"), "utf8"));
  const marked = catalog.operations.filter((op: any) => op.profile !== undefined);
  expect(marked.map((op: any) => op.id).sort()).toEqual(["LAB_PAIR_DELETE_GIT_SIDE_ONLY", "LAB_PAIR_DELETE_SIDE_REFUSED_DURING_SYNC",
    "LAB_PAIR_DELETE_SIDE_UNAUTHORIZED", "LAB_PAIR_DELETE_SVN_SIDE_ONLY"]);
  expect(marked.every((op: any) => op.profile === "archive199_manual_poll" && op.suite === "full" && op.disposition === "execute")).toBe(true);
  const spec = readFileSync(join(lab, "specs/catalog.spec.ts"), "utf8");
  expect(spec).toContain('const profile = process.env.ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL === "1" ? "archive199_manual_poll" : "";');
  expect(spec).toContain('&& ((operation as { profile?: string }).profile ?? "") === profile);');
  const launcher = readFileSync(join(process.cwd(), "scripts/acceptance-lab.sh"), "utf8");
  expect(launcher).toContain('if [ "${ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL:-}" = "1" ]; then\n    args+=(--profile archive199_manual_poll)\n  fi');
  const workflow = readFileSync(join(process.cwd(), ".github/workflows/acceptance-lab.yml"), "utf8");
  expect(workflow.match(/ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL: "1"/g)).toHaveLength(1);
  expect(workflow.match(/--profile-evidence profile-evidence/g)).toHaveLength(2);
  expect(workflow).toMatch(/^on:\n  workflow_dispatch:\n/m);
  expect(workflow).toMatch(/^permissions:\n  contents: read\n\n/m);
  expect(workflow).not.toMatch(/^\s*(push|pull_request|pull_request_target|schedule):/m);
  expect(workflow).not.toMatch(/\$\{\{\s*secrets\./);
});

// GIT-MERGE-DAG: the first new SVN revision is not the end of the publication.
const mergePair: Pair = {id: "merge-fixture", name: "pgitmergedag", svnUrl: "https://unused/svn/pgitmergedag", gitRepo: "lab/pgitmergedag"};
const [base, side, main, merge] = ["a", "b", "c", "d"].map(letter => letter.repeat(40));
const mergeBefore: Snap = {svn: "1", git: base, maps: "1", records: "1", watermark: "1", gitWatermark: base, gitColumn: base};

// The daemon's progress, one step per snapshot read: nothing, then the side
// commit as r2, then the main commit as r3 with both checkpoints on the merge.
function mergeLab(steps: number, duplicate = false, mergeRevision = "", lagging?: "gitColumn" | "gitWatermark") {
  let reads = 0;
  const step = () => Math.min(reads, steps);
  const fake: any = {
    gitCommitsSince: async () => [side, main, merge],
    snap: async (): Promise<Snap> => {
      reads += 1;
      const at = step();
      if (at < 2) return {...mergeBefore, git: merge};
      if (at === 2) return {...mergeBefore, git: merge, svn: "2", records: "2"};
      const settled = {svn: "3", git: merge, maps: "1", records: "3", watermark: "1", gitWatermark: merge, gitColumn: merge};
      if (lagging && at === 3) settled[lagging] = base;
      return settled;
    },
    appliedGitToSvn: async () => [
      ...(step() >= 2 ? [{git_sha: side, svn_rev: "2"}] : []),
      ...(step() >= 3 ? [{git_sha: main, svn_rev: "3"}] : []),
      ...(duplicate && step() >= 3 ? [{git_sha: side, svn_rev: "4"}] : []),
      ...(mergeRevision && step() >= 3 ? [{git_sha: merge, svn_rev: mergeRevision}] : []),
    ],
    svnBytesOrMissing: async (_pair: Pair, path: string) => path === "side.txt" ? (step() >= 2 ? "side\n" : null) : (step() >= 3 ? "main\n" : null),
    svnRevisionLog: async (_pair: Pair, revision: string) => `<path action="A">/trunk/${revision === "2" ? "side" : "main"}.txt</path>`,
    waitUntil: (read: () => Promise<boolean>) => Lab.prototype.waitUntil.call(fake, read, 6_000),
    observation: () => undefined,
    reads: () => reads,
  };
  return fake as Lab & {reads: () => number};
}

test("merge DAG settle waits past the first SVN revision for both parents and the merge checkpoint", async () => {
  const fake = mergeLab(3);
  expect(await requireMergeDagPublished(fake, mergePair, mergeBefore, merge)).toEqual({side: "2", main: "3"});
  // The first revision alone (the old wait) was reached two reads earlier.
  expect(fake.reads()).toBeGreaterThanOrEqual(3);
});

for (const lagging of ["gitColumn", "gitWatermark"] as const) {
  test(`merge DAG settle waits for ${lagging} even with both parent receipts and bytes`, async () => {
    const fake = mergeLab(4, false, "", lagging);
    expect(await requireMergeDagPublished(fake, mergePair, mergeBefore, merge)).toEqual({side: "2", main: "3"});
    expect(fake.reads()).toBeGreaterThanOrEqual(4);
  });
}

test("merge DAG settle is not satisfied by the first SVN revision alone", async () => {
  test.setTimeout(20_000);
  await expect(requireMergeDagPublished(mergeLab(2), mergePair, mergeBefore, merge)).rejects.toThrow(/merge DAG not published before the repeat baseline/);
});

test("merge DAG settle requires a revision for the merge commit to follow both parents", async () => {
  // Written after both parents: topological order holds.
  expect(await requireMergeDagPublished(mergeLab(3, false, "4"), mergePair, mergeBefore, merge)).toEqual({side: "2", main: "3"});
  // Written before a parent it descends from.
  await expect(requireMergeDagPublished(mergeLab(3, false, "1"), mergePair, mergeBefore, merge)).rejects.toThrow(/the merge commit was written to SVN as r1, not after its parents r2 and r3/);
});

test("merge DAG settle rejects a merged commit written twice", async () => {
  await expect(requireMergeDagPublished(mergeLab(3, true), mergePair, mergeBefore, merge)).rejects.toThrow(/more than one applied receipt/);
});
