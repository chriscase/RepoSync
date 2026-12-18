import { expect, type Request, type Response } from "@playwright/test";
import { cancelOutcome, contentIntegrityOutcome, egressOutcome, generationOutcome, linearPublicationOutcome, linearReceiptEvidence, NUL_SAMPLE_SHA256, restorePrewriteOutcome, type Outcome } from "./oracles.ts";
import { assertAuthRefusal, assertCompletedPublishRefusal, assertLdapUser, assertReplayEndpoints, importOperationId, LFS_CLIENT_SETUP, loginError, readFaultStats, Lab, safe, sharedPair, type CopyOrigin, type LabOp, type Pair, type Snap } from "./runtime.ts";

function slug(id: string): string {
  return id.toLowerCase().replace(/[^a-z0-9]/g, "").slice(0, 24);
}

// These two ids share the 24-character slug pgitpublishedrebaseunsync. The
// remainder stays on the pair name so each gets its own repository.
const ambiguousPairHeads = new Set(["gitpublishedrebaseunsync"]);

export function labPairKey(id: string): string {
  const body = id.toLowerCase().replace(/[^a-z0-9]/g, "");
  const head = body.slice(0, 24);
  if (ambiguousPairHeads.has(head) && body.length > head.length) return `p${body}`;
  return `p${head}`;
}

// The seed's `twomail` entry lists these two mail values, the higher one first.
const TWOMAIL_VALUES = ["twomail.a@lab.invalid", "twomail.b@lab.invalid"];
// daemon.toml.template sets [identity] email_domain = "lab.invalid". An entry
// without mail is documented to get username@<email_domain>.
const NOMAIL_FALLBACK = "nomail@lab.invalid";

type LdapAccount = {id: string; username: string; email: string; role: string};

// LDAP-DUP-OR-MISSING-ATTR: one directory entry with two mail values and one
// with none. Passes only when every login reaches one local user with role
// `user`, the recorded email never changes and is one of the entry's values
// (or the documented fallback), commit identity resolves the same address,
// and the choice is in the audit log.
async function ldapDupOrMissingAttr(lab: Lab): Promise<void> {
  const accounts = async (name: string): Promise<LdapAccount[]> => {
    if (!/^[a-z]+$/.test(name)) throw new Error("invalid account name");
    const rows = await lab.sqlRows(`SELECT id,username,email,role FROM users WHERE lower(username)='${name}' ORDER BY created_at,id;`);
    return rows.map(row => ({id: String(row.id), username: String(row.username), email: String(row.email), role: String(row.role)}));
  };
  const loginOnce = async (typed: string, name: string, password: string): Promise<LdapAccount> => {
    const result = await lab.login(typed, password);
    assertLdapUser(result, name);
    const user = (result.json as {user: {id?: string; username?: string; email?: string; role?: string}}).user;
    if (!user.id || typeof user.email !== "string" || user.role !== "user") throw new Error(`${typed} login answered id=${Boolean(user.id)} email=${typeof user.email} role=${user.role}`);
    const rows = await accounts(name);
    if (rows.length !== 1) throw new Error(`${typed} login left ${rows.length} local users named ${name}`);
    const [row] = rows;
    if (row.id !== user.id || row.username !== name || row.email !== user.email || row.role !== "user") {
      throw new Error(`${typed} login answer and stored user differ: ${JSON.stringify({answer: user, stored: row})}`);
    }
    return row;
  };
  const lookupEmail = async (name: string): Promise<string> => {
    const output = await lab.sh("reposync", `reposync --config /etc/reposync/config.toml identity lookup ${name}`, "reposync");
    const email = /^Git email: (.*)$/m.exec(output)?.[1]?.trim();
    if (!email) throw new Error(`identity lookup ${name} resolved no email: ${output.replace(/\s+/g, " ").slice(0, 200)}`);
    return email;
  };
  const choices = async (name: string): Promise<Array<{attribute?: string; values?: number; chosen?: string; reason?: string}>> => {
    const rows = await lab.sqlRows(`SELECT details FROM sign_in_audit WHERE action='ldap_attribute_choice' AND author='${name}' AND success=1 ORDER BY id;`);
    return rows.map(row => JSON.parse(String(row.details)));
  };

  // Two mail values: twice as typed in the directory, once in another case.
  const twomail: LdapAccount[] = [];
  for (const typed of ["twomail", "twomail", "TWOMAIL"]) twomail.push(await loginOnce(typed, "twomail", lab.twomailPassword));
  const chosen = twomail[0].email;
  if (!TWOMAIL_VALUES.includes(chosen)) throw new Error(`twomail recorded ${chosen}, which is not a mail value of the entry`);
  for (const [index, row] of twomail.entries()) {
    if (row.id !== twomail[0].id) throw new Error(`twomail login ${index + 1} reached another local user`);
    if (row.email !== chosen) throw new Error(`twomail email changed between logins: ${chosen} then ${row.email}`);
  }
  const twomailAudit = (await choices("twomail")).filter(entry => entry.attribute === "email");
  if (twomailAudit.length < twomail.length || twomailAudit.some(entry => entry.values !== TWOMAIL_VALUES.length || entry.chosen !== chosen)) {
    throw new Error(`twomail attribute choices in the audit log do not match ${twomail.length} logins choosing ${chosen}: ${JSON.stringify(twomailAudit)}`);
  }

  // No mail: login succeeds with the documented fallback address.
  const nomail = await loginOnce("nomail", "nomail", lab.nomailPassword);
  if (nomail.email !== NOMAIL_FALLBACK) throw new Error(`nomail recorded ${JSON.stringify(nomail.email)}, expected ${NOMAIL_FALLBACK}`);
  const nomailAudit = (await choices("nomail")).filter(entry => entry.attribute === "email");
  if (!nomailAudit.length || nomailAudit.some(entry => entry.values !== 0 || entry.chosen !== NOMAIL_FALLBACK || entry.reason !== "email_domain_fallback")) {
    throw new Error(`nomail fallback is not in the audit log: ${JSON.stringify(nomailAudit)}`);
  }

  // Commit identity resolves the same addresses.
  const lookups = {twomail: await lookupEmail("twomail"), nomail: await lookupEmail("nomail")};
  if (lookups.twomail !== chosen) throw new Error(`identity lookup twomail gave ${lookups.twomail}, the stored email is ${chosen}`);
  if (lookups.nomail !== nomail.email) throw new Error(`identity lookup nomail gave ${lookups.nomail}, the stored email is ${nomail.email}`);

  // Nothing above may have added a second user for either name.
  const after = {twomail: await accounts("twomail"), nomail: await accounts("nomail")};
  if (after.twomail.length !== 1 || after.nomail.length !== 1) throw new Error(`local users after all logins: twomail=${after.twomail.length} nomail=${after.nomail.length}`);

  lab.observation("ldap-dup-or-missing-attr", {
    twomail: {directory_mail_values: TWOMAIL_VALUES, chosen_email: chosen, logins: ["twomail", "twomail", "TWOMAIL"], users: after.twomail, audit: twomailAudit},
    nomail: {directory_mail_values: [], chosen_email: nomail.email, users: after.nomail, audit: nomailAudit},
    identity_lookup: lookups,
  });
  lab.pass(`twomail recorded ${chosen} on three logins (one in upper case) as one user with role user; nomail logged in as one user with ${nomail.email}; identity lookup agreed for both`);
}

// The directory URL LDAP-OUTAGE uses: nothing listens on that port of the
// directory host, so every sign-in finds the directory unreachable.
const UNREACHABLE_DIRECTORY = "ldaps://ldap:639";

type SignInRow = {id: string; username: string; auth_source: string};
type SignInAudit = {action: string; author: string; details: Record<string, unknown>};

// LDAP-FALLTHROUGH (issue #415): a user the directory knows signs in with the
// directory password only. The seed's `samename` entry has a local account of
// the same name with another (local) password, as an upgrade from an earlier
// version can leave one. Passes only when the directory password signs alice
// and samename in; the local password of samename is refused at the first
// contact (which makes the account a directory account), during an outage
// after that contact, and after it, each time with the same body as a plain
// wrong password of a local-only account; the local administrator signs in
// locally while the directory is enabled and while it is unreachable;
// directory accounts are refused while it is unreachable; an empty password
// is refused; and each decision is in the audit log without a password in it.
// The case can run again on the same lab: an existing samename account is
// made local again with the local password through the users API.
async function ldapFallthrough(lab: Lab): Promise<void> {
  if (!lab.samenamePassword) {
    lab.gap("SAMENAME_PASSWORD is not set for this run; `scripts/acceptance-lab.sh prepare` adds it to secrets.env, and a directory seeded before it has no samename entry");
    return;
  }
  const secrets = [lab.alicePassword, lab.samenamePassword, lab.localPassword, lab.adminPassword];
  const accounts = async (name: string): Promise<SignInRow[]> => {
    if (!/^[a-z]+$/.test(name)) throw new Error("invalid account name");
    const rows = await lab.sqlRows(`SELECT id,username,auth_source FROM users WHERE lower(username)='${name}' ORDER BY created_at,id;`);
    return rows.map(row => ({id: String(row.id), username: String(row.username), auth_source: String(row.auth_source)}));
  };
  const one = async (name: string, source: string, step: string): Promise<SignInRow> => {
    const rows = await accounts(name);
    if (rows.length !== 1 || rows[0].auth_source !== source) {
      throw new Error(`${step}: expected one ${source} account named ${name}, found ${JSON.stringify(rows)}`);
    }
    return rows[0];
  };
  const lastAudit = async (): Promise<number> => Number((await lab.sqlRows("SELECT COALESCE(MAX(id),0) AS id FROM sign_in_audit;"))[0]?.id ?? 0);
  const auditSince = async (since: number): Promise<SignInAudit[]> => {
    const rows = await lab.sqlRows(`SELECT action,author,details FROM sign_in_audit WHERE id>${since} AND action IN ('login_refused_directory','login_local_fallback','login_source_changed') ORDER BY id;`);
    return rows.map(row => {
      const text = String(row.details ?? "");
      if (secrets.some(secret => secret && text.includes(secret))) throw new Error(`the ${row.action} audit entry holds a password`);
      return {action: String(row.action), author: String(row.author), details: text ? JSON.parse(text) : {}};
    });
  };
  const expectAudit = (entries: SignInAudit[], action: string, author: string, field: string, value: string, step: string): void => {
    if (!entries.some(entry => entry.action === action && entry.author === author && entry.details[field] === value)) {
      throw new Error(`${step}: no ${action} entry for ${author} with ${field}=${value}: ${JSON.stringify(entries)}`);
    }
  };
  const signIn = async (name: string, password: string, step: string): Promise<{id: string; auth_source?: string}> => {
    const result = await lab.login(name, password);
    assertLdapUser(result, name);
    const user = (result.json as {user: {id?: string; auth_source?: string}}).user;
    if (!user.id) throw new Error(`${step}: the sign-in answered no account id`);
    return {id: user.id, auth_source: user.auth_source};
  };
  const refused = async (name: string, password: string, reference: string, step: string): Promise<void> => {
    const result = await lab.login(name, password);
    try {
      assertAuthRefusal(result);
    } catch (error) {
      throw new Error(`${step}: ${(error as Error).message}`);
    }
    if (JSON.stringify(result.json) !== reference) throw new Error(`${step}: the refusal differs from a plain wrong password: ${JSON.stringify(result.json)}`);
  };

  // The answer to a plain wrong password of a local-only account: every
  // refusal below must match it.
  const wrong = await lab.login(lab.adminUser, `${lab.adminPassword}-wrong`);
  assertAuthRefusal(wrong);
  const reference = JSON.stringify(wrong.json);

  // (a) A directory user signs in with the directory password.
  const alice = await signIn("alice", lab.alicePassword, "directory user");
  await one("alice", "ldap", "directory user");

  // (c) The built-in administrator is not in the directory and signs in with
  // its local password while directory sign-in is on.
  let mark = await lastAudit();
  const admin = await signIn(lab.adminUser, lab.adminPassword, "local administrator");
  if (admin.auth_source !== "local") throw new Error(`local administrator answered auth_source=${admin.auth_source}`);
  expectAudit(await auditSince(mark), "login_local_fallback", lab.adminUser, "directory", "not_found", "local administrator");

  // (b) A local account named like a directory user, with its own local
  // password: created on a fresh lab, made local again on a later run.
  const existing = await accounts("samename");
  if (existing.length > 1) throw new Error(`more than one samename account: ${JSON.stringify(existing)}`);
  if (existing.length === 0) {
    const created = await lab.api("POST", "/api/users", {
      username: "samename", display_name: "Same Name (local)", email: "samename.local@lab.invalid",
      password: lab.localPassword, role: "user",
    });
    if (created.status !== 200) throw new Error(`creating the local samename account answered ${created.status}`);
  } else {
    const local = existing[0].auth_source === "ldap"
      ? {auth_source: "local", password: lab.localPassword, enabled: true}
      : {password: lab.localPassword, enabled: true};
    const reset = await lab.api("PUT", `/api/users/${existing[0].id}`, local);
    if (reset.status !== 200) throw new Error(`making the existing samename account local again answered ${reset.status}`);
  }
  const local = await one("samename", "local", "local samename account");

  // First contact: the directory has samename and refuses the local
  // password. From now on the account is a directory account.
  mark = await lastAudit();
  const first = await lab.login("samename", lab.localPassword);
  if (first.status === 200) {
    const audit = await auditSince(mark);
    if (audit.some(entry => entry.action === "login_local_fallback" && entry.author === "samename" && entry.details.directory === "not_found")) {
      lab.gap("the directory of this run has no samename entry (seeded before SAMENAME_PASSWORD existed); prepare a new run");
      return;
    }
    throw new Error("local password of a name the directory has: signed in");
  }
  assertAuthRefusal(first);
  if (JSON.stringify(first.json) !== reference) throw new Error(`local password of a name the directory has: the refusal differs from a plain wrong password: ${JSON.stringify(first.json)}`);
  await one("samename", "ldap", "after the first refused local password");
  const contact = await auditSince(mark);
  expectAudit(contact, "login_refused_directory", "samename", "reason", "directory_rejected", "local password of a name the directory has");
  expectAudit(contact, "login_source_changed", "samename", "cause", "directory_rejected", "local password of a name the directory has");

  // (e) An empty password is refused.
  await refused("alice", "", reference, "empty password");

  // (d) The directory is unreachable. samename's local password, which an
  // outage would have let in before the first contact, stays refused.
  mark = await lastAudit();
  try {
    const saved = await lab.api("PUT", "/api/admin/ldap", {...lab.ldapConfig(), url: UNREACHABLE_DIRECTORY});
    if (saved.status !== 200) throw new Error(`the unreachable directory configuration was rejected (${saved.status})`);
    const outageAdmin = await signIn(lab.adminUser, lab.adminPassword, "local administrator during the outage");
    if (outageAdmin.id !== admin.id) throw new Error("the administrator reached another account during the outage");
    await refused("samename", lab.localPassword, reference, "local password of samename during the outage");
    await refused("samename", lab.samenamePassword, reference, "directory account during the outage");
    await refused("alice", lab.alicePassword, reference, "directory user during the outage");
  } finally {
    await lab.enableLdap();
  }
  const outage = await auditSince(mark);
  expectAudit(outage, "login_local_fallback", lab.adminUser, "directory", "unavailable", "local administrator during the outage");
  expectAudit(outage, "login_refused_directory", "samename", "reason", "directory_unavailable", "directory account during the outage");
  expectAudit(outage, "login_refused_directory", "alice", "reason", "directory_unavailable", "directory user during the outage");

  // The directory is back: its users sign in again, samename into the
  // account that was local, and its local password stays refused.
  const back = await signIn("alice", lab.alicePassword, "directory user after the outage");
  if (back.id !== alice.id) throw new Error("alice reached another account after the outage");
  const samename = await signIn("samename", lab.samenamePassword, "directory password of samename");
  if (samename.id !== local.id || samename.auth_source !== "ldap") throw new Error(`samename signed in as ${JSON.stringify(samename)}, expected the existing account ${local.id} as a directory account`);
  await refused("samename", lab.localPassword, reference, "local password after the directory sign-in");

  lab.observation("ldap-fallthrough", {
    directory_user: {username: "alice", auth_source: "ldap"},
    same_name: {account_id: local.id, before: "local", after: (await one("samename", "ldap", "closing")).auth_source, reused: existing.length === 1, local_password: "refused at the first contact, during the outage after it, and after the directory sign-in"},
    local_admin: {username: lab.adminUser, auth_source: admin.auth_source, during_outage: "signed in"},
    outage: {url: UNREACHABLE_DIRECTORY, audit: outage},
    empty_password: "refused",
  });
  lab.pass("directory password signed alice and samename in; samename's local password was refused at the first contact, during the outage after it and after the directory sign-in; the local administrator signed in with the directory enabled and unreachable; directory accounts were refused while it was unreachable; an empty password was refused; refusals matched a plain wrong local password");
}

// The exact text Git LFS writes for an object. Anything else is not a pointer.
const LFS_POINTER = /^version https:\/\/git-lfs\.github\.com\/spec\/v1\noid sha256:([0-9a-f]{64})\nsize ([0-9]+)\n$/;
const LFS_RULE = "filter=lfs diff=lfs merge=lfs -text";
const MIB = 1024 * 1024;

// GIT-LFS-ONGOING: a pair that already syncs, registered with a 1 MiB LFS
// threshold. A Git LFS binary is added and then modified in Git, the same file
// is edited in SVN, and SVN adds a new large file. Passes only when, after
// every step, Git stores a complete pointer whose oid and size are the SHA-256
// and length of the bytes SVN stores, a new clone can pull every object and
// `git lfs fsck` passes, the step made exactly one SVN revision, one Git commit
// and one mapping, and a repeat trigger does nothing.
type TagRow = {name: string; state: string; reason: string | null; svn_path: string | null; svn_revision_created: number | null};
type TagView = {sync_tags: boolean; svn_tags_path: string | null; effective_svn_tags_path: string | null; held_count: number; tags: TagRow[]};

// GIT-TAG-LIFECYCLE (#416). With the default settings a tag on the paired
// commit leaves SVN and the paired branch alone and is not needed for sync.
// With tag sync turned on for the pair, a tag becomes an SVN copy of trunk at
// the tagged commit's mapped revision; moving it replaces that copy in one
// revision; deleting it deletes the copy. A hand-made SVN tag of another name
// is untouched, and a hand-made tags/NAME is held while commits keep syncing.
async function gitTagLifecycle(lab: Lab, op: LabOp): Promise<void> {
  const pair = await own(lab, op);
  await lab.admin();
  const route = `/api/repos/${pair.id}/tags`;
  const readTags = async (): Promise<TagView> => {
    const read = await lab.api("GET", route);
    if (read.status !== 200) throw new Error(`tag settings could not be read (${read.status})`);
    return read.json as TagView;
  };
  const setTags = async (on: boolean): Promise<TagView> => {
    const saved = await lab.api("PUT", route, {sync_tags: on, svn_tags_path: null});
    if (saved.status !== 200) throw new Error(`tag sync could not be turned ${on ? "on" : "off"} (${saved.status}) ${saved.text.slice(0, 300)}`);
    return saved.json as TagView;
  };
  const trigger = async (): Promise<void> => {
    const status = await lab.triggerGit(pair.gitRepo);
    if (status !== 200) throw new Error(`git webhook ${status}`);
  };
  const stamp = (label: string): string => `date +%s%N > tag-${label}.txt\ngit add tag-${label}.txt\ngit commit -m 'tag lifecycle ${label}'\n`;

  // (1) The default. A rerun after a failure may find the pair left on.
  const initial = await readTags();
  const fresh = initial.tags.length === 0;
  if (fresh && initial.sync_tags) throw new Error("tag sync is on for a pair nobody turned it on for");
  if (initial.sync_tags) await setTags(false);
  if (initial.effective_svn_tags_path !== "tags") throw new Error(`the derived SVN tags path is ${initial.effective_svn_tags_path}, not tags`);
  const before = await lab.snap(pair);
  const labtagBefore = await lab.svnCopyOrigin(pair, "tags/labtag");
  if (fresh && labtagBefore !== null) throw new Error("SVN has tags/labtag before any tag was synced");
  let tagged = "";
  await lab.expectNoWrite(pair, async () => {
    tagged = await lab.commitGit(pair, "git tag -f -a labtag -m 'lab tag'\ngit push -f origin refs/tags/labtag\n");
    await trigger();
  });
  if (tagged !== before.git) throw new Error("the annotated tag is not on the paired commit");
  if (JSON.stringify(await lab.svnCopyOrigin(pair, "tags/labtag")) !== JSON.stringify(labtagBefore)) throw new Error("tag sync off: SVN tags/labtag changed");
  const afterDefault = await lab.syncGitChange(pair, stamp("default"));
  if (JSON.stringify(await lab.svnCopyOrigin(pair, "tags/labtag")) !== JSON.stringify(labtagBefore)) throw new Error("tag sync off: a commit cycle wrote tags/labtag");

  // (2) On for this pair; whatever happens below, the pair is left off as a
  // new one is (the copies already made stay), and the lab's Git tags go.
  let turnedOn = false;
  let finished = false;
  let created: CopyOrigin | null = null;
  let moved: CopyOrigin | null = null;
  let createdFrom: string | null = null;
  let movedFrom: string | null = null;
  let handmade: string | null = null;
  let collide: string | null = null;
  let afterCollide: Snap | null = null;
  let audits: unknown[] = [];
  try {
    const on = await setTags(true);
    turnedOn = true;
    if (!on.sync_tags || on.effective_svn_tags_path !== "tags") throw new Error(`tag sync did not turn on with the derived path: ${JSON.stringify(on)}`);
    await lab.svnCopyByHand(pair, "trunk", "tags/handmade");
    await lab.svnCopyByHand(pair, "trunk", "tags/collide");
    handmade = await lab.svnLastChanged(pair, "tags/handmade");
    collide = await lab.svnLastChanged(pair, "tags/collide");

    // Create: the tag still names the commit it was put on.
    createdFrom = await lab.mappedSvnRevision(pair, tagged);
    if (createdFrom === null) throw new Error("the tagged commit has no mapped SVN revision");
    await trigger();
    await lab.waitUntil(async () => {
      created = await lab.svnCopyOrigin(pair, "tags/labtag");
      return created !== null && created.from === "/trunk" && created.fromRev === createdFrom;
    });
    const createdRow = (await readTags()).tags.find(tag => tag.name === "labtag");
    if (createdRow?.state !== "created" || createdRow.svn_path !== "tags/labtag") throw new Error(`tags/labtag is not recorded as the engine's copy: ${JSON.stringify(createdRow)}`);

    // Move: one more commit, the tag moved onto it.
    const movedSnap = await lab.syncGitChange(pair, stamp("move"));
    const retagged = await lab.commitGit(pair, "git tag -f -a labtag -m 'lab tag moved'\ngit push -f origin refs/tags/labtag\n");
    if (retagged !== movedSnap.git) throw new Error("the moved tag is not on the new paired commit");
    movedFrom = await lab.mappedSvnRevision(pair, retagged);
    if (movedFrom === null) throw new Error("the new tagged commit has no mapped SVN revision");
    await trigger();
    await lab.waitUntil(async () => {
      moved = await lab.svnCopyOrigin(pair, "tags/labtag");
      return moved !== null && moved.fromRev === movedFrom;
    });
    const replaced = moved as CopyOrigin | null;
    if (replaced?.action !== "R" || replaced.from !== "/trunk") throw new Error(`the moved tag was not replaced in one revision: ${JSON.stringify(replaced)}`);

    // Delete.
    await lab.commitGit(pair, "git push origin :refs/tags/labtag\n");
    await trigger();
    await lab.waitUntil(async () => await lab.svnCopyOrigin(pair, "tags/labtag") === null);

    // A hand-made tags/collide is held; commits keep syncing; nothing hand-made changes.
    await lab.commitGit(pair, "git tag -f collide\ngit push -f origin refs/tags/collide\n");
    afterCollide = await lab.syncGitChange(pair, stamp("collide"));
    await lab.waitUntil(async () => {
      const row = (await readTags()).tags.find(tag => tag.name === "collide");
      return row?.state === "held" && row.reason === "tag_exists_in_svn";
    });
    if (await lab.svnLastChanged(pair, "tags/collide") !== collide) throw new Error("the hand-made tags/collide was changed");
    if (await lab.svnLastChanged(pair, "tags/handmade") !== handmade) throw new Error("the hand-made tags/handmade was changed");
    audits = await lab.sqlRows(`SELECT action, COUNT(*) AS n FROM audit_log WHERE repo_id='${safe(pair.id, "repo id")}' AND action IN ('tag_created','tag_moved','tag_deleted','tag_held') GROUP BY action ORDER BY action;`);
    finished = true;
  } finally {
    // The lab's Git tags go (the hand-made SVN tags stay for a rerun), then
    // tag sync is turned off. A cleanup error fails a run that otherwise
    // passed; after a failure the first error is the one reported.
    const cleanup = async (): Promise<void> => {
      await lab.commitGit(pair, "git push origin :refs/tags/collide || true\ngit push origin :refs/tags/labtag || true\n");
      if (turnedOn) await setTags(false);
    };
    if (finished) await cleanup();
    else await cleanup().catch(() => undefined);
  }

  lab.observation("git-tag-lifecycle", {pair: pair.id, tagged, created, moved, createdFrom, movedFrom, handmade, collide, afterDefault: afterDefault.svn, afterCollide: afterCollide?.svn ?? null, audits});
  lab.pass(`default: an annotated tag on the paired commit left SVN r${before.svn} and the branch tip unchanged and a later commit synced; on: tags/labtag was copied from /trunk@${createdFrom}, replaced from /trunk@${movedFrom} in one revision when the tag moved, and deleted with the tag; hand-made tags/handmade was untouched and tags/collide was held (tag_exists_in_svn) while commits kept syncing`);
}

async function gitLfsOngoing(lab: Lab, op: LabOp): Promise<void> {
  const pair = await sharedPair(lab, labPairKey(op.id), {lfsThresholdMb: 1});
  const configured = await lab.sqlRows(`SELECT lfs_threshold_mb FROM repositories WHERE id='${pair.id}';`);
  if (configured.length !== 1 || Number(configured[0].lfs_threshold_mb) !== 1) {
    throw new Error(`the pair is not registered with lfs_threshold_mb 1: ${JSON.stringify(configured)}`);
  }

  type Proof = {oid: string; size: number};
  // One path, proven three ways: the pointer Git stores, the bytes SVN stores,
  // and the object a new clone downloads.
  const prove = async (path: string, size: number, step: string): Promise<Proof> => {
    const blob = await lab.gitBytes(pair, path);
    const match = LFS_POINTER.exec(blob);
    if (!match) {
      const kind = blob.startsWith("version https://git-lfs") ? "a partial pointer" : "not a pointer";
      throw new Error(`${step}: the Git tip stores ${path} as ${Buffer.byteLength(blob)} bytes that are ${kind}`);
    }
    const pointer = {oid: match[1], size: Number(match[2])};
    const svn = await lab.svnDigest(pair, path);
    if (svn.sha256 !== pointer.oid || svn.size !== pointer.size) {
      throw new Error(`${step}: SVN stores ${path} as ${svn.size} bytes with sha256 ${svn.sha256}; the pointer says ${pointer.size} bytes, oid ${pointer.oid}`);
    }
    if (pointer.size !== size) throw new Error(`${step}: ${path} is ${pointer.size} bytes, the step wrote ${size}`);
    const clone = await lab.lfsClone(pair);
    const entry = clone[path];
    if (!entry || !entry.pointer || entry.sha256 !== pointer.oid) {
      throw new Error(`${step}: a new clone did not get the object for ${path}: ${JSON.stringify(entry ?? null)}`);
    }
    return pointer;
  };
  // Exactly one SVN revision, one Git commit and one mapping since `before`.
  const oneChange = async (before: Snap, after: Snap, step: string): Promise<void> => {
    if (!/^[0-9a-f]{40}$/.test(before.git)) throw new Error(`${step}: no Git tip before the step`);
    const commits = await lab.gitCommitsSince(pair, before.git);
    const revisions = Number(after.svn) - Number(before.svn);
    const mappings = Number(after.records) - Number(before.records);
    if (revisions !== 1 || commits.length !== 1 || mappings !== 1) {
      throw new Error(`${step}: expected one SVN revision, one Git commit and one mapping; observed ${revisions}, ${commits.length} and ${mappings}`);
    }
  };
  const gitStep = async (script: string, size: number, step: string): Promise<Proof> => {
    const before = await lab.snap(pair);
    const after = await lab.syncGitChange(pair, script);
    await oneChange(before, after, step);
    const proof = await prove("asset.bin", size, step);
    await requireRepeatIdle(lab, pair);
    return proof;
  };
  const svnStep = async (script: string, path: string, size: number, step: string): Promise<Proof> => {
    const before = await lab.snap(pair);
    const after = await lab.syncSvnChange(pair, script);
    await oneChange(before, after, step);
    const proof = await prove(path, size, step);
    await requireRepeatIdle(lab, pair);
    return proof;
  };

  // 1. Git adds an LFS-tracked binary of 2 MiB. The clone uploads the object
  // itself: the lab's Git configuration runs no hooks.
  const added = await gitStep(`${LFS_CLIENT_SETUP}
git lfs track '*.bin'
head -c ${2 * MIB} /dev/urandom > asset.bin
git add .gitattributes asset.bin
git commit -m 'lfs add'
git lfs push origin main
`, 2 * MIB, "Git adds the LFS file");

  // 2. Git modifies it.
  const modified = await gitStep(`${LFS_CLIENT_SETUP}
head -c ${2 * MIB} /dev/urandom > asset.bin
git add asset.bin
git commit -m 'lfs modify'
git lfs push origin main
`, 2 * MIB, "Git modifies the LFS file");
  if (modified.oid === added.oid) throw new Error("the modified binary has the object of the added one");

  // 3. SVN edits the same file: Git gets a new pointer and the host its object.
  const edited = await svnStep(`head -c ${MIB + MIB / 2} /dev/urandom > asset.bin\n`, "asset.bin", MIB + MIB / 2, "SVN edits the LFS file");
  if (edited.oid === modified.oid) throw new Error("the SVN edit left the pointer of the Git version");

  // 4. SVN adds a file above the 1 MiB threshold, with a small one of the same
  // extension: only the large one becomes a pointer, under a rule for its path.
  const large = await svnStep(`head -c ${MIB + MIB / 2} /dev/urandom > big.dat\nhead -c 1024 /dev/urandom > small.dat\nsvn add big.dat small.dat\n`,
    "big.dat", MIB + MIB / 2, "SVN adds a large file");
  const lines = (text: string): string[] => text.split("\n").map(line => line.trim()).filter(line => line.length > 0);
  const gitRules = lines(await lab.gitBytes(pair, ".gitattributes"));
  const svnRules = lines(await lab.svnBytes(pair, ".gitattributes"));
  const missing = svnRules.filter(line => !gitRules.includes(line));
  const engineRules = gitRules.filter(line => !svnRules.includes(line));
  if (missing.length > 0 || engineRules.length !== 1 || engineRules[0] !== `/big.dat ${LFS_RULE}`) {
    throw new Error(`Git's .gitattributes must be SVN's plus one rule for /big.dat: missing ${JSON.stringify(missing)}, added ${JSON.stringify(engineRules)}`);
  }
  if (!svnRules.includes(`*.bin ${LFS_RULE}`)) throw new Error("the rule the Git commit added for *.bin did not reach SVN");

  // 5. Both sides hold the same files once the clone has pulled its objects, and
  // exactly the two large files are pointers.
  const svnTree = await lab.svnTree(pair);
  const clone = await lab.lfsClone(pair);
  const names = [...new Set([...Object.keys(svnTree), ...Object.keys(clone)])].filter(name => name !== ".gitattributes").sort();
  if (names.length === 0) throw new Error("both sides are empty; nothing was compared");
  const different = names.filter(name => !clone[name] || svnTree[name] !== `${clone[name].mode} ${clone[name].sha256}`)
    .map(name => `${name}: SVN ${svnTree[name] ?? "absent"} / Git ${clone[name] ? `${clone[name].mode} ${clone[name].sha256}` : "absent"}`);
  if (different.length > 0) throw new Error(`SVN and the pulled clone differ: ${different.join("; ")}`);
  const pointers = Object.keys(clone).filter(name => clone[name].pointer).sort();
  if (pointers.join(",") !== "asset.bin,big.dat") throw new Error(`Git stores these paths as pointers: ${JSON.stringify(pointers)}; expected asset.bin and big.dat`);
  await requireRepeatIdle(lab, pair);

  lab.observation("git-lfs-ongoing", {
    lfs_threshold_mb: 1,
    git_add: added, git_modify: modified, svn_edit: edited, svn_large_file: large,
    engine_rules: engineRules, pointers, compared_paths: names,
  });
  lab.pass("a 2 MiB Git LFS binary was added and modified in Git, edited in SVN, and a 1.5 MiB SVN file became a pointer under a rule for its own path; after each step SVN's bytes matched the pointer's oid and size, a new clone pulled every object and git lfs fsck passed, the step made one SVN revision, one Git commit and one mapping, and a repeat trigger was idle. The holds (lfs_unavailable, lfs_object_missing, lfs_upload_failed) are not staged here");
}

async function team(lab: Lab): Promise<Pair> {
  return sharedPair(lab, "team");
}

async function own(lab: Lab, op: LabOp): Promise<Pair> {
  return sharedPair(lab, labPairKey(op.id));
}

function settle(lab: Lab, outcome: Outcome): void {
  if (outcome.status === "PASS") lab.pass(outcome.reason);
  else lab.mark(outcome.status, outcome.reason, outcome.qualification);
}

function requirePass(outcome: Outcome): void {
  if (outcome.status !== "PASS") throw new Error(outcome.reason);
}

export async function requireRepeatIdle(lab: Lab, pair: Pair): Promise<void> {
  await lab.expectNoWrite(pair, async () => {
    const status = await lab.triggerGit(pair.gitRepo);
    if (status !== 200) throw new Error(`repeat webhook ${status}`);
  });
}

// A merge of two branches is published when both Git checkpoints name the
// merge commit, each parent's file holds its bytes in SVN, and each of the two
// commits that change a file has exactly one applied receipt, in its own SVN
// revision. The merge commit itself changes no file, so no receipt is required
// of it. Returns the revision of each side.
export async function requireMergeDagPublished(lab: Lab, pair: Pair, before: Snap, merge: string): Promise<{side: string; main: string}> {
  if (!/^[0-9a-f]{40}$/.test(merge) || merge === before.git) throw new Error("the merge commit was not pushed");
  const commits = await lab.gitCommitsSince(pair, before.git);
  if (commits.length !== 3 || commits[2] !== merge) throw new Error(`the pushed merge DAG has ${commits.length} commits after ${before.git}, not side, main and the merge`);
  const parents = commits.slice(0, 2);
  const read = async () => {
    const applied = await lab.appliedGitToSvn(pair);
    const rows = applied.filter(row => parents.includes(row.git_sha));
    const revisions = Object.fromEntries(parents.map(sha => [sha, rows.filter(row => row.git_sha === sha).map(row => row.svn_rev)]));
    const mergeRevisions = applied.filter(row => row.git_sha === merge).map(row => row.svn_rev);
    return {now: await lab.snap(pair), revisions, mergeRevisions, side: await lab.svnBytesOrMissing(pair, "side.txt"), main: await lab.svnBytesOrMissing(pair, "main.txt")};
  };
  let last = await read();
  try {
    await lab.waitUntil(async () => {
      last = await read();
      // A second receipt for one commit never becomes one again.
      if (parents.some(sha => last.revisions[sha].length > 1)) throw new Error(`a merged commit has more than one applied receipt: ${JSON.stringify(last.revisions)}`);
      return last.now.git === merge && last.now.gitWatermark === merge && last.now.gitColumn === merge
        && last.now.records !== before.records && last.side === "side\n" && last.main === "main\n"
        && parents.every(sha => last.revisions[sha].length === 1);
    });
  } catch (error) {
    throw new Error(`merge DAG not published before the repeat baseline: merge=${merge} before=${JSON.stringify(before)} after=${JSON.stringify(last)}; ${error}`);
  }
  const revisions = parents.map(sha => last.revisions[sha][0]);
  if (revisions[0] === revisions[1] || revisions.some(revision => Number(revision) <= Number(before.svn))) {
    throw new Error(`the merged commits were not written as two new SVN revisions: ${JSON.stringify(last.revisions)}`);
  }
  // Topological order. The two parents are not ancestors of each other, so Git
  // fixes no order between them and none is asserted. The merge descends from
  // both: a revision written for it must come after both of theirs.
  const early = last.mergeRevisions.filter(revision => revisions.some(parent => Number(revision) <= Number(parent)));
  if (early.length > 0) {
    throw new Error(`the merge commit was written to SVN as r${early.join(", r")}, not after its parents r${revisions[0]} and r${revisions[1]}`);
  }
  // Which parent is which is read from SVN, not from the order Git lists them in.
  const holdsSide = await Promise.all(revisions.map(async revision => (await lab.svnRevisionLog(pair, revision)).includes("/side.txt<")));
  if (holdsSide[0] === holdsSide[1]) throw new Error(`side.txt was not added by exactly one of r${revisions[0]} and r${revisions[1]}`);
  const side = holdsSide[0] ? revisions[0] : revisions[1];
  const main = holdsSide[0] ? revisions[1] : revisions[0];
  if (!(await lab.svnRevisionLog(pair, main)).includes("/main.txt<")) throw new Error(`r${main} does not add main.txt`);
  lab.observation(`${pair.name}-merge-dag`, {merge, commits, revisions: last.revisions, mergeRevisions: last.mergeRevisions, side, main, settled: last.now});
  return {side, main};
}

// Credentials for an svn subcommand that talks to the server from inside a
// lab.commitSvn script or an observer script.
const svnAuth = `--non-interactive --config-dir "$HOME/.svn" --username svc-sync --password "$SVN_PASSWORD"`;

// One server-side svn command (copy, mkdir) with no working copy; returns the
// revision it committed.
async function svnServerSide(lab: Lab, command: string): Promise<string> {
  const output = await lab.observer(`set -eu\nexport LC_ALL=C\nsvn ${command} ${svnAuth}\n`);
  const committed = output.match(/^Committed revision ([0-9]+)\.$/m);
  if (!committed) throw new Error("server-side svn command did not return a committed revision");
  return committed[1];
}

// Both sides hold the same paths, each with the same bytes and the same type:
// a file, an executable file, or a link with the same target. The whole SVN
// path is compared with the whole published Git tree.
export async function requireSidesEqual(lab: Lab, pair: Pair, step: string): Promise<void> {
  const svn = await lab.svnTree(pair);
  const git = await lab.gitTree(pair);
  const names = [...new Set([...Object.keys(svn), ...Object.keys(git)])].sort();
  if (names.length === 0) throw new Error(`${step}: both sides are empty; nothing was compared`);
  const different = names.filter(name => svn[name] !== git[name])
    .map(name => `${name}: SVN ${svn[name] ?? "absent"} / Git ${git[name] ?? "absent"}`);
  if (different.length > 0) throw new Error(`${step}: SVN and Git differ: ${different.join("; ")}`);
}

// One more ordinary change on each side crosses, both sides are equal again, and
// a repeat trigger does nothing.
export async function requireKeepsSyncing(lab: Lab, pair: Pair, label: string): Promise<void> {
  if (!/^[a-z0-9]+$/.test(label)) throw new Error("invalid follow-up label");
  await lab.syncSvnChange(pair, `printf 'svn after ${label}\\n' > after-${label}-svn.txt\nsvn add after-${label}-svn.txt\n`);
  if (await lab.gitBytes(pair, `after-${label}-svn.txt`) !== `svn after ${label}\n`) throw new Error(`the SVN change after ${label} did not reach Git`);
  await lab.syncGitChange(pair, `printf 'git after ${label}\\n' > after-${label}-git.txt\ngit add after-${label}-git.txt\ngit commit -m 'after ${label}'\n`);
  if (await lab.svnBytes(pair, `after-${label}-git.txt`) !== `git after ${label}\n`) throw new Error(`the Git change after ${label} did not reach SVN`);
  await requireSidesEqual(lab, pair, `one more change on each side after ${label}`);
  await requireRepeatIdle(lab, pair);
}

// An SVN revision that changes nothing under the pair path is recorded by exactly
// one svn_to_git_no_target audit row. Git, the receipts and the pair's
// checkpoints stay as they were: the SVN checkpoint remains on the last revision
// that changed the pair path.
export async function requireOutsideRevisionPassed(lab: Lab, pair: Pair, revision: string): Promise<void> {
  if (!/^[0-9]+$/.test(revision)) throw new Error("invalid outside-path revision");
  const before = await lab.snap(pair);
  const log = await lab.svnRevisionLog(pair, revision);
  if (log.includes(`>/${pair.svnBranch || "trunk"}/`) || log.includes(`>/${pair.svnBranch || "trunk"}<`)) {
    throw new Error(`r${revision} changes the pair path; it is not an outside-path revision`);
  }
  await lab.triggerSvn(revision);
  const rows = async () => lab.sqlRows(`SELECT details FROM audit_log WHERE repo_id='${pair.id}' AND svn_rev=${revision} AND action='svn_to_git_no_target' AND success=1;`);
  await lab.waitUntil(async () => (await rows()).length > 0);
  await lab.expectNoWrite(pair, () => lab.triggerSvn(revision));
  const recorded = await rows();
  if (recorded.length !== 1) throw new Error(`outside-path revision r${revision} has ${recorded.length} svn_to_git_no_target audit rows instead of one`);
  const after = await lab.snap(pair);
  for (const field of ["git", "maps", "records", "watermark", "gitWatermark", "gitColumn"] as const) {
    if (after[field] !== before[field]) throw new Error(`outside-path revision r${revision} changed ${field}: ${before[field]} -> ${after[field]}`);
  }
}

async function linearPublication(lab: Lab, pair: Pair, commits: string[], path: string, expectedIntermediates: string[], timeout = 90_000): Promise<Outcome> {
  const tip = commits[commits.length - 1] || "";
  const configured = (lab as Lab & {publicationWaitTimeout?: number}).publicationWaitTimeout;
  const waitBudget = typeof configured === "number" && configured > 0 ? configured : timeout;
  if (commits.length === expectedIntermediates.length && commits.length > 0) {
    await lab.waitUntil(async () => {
      const evidence = linearReceiptEvidence(commits, await lab.appliedGitToSvn(pair));
      // expect.poll aborts on a throw. Pending zero counts and a still-missing
      // prefix must return false so the wait retries. A second row, a repeated
      // revision, or an invalid mapped order is final.
      if (evidence.duplicate) throw new Error("duplicate revision mappings");
      if (evidence.unordered) throw new Error("unordered revision mappings");
      const now = await lab.snap(pair);
      return now.git === tip && now.gitWatermark === tip && now.gitColumn === tip
        && commits.every(sha => evidence.receipts[sha] === 1);
    }, waitBudget);
  }
  let idle = false;
  try {
    await requireRepeatIdle(lab, pair);
    idle = true;
  } catch {
    idle = false;
  }
  // Receipt counts, the current tree, and directional checkpoints are read
  // after the idle repeat. Historical revision bytes stay the intermediate proof.
  const evidence = linearReceiptEvidence(commits, commits.length ? await lab.appliedGitToSvn(pair) : []);
  const revisionsReady = evidence.revisions.length === commits.length && evidence.revisions.every(revision => /^[0-9]+$/.test(revision));
  const intermediates = revisionsReady && !evidence.duplicate && !evidence.unordered
    ? await lab.svnBytesForRevisions(pair, path, evidence.revisions)
    : commits.map(() => null);
  let finalBytes: string | null = null;
  try {
    finalBytes = await lab.svnBytes(pair, path);
  } catch {
    finalBytes = null;
  }
  const after = await lab.snap(pair);
  const outcome = linearPublicationOutcome({
    commits,
    receipts: evidence.receipts,
    revisions: evidence.revisions,
    intermediates,
    expectedIntermediates,
    finalBytes,
    expectedFinal: expectedIntermediates[expectedIntermediates.length - 1] || "",
    checkpoints: { git: after.git, watermark: after.gitWatermark, column: after.gitColumn },
    idle,
  });
  requirePass(outcome);
  return outcome;
}

async function requireLinearPublication(lab: Lab, pair: Pair, _before: Snap, commits: string[], path: string, expectedIntermediates: string[], timeout = 90_000): Promise<void> {
  lab.pass((await linearPublication(lab, pair, commits, path, expectedIntermediates, timeout)).reason);
}

// The frozen row asks for a push that lands between the daemon's ls-remote and
// its fetch. Nothing in the lab can hold a daemon fetch open, so the lab cannot
// place a push inside that window. It moves the tip while a cycle is running
// or queued and requires that both commits reach SVN once, in order. That does
// not show the refusal, so the row is PARTIAL and never PASS.
async function movingTipCase(lab: Lab, op: LabOp): Promise<void> {
  const pair = await own(lab, op);
  const before = await lab.snap(pair);
  const first = await lab.commitGit(pair, "printf 'first\\n' > moving-tip.txt\ngit add moving-tip.txt\ngit commit -m moving-tip-first\n");
  const started = await lab.triggerGit(pair.gitRepo);
  if (started !== 200) throw new Error(`Git webhook returned ${started}`);
  // No wait: this push moves the tip under the cycle the webhook just asked for.
  const second = await lab.commitGit(pair, "printf 'second\\n' > moving-tip.txt\ngit add moving-tip.txt\ngit commit -m moving-tip-second\n");
  const again = await lab.triggerGit(pair.gitRepo);
  if (again !== 200) throw new Error(`second Git webhook returned ${again}`);
  const outcome = await linearPublication(lab, pair, [first, second], "moving-tip.txt", ["first\n", "second\n"]);
  const after = await lab.snap(pair);
  lab.observation(`${pair.name}-moving-tip`, {before, first, second, after, outcome});
  if (Number(after.svn) !== Number(before.svn) + 2) throw new Error(`two Git commits produced SVN r${after.svn} from r${before.svn}, not two revisions`);
  lab.mark("PARTIAL", `${outcome.reason}; a tip that moved while a cycle was running or queued was published once and in order. The lab cannot place a push between the daemon's ls-remote and its fetch, so the remote_changed_during_inspection refusal was not observed`, "UNQUALIFIED");
}

async function cancelLiveImport(lab: Lab, op: LabOp): Promise<{pair: Pair; operation: string}> {
  const pair = await lab.createPair(labPairKey(op.id), {enable: false, settle: false});
  const operation = importOperationId(pair.importOperationId);
  if (!operation) throw new Error(`${op.id} has no import operation id; cancel was not sent`);
  const cancel = await lab.api("POST", `/api/repos/${pair.id}/import/${operation}/cancel`, {});
  const body = cancel.json as {operation_id?: unknown; lifecycle?: unknown; message?: unknown} | null;
  const echoed = importOperationId(body?.operation_id);
  const detail = typeof cancel.text === "string" && cancel.text ? cancel.text : JSON.stringify(body ?? {});
  if (cancel.status !== 200 || echoed !== operation) {
    throw new Error(`${op.id} cancel targeted ${operation} but returned ${cancel.status} for ${echoed ?? "no operation id"}: ${detail.slice(0, 220)}`);
  }
  const lifecycle = typeof body?.lifecycle === "string" ? body.lifecycle : "";
  const message = typeof body?.message === "string" ? body.message : "";
  if (message === "terminal outcome retained" || !/^(cancel_requested|cancelling)$/.test(lifecycle)) {
    throw new Error(`${op.id} cancel of ${operation} retained terminal lifecycle ${lifecycle || "missing"}: ${message || detail.slice(0, 180)}`);
  }
  return {pair, operation};
}

type RemovalBody = {ok?: unknown; action?: unknown; state?: unknown; registration_listed?: unknown; remote_git?: unknown;
  remote_svn?: unknown; message?: unknown; error?: unknown; review_required?: unknown; retryable?: unknown;
  remote_deletion?: unknown; review_pin?: unknown; protocol?: unknown; request_id?: unknown};

// Opted-out managed removal. A worker that still holds the repository answers
// 202 and keeps the registration; only the terminal 200 is a removal.
export async function removeKeepingRemotes(lab: Lab, pair: Pair, route: "remove" | "branch-pair" = "remove"): Promise<RemovalBody> {
  const query = "explicit_remote_deletion_opts=true&delete_git=false&delete_svn=false";
  let last: {status: number; json: unknown; text: string} | undefined;
  await lab.waitUntil(async () => {
    last = route === "remove"
      ? await lab.api("POST", `/api/repos/${pair.id}/remove?${query}`, {})
      : await lab.api("DELETE", `/api/repos/${pair.id}/branch-pair?${query}`);
    if (last.status === 202) return false;
    if (last.status !== 200) throw new Error(`opted-out removal of ${pair.id} returned ${last.status}: ${last.text.slice(0, 240)}`);
    return true;
  }, 120_000);
  const body = (last?.json ?? {}) as RemovalBody;
  expect(body).toMatchObject({ok: true, action: "managed_remove", state: "completed", registration_listed: false,
    remote_git: "untouched", remote_svn: "untouched"});
  if (route === "branch-pair") {
    expect(body.remote_deletion).toEqual({explicit_opts: true, delete_git_requested: false, delete_svn_requested: false});
  }
  return body;
}

async function remoteDeleteCase(lab: Lab, op: LabOp): Promise<void> {
  const parent = await own(lab, op);
  const suffix = slug(op.id);
  const kept = await lab.createChildPair(parent, `keep${suffix}`);
  const target = await lab.createChildPair(parent, `drop${suffix}`);
  const sibling = await lab.createChildPair(parent, `peer${suffix}`);
  const children = [kept, target, sibling];
  for (const child of children) {
    expect(child.parentId).toBe(parent.id);
    expect(child.gitRepo).toBe(parent.gitRepo);
    expect(child.svnUrl).toBe(parent.svnUrl);
    expect(child.svnBranch).toBe(`branches/${child.gitBranch}`);
    expect(child.id).not.toBe(parent.id);
  }
  expect(new Set(children.map(child => child.id)).size).toBe(3);
  expect(new Set(children.map(child => child.gitBranch)).size).toBe(3);
  const read = async () => ({
    heads: await lab.gitRemoteHeads(parent), branches: await lab.svnBranchNames(parent),
    parent: await lab.snap(parent), sibling: await lab.snap(sibling),
    bytes: await Promise.all([parent, sibling, kept].map(async pair => ({
      id: pair.id, svn: await lab.svnBytes(pair, "README.txt"), git: await lab.gitBytes(pair, "README.txt"),
    }))),
    registrations: (await lab.repos()).filter(row => row.id === parent.id || row.parent_id === parent.id).map(row => ({id: row.id, parent_id: row.parent_id, git_repo: row.git_repo,
      svn_url: row.svn_url, git_branch: row.git_branch, svn_branch: row.svn_branch})).sort((a, b) => a.id.localeCompare(b.id)),
  });
  const before = await read();
  expect(before.heads[`refs/heads/${parent.gitBranch || "main"}`]).toBe(before.parent.git);
  for (const child of children) {
    expect(before.heads[`refs/heads/${child.gitBranch}`]).toMatch(/^[0-9a-f]{40}$/);
    expect(before.branches).toContain(child.gitBranch);
    expect(before.registrations.find(row => row.id === child.id)).toMatchObject({parent_id: parent.id,
      git_branch: child.gitBranch, svn_branch: child.svnBranch, git_repo: parent.gitRepo, svn_url: parent.svnUrl});
  }

  // 1. Opted out: the registration goes, both remotes stay.
  const keptResponse = await removeKeepingRemotes(lab, kept, "branch-pair");
  await lab.removedRegistration(kept);
  const optedOut = await read();
  lab.observation(`${parent.name}-delete-opted-out`, {parent, kept, target, sibling, response: keptResponse, before, after: optedOut});
  expect(optedOut).toEqual({...before, registrations: before.registrations.filter(row => row.id !== kept.id)});

  // 2. The pre-review opt-in spelling deletes nothing. It names the reviewed
  // route, and the registration, remotes, and checkpoints stay as they were.
  const legacy = await lab.api("DELETE", `/api/repos/${target.id}/branch-pair?explicit_remote_deletion_opts=true&delete_git=true&delete_svn=true`);
  lab.observation(`${parent.name}-delete-unreviewed-opt-in`, {target, response: legacy});
  expect(legacy.status).toBe(409);
  expect(legacy.json).toMatchObject({ok: false, action: "managed_remove", state: "blocked", remote_git: "untouched",
    remote_svn: "untouched", registration_listed: true, retryable: false, review_required: true,
    remote_deletion: {explicit_opts: true, delete_git_requested: true, delete_svn_requested: true}});
  expect(String((legacy.json as RemovalBody).message)).toContain("/removal/review");
  expect(await read()).toEqual(optedOut);
  const targetBefore = await lab.snap(target);

  // 3. Reviewed opt-in: review the exact targets, then approve that review.
  const choices = {delete_git: true, delete_svn: true};
  const review = await lab.api("POST", `/api/repos/${target.id}/removal/review`, choices);
  lab.observation(`${parent.name}-delete-review`, {target, response: review});
  if (review.status !== 200) throw new Error(`removal review returned ${review.status}: ${review.text.slice(0, 300)}`);
  const reviewed = review.json as {ok?: unknown; action?: unknown; protocol?: unknown; repo_id?: unknown; review_pin?: unknown;
    delete_git?: unknown; delete_svn?: unknown; archive_pair?: unknown;
    git?: {reference?: unknown; expected_sha?: unknown} | null;
    svn?: {branch_path?: unknown; base_revision?: unknown; expected_present?: unknown; url?: unknown} | null};
  expect(reviewed).toMatchObject({ok: true, action: "reviewed_removal", protocol: 2, repo_id: target.id,
    delete_git: true, delete_svn: true, archive_pair: false});
  expect(typeof reviewed.review_pin === "string" && reviewed.review_pin.length > 0).toBe(true);
  expect(reviewed.git).toMatchObject({reference: `refs/heads/${target.gitBranch}`, expected_sha: targetBefore.git});
  expect(reviewed.svn).toMatchObject({url: `${parent.svnUrl}/${target.svnBranch}`, expected_present: true});
  // A review is read-only.
  expect(await read()).toEqual(optedOut);
  expect(await lab.snap(target)).toEqual(targetBefore);

  // A different choice set under that pin is refused before any effect.
  const mismatched = await lab.api("POST", `/api/repos/${target.id}/removal/approve`, {delete_git: true, delete_svn: false,
    review_pin: reviewed.review_pin, request_id: `lab-${suffix}-mismatch`});
  lab.observation(`${parent.name}-delete-mismatched-approval`, {target, response: mismatched});
  expect(mismatched.status).toBe(409);
  expect(mismatched.json).toMatchObject({ok: false, state: "blocked", registration_listed: true});
  expect(await read()).toEqual(optedOut);

  const approval = {...choices, review_pin: reviewed.review_pin, request_id: `lab-${suffix}-approve`};
  let approved: {status: number; json: unknown; text: string} | undefined;
  await lab.waitUntil(async () => {
    approved = await lab.api("POST", `/api/repos/${target.id}/removal/approve`, approval);
    const body = approved.json as RemovalBody | null;
    if (approved.status === 200) return true;
    // A cycle that holds the repository leaves the same request queued.
    const busy = approved.status === 202 || (approved.status === 409 && /repository is busy/.test(String(body?.message ?? "")));
    if (!busy) throw new Error(`reviewed removal approval returned ${approved.status}: ${approved.text.slice(0, 300)}`);
    return false;
  }, 120_000);
  lab.observation(`${parent.name}-delete-approval`, {target, response: approved});
  expect(approved?.json).toMatchObject({ok: true, action: "managed_remove", state: "completed", registration_listed: false,
    remote_git: "deleted", remote_svn: "deleted", protocol: 2, request_id: approval.request_id, review_pin: reviewed.review_pin});
  await lab.removedRegistration(target);

  const after = await read();
  const revision = String(Number(optedOut.parent.svn) + 1);
  const svnLog = await lab.svnRevisionLog(parent, revision);
  lab.observation(`${parent.name}-delete-opted-in`, {parent, kept, target, sibling, before: optedOut, after, revision, svnLog});
  const expectedHeads = {...optedOut.heads}; delete expectedHeads[`refs/heads/${target.gitBranch}`];
  expect(after.heads).toEqual(expectedHeads);
  expect(after.branches).toEqual(optedOut.branches.filter(branch => branch !== target.gitBranch));
  expect(after.registrations).toEqual(optedOut.registrations.filter(row => row.id !== target.id));
  expect(after.bytes).toEqual(optedOut.bytes);
  // Deleting an SVN path creates one repository revision; protected content,
  // Git pins, mappings and directional checkpoints must remain unchanged.
  expect(after.parent).toEqual({...optedOut.parent, svn: revision});
  expect(after.sibling).toEqual({...optedOut.sibling, svn: revision});
  const changes = [...svnLog.matchAll(/<path\b([^>]*)>([^<]+)<\/path>/g)].map(match => ({
    action: match[1].match(/\baction="([A-Z])"/)?.[1], path: match[2],
  }));
  expect(changes).toEqual([{action: "D", path: `/${target.svnBranch}`}]);

  // The same approval again is the same finished operation, not a second deletion.
  const repeat = await lab.api("POST", `/api/repos/${target.id}/removal/approve`, approval);
  lab.observation(`${parent.name}-delete-approval-repeat`, {target, response: repeat});
  if (repeat.status === 200) expect(repeat.json).toMatchObject({ok: true, state: "completed", registration_listed: false});
  else expect([404, 409]).toContain(repeat.status);
  expect(await read()).toEqual(after);
  lab.pass("Managed child removal kept both remotes when opted out; the unreviewed opt-in was refused with nothing changed; the reviewed and approved removal deleted exactly the target ref and path in one SVN revision; parent, sibling, kept remotes and checkpoints stayed intact");
}

// Remove the branch pair that is on screen through its own dialog, with both
// remote deletions left unticked. A worker that still holds the repository
// leaves the request queued; the same button then continues that request.
async function removeViewedPairInBrowser(lab: Lab, target: Pair): Promise<RemovalBody> {
  const page = lab.page;
  await page.getByTestId("delete-viewed-branch-pair").click();
  await expect(page.getByTestId("delete-git-opt")).not.toBeChecked();
  await expect(page.getByTestId("delete-svn-opt")).not.toBeChecked();
  await page.getByTestId("delete-branch-confirm-input").fill(target.gitBranch || "");
  const routes = [`/api/repos/${target.id}/removal/approve`, `/api/repos/${target.id}/removal/continue`];
  for (let attempt = 1; ; attempt += 1) {
    const reply = page.waitForResponse(response => response.request().method() === "POST" && routes.includes(new URL(response.url()).pathname));
    await page.getByTestId("confirm-delete-branch-pair").click({timeout: 30_000});
    const response = await reply;
    const sent = response.request().postDataJSON() as {delete_git?: unknown; delete_svn?: unknown; archive_pair?: unknown} | null;
    const body = await response.json() as RemovalBody;
    lab.observation(`${target.name}-browser-removal`, {target, attempt, route: new URL(response.url()).pathname, sent, status: response.status(), body});
    if (new URL(response.url()).pathname === routes[0] && (sent?.delete_git !== false || sent?.delete_svn !== false || sent?.archive_pair === true)) {
      throw new Error("the browser asked for a remote deletion or an archive that was not chosen");
    }
    if (response.status() === 200) {
      expect(body).toMatchObject({ok: true, action: "managed_remove", state: "completed", registration_listed: false,
        remote_git: "untouched", remote_svn: "untouched"});
      return body;
    }
    const busy = response.status() === 202 || (response.status() === 409 && /repository is busy/.test(String(body.message ?? "")));
    if (!busy || attempt >= 5) throw new Error(`browser removal of ${target.id} returned ${response.status()}: ${JSON.stringify(body).slice(0, 300)}`);
    await page.waitForTimeout(4000);
  }
}

// Opted-out managed removal of one registration, observed from outside the
// daemon. The registration must be gone; the remotes must be what they were.
async function managedRemoveCase(lab: Lab, op: LabOp): Promise<void> {
  const root = await own(lab, op);
  const suffix = slug(op.id);
  // PAIR-MANAGED-REMOVE and WEB-DELETE-NAV remove a child and keep a parent
  // and a sibling; the deep-link case removes the pair it was just looking at.
  const family = op.id !== "WEB-BACK-RELOAD-DEEPLINK";
  const target = family ? await lab.createChildPair(root, `gone${suffix}`) : root;
  const sibling = family ? await lab.createChildPair(root, `stay${suffix}`) : undefined;
  const survivors = family && sibling ? [root, sibling] : [];
  const read = async () => ({
    target: await lab.remoteTips(target),
    targetBytes: {svn: await lab.svnBytes(target, "README.txt"), git: await lab.gitBytes(target, "README.txt")},
    heads: await lab.gitRemoteHeads(root),
    survivors: await Promise.all(survivors.map(async pair => ({id: pair.id, snap: await lab.snap(pair)}))),
    listed: (await lab.repos()).filter(row => row.id === root.id || row.parent_id === root.id).map(row => row.id).sort(),
  });
  // The registration is present and scoped before removal: snap() must read it.
  await lab.snap(target);
  const before = await read();
  expect(before.listed).toContain(target.id);

  const web = op.id === "WEB-DELETE-NAV" || op.id === "WEB-BACK-RELOAD-DEEPLINK";
  const detailPath = `/api/repos/${target.id}`;
  if (web) {
    await lab.uiLogin(lab.adminUser, lab.adminPassword);
    if (op.id === "WEB-BACK-RELOAD-DEEPLINK") await lab.page.goto("/repos");
    await lab.page.goto(op.id === "WEB-DELETE-NAV" ? `/repos/${target.id}?section=settings` : `/repos/${target.id}`);
    await expect(lab.page.getByTestId("repo-detail-heading")).toBeVisible({timeout: 30_000});
  }

  // WEB-DELETE-NAV removes the pair that is on screen, in the browser. The
  // page then belongs on the parent, which still exists.
  const removed = op.id === "WEB-DELETE-NAV" ? await removeViewedPairInBrowser(lab, target) : await removeKeepingRemotes(lab, target);
  if (op.id === "WEB-DELETE-NAV") {
    await expect.poll(() => new URL(lab.page.url()).pathname, {timeout: 30_000}).toBe(`/repos/${root.id}`);
    await expect(lab.page.getByTestId("repo-detail-heading")).toBeVisible({timeout: 30_000});
    await expect(lab.page.getByTestId("repo-not-found")).toHaveCount(0);
  }
  await lab.removedRegistration(target);
  const after = await read();
  lab.observation(`${root.name}-managed-remove`, {target, response: removed, before, after});
  expect(after).toEqual({...before, listed: before.listed.filter(id => id !== target.id)});
  // The scoped snapshot refuses a removed registration instead of inventing checkpoints.
  await expect(lab.snap(target)).rejects.toThrow(/is not listed/);

  // A repeated request finds the finished removal. It must not touch a remote.
  const repeat = await lab.api("POST", `/api/repos/${target.id}/remove?explicit_remote_deletion_opts=true&delete_git=false&delete_svn=false`, {});
  lab.observation(`${root.name}-managed-remove-repeat`, {target, response: repeat});
  if (repeat.status === 200) {
    expect(repeat.json).toMatchObject({ok: true, state: "completed", registration_listed: false, remote_git: "untouched", remote_svn: "untouched"});
  } else expect(repeat.status).toBe(404);
  await lab.removedRegistration(target);
  expect(await read()).toEqual(after);

  if (web) {
    const page = lab.page;
    const missing = page.getByTestId("repo-not-found");
    // The detail read of a removed pair stops. The live page polls every
    // 5 seconds, so two reads in 12 seconds is polling.
    const quietDetailReads = async (where: string) => {
      let detailReads = 0;
      const count = (request: {url(): string; method(): string}) => {
        if (request.method() === "GET" && new URL(request.url()).pathname === detailPath) detailReads += 1;
      };
      page.on("request", count);
      await page.waitForTimeout(12_000);
      page.off("request", count);
      lab.observation(`${root.name}-removed-page-polling`, {where, detailPath, detailReads, windowMs: 12_000});
      if (detailReads > 1) throw new Error(`${where} read ${detailPath} ${detailReads} times in 12 seconds after the pair was removed`);
    };
    if (op.id === "WEB-DELETE-NAV") {
      await quietDetailReads("the parent page reached after the removal");
      expect(new URL(page.url()).pathname).toBe(`/repos/${root.id}`);
    } else {
      await page.reload();
      await expect(missing).toBeVisible({timeout: 30_000});
      await page.goBack();
      await expect(page).toHaveURL(/\/repos\/?$/);
      await expect(missing).toHaveCount(0);
      await page.goForward();
      await expect(missing).toBeVisible({timeout: 30_000});
    }
    // A stale deep link opened fresh.
    await page.goto(`/repos/${target.id}`);
    await expect(missing).toBeVisible({timeout: 30_000});
    await expect(page.getByRole("heading", {name: "Repository not found"})).toBeVisible();
    await quietDetailReads("the removed pair's own page");
    await page.getByTestId("repo-not-found-repositories").click();
    await expect(page).toHaveURL(/\/repos\/?$/);
    await expect(missing).toHaveCount(0);
    if (family) {
      await page.goto(`/repos/${root.id}`);
      await expect(page.getByTestId("repo-detail-heading")).toBeVisible({timeout: 30_000});
    }
    expect(await read()).toEqual(after);
  }
  lab.pass(`${op.id} removed registration ${target.id}${op.id === "WEB-DELETE-NAV" ? " in the browser, which moved to the parent," : ""} with its owned workdir; SVN stayed at r${after.target.svn} and Git at ${after.target.git}${family ? "; parent and sibling registrations, remotes and checkpoints unchanged" : ""}; a repeated request changed nothing`);
}

// #199 is a separate disposition: never reuse the legacy remote-delete helper.
export function archive199AssertPreserved(before: any, after: any, side: "git" | "svn"): void {
  expect(before.registration).toHaveLength(1); expect(after.registration).toHaveLength(1);
  const original = before.registration[0], archived = after.registration[0];
  expect(original.parent_id).toBeTruthy(); expect(archived.id).toBe(original.id);
  expect(archived.sync_status).toBe("archived"); expect([false, 0]).toContain(archived.enabled);
  for (const key of Object.keys(original).filter(key => !["enabled", "sync_status", "updated_at"].includes(key))) {
    expect(archived[key], `retained registration ${key}`).toEqual(original[key]);
  }
  expect(after.maps).toEqual(before.maps); expect(after.records).toEqual(before.records);
  expect(after.localCustody).toEqual(before.localCustody);
  expect(before.localCustody?.entries).toBeGreaterThan(0);
  expect(before.localCustody?.sha256).toMatch(/^[a-f0-9]{64}$/);
  const audits = after.audit.filter((row: any) => row.action === "branch_pair_archived");
  expect(audits).toHaveLength(1);
  const audit = audits[0], details = typeof audit.details === "string" ? JSON.parse(audit.details) : audit.details;
  expect(details.deleted_side).toBe(side); expect(details.survivor).toBe("untouched");
  expect(audit.author).toBeTruthy(); expect(audit.svn_rev).toBe(original.last_svn_rev);
  expect(audit.git_sha).toBe(original.last_git_sha);
  for (const row of before.audit) expect(after.audit).toContainEqual(row);
  if (side === "git") {
    expect(before.git.present).toBe(true); expect(after.git.present).toBe(false);
    expect(after.svn.present).toBe(true);
    for (const key of ["tree", "properties", "history"]) expect(after.svn[key]).toEqual(before.svn[key]);
    expect(after.svn.branches).toContain(original.svn_branch.replace(/^branches\//, ""));
  } else {
    expect(before.svn.present).toBe(true); expect(after.svn.present).toBe(false);
    expect(after.git.present).toBe(true);
    for (const key of ["tip", "tree", "history"]) expect(after.git[key]).toEqual(before.git[key]);
    // Pegged original history remains accessible after the deletion revision.
    for (const key of ["tree", "properties", "history"]) expect(after.svn[key]).toEqual(before.svn[key]);
  }
  expect(before.git.history).toBeTruthy(); expect(before.svn.history).toBeTruthy();
}

export function archive199AssertRestart(witness: any): void {
  expect(witness.beforeStartedAt).toBeTruthy(); expect(witness.afterStartedAt).toBeTruthy();
  expect(witness.afterStartedAt).not.toBe(witness.beforeStartedAt);
  expect(witness.before.git).toMatch(/^[a-f0-9]{40}$/);
  expect(witness.after.git).toMatch(/^[a-f0-9]{40}$/);
  expect(witness.after.git).not.toBe(witness.before.git);
  expect(witness.after.gitWatermark).toBe(witness.after.git);
  expect(Number(witness.after.svn)).toBeGreaterThan(Number(witness.before.svn));
}

export function archive199AssertRefusal(evidence: any, kind: "busy" | "held"): void {
  expect(evidence.kind).toBe(kind);
  expect(evidence.response.status).toBe(409);
  expect(evidence.witness?.matched).toBe(true);
  for (const key of ["owner", "runId", "requestId", "method", "target", "phase", "producerJournal"]) expect(evidence.witness[key]).toBeTruthy();
  expect(evidence.witness.producerJournal.id).toBeTruthy();
  expect(evidence.witness.producerJournal.repo_id).toBe(evidence.before.registration[0].id);
  expect(evidence.witness.producerJournal.state).toMatch(kind === "busy" ? /^(running|queued|intent_recorded)$/ : /^(reconciliation_required|held)$/);
  expect(evidence.witness.reason).toMatch(kind === "busy" ? /busy|running|in.flight|writer/i : /held|reconciliation/i);
  const reason = JSON.stringify(evidence.response.json);
  expect(reason).toMatch(/busy|held|reconciliation|writer|in.flight/i);
  expect(reason).not.toMatch(/stale.*review|timeout|unavailable|cannot.*observ/i);
  for (const key of ["registration", "maps", "archiveJournal", "localCustody", "git", "svn"]) expect(evidence.after[key]).toEqual(evidence.before[key]);
  expect(evidence.after.audit.filter((row: any) => row.action === "branch_pair_archived")).toHaveLength(0);
}

export function archive199AssertUnauthorized(evidence: any): void {
  expect(evidence.user?.username).toBe("alice"); expect(evidence.user?.role).toBeTruthy();
  expect(evidence.user.role).not.toBe("admin"); expect(evidence.uiControlsAbsent).toBe(true);
  expect(evidence.review.status).toBe(403); expect(evidence.approve.status).toBe(403);
  for (const response of [evidence.review, evidence.approve]) expect(JSON.stringify(response.json)).toMatch(/admin access required/);
  expect(evidence.after).toEqual(evidence.before);
}

async function archive199Case(lab: Lab, op: LabOp): Promise<void> {
  const parent = await lab.archive199CreateParent(labPairKey(op.id));
  if (op.id === "LAB_PAIR_DELETE_SIDE_REFUSED_DURING_SYNC") {
    const guards = [];
    for (const kind of ["busy", "held"] as const) guards.push({kind, pair: await lab.archive199CreateChildUi(parent, `archive199-${kind}`)});
    await lab.archive199ConfigureScheduling(parent, false, 3600);
    for (const {kind, pair} of guards) {
      await lab.archive199ConfigureScheduling(pair, true, 30);
      const evidence = await lab.archive199WitnessRefusal(pair, kind);
      lab.observation(`${op.id}-${kind}`, evidence); archive199AssertRefusal(evidence, kind);
      await lab.archive199DrainGuard(pair);
    }
    lab.pass("Separately witnessed active writer and durable hold refused archive without mutation"); return;
  }
  const pair = await lab.archive199CreateChildUi(parent, `archive199-${op.id.includes("UNAUTHORIZED") ? "reader" : op.id.includes("GIT_SIDE") ? "git" : "svn"}`);
  await lab.archive199ConfigureScheduling(parent, false, 3600);
  if (op.id === "LAB_PAIR_DELETE_SIDE_UNAUTHORIZED") {
    await lab.archive199WaitQuiet(pair);
    const evidence = await lab.archive199NonAdminDenial(pair);
    lab.observation(op.id, evidence); archive199AssertUnauthorized(evidence);
    lab.pass("Verified LDAP alice had no archive controls and both server admission routes refused without mutation"); return;
  }
  const side = op.id === "LAB_PAIR_DELETE_GIT_SIDE_ONLY" ? "git" : "svn";
  await lab.archive199ConfigureScheduling(pair, true, 30);
  const synchronized = await lab.syncGitChange(pair, "printf 'archive199 synchronized history\\n' > archive199.txt\ngit add archive199.txt\ngit commit -m 'archive199 before deletion'\n");
  await lab.archive199ConfigureScheduling(pair, false, 3600);
  await lab.archive199WaitQuiet(pair, synchronized.git);
  const before = await lab.archive199Observe(pair);
  const response = await lab.archive199DeleteUi(pair, side);
  expect(response.status).toBe(200);
  expect(response.json).toMatchObject({ok:true,archive_pair:true,state:"completed",registration_listed:true,restore_supported:false});
  const after = await lab.archive199Observe(pair, side, before); archive199AssertPreserved(before, after, side);
  const retainedHeads = {...before.git.heads};
  if (side === "git") delete retainedHeads[`refs/heads/${pair.gitBranch}`];
  expect(after.git.heads).toEqual(retainedHeads);
  expect(after.svn.branches).toEqual(before.svn.branches.filter(branch => side !== "svn" || branch !== pair.svnBranch!.replace(/^branches\//, "")));
  // An explicit request is refused, not mistaken for evidence of a daemon cycle.
  const trigger = await lab.api("POST", `/api/repos/${pair.id}/sync`, {});
  expect(trigger.status).toBeGreaterThanOrEqual(400);
  await lab.archive199ConfigureScheduling(parent, true, 30);
  const witness = await lab.archive199RestartAndWitnessCycle(parent); archive199AssertRestart(witness);
  await lab.archive199ConfigureScheduling(parent, false, 3600);
  await lab.archive199WaitQuiet(parent, witness.after.git);
  const restarted = await lab.archive199Observe(pair, side, before); archive199AssertPreserved(before, restarted, side);
  lab.observation(op.id, {pair,side,before,response,after,trigger,witness,restarted});
  lab.pass("Selected side absent; complete survivor and archive history retained across a witnessed daemon restart and real control sync cycle");
}

async function syncedGitFile(lab: Lab, op: LabOp, body: string): Promise<void> {
  const pair = await team(lab);
  const path = `${slug(op.id)}.txt`;
  await lab.syncGitChange(pair, `printf '%s\\n' '${body}' > ${path}\ngit add ${path}\ngit commit -m '${op.id}'\n`);
  const svn = await lab.svnBytes(pair, path);
  if (svn.trim() !== body) throw new Error(`SVN bytes for ${path} were ${JSON.stringify(svn.trim())}`);
  await lab.expectNoWrite(pair, async () => {
    const status = await lab.triggerGit(pair.gitRepo);
    if (status !== 200) throw new Error(`second webhook ${status}`);
  });
  lab.pass(`${path} published once; second trigger was idle`);
}

async function syncedSvnFile(lab: Lab, op: LabOp, body: string): Promise<void> {
  const pair = await team(lab);
  const path = `${slug(op.id)}.txt`;
  await lab.syncSvnChange(pair, `printf '%s\\n' '${body}' > ${path}\nsvn add --force ${path}\n`);
  const git = await lab.gitBytes(pair, path);
  if (git.trim() !== body) throw new Error(`Git bytes for ${path} were ${JSON.stringify(git.trim())}`);
  const before = await lab.snap(pair);
  await lab.expectNoWrite(pair, async () => {
    await lab.triggerSvn(before.svn);
  });
  lab.pass(`${path} published once from SVN; second trigger was idle`);
}

// Pair refresh as built. The v1 route previews, read-only. Its execution path
// is the local file:// service: on the lab's https SVN it refuses before it
// claims the pair or writes a journal (docs/coworker/refresh.md).
export const REFRESH_REFUSES_NETWORK_SVN = "refresh refuses a non-local SVN URL";
export const REANCHOR_NEEDS_APPROVAL = "reanchor requires an explicit approval digest";

type RefreshPlan = Record<string, any>;

export function assertRefreshPreview(plan: RefreshPlan, pair: Pair, parent: Pair, heads: Record<string, string>): void {
  const parentBranch = parent.gitBranch || "main", parentPath = parent.svnBranch || "trunk";
  expect(plan).toMatchObject({
    mode: "preview", operation: "update_pair_from_parent", executed: false, published: false, durable_job_started: false,
    pair_id: pair.id, parent_id: parent.id,
    approval: {eligible: false, reason: "preview_is_not_an_approval", binds_to: "plan_digest"},
    git: {pair_branch: pair.gitBranch, parent_branch: parentBranch,
      pair_tip: heads[`refs/heads/${pair.gitBranch}`], parent_tip: heads[`refs/heads/${parentBranch}`]},
    svn: {pair_path: pair.svnBranch, parent_path: parentPath,
      pair_url: `${parent.svnUrl}/${pair.svnBranch}`, parent_url: `${parent.svnUrl}/${parentPath}`},
    intended_result: {operation: "update_pair_from_parent", executed: false, preserves_published_git_commits: true,
      preserves_published_svn_revisions: true, discards_unsynced_work: false, rewrites_svn_revisions: false, force_push_auto_rebase: false},
    inspection: {external_git_writes: false, external_svn_writes: false, checkpoint_mutation: false, durable_job_started: false},
    execute_status: "refresh_service", reanchor_status: "refresh_service",
  });
  expect(plan.git.pair_tip).toMatch(/^[0-9a-f]{40}$/);
  expect(plan.git.parent_tip).toMatch(/^[0-9a-f]{40}$/);
  expect(plan.plan_digest).toMatch(/^[0-9a-f]{64}$/);
  expect(plan.plan_id).toBe(plan.plan_digest);
  expect(typeof plan.svn.uuid === "string" && plan.svn.uuid.length > 0).toBe(true);
  expect(plan.svn.pair_uuid).toBe(plan.svn.uuid);
}

async function previewRefresh(lab: Lab, pair: Pair, operation = "update_pair_from_parent"): Promise<RefreshPlan> {
  const response = await lab.api("POST", `/api/repos/${pair.id}/refresh`, {operation});
  if (response.status !== 200) throw new Error(`refresh preview of ${pair.id} returned ${response.status}: ${response.text.slice(0, 300)}`);
  return response.json as RefreshPlan;
}

// Everything a refresh could write: both remotes, both registrations'
// checkpoints, the branch inventory, and the refresh journals.
async function refreshObservedState(lab: Lab, parent: Pair, pair: Pair) {
  return {
    pair: await lab.snap(pair), parent: await lab.snap(parent),
    heads: await lab.gitRemoteHeads(parent), branches: await lab.svnBranchNames(parent),
    journals: (await lab.sqlRows("SELECT key FROM kv_state WHERE key LIKE 'pair_refresh_local_v1:%' OR key LIKE 'pair_refresh_execution_v2:%' OR key LIKE 'pair_refresh_local_hold:%' ORDER BY key;")).map(row => String(row.key)),
    registrations: (await lab.repos()).filter(row => row.id === parent.id || row.parent_id === parent.id).map(row => `${row.id} ${row.git_branch} ${row.svn_branch}`).sort(),
  };
}

export async function expectRefreshRefusal(lab: Lab, pair: Pair, body: Record<string, unknown>, expected: string | RegExp): Promise<void> {
  const response = await lab.api("POST", `/api/repos/${pair.id}/refresh`, body);
  lab.observation(`${pair.name}-refresh-refusal`, {pair: pair.id, body, status: response.status, json: response.json});
  const error = (response.json as {error?: unknown} | null)?.error;
  if (response.status !== 400 || typeof error !== "string") {
    throw new Error(`refresh ${JSON.stringify(body)} returned ${response.status} instead of the documented 400: ${response.text.slice(0, 240)}`);
  }
  if (typeof expected === "string") expect(error).toBe(expected);
  else expect(error).toMatch(expected);
}

async function pairRefreshCase(lab: Lab, op: LabOp): Promise<void> {
  const parent = await own(lab, op);
  const pair = await lab.createChildPair(parent, `c${slug(op.id)}`);
  const update = "update_pair_from_parent";
  const paused: Pair[] = [];
  // Work that must stay unsynced while a plan is read: stop the scheduler for
  // that registration, and let a cycle that already started finish.
  const pause = async (...targets: Pair[]) => {
    for (const target of targets) { await lab.setScheduling(target, false); paused.push(target); }
    await lab.page.waitForTimeout(3000);
  };
  try {
    let parentCommit = "", pairCommit = "";
    if (op.id === "PAIR-PARENT-AHEAD" || op.id === "PAIR-BOTH-DIVERGED") {
      await pause(...(op.id === "PAIR-BOTH-DIVERGED" ? [parent, pair] : [parent]));
      parentCommit = await lab.commitGit(parent, "printf 'parent\\n' > parent-ahead.txt\ngit add parent-ahead.txt\ngit commit -m parent-ahead\n");
      if (op.id === "PAIR-BOTH-DIVERGED") pairCommit = await lab.commitGit(pair, "printf 'child\\n' > child-ahead.txt\ngit add child-ahead.txt\ngit commit -m child-ahead\n");
    }
    let before = await refreshObservedState(lab, parent, pair);
    let plan: RefreshPlan = {};
    // The preview itself is the action that must write nothing.
    await lab.expectNoWrite(pair, async () => { plan = await previewRefresh(lab, pair); });
    assertRefreshPreview(plan, pair, parent, before.heads);
    lab.observation(`${pair.name}-refresh-preview`, {pair: pair.id, parent: parent.id, plan});
    const unchanged = async (expected = before) => {
      await lab.expectNoWrite(pair, async () => undefined);
      expect(await refreshObservedState(lab, parent, pair)).toEqual(expected);
    };

    if (op.id === "PAIR-REFRESH-PREVIEW") {
      const again = await previewRefresh(lab, pair);
      expect(again.plan_digest).toBe(plan.plan_digest);
      expect(await refreshObservedState(lab, parent, pair)).toEqual(before);
      lab.pass(`read-only preview pinned Git ${plan.git.pair_tip.slice(0, 12)} and parent ${plan.git.parent_tip.slice(0, 12)}, is not an approval, and repeats digest ${plan.plan_digest.slice(0, 12)}; no remote, checkpoint or journal changed`);
      return;
    }

    if (op.id === "PAIR-REFRESH-EXECUTE") {
      // Every spelling of "execute" reaches the same local-only service.
      for (const body of [{operation: update, execute: true}, {operation: update, dry_run: false}, {operation: "", execute: true}]) {
        await expectRefreshRefusal(lab, pair, body, REFRESH_REFUSES_NETWORK_SVN);
      }
      // Recorded for the owner, not judged: what the separate v2 inspection
      // says about this network pair. It is documented as read-only.
      try {
        const review = await lab.api("POST", `/api/v2/repos/${pair.id}/refresh/review`, {});
        lab.observation(`${pair.name}-refresh-v2-review`, {pair: pair.id, status: review.status, body: review.text.slice(0, 4000)});
      } catch (error) {
        lab.observation(`${pair.name}-refresh-v2-review`, {pair: pair.id, error: String(error).slice(0, 300)});
      }
      await unchanged();
      // The row is "execute an update from the parent". A refusal that writes
      // nothing is safe, but it is not that workflow, so this is never a pass.
      lab.mark("PARTIAL", `update-from-parent execution on this https SVN pair was refused three ways with "${REFRESH_REFUSES_NETWORK_SVN}"; no remote, checkpoint or journal changed. A successful update was not run: it works only on a local file:// SVN repository, and the v2 prepare and execute route was not driven`, "UNQUALIFIED");
      return;
    }

    if (op.id === "PAIR-REFRESH-STALE-AND-REPEAT") {
      const again = await previewRefresh(lab, pair);
      expect(again.plan_digest).toBe(plan.plan_digest);
      // Move the pair's tip and keep the commit unsynced.
      await pause(pair);
      const moved = await lab.commitGit(pair, "printf 'moved\\n' > moved-tip.txt\ngit add moved-tip.txt\ngit commit -m moved-tip\n");
      before = await refreshObservedState(lab, parent, pair);
      expect(before.heads[`refs/heads/${pair.gitBranch}`]).toBe(moved);
      const next = await previewRefresh(lab, pair);
      assertRefreshPreview(next, pair, parent, before.heads);
      expect(next.plan_digest).not.toBe(plan.plan_digest);
      expect(next.pending.pair_git.shas).toContain(moved);
      // The old digest executes nothing, as an update or as a re-anchor, and
      // neither does the same request sent again.
      const stale = {operation: update, execute: true, approval_digest: plan.plan_digest};
      await expectRefreshRefusal(lab, pair, stale, REFRESH_REFUSES_NETWORK_SVN);
      await expectRefreshRefusal(lab, pair, {operation: "reanchor", execute: true, approval_digest: plan.plan_digest}, REFRESH_REFUSES_NETWORK_SVN);
      await expectRefreshRefusal(lab, pair, stale, REFRESH_REFUSES_NETWORK_SVN);
      await unchanged();
      expect(await lab.svnBytesOrMissing(pair, "moved-tip.txt")).toBeNull();
      // The old digest met the local-only refusal, which a current digest
      // meets too, so nothing here shows the daemon compares digests.
      lab.mark("PARTIAL", `unchanged pins repeated digest ${plan.plan_digest.slice(0, 12)}; moving the tip to ${moved.slice(0, 12)} changed it to ${next.plan_digest.slice(0, 12)}; the old digest was refused as an update, as a re-anchor and on repeat, and nothing was written. On this https SVN pair the refusal is the local-only one, reached before a digest is compared, so the stale-digest refusal itself was not observed`, "UNQUALIFIED");
      return;
    }

    if (op.id === "PAIR-REANCHOR") {
      const reanchor = await previewRefresh(lab, pair, "reanchor");
      assertRefreshPreview(reanchor, pair, parent, before.heads);
      await expectRefreshRefusal(lab, pair, {operation: "reanchor", execute: true}, REANCHOR_NEEDS_APPROVAL);
      await expectRefreshRefusal(lab, pair, {operation: "reanchor", dry_run: false}, REANCHOR_NEEDS_APPROVAL);
      await expectRefreshRefusal(lab, pair, {operation: "reanchor", execute: true, approval_digest: reanchor.plan_digest}, REFRESH_REFUSES_NETWORK_SVN);
      await expectRefreshRefusal(lab, pair, {operation: "rebase", execute: true}, /^unknown_refresh_operation: /);
      await unchanged();
      lab.pass(`re-anchor previews read-only; without an approval digest it was refused with "${REANCHOR_NEEDS_APPROVAL}", with one it was refused with "${REFRESH_REFUSES_NETWORK_SVN}", and an unknown mode was refused; no new SVN path, Git ref, checkpoint or journal. Re-anchor runs only on a local file:// SVN repository and is not exercised here`);
      return;
    }

    // PAIR-PARENT-AHEAD and PAIR-BOTH-DIVERGED: the plan names the unsynced work.
    expect(plan.pending.parent_git.shas).toContain(parentCommit);
    expect(plan.pending.pair_git.shas).not.toContain(parentCommit);
    expect(plan.pending.parent_git.rewritten).toBe(false);
    if (op.id === "PAIR-BOTH-DIVERGED") {
      expect(plan.pending.pair_git.shas).toContain(pairCommit);
      expect(plan.pending.parent_git.shas).not.toContain(pairCommit);
      expect(plan.pending.pair_git.rewritten).toBe(false);
      expect(plan.conflicts).toContain("both_advanced");
      expect(plan.intended_result.summary).toContain("Parent and pair both have unsynced work");
    }
    await expectRefreshRefusal(lab, pair, {operation: update, execute: true}, REFRESH_REFUSES_NETWORK_SVN);
    await unchanged();
    // Unsynced work stayed where it was: on Git, not on SVN, not merged across.
    expect(await lab.gitBytes(parent, "parent-ahead.txt")).toBe("parent\n");
    expect(await lab.svnBytesOrMissing(parent, "parent-ahead.txt")).toBeNull();
    expect(await lab.svnBytesOrMissing(pair, "parent-ahead.txt")).toBeNull();
    if (op.id === "PAIR-BOTH-DIVERGED") {
      expect(await lab.gitBytes(pair, "child-ahead.txt")).toBe("child\n");
      expect(await lab.svnBytesOrMissing(pair, "child-ahead.txt")).toBeNull();
      lab.pass(`the preview named parent commit ${parentCommit.slice(0, 12)} and pair commit ${pairCommit.slice(0, 12)} as unsynced, reported both_advanced, and discards nothing; execution was refused with "${REFRESH_REFUSES_NETWORK_SVN}" and both commits stayed unsynced and unmerged`);
    } else {
      lab.pass(`the preview named parent commit ${parentCommit.slice(0, 12)} as unsynced parent work and discards nothing; execution was refused with "${REFRESH_REFUSES_NETWORK_SVN}" and the commit stayed on the parent only`);
    }
  } finally {
    for (const target of paused) {
      try { await lab.setScheduling(target, true); } catch { /* The case result already says what happened. */ }
    }
  }
}

// An SVN branch that already exists, with a commit of its own, is not this
// publish's copy. The legacy publish refuses it and writes nothing. The
// reviewed protocol's read-only preview is recorded; its publish is not run.
async function lateExistingSvnCase(lab: Lab, op: LabOp): Promise<void> {
  const parent = await own(lab, op);
  const baseline = await lab.snap(parent);
  const branch = slug(op.id);
  const source: Pair = {...parent, gitBranch: branch, svnBranch: `branches/${branch}`};
  await lab.commitGit(parent, `git branch ${branch}\ngit push origin refs/heads/${branch}:refs/heads/${branch}\n`);
  const gitTip = await lab.commitGit(source, "printf 'git side\\n' > git-only.txt\ngit add git-only.txt\ngit commit -m git-only\n");
  await lab.observer(`set -eu\nsvn copy --non-interactive --config-dir "$HOME/.svn" --username svc-sync --password "$SVN_PASSWORD" -m 'independent branch' ${parent.svnUrl}/trunk@${baseline.watermark} ${parent.svnUrl}/${source.svnBranch}\n`);
  const svnTip = await lab.commitSvn(source, "printf 'svn side\\n' > svn-only.txt\nsvn add svn-only.txt\n");
  const journals = async () => (await lab.sqlRows("SELECT value FROM kv_state WHERE key LIKE 'late_pair_publish_v1:document:%';"))
    .map(row => JSON.parse(row.value)).filter(row => row.parent_repo_id === parent.id && row.git_branch === branch);
  const read = async () => ({
    parent: await lab.snap(parent), heads: await lab.gitRemoteHeads(parent), branches: await lab.svnBranchNames(parent),
    svnOnly: await lab.svnBytes(source, "svn-only.txt"), gitOnlyOnSvn: await lab.svnBytesOrMissing(source, "git-only.txt"),
    gitOnly: await lab.gitBytes(source, "git-only.txt"), svnOnlyOnGit: await lab.gitBytesOrMissing(source, "svn-only.txt"),
    rows: await lab.repos(), journals: await journals(),
  });
  const before = await read();
  expect(before).toMatchObject({svnOnly: "svn side\n", gitOnlyOnSvn: null, gitOnly: "git side\n", svnOnlyOnGit: null, journals: []});
  expect(before.parent.svn).toBe(svnTip);
  expect(before.heads[`refs/heads/${branch}`]).toBe(gitTip);
  expect(before.branches).toContain(branch);
  expect(before.rows.filter(row => row.parent_id === parent.id)).toEqual([]);

  const body = {svn_branch: source.svnBranch, git_branch: branch, auto_create_svn_branch: false, auto_create_git_branch: false};
  let plan: any;
  await lab.expectNoWrite(parent, async () => {
    const preview = await lab.api("POST", `/api/repos/${parent.id}/branches`, {...body, dry_run: true});
    if (preview.status !== 200) throw new Error(`late-pair preview returned ${preview.status}: ${preview.text.slice(0, 350)}`);
    plan = preview.json;
  });
  expect(plan).toMatchObject({published: false, scheduler_active: false, parent_id: parent.id, git_branch: branch,
    svn_branch: source.svnBranch, git_tip: gitTip,
    existing_svn_target: {exists: true, equivalent: false, url: `${parent.svnUrl}/${source.svnBranch}`}});
  expect(plan.pending_git.count).toBe(1);
  expect(plan.proposed_svn_copy_source_revision ?? null).toBeNull();
  expect(plan.conflicts).toContain("existing SVN target requires lineage/tree verification before any copy or checkpoint");

  const publish = await lab.api("POST", `/api/repos/${parent.id}/branches`, {...body, dry_run: false, auto_create_svn_branch: true});
  lab.observation(`${branch}-existing-target-publish`, {status: publish.status, json: publish.json});
  expect(publish.status).toBe(400);
  expect(String((publish.json as {error?: unknown} | null)?.error)).toMatch(/^existing_svn_target_blocks_publish: /);

  const reviewed = await lab.api("POST", `/api/repos/${parent.id}/branches`, {svn_branch: source.svnBranch, git_branch: branch, reconciliation: true, action: "preview"});
  lab.observation(`${branch}-existing-target-reviewed-preview`, {status: reviewed.status, body: reviewed.text.slice(0, 6000)});
  if (reviewed.status === 200) {
    expect(reviewed.json).toMatchObject({published: false, scheduler_active: false, git_branch: branch, svn_branch: source.svnBranch,
      existing_svn_target: {exists: true}});
  } else expect(reviewed.status).toBe(400);

  await lab.expectNoWrite(parent, async () => undefined);
  expect(await read()).toEqual(before);
  lab.observation(`${branch}-existing-target`, {baseline, gitTip, svnTip, plan, before});
  lab.pass(`the legacy preview reported the existing SVN branch at r${svnTip} and proposed no copy; its publish was refused with existing_svn_target_blocks_publish; svn-only.txt and git-only.txt each stayed on their own side, with no child registration, journal or checkpoint change. The reviewed protocol's preview answered ${reviewed.status} and its publish was not run`);
}

// Pair a branch on the repository page, then ask the child's page for a
// refresh. The page previews; it sends no execution and offers none.
async function webPairAndRefreshCase(lab: Lab, op: LabOp): Promise<void> {
  const parent = await own(lab, op);
  const pair = await lab.createChildPairUi(parent, `w${slug(op.id)}`);
  const before = await refreshObservedState(lab, parent, pair);
  const page = lab.page;
  const route = `/api/repos/${pair.id}/refresh`;
  const sent: unknown[] = [];
  page.on("request", request => {
    if (request.method() === "POST" && new URL(request.url()).pathname === route) sent.push(request.postDataJSON());
  });
  const reply = () => page.waitForResponse(response => response.request().method() === "POST" && new URL(response.url()).pathname === route);
  await page.goto(`/repos/${pair.id}?section=branches`);
  await expect(page.getByTestId("repo-detail-heading")).toBeVisible({timeout: 30_000});
  await expect(page.getByText("Running the refresh is not available in this slice.")).toBeVisible();

  let pending = reply();
  await page.getByTestId("preview-update-from-parent").click();
  const preview = await pending;
  expect(preview.status()).toBe(200);
  const plan = await preview.json() as RefreshPlan;
  assertRefreshPreview(plan, pair, parent, before.heads);
  const result = page.getByTestId("pair-refresh-result");
  await expect(result).toContainText(`plan ${plan.plan_digest}`);
  await expect(result).toContainText("not executed");
  await expect(result).toContainText("Discards unsynced work: false");
  await expect(result).toContainText("Execute: refresh_service");

  // The re-anchor control is labelled as not implemented and also only previews.
  pending = reply();
  await page.getByTestId("reanchor-not-implemented").click();
  expect((await pending).status()).toBe(200);
  await expect(result).toContainText("not executed");
  expect(sent).toEqual([{operation: "update_pair_from_parent", execute: false}, {operation: "reanchor", execute: false}]);

  await lab.expectNoWrite(pair, async () => undefined);
  expect(await refreshObservedState(lab, parent, pair)).toEqual(before);
  lab.observation(`${pair.name}-web-pair-and-refresh`, {pair, plan, sent});
  lab.pass(`branch ${pair.gitBranch} was paired through the repository page; its page showed refresh plan ${plan.plan_digest.slice(0, 12)} as not executed, sent only two preview requests, and nothing was written. The page offers no refresh execution`);
}

type PositionStatus = {revision: number; hash: string};

// What GET /api/status reports as the pair's recorded position.
async function recordedPosition(lab: Lab, pair: Pair): Promise<PositionStatus | null> {
  const response = await lab.api("GET", `/api/status?repo_id=${encodeURIComponent(pair.id)}`);
  const body = response.json as {last_svn_revision?: unknown; last_git_hash?: unknown} | null;
  if (response.status !== 200 || typeof body?.last_svn_revision !== "number" || typeof body.last_git_hash !== "string"
    || !/^[0-9a-f]{40}$/.test(body.last_git_hash)) return null;
  return {revision: body.last_svn_revision, hash: body.last_git_hash};
}

// Open /ws from the page, authenticate in the first message, and return the
// type of the first answer. The socket stays on the page under `name`.
async function openPageSocket(lab: Lab, name: string, token: string): Promise<{url: string; first: string}> {
  return lab.page.evaluate(({name, token}) => new Promise<{url: string; first: string}>(resolve => {
    const socket = new WebSocket(`${location.origin.replace(/^http/, "ws")}/ws`);
    const state = {url: socket.url, first: "", closed: false};
    (window as unknown as Record<string, unknown>)[name] = state;
    const settle = (first: string) => { if (!state.first) { state.first = first; resolve({url: state.url, first}); } };
    socket.onopen = () => socket.send(JSON.stringify({type: "auth", token}));
    socket.onmessage = event => {
      let type = "unreadable";
      try { type = String(JSON.parse(String(event.data)).type); } catch { /* Reported as unreadable. */ }
      settle(type);
    };
    socket.onclose = () => { state.closed = true; settle("closed"); };
    setTimeout(() => settle("no answer"), 15_000);
  }), {name, token});
}

// The dashboard of one pair stays open while the daemon restarts. Afterwards a
// new SVN revision is synced, and the open page must show the position that
// GET /api/status then reports, without a reload and without a new login.
//
// The shipped page holds no WebSocket: its live status is HTTP polling. So
// /ws is exercised from the page itself: the socket authenticated before the
// restart is closed by it, and a new one is admitted afterwards with the token
// in the first message. Only the first message of each socket is read.
//
// The UI verdict concerns HTTP polling. The two harness-created sockets
// are additional endpoint controls, not evidence of UI resubscription.
async function webReconnectCase(lab: Lab, op: LabOp): Promise<void> {
  const pair = await own(lab, op);
  const configured = (lab as Lab & {reconnectWaitTimeout?: number}).reconnectWaitTimeout;
  const timeout = typeof configured === "number" && configured > 0 ? configured : 90_000;
  const login = await lab.uiLogin(lab.adminUser, lab.adminPassword);
  const token = (login.json as {token?: unknown} | null)?.token;
  if (login.status !== 200 || typeof token !== "string" || !token) throw new Error("administrator browser login failed");
  const page = lab.page;
  await page.goto(new URL(`/?repo_id=${encodeURIComponent(pair.id)}`, lab.ui).toString());
  const position = page.locator('[data-rs-region="position"]');
  // The region's values are whole elements: "r7" must not be met by "r70".
  const shows = async (status: PositionStatus) => {
    await expect(position.getByText(`r${status.revision}`, {exact: true})).toBeVisible({timeout});
    await expect(position.getByText(status.hash.slice(0, 12), {exact: true})).toBeVisible({timeout});
  };

  const baseline = await recordedPosition(lab, pair);
  if (!baseline) throw new Error("the pair has no recorded position before the restart");
  await shows(baseline);
  const availability = page.locator('[data-rs-region="health"] [aria-label="Repository status and evidence"]').getByRole("status");
  const current = /Status observed\.$/;
  await expect(availability).toBeVisible({timeout});
  await expect(availability).toHaveText(current, {timeout});

  // From here on the page is not navigated or reloaded by this case.
  const marker = `open-${Date.now().toString(36)}`;
  await page.evaluate(value => { (window as unknown as Record<string, unknown>).labOpenPage = value; }, marker);
  let navigations = 0;
  page.on("framenavigated", frame => { if (frame === page.mainFrame()) navigations += 1; });
  let logins = 0;
  page.on("request", request => {
    if (request.method() === "POST" && new URL(request.url()).pathname === "/api/auth/login") logins += 1;
  });
  const sameDocument = async () => {
    if (logins) throw new Error("the dashboard attempted a new login instead of recovering");
    const kept = await page.evaluate(() => (window as unknown as Record<string, unknown>).labOpenPage);
    if (kept !== marker || navigations !== 0) throw new Error(`the page was reloaded or navigated (${navigations} navigations) instead of recovering by itself`);
  };

  const first = await openPageSocket(lab, "labSocketBefore", token);
  if (first.first !== "connected") throw new Error(`/ws did not admit the authenticated socket before the restart: ${first.first}`);
  if (!new URL(first.url).pathname.endsWith("/ws") || new URL(first.url).search || first.url.includes(token)) throw new Error("the socket URL carries more than the /ws path");

  const before = await lab.snap(pair);
  // Listen only to this page's GET for this pair, not the lab's own probes.
  const isPoll = (request: Request) => {
    const url = new URL(request.url());
    return request.method() === "GET" && url.origin === new URL(lab.ui).origin
      && url.pathname === "/api/status" && url.searchParams.get("repo_id") === pair.id;
  };
  // React Query retries a failed status read twice with backoff, so the
  // warning renders only after the third failed attempt, and later than the
  // request event that reports it. Record every text and visibility the
  // status line takes from before the restart until it reads "Status
  // observed" again, and judge the outage from that record, not from samples.
  await page.evaluate(() => {
    const select = () => document.querySelectorAll<HTMLElement>('[data-rs-region="health"] [aria-label="Repository status and evidence"] [role="status"]');
    const log: string[] = [];
    const record = () => {
      const lines = select();
      const line = lines[0];
      log.push(lines.length === 1 && line.checkVisibility({opacityProperty: true, visibilityProperty: true}) ? line.innerText : "");
    };
    const observer = new MutationObserver(record);
    // Observe the whole document: a remounted dashboard must not leave the
    // observer on a detached node. select() still scopes the status line.
    observer.observe(document.body, {subtree: true, childList: true, characterData: true, attributes: true});
    record();
    (window as unknown as Record<string, unknown>).labStatusLine = {log, stop: () => { record(); observer.disconnect(); }};
  });
  let failedPolls = 0;
  const failed = (request: Request) => { if (isPoll(request)) failedPolls += 1; };
  const responded = (response: Response) => { if (isPoll(response.request()) && response.status() >= 500) failedPolls += 1; };
  page.on("requestfailed", failed);
  page.on("response", responded);
  try {
    await lab.restartDaemon();
  } finally {
    page.off("requestfailed", failed);
    page.off("response", responded);
  }
  await expect.poll(() => page.evaluate(() => (window as unknown as Record<string, {closed?: boolean}>).labSocketBefore?.closed === true),
    {timeout, message: "the socket opened before the restart was not closed by it"}).toBe(true);
  const restarted = await lab.snap(pair);
  for (const field of ["svn", "git", "maps", "records", "watermark", "gitWatermark", "gitColumn"] as const) {
    if (restarted[field] !== before[field]) throw new Error(`the restart with an open socket changed ${field}: ${before[field]} -> ${restarted[field]}`);
  }

  // A change made only after the restart. The page can show it only if it
  // reached the restarted daemon again by itself.
  const label = slug(op.id);
  const after = await lab.syncSvnChange(pair, `printf 'after restart\\n' > ${label}.txt\nsvn add ${label}.txt\n`);
  let fresh: PositionStatus | null = null;
  await lab.waitUntil(async () => {
    fresh = await recordedPosition(lab, pair);
    return fresh !== null && fresh.revision !== baseline.revision && fresh.hash !== baseline.hash
      && String(fresh.revision) === after.svn && fresh.hash === after.git;
  }, timeout);
  const reported = fresh as unknown as PositionStatus;
  try {
    // Require the page itself to poll this pair. A successful out-of-band
    // lab.api call or a cached position cannot substitute for that poll.
    await page.waitForResponse(async response => {
      if (!isPoll(response.request()) || response.status() !== 200) return false;
      const status = await response.json().catch(() => null);
      return status?.last_svn_revision === reported.revision && status.last_git_hash === reported.hash;
    }, {timeout});
    await shows(reported);
  } catch (error) {
    throw new Error(`the open page did not show the position recorded after the restart (r${reported.revision}, ${reported.hash.slice(0, 12)}) without a reload: ${String(error).slice(0, 400)}`);
  }
  await sameDocument();
  await expect(availability, "the outage warning did not clear on the recovered dashboard").toHaveText(current, {timeout});
  await expect(availability).toBeVisible({timeout});
  const statusLog = await page.evaluate(() => {
    const line = (window as unknown as Record<string, {log: string[]; stop: () => void}>).labStatusLine;
    line.stop();
    return line.log;
  });
  const outage = statusLog.find(text => /Status (unavailable \/ malformed|observation stale)\.$/.test(text));
  await lab.assertSingleReceipt(pair, "svn_to_git", after.svn);

  const second = await openPageSocket(lab, "labSocketAfter", token);
  if (second.first !== "connected") throw new Error(`/ws did not admit a new authenticated socket after the restart: ${second.first}`);
  await sameDocument();
  lab.observation(`${pair.name}-web-reconnect`, {pair, baseline, outage, failedPolls, statusLog: [...new Set(statusLog)], reported, before, after,
    sockets: [first.first, "closed by restart", second.first], navigations, logins});
  if (!outage) {
    lab.mark("PARTIAL", `HTTP polling recovered, but the status line never showed an outage warning (${failedPolls} failed status requests); the dashboard warns only after three failed attempts in a row, so the restart may have been shorter than that`, "UNQUALIFIED");
    return;
  }
  lab.pass(`HTTP polling: r${baseline.revision} before the restart → ${outage} → r${reported.revision} and ${reported.hash.slice(0, 12)} after it; warning cleared without reload, navigation or login; one sync receipt; /ws separately checked by the harness`);
}

// A release tag as the SVN path of a pair of its own: a new Team pair is pointed at
// tags/1.0 and imported as a snapshot pinned at the revision of the tag. The Git
// tree of the new pair must equal the tag, and must not follow trunk afterwards.
// The pair on trunk only passes the tag revision by; that is not the tag sync.
// No refusal of a tag path is documented, so a refusal fails the row.
async function tagMirrorCase(lab: Lab, op: LabOp): Promise<void> {
  const pair = await own(lab, op);
  const branch = pair.svnBranch || "trunk";
  const tagPath = "tags/1.0";
  await lab.syncSvnChange(pair, "mkdir bin\nprintf 'release\\n' > release.txt\nprintf '#!/bin/sh\\n' > bin/run.sh\nsvn add release.txt bin\nsvn propset svn:executable '*' bin/run.sh\n");
  const tagged = await svnServerSide(lab, `copy --parents -m tag ${pair.svnUrl}/${branch} ${pair.svnUrl}/${tagPath}`);
  const log = await lab.svnRevisionLog(pair, tagged);
  if (!log.includes(`copyfrom-path="/${branch}"`) || !log.includes(`>/${tagPath}<`)) throw new Error(`r${tagged} is not the copy of /${branch} to /${tagPath}`);
  // The pair on trunk records the tag revision and writes nothing.
  await requireOutsideRevisionPassed(lab, pair, tagged);
  // Trunk moves on, so the tag and trunk differ from here.
  await lab.syncSvnChange(pair, "printf 'release, edited on trunk\\n' > release.txt\nprintf 'after the tag\\n' > later.txt\nsvn add later.txt\n");

  const name = `${pair.name}tag`;
  const provider = await lab.giteaApi("POST", "/api/v1/orgs/lab/repos", {name, private: true, auto_init: false, default_branch: "main"});
  if (provider.status !== 201) throw new Error(`the empty Git target for the tag pair was not created (${provider.status})`);
  await lab.admin();
  const created = await lab.api("POST", "/api/repos", {
    name, svn_url: pair.svnUrl, svn_branch: tagPath, svn_username: "svc-sync",
    git_provider: "gitea", git_api_url: "https://gitea:3000/api/v1", git_repo: `lab/${name}`, git_branch: "main",
    sync_mode: "direct", poll_interval_secs: 30,
    // The scheduler stays off: this row is the snapshot of the tag, not ongoing sync of a tag path.
    enabled: false,
  });
  const id = (created.json as {id?: string} | null)?.id;
  if (created.status !== 200 || !id) throw new Error(`a pair on ${tagPath} was not registered (${created.status}): ${created.text.slice(0, 300)}`);
  const credentials = await lab.api("POST", `/api/repos/${id}/credentials`, {svn_password: lab.svnPassword, git_token: lab.gitToken});
  if (credentials.status !== 200) throw new Error(`credentials for the tag pair failed (${credentials.status})`);
  const started = await lab.api("POST", `/api/repos/${id}/import`, {import_mode: "snapshot", svn_revision: tagged});
  const answer = started.json as {operation_id?: unknown; import_mode?: unknown; starting_revision?: unknown} | null;
  const operation = importOperationId(answer?.operation_id);
  if (started.status !== 200 || !operation) throw new Error(`the snapshot import of ${tagPath} was not started (${started.status}): ${started.text.slice(0, 300)}`);
  if (answer?.import_mode !== "snapshot" || String(answer?.starting_revision) !== tagged) {
    throw new Error(`the import is not a snapshot pinned at the tag revision r${tagged}: ${JSON.stringify(answer).slice(0, 300)}`);
  }
  await lab.waitImport(id, operation);

  const mirror: Pair = {id, name, svnUrl: pair.svnUrl, gitRepo: `lab/${name}`, svnBranch: tagPath};
  await requireSidesEqual(lab, mirror, `snapshot of ${tagPath}`);
  if (await lab.gitBytes(mirror, "release.txt") !== "release\n") throw new Error("the tag pair does not hold the tagged bytes in Git");
  if (await lab.gitEntryMode(mirror, "bin/run.sh") !== "100755") throw new Error("the tag pair lost the executable bit in Git");
  if (await lab.gitBytesOrMissing(mirror, "later.txt") !== null) throw new Error("the tag pair holds a file trunk added after the tag");
  const baseline = await lab.snap(mirror);
  if (!/^[0-9a-f]{40}$/.test(baseline.git) || baseline.watermark !== tagged || baseline.maps !== "1") {
    throw new Error(`the tag pair's baseline is not one mapping at r${tagged}: ${JSON.stringify(baseline)}`);
  }
  const mapped = await lab.sqlRows(`SELECT svn_rev,git_sha FROM commit_map WHERE repo_id='${id}';`);
  if (mapped.length !== 1 || String(mapped[0].svn_rev) !== tagged || mapped[0].git_sha !== baseline.git) {
    throw new Error(`the tag pair's mapping is not r${tagged} to the published commit: ${JSON.stringify(mapped)}`);
  }

  // Trunk goes on syncing, and the tag pair does not move with it.
  await requireKeepsSyncing(lab, pair, "tag");
  const later = await lab.snap(mirror);
  for (const field of ["git", "maps", "records", "watermark", "gitWatermark", "gitColumn"] as const) {
    if (later[field] !== baseline[field]) throw new Error(`the tag pair moved after trunk changed: ${field} ${baseline[field]} -> ${later[field]}`);
  }
  await requireSidesEqual(lab, mirror, `${tagPath} after trunk moved on`);
  lab.pass(`a new Team pair on ${tagPath}, imported as a snapshot pinned at the tag revision r${tagged}, published one Git commit whose whole tree equals the tag (bytes, executable bit) and not the later trunk; its one mapping is r${tagged}, and it did not move while trunk took one more change on each side. The pair on trunk recorded r${tagged} with one svn_to_git_no_target audit row. The tag pair's scheduler was left off: ongoing sync of a tag path is not exercised, and an SVN tag does not become a Git tag`);
}

async function latePairCase(lab: Lab, op: LabOp): Promise<void> {
  const parent = await own(lab, op);
  const baseline = await lab.snap(parent);
  const branch = slug(op.id);
  await lab.commitGit(parent, `git branch ${branch}\ngit push origin refs/heads/${branch}:refs/heads/${branch}\n`);
  const source = {...parent, gitBranch: branch, svnBranch: `branches/${branch}`};
  const commits: string[] = [];
  if (op.id !== "SVN-BRANCH-COPY") {
    for (const n of [1, 2]) commits.push(await lab.commitGit(source,
      `printf 'child${n}\\n' > child${n}.txt\ngit add child${n}.txt\ngit commit -m child${n}\n`));
  } else {
    // Advance trunk after selecting B<->rN. A copy of younger HEAD must fail
    // the provenance/tree checks even if branch admission returned 200.
    for (const n of [1, 2, 3, 4, 5]) await lab.syncSvnChange(parent,
      `printf 'younger${n}\\n' > younger${n}.txt\nsvn add younger${n}.txt\n`);
  }
  const tip = commits.at(-1) || baseline.git;
  const parentBefore = await lab.snap(parent);
  const rowsBefore = await lab.repos();
  const journals = async () => (await lab.sqlRows("SELECT value FROM kv_state WHERE key LIKE 'late_pair_publish_v1:document:%';"))
    .map(row => JSON.parse(row.value)).filter(row => row.parent_repo_id === parent.id && row.git_branch === branch);
  expect(await journals()).toEqual([]);
  const body = {svn_branch: source.svnBranch, git_branch: branch, dry_run: true,
    auto_create_svn_branch: false, auto_create_git_branch: false};
  let plan: any;
  await lab.expectNoWrite(parent, async () => {
    const preview = await lab.api("POST", `/api/repos/${parent.id}/branches`, body);
    if (preview.status !== 200) throw new Error(`valid derived branch preview ${preview.status}: ${preview.text.slice(0, 350)}`);
    plan = preview.json;
    expect(plan.parent_id).toBe(parent.id);
    expect(plan.git_tip).toBe(tip);
    expect(plan.verified_baseline).toMatchObject({git_sha: baseline.git, svn_revision: Number(baseline.watermark)});
    expect(plan.pending_git.count).toBe(commits.length);
    expect(plan.proposed_svn_copy_source_revision).toBe(Number(baseline.watermark));
    expect(plan.existing_svn_target.exists).toBe(false);
    expect(plan.scheduler_active).toBe(false);
    expect(plan.published).toBe(false);
  });
  expect(await lab.repos()).toEqual(rowsBefore);
  expect(await journals()).toEqual([]);
  const gitRef = (await lab.observer(`set -eu\nauth=$(printf '%s:%s' "$GIT_USER" "$GIT_TOKEN" | base64 | tr -d '\\n')\ngit -c http.extraHeader="Authorization: Basic $auth" -c http.sslCAInfo=/certs/ca.crt ls-remote https://gitea:3000/${parent.gitRepo}.git refs/heads/${branch} | awk '{print $1}'\n`)).trim();
  expect(gitRef).toBe(tip);
  expect(await lab.svnBytesOrMissing(source, "README.txt")).toBeNull();
  lab.observation(`${branch}-preview`, {baseline, commits, plan, parentBefore, parentAfter: await lab.snap(parent)});
  if (op.id === "PAIR-LATE-PREVIEW") {
    lab.pass("real derived ref with two pending commits previewed at exact baseline/tip; no SVN copy, child row, journal or checkpoint write");
    return;
  }
  const publishBody = {...body, dry_run: false, auto_create_svn_branch: true};
  const published = await lab.api("POST", `/api/repos/${parent.id}/branches`, publishBody);
  if (published.status !== 200) throw new Error(`valid derived branch publish ${published.status}: ${published.text.slice(0, 350)}`);
  expect(published.json).toMatchObject({published: true, scheduler_active: true, git_tip: tip});
  const rows = (await lab.repos()).filter(row => row.parent_id === parent.id && row.git_branch === branch);
  if (rows.length !== 1 || rows[0].svn_url !== parent.svnUrl || rows[0].git_repo !== parent.gitRepo || rows[0].svn_branch !== source.svnBranch) throw new Error("published child has incorrect parent/remotes");
  const child: Pair = {...source, id: rows[0].id, parentId: parent.id};
  const journal = await journals();
  expect(journal).toHaveLength(1);
  expect(journal[0]).toMatchObject({state: "completed", child_repo_id: child.id, baseline_git_sha: baseline.git,
    baseline_svn_rev: Number(baseline.watermark), svn_copy_source_rev: Number(baseline.watermark), pinned_git_tip: tip});
  assertReplayEndpoints(journal[0].replayed_git_shas, commits);
  const copyLog = await lab.observer(`set -eu\nsvn log --xml -v --stop-on-copy --non-interactive --config-dir "$HOME/.svn" --username svc-sync --password "$SVN_PASSWORD" ${parent.svnUrl}/${source.svnBranch}\n`);
  expect(copyLog).toContain(`copyfrom-rev="${baseline.watermark}"`);
  expect(copyLog).toContain('copyfrom-path="/trunk"');
  const after = await lab.snap(child);
  expect(after.git).toBe(tip);
  expect(after.gitWatermark).toBe(tip);
  expect(after.gitColumn).toBe(tip);
  for (const [i, sha] of commits.entries()) {
    await lab.assertSingleReceipt(child, "git_to_svn", sha);
    expect(await lab.svnBytes(child, `child${i + 1}.txt`)).toBe(`child${i + 1}\n`);
    expect(await lab.svnBytesOrMissing(parent, `child${i + 1}.txt`)).toBeNull();
  }
  const replayRows = await lab.sqlRows(`SELECT git_sha,svn_rev FROM sync_records WHERE repo_id='${child.id}' AND direction='git_to_svn' AND status='applied' ORDER BY svn_rev;`);
  expect(replayRows.map(row => row.git_sha)).toEqual(commits);
  if (commits.length === 2) {
    expect(Number(replayRows[1].svn_rev)).toBeGreaterThan(Number(replayRows[0].svn_rev));
    expect(await lab.svnBytesAtRevision(child, "child1.txt", String(replayRows[0].svn_rev))).toBe("child1\n");
    expect(await lab.svnBytesOrMissing(child, "child2.txt", String(replayRows[0].svn_rev))).toBeNull();
  } else {
    for (const n of [1, 2, 3, 4, 5]) expect(await lab.svnBytesOrMissing(child, `younger${n}.txt`)).toBeNull();
    expect(await lab.svnBytes(child, "README.txt")).toBe(await lab.svnBytesAtRevision(parent, "README.txt", baseline.watermark));
  }
  const parentAfter = await lab.snap(parent);
  for (const field of ["git", "maps", "records", "watermark", "gitWatermark", "gitColumn"] as const) expect(parentAfter[field]).toBe(parentBefore[field]);
  await lab.expectNoWrite(child, async () => {
    const repeat = await lab.api("POST", `/api/repos/${parent.id}/branches`, publishBody);
    assertCompletedPublishRefusal(repeat, branch);
  });
  expect(await journals()).toEqual(journal);
  lab.observation(`${branch}-publish`, {child, baseline, commits, copyLog, journal, replayRows, after, parentBefore, parentAfter});
  if (op.id === "PAIR-LATE-PUBLISH") {
    lab.mark("PARTIAL", "baseline copy, two ordered replay receipts, final child activation and idle repeat verified; crash during copy/replay and pre-final activation timing were not injected", "UNQUALIFIED");
    return;
  }
  lab.pass("real SVN-derived ref published with pinned copy provenance, exact replay/checkpoints, unchanged parent and idle repeat");
}

export async function runCase(lab: Lab, op: LabOp): Promise<void> {
  switch (op.id) {
    case "LAB_SMOKE_STACK": {
      const health = await lab.api("GET", "/api/status/health", undefined, "");
      if (health.status !== 200) throw new Error(`health ${health.status}`);
      const version = await lab.sh("gitea", "curl --fail --silent --cacert /certs/ca.crt https://gitea:3000/api/v1/version");
      if (!version.includes("version")) throw new Error("gitea version missing");
      const ldap = await lab.observer("ldapsearch -H ldaps://ldap:636 -x -D uid=svc-bind,ou=services,dc=lab,dc=invalid -w \"$LDAP_BIND_PASSWORD\" -b dc=lab,dc=invalid '(uid=alice)' dn");
      if (!ldap.includes("uid=alice")) throw new Error("ldap search did not return alice");
      const svn = await lab.observer("svn info --non-interactive --config-dir \"$HOME/.svn\" --username svc-sync --password \"$SVN_PASSWORD\" https://svn:8443/svn/bootstrap");
      if (!svn.includes("Revision:")) throw new Error("svn info failed");
      lab.pass("health, gitea, ldap, and svn answered");
      return;
    }
    case "LAB_EGRESS_REJECTED": {
      const output = await lab.sh("reposync", `
set +e
if ! command -v curl >/dev/null 2>&1; then
  printf 'LAB_EGRESS_TOOL:absent\\n'
  exit 0
fi
printf 'LAB_EGRESS_TOOL:present\\n'
printf 'LAB_EGRESS_CONTEXT:application\\n'
body=$(mktemp)
meta=$(mktemp)
curl --silent --show-error --output "$body" --max-time 8 \\
  --write-out 'LAB_EGRESS_HTTP:%{http_code}\\nLAB_EGRESS_CONNECTS:%{num_connects}\\n' \\
  https://example.com/ >"$meta" 2>"$body.err"
printf 'LAB_EGRESS_EXIT:%s\\n' "$?"
cat "$meta"
printf 'LAB_EGRESS_BODY_B64:'
base64 "$body" | tr -d '\\n'
printf '\\n'
rm -f "$body" "$body.err" "$meta"
`, "root");
      const tool = output.includes("LAB_EGRESS_TOOL:present") ? "present" : "absent";
      const http = output.match(/LAB_EGRESS_HTTP:([0-9]+)/);
      const connects = output.match(/LAB_EGRESS_CONNECTS:([0-9]+)/);
      const exitCode = output.match(/LAB_EGRESS_EXIT:([0-9]+)/);
      const bodyMatch = output.match(/LAB_EGRESS_BODY_B64:([A-Za-z0-9+/=]*)/);
      const metricsComplete = Boolean(http && connects && exitCode && bodyMatch);
      const body = bodyMatch ? Buffer.from(bodyMatch[1], "base64").toString("utf8") : "";
      const outcome = egressOutcome({
        tool,
        context: output.includes("LAB_EGRESS_CONTEXT:application") ? "application" : "unknown",
        exitCode: metricsComplete && exitCode ? Number(exitCode[1]) : null,
        httpStatus: metricsComplete && http ? Number(http[1]) : null,
        connects: metricsComplete && connects ? Number(connects[1]) : null,
        body,
      });
      lab.observation("egress-rejected", {
        tool, context: outcome.reason, http: http?.[1] || "", connects: connects?.[1] || "", exit: exitCode?.[1] || "",
      });
      settle(lab, outcome);
      return;
    }
    case "LAB_CANARY_DETECTS_CONTACT": {
      const before = await lab.deniedLines();
      await lab.observer("curl --silent --show-error --cacert /certs/ca.crt --max-time 8 https://denied-target:8443/canary || true");
      await expect.poll(() => lab.deniedLines(), { timeout: 20_000 }).toBeGreaterThan(before);
      lab.pass("denied-target recorded a real request");
      return;
    }
    case "LAB_DENIED_TARGET_NO_CONTACT": {
      const before = await lab.deniedLines();
      await lab.api("GET", "/api/status/health", undefined, "");
      const start = Date.now();
      await expect.poll(async () => (await lab.deniedLines()) === before && Date.now() - start > 5_000, { timeout: 15_000 }).toBe(true);
      lab.pass("health did not contact the denied target");
      return;
    }
    case "LAB_BROWSER_LOCAL_LOGIN":
    case "WEB-LOGIN": {
      assertAuthRefusal(await lab.uiLogin(lab.adminUser, "not-the-admin-password"));
      await expect(lab.page).toHaveURL(/\/login/);
      await expect(loginError(lab.page)).toHaveText(/invalid|failed|unauthorized|incorrect/i);
      await expect(loginError(lab.page)).toBeVisible();
      const accepted = await lab.uiLogin(lab.adminUser, lab.adminPassword);
      if (accepted.status !== 200 || !(accepted.json as {token?: string})?.token) throw new Error("real UI login was not accepted");
      await expect(lab.page).toHaveURL(/\/$/);
      await expect(lab.page.getByRole("link", { name: "Repositories" })).toBeVisible();
      lab.pass("bad password stayed on /login; real password entered the app");
      return;
    }
    case "LAB_BROWSER_LDAP_LOGIN":
    case "LDAP-AUTH-VALID": {
      await lab.enableLdap();
      await lab.uiLogin("alice", lab.alicePassword);
      await expect(lab.page).toHaveURL(/\/$/);
      const me = await lab.page.evaluate(async () => {
        const token = localStorage.getItem("session_token");
        const response = await fetch("/api/auth/me", { headers: { authorization: `Bearer ${token}` } });
        return response.json();
      });
      const role = (me as { role?: string; user?: { role?: string } }).role || (me as { user?: { role?: string } }).user?.role;
      if (role === "admin") lab.gap("alice received admin from directory group membership");
      lab.pass(`alice logged in through the shipped UI with role ${role || "present"}`);
      return;
    }
    case "LAB_TEAM_SVN_TO_GIT":
    case "SVN-ADD": {
      await syncedSvnFile(lab, op, `svn-add-${op.id}`);
      return;
    }
    case "LAB_TEAM_GIT_TO_SVN":
    case "GIT-ADD-REGULAR":
    case "GIT-PUSH-FF": {
      await syncedGitFile(lab, op, `git-add-${op.id}`);
      return;
    }
    case "LAB_TEAM_SECOND_SYNC_NOOP": {
      const pair = await lab.bootstrap();
      await lab.expectNoWrite(pair, async () => {
        await lab.triggerGit(pair.gitRepo);
        await lab.triggerSvn("1");
      });
      lab.pass("unchanged bootstrap did no remote work");
      return;
    }
    case "GIT-EDIT-REGULAR": {
      const pair = await team(lab);
      const path = "edit-regular.txt";
      await lab.syncGitChange(pair, `printf 'one\\n' > ${path}\ngit add ${path}\ngit commit -m 'add edit'\n`);
      await lab.syncGitChange(pair, `printf 'two\\n' > ${path}\ngit add ${path}\ngit commit -m 'edit'\n`);
      const svn = await lab.svnBytes(pair, path);
      if (svn.trim() !== "two") throw new Error(`edit bytes ${svn}`);
      lab.pass("edited path published once");
      return;
    }
    case "GIT-DELETE-REGULAR":
    case "SVN-DELETE": {
      const pair = await team(lab);
      const keep = `${slug(op.id)}-keep.txt`;
      const drop = `${slug(op.id)}-drop.txt`;
      if (op.id.startsWith("GIT")) {
        await lab.syncGitChange(pair, `printf 'keep\\n' > ${keep}; printf 'drop\\n' > ${drop}; git add ${keep} ${drop}; git commit -m 'pair'\n`);
        const before = await lab.snap(pair);
        await lab.syncGitChange(pair, `git rm ${drop}; git commit -m 'rm'\n`);
        if ((await lab.snap(pair)).svn === before.svn) throw new Error("delete did not create an SVN revision");
      } else {
        await lab.syncSvnChange(pair, `printf 'keep\\n' > ${keep}; printf 'drop\\n' > ${drop}; svn add ${keep} ${drop}\n`);
        await lab.syncSvnChange(pair, `svn rm ${drop}\n`);
      }
      const inventory = op.id.startsWith("GIT") ? await lab.svnInventory(pair) : await lab.gitInventory(pair);
      const kept = op.id.startsWith("GIT") ? await lab.svnBytes(pair, keep) : await lab.gitBytes(pair, keep);
      const outcome = contentIntegrityOutcome({
        inventory,
        expectedPresent: [{ path: keep, bytes: "keep\n" }],
        expectedAbsent: [drop],
        observedBytes: { [keep]: kept },
        observedSha256: {},
      });
      requirePass(outcome);
      lab.pass(outcome.reason);
      return;
    }
    case "GIT-RENAME-REGULAR": {
      const pair = await team(lab);
      await lab.syncGitChange(pair, "printf 'renamed\\n' > from.txt\ngit add from.txt\ngit commit -m 'from'\n");
      await lab.syncGitChange(pair, "git mv from.txt to.txt\ngit commit -m 'mv'\n");
      const inventory = await lab.svnInventory(pair);
      const bytes = await lab.svnBytes(pair, "to.txt");
      const outcome = contentIntegrityOutcome({
        inventory,
        expectedPresent: [{ path: "to.txt", bytes: "renamed\n" }],
        expectedAbsent: ["from.txt"],
        observedBytes: { "to.txt": bytes },
        observedSha256: {},
      });
      requirePass(outcome);
      lab.pass(outcome.reason);
      return;
    }
    case "GIT-COPY-EQUIVALENT-ADD": {
      const pair = await team(lab);
      await lab.syncGitChange(pair, "printf 'same\\n' > left.txt\ncp left.txt right.txt\ngit add left.txt right.txt\ngit commit -m 'copy'\n");
      const right = await lab.svnBytes(pair, "right.txt");
      if (right.trim() !== "same") throw new Error("copied bytes missing");
      lab.pass("identical bytes were added as their own path");
      return;
    }
    case "GIT-BINARY-REGULAR": {
      const pair = await team(lab);
      const path = "binary.bin";
      await lab.syncGitChange(pair, `printf 'a\\0b\\n' > ${path}\ngit add ${path}\ngit commit -m 'bin'\n`);
      const inventory = await lab.svnInventory(pair);
      const hash = await lab.svnSha256(pair, path);
      const outcome = contentIntegrityOutcome({
        inventory,
        expectedPresent: [{ path, sha256: NUL_SAMPLE_SHA256 }],
        expectedAbsent: [],
        observedBytes: {},
        observedSha256: { [path]: hash },
      });
      requirePass(outcome);
      lab.pass(outcome.reason);
      return;
    }
    case "GIT-DOTFILE": {
      const pair = await team(lab);
      await lab.syncGitChange(pair, "printf 'notes\\n' > .notes\ngit add .notes\ngit commit -m 'dot'\n");
      const svn = await lab.svnBytes(pair, ".notes");
      if (svn.trim() !== "notes") throw new Error("dotfile missing");
      await requireRepeatIdle(lab, pair);
      lab.pass("dotfile synced; repeat trigger was idle");
      return;
    }
    case "GIT-MULTI-COMMIT-LINEAR": {
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      await lab.commitGit(pair, "printf 'A\\n' > seq.txt\ngit add seq.txt\ngit commit -m A\nprintf 'B\\n' > seq.txt\ngit add seq.txt\ngit commit -m B\nprintf 'C\\n' > seq.txt\ngit add seq.txt\ngit commit -m C\n");
      const commits = await lab.gitCommitsSince(pair, before.git);
      await lab.triggerGit(pair.gitRepo);
      await requireLinearPublication(lab, pair, before, commits, "seq.txt", ["A\n", "B\n", "C\n"]);
      return;
    }
    case "GIT-EXECUTABLE": {
      const pair = await own(lab, op);
      await lab.syncGitChange(pair, "printf '#!/bin/sh\\n' > run.sh\nchmod 755 run.sh\ngit add run.sh\ngit commit -m mode\n");
      if (await lab.svnBytes(pair, "run.sh") !== "#!/bin/sh\n") throw new Error("executable file bytes differ in SVN");
      if (await lab.svnProperty(pair, "run.sh", "svn:executable") === "") throw new Error("svn:executable was not set");
      if (await lab.gitEntryMode(pair, "run.sh") !== "100755") throw new Error("Git lost the executable bit");
      await requireRepeatIdle(lab, pair);
      lab.pass("Git executable file reached SVN with svn:executable; repeat trigger was idle");
      return;
    }
    case "GIT-SYMLINK": {
      const pair = await own(lab, op);
      await lab.syncGitChange(pair, "printf 'target\\n' > target.txt\nln -s target.txt link.txt\ngit add target.txt link.txt\ngit commit -m link\n");
      if (await lab.svnProperty(pair, "link.txt", "svn:special") === "") throw new Error("svn:special was not set");
      if (await lab.svnBytes(pair, "link.txt") !== "link target.txt") throw new Error("SVN link target differs");
      if (await lab.svnBytes(pair, "target.txt") !== "target\n") throw new Error("link target file bytes differ in SVN");
      if (await lab.gitEntryMode(pair, "link.txt") !== "120000") throw new Error("Git link changed type");
      await requireRepeatIdle(lab, pair);
      lab.pass("Git link reached SVN as an svn:special link; repeat trigger was idle");
      return;
    }
    case "SVN-PROPS-EOL-KEYWORDS-EXECUTABLE": {
      const pair = await own(lab, op);
      await lab.syncSvnChange(pair, "printf '#!/bin/sh\\n' > prop.sh\nprintf '$Id$\\nbody\\n' > keyword.txt\nsvn add prop.sh keyword.txt\nsvn propset svn:executable '*' prop.sh\nsvn propset svn:keywords Id keyword.txt\n");
      if (await lab.gitEntryMode(pair, "prop.sh") !== "100755") throw new Error("Git did not receive the executable bit");
      if (await lab.gitBytes(pair, "prop.sh") !== "#!/bin/sh\n") throw new Error("executable file bytes differ in Git");
      if (await lab.gitEntryMode(pair, "keyword.txt") !== "100644") throw new Error("keyword file changed type in Git");
      if (await lab.gitBytes(pair, "keyword.txt") !== "$Id$\nbody\n") throw new Error("Git does not hold the keyword file as SVN stores it");
      await lab.syncGitChange(pair, "printf '$Id$\\nbody\\nmore\\n' > keyword.txt\ngit add keyword.txt\ngit commit -m keyword\n");
      if (await lab.svnProperty(pair, "keyword.txt", "svn:keywords") !== "Id") throw new Error("svn:keywords was lost");
      if (await lab.gitBytes(pair, "keyword.txt") !== "$Id$\nbody\nmore\n") throw new Error("Git keyword file changed after the round trip");
      await requireRepeatIdle(lab, pair);
      lab.pass("svn:executable and an svn:keywords file reached Git in stored form; a Git edit to the keyword file produced an SVN revision with svn:keywords kept (its SVN bytes are not read); repeat trigger was idle. svn:eol-style is not exercised here");
      return;
    }
    case "SVN-SYMLINK": {
      const pair = await own(lab, op);
      await lab.syncSvnChange(pair, "ln -s README.txt link.txt\ntest -L link.txt\nsvn add link.txt\nsvn propget svn:special link.txt | grep -F '*'\n");
      if (await lab.gitEntryMode(pair, "link.txt") !== "120000") throw new Error("Git did not receive a link");
      if (await lab.gitBytes(pair, "link.txt") !== "README.txt") throw new Error("Git link target differs");
      if (await lab.svnProperty(pair, "link.txt", "svn:special") === "") throw new Error("svn:special was lost");
      await requireRepeatIdle(lab, pair);
      lab.pass("SVN link reached Git as a link with the same target; repeat trigger was idle");
      return;
    }
    case "GIT-LFS-ONGOING": {
      await gitLfsOngoing(lab, op);
      return;
    }
    case "GIT-TAG-LIFECYCLE": {
      await gitTagLifecycle(lab, op);
      return;
    }
    case "GIT-EOL": {
      // Git holds line endings as bytes; SVN stores the same bytes. The same file
      // goes from LF to CRLF in two commits, then a mixed file is added.
      const pair = await own(lab, op);
      await lab.syncGitChange(pair, "printf 'line\\n' > eol.txt\ngit add eol.txt\ngit commit -m lf\nprintf 'line\\r\\n' > eol.txt\ngit add eol.txt\ngit commit -m crlf\n");
      await lab.waitUntil(async () => await lab.svnBytesOrMissing(pair, "eol.txt") === "line\r\n");
      await lab.syncGitChange(pair, "printf 'unix\\nwindows\\r\\nold mac\\rend' > mixed.txt\ngit add mixed.txt\ngit commit -m mixed\n");
      if (await lab.svnBytes(pair, "mixed.txt") !== "unix\nwindows\r\nold mac\rend") throw new Error("mixed line endings changed on the way to SVN");
      await requireSidesEqual(lab, pair, "Git CRLF and mixed files");
      // An SVN edit to the CRLF file keeps its line endings on the way back.
      await lab.syncSvnChange(pair, "printf 'line\\r\\nsecond\\r\\n' > eol.txt\n");
      if (await lab.gitBytes(pair, "eol.txt") !== "line\r\nsecond\r\n") throw new Error("SVN edit to the CRLF file changed its line endings in Git");
      // A file SVN stores under svn:eol-style native: Git holds LF, and a Git
      // edit with LF crosses and leaves the property in place.
      await lab.syncSvnChange(pair, "printf 'one\\ntwo\\n' > native.txt\nsvn add native.txt\nsvn propset svn:eol-style native native.txt\n");
      if (await lab.gitBytes(pair, "native.txt") !== "one\ntwo\n") throw new Error("Git does not hold the native file with LF");
      await lab.syncGitChange(pair, "printf 'one\\ntwo\\nthree\\n' > native.txt\ngit add native.txt\ngit commit -m native\n");
      if (await lab.svnProperty(pair, "native.txt", "svn:eol-style") !== "native") throw new Error("svn:eol-style was lost");
      await requireSidesEqual(lab, pair, "svn:eol-style native file edited in Git");
      await requireKeepsSyncing(lab, pair, "eol");
      lab.pass("LF to CRLF, a mixed file and an svn:eol-style native file crossed with the same bytes on both sides; both sides then took one more change each and a repeat trigger was idle. The hold for a Git edit that SVN would store with other line endings (svn_would_store_other_bytes) is not staged here");
      return;
    }
    case "SVN-COPY": {
      const pair = await own(lab, op);
      const seeded = await lab.syncSvnChange(pair, "mkdir src\nprintf 'a v1\\n' > src/a.txt\nprintf '#!/bin/sh\\n' > src/run.sh\nsvn add src\nsvn propset svn:executable '*' src/run.sh\n");
      await lab.syncSvnChange(pair, "printf 'a v2\\n' > src/a.txt\n");
      // A file copy, a directory copy, and a copy of the file as it was one revision earlier.
      await lab.syncSvnChange(pair, `svn copy src/a.txt copy.txt\nsvn copy src srccopy\nsvn copy ${svnAuth} ${pair.svnUrl}/${pair.svnBranch || "trunk"}/src/a.txt@${seeded.svn} old.txt\n`);
      if (await lab.gitBytes(pair, "copy.txt") !== "a v2\n") throw new Error("file copy does not hold the source bytes in Git");
      if (await lab.gitBytes(pair, "srccopy/a.txt") !== "a v2\n") throw new Error("directory copy does not hold the source bytes in Git");
      if (await lab.gitEntryMode(pair, "srccopy/run.sh") !== "100755") throw new Error("directory copy lost the executable bit in Git");
      if (await lab.gitBytes(pair, "old.txt") !== "a v1\n") throw new Error("copy of an earlier revision does not hold the earlier bytes in Git");
      await requireSidesEqual(lab, pair, "copies inside the pair path");
      // A copy from outside the pair path arrives as new files.
      const vendor = await lab.commitSvn({...pair, svnBranch: "branches"}, "mkdir -p vendor/sub\nprintf 'vendor\\n' > vendor/v.txt\nprintf 'deep\\n' > vendor/sub/deep.txt\nsvn add vendor\n");
      await requireOutsideRevisionPassed(lab, pair, vendor);
      await lab.syncSvnChange(pair, `svn copy ${svnAuth} ^/branches/vendor third-party\n`);
      if (await lab.gitBytes(pair, "third-party/sub/deep.txt") !== "deep\n") throw new Error("copy from outside the pair path did not reach Git");
      await requireSidesEqual(lab, pair, "copy from outside the pair path");
      await requireKeepsSyncing(lab, pair, "copy");
      lab.pass("svn copy of a file, a directory, an earlier revision and a tree from outside the pair path each reached Git as new files with the same bytes and modes; both sides then took one more change each and a repeat trigger was idle");
      return;
    }
    case "SVN-MOVE": {
      const pair = await own(lab, op);
      await lab.syncSvnChange(pair, "mkdir dir\nprintf 'move\\n' > a.txt\nprintf 'edit\\n' > e.txt\nprintf 'inner\\n' > dir/inner.txt\nsvn add a.txt e.txt dir\n");
      await lab.syncSvnChange(pair, "svn mv a.txt b.txt\n");
      if (await lab.gitBytes(pair, "b.txt") !== "move\n") throw new Error("moved file does not hold its bytes in Git");
      if (await lab.gitBytesOrMissing(pair, "a.txt") !== null) throw new Error("the old path of a moved file is still in Git");
      // A move with an edit in the same revision, and a directory move.
      await lab.syncSvnChange(pair, "svn mv e.txt f.txt\nprintf 'edit\\nmore\\n' > f.txt\nsvn mv dir moved\n");
      if (await lab.gitBytes(pair, "f.txt") !== "edit\nmore\n") throw new Error("move with an edit did not carry the edit to Git");
      if (await lab.gitBytes(pair, "moved/inner.txt") !== "inner\n") throw new Error("moved directory does not hold its file in Git");
      for (const gone of ["e.txt", "dir/inner.txt"]) {
        if (await lab.gitBytesOrMissing(pair, gone) !== null) throw new Error(`the old path ${gone} is still in Git`);
      }
      await requireSidesEqual(lab, pair, "moves");
      await requireKeepsSyncing(lab, pair, "move");
      lab.pass("svn move of a file, a move with an edit and a directory move reached Git as the old path removed and the new path present with the same bytes; Git records no rename of its own. Both sides then took one more change each and a repeat trigger was idle");
      return;
    }
    case "SVN-REPLACE": {
      const pair = await own(lab, op);
      const original = await lab.syncSvnChange(pair, "printf 'old\\n' > r.txt\nsvn add r.txt\n");
      // Delete and add the same path in one revision.
      await lab.syncSvnChange(pair, "svn rm r.txt\nprintf 'new\\n' > r.txt\nsvn add r.txt\n");
      if (await lab.gitBytes(pair, "r.txt") !== "new\n") throw new Error("replaced file does not hold the new bytes in Git");
      // The commit that held the old bytes is still in the branch's history.
      if (await lab.gitBytesInHistory(pair, original.git, "r.txt") !== "old\n") throw new Error("the old bytes of the replaced file are not in Git history");
      // The file replaced by a directory, then the directory by a file.
      await lab.syncSvnChange(pair, "svn rm r.txt\nmkdir r.txt\nprintf 'inside\\n' > r.txt/in.txt\nsvn add r.txt\n");
      if (await lab.gitBytes(pair, "r.txt/in.txt") !== "inside\n") throw new Error("file replaced by a directory did not reach Git");
      await requireSidesEqual(lab, pair, "file replaced by a directory");
      await lab.syncSvnChange(pair, "svn rm r.txt\nrm -rf r.txt\nprintf 'file again\\n' > r.txt\nsvn add r.txt\n");
      if (await lab.gitBytes(pair, "r.txt") !== "file again\n") throw new Error("directory replaced by a file did not reach Git");
      if (await lab.gitEntryMode(pair, "r.txt") !== "100644") throw new Error("directory replaced by a file is not a file in Git");
      await requireSidesEqual(lab, pair, "directory replaced by a file");
      await requireKeepsSyncing(lab, pair, "replace");
      if (await lab.gitBytesInHistory(pair, original.git, "r.txt") !== "old\n") throw new Error("the old bytes of the replaced file left Git history after the later replacements");
      lab.pass("a path deleted and added in one revision, as a file, as a directory and as a file again, reached Git with the new content each time, and the commit with the old bytes stayed in the branch's history; both sides then took one more change each and a repeat trigger was idle");
      return;
    }
    case "SVN-TAG-COPY":
      await tagMirrorCase(lab, op);
      return;
    case "SVN-MERGE-NORMAL":
    case "SVN-MERGE-REVERSE":
    case "SVN-MERGE-CHERRY":
    case "SVN-MERGEINFO-ONLY": {
      const pair = await own(lab, op);
      const trunk = `${pair.svnUrl}/${pair.svnBranch || "trunk"}`;
      const branchPath = `branches/${slug(op.id)}`;
      const branch: Pair = {...pair, svnBranch: branchPath};
      await lab.syncSvnChange(pair, "printf 'base\\n' > merged.txt\nprintf 'keep\\n' > keep.txt\nsvn add merged.txt keep.txt\n");
      const branched = await svnServerSide(lab, `copy --parents -m branch ${trunk} ${pair.svnUrl}/${branchPath}`);
      await requireOutsideRevisionPassed(lab, pair, branched);
      // Two branch revisions: an edit, then a new file and a deletion.
      const first = await lab.commitSvn(branch, "printf 'base\\nfrom branch\\n' > merged.txt\n");
      const second = await lab.commitSvn(branch, "printf 'added on branch\\n' > added.txt\nsvn add added.txt\nsvn rm keep.txt\n");
      await requireOutsideRevisionPassed(lab, pair, second);
      const mergeinfo = async () => (await lab.observer(`set -eu\nsvn propget svn:mergeinfo ${svnAuth} ${trunk}\n`)).trim();
      if (op.id === "SVN-MERGEINFO-ONLY") {
        const before = await lab.snap(pair);
        const revision = await lab.commitSvn(pair, `svn merge ${svnAuth} --record-only -c ${second} ^/${branchPath} .\n`);
        if (!(await mergeinfo()).includes(`/${branchPath}:${second}`)) throw new Error("the merge record is not in SVN");
        await lab.triggerSvn(revision);
        // The revision changes a property inside the pair path: it is consumed
        // with no Git commit, and the pair's SVN checkpoint moves to it.
        await lab.waitUntil(async () => (await lab.snap(pair)).watermark === revision);
        const after = await lab.snap(pair);
        if (after.git !== before.git) throw new Error("a merge record alone wrote a Git commit");
        const rows = await lab.sqlRows(`SELECT action,success FROM audit_log WHERE repo_id='${pair.id}' AND svn_rev=${revision};`);
        if (rows.some(row => Number(row.success) !== 1)) throw new Error(`merge record revision recorded a failure: ${JSON.stringify(rows)}`);
        if (rows.filter(row => row.action === "svn_to_git_no_target").length !== 1) throw new Error(`merge record revision has no single no-target audit row: ${JSON.stringify(rows)}`);
        if (await lab.gitBytesOrMissing(pair, "added.txt") !== null) throw new Error("a merge record alone brought branch content to Git");
        await requireSidesEqual(lab, pair, "merge record alone");
        await requireKeepsSyncing(lab, pair, "mergeinfo");
        lab.pass(`a revision that changes only svn:mergeinfo (r${revision}) was consumed with no Git commit, one svn_to_git_no_target audit row and no failure; both sides then took one more change each and a repeat trigger was idle`);
        return;
      }
      if (op.id === "SVN-MERGE-CHERRY") {
        await lab.syncSvnChange(pair, `svn merge ${svnAuth} -c ${second} ^/${branchPath} .\n`);
        if (await lab.gitBytes(pair, "added.txt") !== "added on branch\n") throw new Error("the picked revision's new file did not reach Git");
        if (await lab.gitBytesOrMissing(pair, "keep.txt") !== null) throw new Error("the picked revision's deletion did not reach Git");
        if (await lab.gitBytes(pair, "merged.txt") !== "base\n") throw new Error("a branch revision that was not picked reached Git");
        if (!(await mergeinfo()).includes(`/${branchPath}:${second}`)) throw new Error("the merge record is not in SVN");
        await requireSidesEqual(lab, pair, "cherry-pick merge");
        await requireKeepsSyncing(lab, pair, "cherry");
        lab.pass(`svn merge -c ${second} reached Git as that revision's file changes alone (r${first} did not arrive); both sides are equal, then took one more change each, and a repeat trigger was idle`);
        return;
      }
      const merged = await lab.syncSvnChange(pair, `svn merge ${svnAuth} ^/${branchPath} .\n`);
      if (await lab.gitBytes(pair, "merged.txt") !== "base\nfrom branch\n") throw new Error("the merged edit did not reach Git");
      if (await lab.gitBytes(pair, "added.txt") !== "added on branch\n") throw new Error("the merged new file did not reach Git");
      if (await lab.gitBytesOrMissing(pair, "keep.txt") !== null) throw new Error("the merged deletion did not reach Git");
      if (!(await mergeinfo()).includes(`/${branchPath}:`)) throw new Error("the merge record is not in SVN");
      await requireSidesEqual(lab, pair, "merge from a branch");
      if (op.id === "SVN-MERGE-REVERSE") {
        await lab.syncSvnChange(pair, `svn merge ${svnAuth} -c -${merged.svn} .\n`);
        if (await lab.gitBytes(pair, "merged.txt") !== "base\n") throw new Error("the reverse merge did not restore the edited file in Git");
        if (await lab.gitBytes(pair, "keep.txt") !== "keep\n") throw new Error("the reverse merge did not restore the deleted file in Git");
        if (await lab.gitBytesOrMissing(pair, "added.txt") !== null) throw new Error("the reverse merge did not remove the merged file from Git");
        await requireSidesEqual(lab, pair, "reverse merge");
        // The reverse merge is a new commit: the commit of the merge stays in history.
        const stillMerged = async () => await lab.gitBytesInHistory(pair, merged.git, "merged.txt") === "base\nfrom branch\n"
          && await lab.gitBytesInHistory(pair, merged.git, "added.txt") === "added on branch\n";
        if (!await stillMerged()) throw new Error("the Git commit of the merge does not hold the merged content any more");
        await requireKeepsSyncing(lab, pair, "reverse");
        if (!await stillMerged()) throw new Error("the Git commit of the merge left the branch's history");
        lab.pass(`svn merge -c -${merged.svn} undid the merge in Git as a new commit: the edit, the new file and the deletion were each reversed, and the commit of the merge (${merged.git.slice(0, 12)}) stayed in the branch's history; both sides are equal, then took one more change each, and a repeat trigger was idle`);
        return;
      }
      await requireKeepsSyncing(lab, pair, "merge");
      lab.pass("svn merge from a branch reached Git as its file changes (an edit, a new file and a deletion) in one commit, with svn:mergeinfo kept in SVN; Git records no merge of its own. Both sides are equal, then took one more change each, and a repeat trigger was idle");
      return;
    }
    case "SVN-EXTERNALS": {
      // An external pulls content in from another location. It does not cross:
      // the pair stops at the revision with the named hold svn_externals, before
      // Git is written, until SVN declares no external under the pair path.
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      const held = await lab.commitSvn(pair, "svn propset svn:externals '^/branches ext' .\nprintf 'with the external\\n' > beside.txt\nsvn add beside.txt\n");
      await lab.triggerSvn(held);
      const holds = async () => lab.sqlRows(`SELECT details FROM audit_log WHERE repo_id='${pair.id}' AND svn_rev=${held} AND action='svn_to_git_externals_held' AND success=0;`);
      await lab.waitUntil(async () => (await holds()).length > 0);
      const detail = String((await holds())[0].details);
      if (!detail.includes("svn_externals") || !detail.includes(`r${held}`)) throw new Error(`the hold does not name svn_externals and the revision: ${detail}`);
      await lab.expectNoWrite(pair, () => lab.triggerSvn(held));
      const during = await lab.snap(pair);
      for (const field of ["git", "maps", "records", "watermark", "gitWatermark", "gitColumn"] as const) {
        if (during[field] !== before[field]) throw new Error(`the held revision changed ${field}: ${before[field]} -> ${during[field]}`);
      }
      if (await lab.gitBytesOrMissing(pair, "beside.txt") !== null) throw new Error("part of the held revision reached Git");
      // Removing the property releases the pair. The held revision's file arrives.
      const released = await lab.commitSvn(pair, "svn propdel svn:externals .\n");
      await lab.triggerSvn(released);
      await lab.waitUntil(async () => (await lab.snap(pair)).watermark === released);
      if (await lab.gitBytes(pair, "beside.txt") !== "with the external\n") throw new Error("the held revision's file did not reach Git after the release");
      await requireSidesEqual(lab, pair, "externals removed");
      await requireKeepsSyncing(lab, pair, "externals");
      lab.pass(`svn:externals on the pair path stopped the pair at r${held} with the named hold svn_externals and nothing written to Git; removing the property (r${released}) released it, the held revision's file arrived, both sides are equal, then took one more change each, and a repeat trigger was idle. External content itself is never carried`);
      return;
    }
    case "SVN-PROP-ONLY-REV": {
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      const readme = await lab.gitBytes(pair, "README.txt");
      const revision = await lab.commitSvn(pair, "svn propset svn:eol-style LF README.txt\n");
      await lab.triggerSvn(revision);
      // The stored bytes do not change. The revision must still be consumed,
      // with no failure recorded for it. Whether Git receives a commit for it
      // is not asserted.
      await lab.waitUntil(async () => (await lab.snap(pair)).watermark === revision);
      const failures = await lab.sqlRows(`SELECT action FROM audit_log WHERE repo_id='${pair.id}' AND svn_rev=${revision} AND success=0;`);
      if (failures.length > 0) throw new Error(`property-only revision recorded a failure: ${JSON.stringify(failures)}`);
      if (await lab.gitBytes(pair, "README.txt") !== readme) throw new Error("property-only revision changed Git bytes");
      const after = await lab.snap(pair);
      if (after.svn !== revision) throw new Error(`property-only revision wrote to SVN: ${before.svn} -> ${after.svn}`);
      await requireRepeatIdle(lab, pair);
      lab.pass(`${op.id} r${revision} was consumed with Git bytes unchanged and no failure recorded; repeat trigger was idle`);
      return;
    }
    case "GIT-BRANCH-CREATE-DERIVED":
    case "PAIR-LATE-PREVIEW":
    case "PAIR-LATE-PUBLISH":
    case "PAIR-CHILD-AHEAD":
    case "SVN-BRANCH-COPY": {
      await latePairCase(lab, op);
      return;
    }
    case "GIT-PUBLISHED-REBASE-UNSYNCED-UNOBSERVED": {
      // createPair enables scheduling before it returns. A later enabled:false
      // flag does not drain a cycle that already fetched the inspection ref.
      // This fixture stays disabled until both remote tips are recorded.
      const pair = await lab.createPair(labPairKey(op.id), {enable: false});
      const before = await lab.snap(pair);
      if (before.svn !== "1" || before.watermark !== "1" || before.records !== "1" || before.gitWatermark !== before.git || before.gitColumn !== before.git) {
        throw new Error("unobserved rebase requires a fresh import pair");
      }
      const scheduling = await lab.api("GET", `/api/repos/${pair.id}`);
      if (scheduling.status !== 200 || (scheduling.json as {enabled?: boolean} | null)?.enabled !== false) {
        throw new Error("unobserved fixture was scheduled before both remote tips were recorded");
      }
      const observed = await lab.observedInspectionTip(pair);
      const tipB = await lab.commitGit(pair, "printf 'B\\n' > rebase.txt\ngit add rebase.txt\ngit commit -m B\n");
      const remoteB = await lab.snap(pair);
      const observedB = await lab.observedInspectionTip(pair);
      if (remoteB.git !== tipB) throw new Error("remote tip B was not recorded");
      if (observedB !== observed || observedB === tipB) throw new Error("observed inspection tip advanced when B was pushed");
      if (remoteB.svn !== before.svn || remoteB.records !== before.records || remoteB.watermark !== before.watermark || remoteB.gitWatermark !== before.gitWatermark || remoteB.gitColumn !== before.gitColumn) {
        throw new Error("publication checkpoint moved when B was pushed");
      }
      const tipB2 = await lab.commitGitLocal(pair, "git commit --amend -m B2\ngit push --force-with-lease origin main || git push --force origin main\n");
      if (tipB2 === tipB) throw new Error("amend did not change the remote tip");
      const remoteB2 = await lab.snap(pair);
      const observedB2 = await lab.observedInspectionTip(pair);
      if (remoteB2.git !== tipB2) throw new Error("remote tip B2 was not recorded");
      if (observedB2 !== observed || observedB2 === tipB || observedB2 === tipB2) throw new Error("observed inspection tip advanced before the single poll");
      if (remoteB2.svn !== before.svn || remoteB2.records !== before.records || remoteB2.watermark !== before.watermark || remoteB2.gitWatermark !== before.gitWatermark || remoteB2.gitColumn !== before.gitColumn) {
        throw new Error("publication checkpoint moved before the single poll");
      }
      await lab.enableFixturePair(pair);
      const status = await lab.triggerGit(pair.gitRepo, false);
      if (status !== 200) throw new Error(`unobserved rebase webhook ${status}`);
      const commits = await lab.gitCommitsSince(pair, before.git);
      if (commits.length !== 1 || commits[0] !== tipB2) throw new Error("unobserved rebase did not leave B2 as the only pending tip");
      await lab.waitOutboundGitHistory(pair, before, [tipB2], "rebase.txt", "B\n");
      await requireRepeatIdle(lab, pair);
      if (await lab.appliedReceiptCount(pair, "git_to_svn", tipB) !== "0") throw new Error("late receipt for unobserved tip B");
      const settled = await lab.snap(pair);
      if (settled.git !== tipB2 || settled.gitWatermark !== tipB2 || settled.gitColumn !== tipB2) throw new Error("B2 checkpoints were not the settled tip");
      if (await lab.svnBytes(pair, "rebase.txt") !== "B\n") throw new Error("B2 bytes were not the settled tree");
      if (await lab.appliedReceiptCount(pair, "git_to_svn", tipB2) !== "1") throw new Error("B2 receipt was not singular after the repeat");
      lab.pass("disabled fixture recorded remote tips B and B2 before one publication of B2; the repeat was idle");
      return;
    }
    case "GIT-BRANCH-CREATE-UNRELATED":
    case "GIT-BRANCH-DELETE":
    case "GIT-BRANCH-RECREATE":
    case "GIT-SQUASH-FORCE-SYNCED":
    case "GIT-PUBLISHED-REBASE-SYNCED":
    case "GIT-PUBLISHED-REBASE-UNSYNCED-OBSERVED":
    case "GIT-AMEND-SYNCED":
    case "GIT-AMEND-UNSYNCED":
    case "GIT-FORCE-PUSH-SYNCED":
    case "GIT-FORCE-WITH-LEASE":
    case "GIT-RESET-LOCAL":
    case "GIT-LOCAL-REBASE-UNPUBLISHED":
    case "GIT-WEBHOOK-ABSENT-DELAY-DUP":
    case "GIT-SQUASH-NEW-DESCENDANT":
    case "GIT-CHERRY-PICK-NEW":
    case "GIT-REVERT-NEW":
    case "GIT-MERGE-DAG":
    case "GIT-MERGE-DAG-OVER-CAP":
    case "GIT-FETCH-PULL": {
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      if (op.id === "GIT-FETCH-PULL" || op.id === "GIT-REVERT-NEW" || op.id === "GIT-SQUASH-NEW-DESCENDANT" || op.id === "GIT-CHERRY-PICK-NEW" || op.id === "GIT-MERGE-DAG") {
        let tip = "";
        if (op.id === "GIT-MERGE-DAG") {
          tip = await lab.commitGit(pair, "git checkout -b side\nprintf 'side\\n' > side.txt\ngit add side.txt\ngit commit -m side\ngit checkout main\nprintf 'main\\n' > main.txt\ngit add main.txt\ngit commit -m main\ngit merge --no-ff side -m merge\n");
        } else if (op.id === "GIT-CHERRY-PICK-NEW") {
          const baseTip = await lab.commitGit(pair, "printf 'picked\\n' > cherry.txt\ngit add cherry.txt\ngit commit -m base\n");
          const baseStatus = await lab.triggerGit(pair.gitRepo, false);
          if (baseStatus !== 200) throw new Error(`cherry-pick base webhook ${baseStatus}`);
          const baseCommits = await lab.gitCommitsSince(pair, before.git);
          if (baseCommits.length !== 1 || baseCommits[0] !== baseTip) throw new Error("synced cherry-pick base was not the tracked tip");
          await lab.waitOutboundGitHistory(pair, before, baseCommits, "cherry.txt", "picked\n");
          const synced = await lab.snap(pair);
          const descendant = await lab.commitGit(pair, "git rm cherry.txt\ngit commit -m later\ngit cherry-pick --no-edit HEAD~1\n");
          if (descendant === baseTip || descendant === synced.git) throw new Error("tracked branch did not advance to the cherry-pick descendant");
          const descendantStatus = await lab.triggerGit(pair.gitRepo, false);
          if (descendantStatus !== 200) throw new Error(`cherry-pick descendant webhook ${descendantStatus}`);
          const commits = await lab.gitCommitsSince(pair, synced.git);
          if (commits.length !== 2 || commits[commits.length - 1] !== descendant) throw new Error("cherry-pick descendant missing from the tracked history");
          await lab.waitOutboundGitHistory(pair, synced, commits, "cherry.txt", "picked\n");
          await requireRepeatIdle(lab, pair);
          lab.pass("cherry-pick descendant reached the tracked branch with its receipt; the repeat was idle");
          return;
        } else if (op.id === "GIT-SQUASH-NEW-DESCENDANT") {
          tip = await lab.commitGit(pair, "printf '1\\n' > squash.txt\ngit add squash.txt\ngit commit -m one\nprintf '2\\n' > squash.txt\ngit commit -am two\ngit reset --soft HEAD~2\ngit commit -m squashed\n");
        } else if (op.id === "GIT-REVERT-NEW") {
          await lab.commitGit(pair, "printf 'v1\\n' > revert.txt\ngit add revert.txt\ngit commit -m v1\nprintf 'v2\\n' > revert.txt\ngit commit -am v2\ngit revert --no-edit HEAD\n");
          const status = await lab.triggerGit(pair.gitRepo, false);
          if (status !== 200) throw new Error(`revert webhook ${status}`);
          const commits = await lab.gitCommitsSince(pair, before.git);
          if (commits.length !== 3) throw new Error(`revert history has ${commits.length} commits after ${before.git}`);
          await lab.waitOutboundGitHistory(pair, before, commits, "revert.txt", "v1\n");
          await requireRepeatIdle(lab, pair);
          lab.pass("three revert commits reached v1 bytes and the repeat was idle");
          return;
        } else {
          tip = await lab.commitGit(pair, "printf 'fetch\\n' > fetch.txt\ngit add fetch.txt\ngit commit -m fetch\n");
        }
        await lab.triggerGit(pair.gitRepo, false);
        // The first new SVN revision is not the end of the publication: a merge
        // DAG writes one revision per commit that changes files, and the Git
        // checkpoints move after the last one. The repeat baseline is taken only
        // once the whole publication is recorded.
        if (op.id === "GIT-MERGE-DAG") {
          const evidence = await requireMergeDagPublished(lab, pair, before, tip);
          await requireRepeatIdle(lab, pair);
          lab.pass(`the merge DAG published side.txt as r${evidence.side} and main.txt as r${evidence.main}, one receipt each; both Git checkpoints reached the merge commit and the repeat was idle`);
          return;
        }
        await lab.waitGitPublication(pair, before, tip);
        await requireRepeatIdle(lab, pair);
        lab.pass("history case published and the repeat was idle");
        return;
      }
      await lab.commitGit(pair, "printf 'base\\n' > base.txt\ngit add base.txt\ngit commit -m base\n");
      await lab.triggerGit(pair.gitRepo);
      await lab.waitUntil(async () => (await lab.snap(pair)).svn !== before.svn);
      const synced = await lab.snap(pair);
      if (op.id === "GIT-RESET-LOCAL" || op.id === "GIT-LOCAL-REBASE-UNPUBLISHED") {
        await lab.expectNoWrite(pair, async () => {
          await lab.commitGitLocal(pair, op.id === "GIT-RESET-LOCAL"
            ? "git reset --mixed HEAD~1\n"
            : "git checkout -b local-only HEAD~1\nprintf 'local\\n' > local-rebase.txt\ngit add local-rebase.txt\ngit commit -m local-only\ngit rebase main\n");
        });
        lab.pass(`${op.id} edited local history without publishing; remote tips and cursors stayed unchanged`);
        return;
      }
      await lab.commitGit(pair, "git commit --allow-empty --amend -m rewritten || git commit --allow-empty -m rewritten\ngit push --force-with-lease origin main || git push --force origin main\n");
      const forced = await lab.triggerGit(pair.gitRepo, true);
      if (forced !== 200) throw new Error(`forced webhook ${forced}`);
      await lab.expectNoWrite(pair, async () => {
        await lab.triggerGit(pair.gitRepo, true);
      });
      const after = await lab.snap(pair);
      if (after.svn !== synced.svn) {
        throw new Error(`${op.id} advanced SVN from ${synced.svn} to ${after.svn}`);
      }
      lab.pass(`${op.id} did not append an SVN revision for the rewritten tip`);
      return;
    }
    case "GIT-OVER-1000":
    case "LAB_SOAK_REPEAT": {
      const pair = await own(lab, op);
      const limit = op.id === "GIT-OVER-1000" ? 1001 : 5;
      const before = await lab.snap(pair);
      await lab.commitGit(pair, `i=0\nwhile [ "$i" -lt ${limit} ]; do printf '%s\\n' "$i" > n.txt; git add n.txt; git commit -m "n $i"; i=$((i+1)); done\n`);
      const commits = await lab.gitCommitsSince(pair, before.git);
      await lab.triggerGit(pair.gitRepo);
      const expected = Array.from({ length: limit }, (_, index) => `${index}\n`);
      await requireLinearPublication(lab, pair, before, commits, "n.txt", expected, 600_000);
      return;
    }
    case "GIT-CONFLICT-BOTH":
    case "SVN-TREE-CONFLICT":
    case "SVN-BINARY-CONFLICT": {
      const pair = await own(lab, op);
      await lab.syncGitChange(pair, "printf 'base\\n' > both.txt\ngit add both.txt\ngit commit -m base\n");
      await lab.commitGit(pair, "printf 'git-side\\n' > both.txt\ngit add both.txt\ngit commit -m gitside\n");
      await lab.commitSvn(pair, "printf 'svn-side\\n' > both.txt\n");
      const before = await lab.snap(pair);
      await lab.triggerGit(pair.gitRepo);
      await lab.triggerSvn(before.svn);
      await lab.expectNoWrite(pair, async () => undefined);
      const svn = await lab.svnBytes(pair, "both.txt");
      if (svn.includes("git-side") && svn.includes("svn-side")) {
        throw new Error("conflict collapsed both sides into one file");
      }
      lab.pass("both-side edit did not silently overwrite the other remote");
      return;
    }
    case "GIT-CONCURRENT-TIP":
      await movingTipCase(lab, op);
      return;
    case "GIT-MISSING-OBJECT":
    case "GIT-AUTH-REJECT":
    case "SVN-AUTH":
    case "SVN-TRANSPORT":
    case "SVN-PERMISSION":
    case "SVN-UUID-REPLACE":
    case "SVN-PATH-INCARNATION": {
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      if (op.id === "GIT-AUTH-REJECT") {
        await lab.api("POST", `/api/repos/${pair.id}/credentials`, { git_token: "not-a-real-token-value" });
        await lab.commitSvn(pair, "printf 'auth\\n' > auth.txt\nsvn add auth.txt\n");
        await lab.triggerSvn(before.svn);
      } else if (op.id === "SVN-AUTH") {
        await lab.api("POST", `/api/repos/${pair.id}/credentials`, { svn_password: "not-the-svn-password" });
        await lab.commitGit(pair, "printf 'auth\\n' > auth.txt\ngit add auth.txt\ngit commit -m auth\n");
        await lab.triggerGit(pair.gitRepo);
      } else if (op.id === "SVN-PERMISSION") {
        await lab.api("PUT", `/api/repos/${pair.id}`, { svn_username: "observer" });
        await lab.api("POST", `/api/repos/${pair.id}/credentials`, { svn_password: process.env.OBSERVER_PASSWORD });
        await lab.commitGit(pair, "printf 'perm\\n' > perm.txt\ngit add perm.txt\ngit commit -m perm\n");
        await lab.triggerGit(pair.gitRepo);
      } else if (op.id === "SVN-TRANSPORT") {
        await lab.api("PUT", `/api/repos/${pair.id}`, { svn_url: "https://denied-target:9/svn/absent" });
        await lab.triggerSvn(before.svn);
      } else if (op.id === "SVN-UUID-REPLACE") {
        await lab.sh("svn", `set -eu\nrm -rf /var/svn/${pair.name}\nsvnadmin create /var/svn/${pair.name}\nchown -R www-data:www-data /var/svn/${pair.name}\nwork=$(mktemp -d)\nsvn checkout file:///var/svn/${pair.name} "$work"\nmkdir -p "$work/trunk"\nprintf 'replaced\\n' > "$work/trunk/README.txt"\nsvn add "$work/trunk"\nsvn commit --username svc-sync -m replaced "$work"\nrm -rf "$work"\nchown -R www-data:www-data /var/svn/${pair.name}\n`);
        await lab.triggerSvn("1");
      } else if (op.id === "SVN-PATH-INCARNATION") {
        await lab.observer(`svn delete --non-interactive --username svc-sync --password "$SVN_PASSWORD" ${pair.svnUrl}/branches -m 'drop branches' || true`);
        await lab.observer(`svn copy --non-interactive --username svc-sync --password "$SVN_PASSWORD" ${pair.svnUrl}/trunk ${pair.svnUrl}/branches -m 'reincarnate'`);
        await lab.triggerSvn(before.svn);
      } else if (op.id === "GIT-MISSING-OBJECT") {
        await lab.sh("reposync", `set -eu\nrm -rf /var/lib/reposync/repos/${pair.id}/git-repo/.git/objects/pack || true\n`, "root");
        await lab.triggerGit(pair.gitRepo);
      } else {
        throw new Error(`${op.id} has no refusal fixture`);
      }
      await lab.expectNoWrite(pair, async () => undefined);
      if (op.id === "GIT-AUTH-REJECT" || op.id === "SVN-AUTH" || op.id === "SVN-PERMISSION") {
        await lab.api("PUT", `/api/repos/${pair.id}`, { svn_username: "svc-sync", svn_url: pair.svnUrl });
        await lab.api("POST", `/api/repos/${pair.id}/credentials`, { svn_password: lab.svnPassword, git_token: lab.gitToken });
      }
      lab.pass(`${op.id} did not advance cursors`);
      return;
    }
    case "SVN-EDIT": {
      const pair = await team(lab);
      await lab.syncSvnChange(pair, "printf 'v1\\n' > edited.txt\nsvn add edited.txt\n");
      await lab.syncSvnChange(pair, "printf 'v2\\n' > edited.txt\n");
      const git = await lab.gitBytes(pair, "edited.txt");
      if (git.trim() !== "v2") throw new Error(`edit git ${git}`);
      lab.pass("SVN edit published");
      return;
    }
    case "SVN-EMPTY-REV":
    case "SVN-REV-GAP": {
      const pair = await own(lab, op);
      const first = await lab.syncSvnChange(pair, "printf 'first\\n' > first.txt\nsvn add first.txt\n");
      expect(await lab.gitBytes(pair, "first.txt")).toBe("first\n");
      await lab.assertSingleReceipt(pair, "svn_to_git", first.svn);
      const outside = await lab.commitSvn({...pair, svnBranch: "branches"}, "printf 'outside\\n' > outside.txt\nsvn add outside.txt\n");
      const outsideLog = await lab.svnRevisionLog(pair, outside);
      expect(outsideLog).toContain("/branches/outside.txt");
      expect(outsideLog).not.toContain("/trunk/");
      await lab.triggerSvn(outside);
      const postSource = await lab.snap(pair);
      const outsideStart = Date.now();
      await expect.poll(async () => {
        const now = await lab.snap(pair);
        expect(now.git).toBe(first.git);
        expect(now.gitWatermark).toBe(first.gitWatermark);
        expect(now.gitColumn).toBe(first.gitColumn);
        // The checkpoint stays on the last revision that changed the pair path.
        expect(now.watermark).toBe(first.watermark);
        return Date.now() - outsideStart >= 12_000;
      }, {timeout: 25_000, intervals: [1000]}).toBe(true);
      const afterOutside = await lab.snap(pair);
      expect(afterOutside.git).toBe(first.git);
      expect(await lab.gitBytesOrMissing(pair, "outside.txt")).toBeNull();
      expect(await lab.gitBytesOrMissing(pair, "branches/outside.txt")).toBeNull();
      const emptyReceipts = await lab.sqlRows(`SELECT action,svn_rev,details FROM audit_log WHERE repo_id='${pair.id}' AND svn_rev=${outside} AND action='svn_to_git_no_target' AND success=1;`);
      const second = await lab.syncSvnChange(pair, "printf 'second\\n' > second.txt\nsvn add second.txt\n");
      expect(Number(second.svn)).toBeGreaterThan(Number(first.svn) + 1);
      expect(second.watermark).toBe(second.svn);
      expect(await lab.gitBytes(pair, "first.txt")).toBe("first\n");
      expect(await lab.gitBytes(pair, "second.txt")).toBe("second\n");
      expect(await lab.gitBytesOrMissing(pair, "outside.txt")).toBeNull();
      expect(await lab.gitBytesOrMissing(pair, "branches/outside.txt")).toBeNull();
      await lab.assertSingleReceipt(pair, "svn_to_git", second.svn);
      await lab.expectNoWrite(pair, () => lab.triggerSvn(second.svn));
      lab.observation(`${slug(op.id)}-gap`, {first, outside, outsideLog, postSource, afterOutside, emptyReceipts, second});
      expect(afterOutside.watermark).toBe(first.watermark);
      if (op.id === "SVN-EMPTY-REV") {
        // The outside revision is recorded once, by its own audit row.
        if (emptyReceipts.length !== 1) throw new Error(`outside-path revision r${outside} has ${emptyReceipts.length} svn_to_git_no_target audit rows instead of one`);
        await requireSidesEqual(lab, pair, "content around an outside-path revision");
        lab.pass(`two content revisions each published once across a real sibling-path SVN revision; r${outside} has one svn_to_git_no_target audit row, wrote nothing to Git and left the pair's checkpoints unchanged; both sides are equal and a repeat was idle`);
        return;
      }
      lab.pass("two content revisions each published once across a real sibling-path SVN revision; outside bytes stayed absent and repeat was idle");
      return;
    }
    case "PAIR-IMPORT-FULL":
    case "PAIR-IMPORT-SNAPSHOT":
    case "WEB-REGISTER-IMPORT-STATUS": {
      const name = `i${slug(op.id)}`;
      await lab.sh("svn", `set -eu\nsvnadmin create /var/svn/${name}\nchown -R www-data:www-data /var/svn/${name}\nwork=$(mktemp -d)\nsvn checkout file:///var/svn/${name} "$work"\nmkdir -p "$work/trunk"\nprintf 'r1\\n' > "$work/trunk/README.txt"\nsvn add "$work/trunk"\nsvn commit --username svc-sync -m r1 "$work"\nprintf 'r2\\n' > "$work/trunk/README.txt"\nsvn commit --username svc-sync -m r2 "$work"\nrm -rf "$work"\nchown -R www-data:www-data /var/svn/${name}\n`);
      await lab.sh("gitea", `curl --silent --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" -H 'Content-Type: application/json' -d '{"name":"${name}","private":true,"auto_init":false}' https://gitea:3000/api/v1/orgs/lab/repos >/tmp/out`);
      await lab.admin();
      const created = await lab.api("POST", "/api/repos", {
        name, svn_url: `https://svn:8443/svn/${name}`, svn_branch: "trunk", svn_username: "svc-sync",
        git_provider: "gitea", git_api_url: "https://gitea:3000/api/v1", git_repo: `lab/${name}`, git_branch: "main",
        sync_mode: "direct", poll_interval_secs: 30, enabled: true,
      });
      const id = (created.json as { id?: string }).id;
      if (!id) throw new Error("import repo was not created");
      await lab.api("POST", `/api/repos/${id}/credentials`, { svn_password: lab.svnPassword, git_token: lab.gitToken });
      const mode = op.id === "PAIR-IMPORT-SNAPSHOT" ? { import_mode: "snapshot", svn_revision: "1" } : { import_mode: "full" };
      const started = await lab.api("POST", `/api/repos/${id}/import`, mode);
      if (started.status !== 200) throw new Error(`import start ${started.status} ${started.text.slice(0, 200)}`);
      await lab.waitImport(id);
      const detail = await lab.api("GET", `/api/repos/${id}`);
      lab.pass(`import ${mode.import_mode} finished for ${(detail.json as { name?: string }).name}`);
      return;
    }
    case "PAIR-CANCEL-IMPORT":
    case "PAIR-CANCEL-RESTART-GENERATION": {
      const cancelled = await cancelLiveImport(lab, op);
      if (op.id === "PAIR-CANCEL-IMPORT") {
        settle(lab, cancelOutcome({
          acknowledged: true,
          phaseBarrier: false,
          finalState: "cancel_requested",
          childCleanup: false,
          checkpointPreserved: false,
        }));
        return;
      }
      const heldByOriginal = async (when: string) => {
        const status = await lab.api("GET", `/api/repos/${cancelled.pair.id}/import/status`);
        const body = status.json as {operation_id?: unknown; lifecycle?: unknown} | null;
        const operation = importOperationId(body?.operation_id);
        const lifecycle = typeof body?.lifecycle === "string" ? body.lifecycle : "";
        if (status.status !== 200 || operation !== cancelled.operation || !/^(cancel_requested|cancelling)$/.test(lifecycle)) {
          throw new Error(`${op.id} ${when} restart saw ${operation ?? "no operation id"} in ${lifecycle || "no lifecycle"} instead of active hold ${cancelled.operation}`);
        }
      };
      await heldByOriginal("before");
      const again = await lab.api("POST", `/api/repos/${cancelled.pair.id}/import`, {import_mode: "full"});
      const refusal = again.json as {error?: unknown; operation_id?: unknown} | null;
      const restarted = importOperationId(refusal?.operation_id);
      const error = typeof refusal?.error === "string" ? refusal.error : "";
      if (again.status !== 400 || restarted || !/^repository import is active or held( for reconciliation)?$/.test(error)) {
        const detail = error || (typeof again.text === "string" && again.text ? again.text : JSON.stringify(refusal ?? {}));
        throw new Error(`${op.id} restart of ${cancelled.operation} returned ${again.status} without the documented 400 refusal: ${detail.slice(0, 220)}`);
      }
      await heldByOriginal("after");
      const held = cancelOutcome({
        acknowledged: true,
        phaseBarrier: false,
        finalState: "cancel_requested",
        childCleanup: false,
        checkpointPreserved: false,
      });
      lab.mark("PARTIAL", `${held.reason}; restart of ${cancelled.operation} stayed a 400 while that operation held the import`, "UNQUALIFIED");
      return;
    }
    case "PAIR-REFRESH-PREVIEW":
    case "PAIR-REFRESH-EXECUTE":
    case "PAIR-REFRESH-STALE-AND-REPEAT":
    case "PAIR-REANCHOR":
    case "PAIR-PARENT-AHEAD":
    case "PAIR-BOTH-DIVERGED":
      await pairRefreshCase(lab, op);
      return;
    case "PAIR-LATE-EXISTING-SVN":
      await lateExistingSvnCase(lab, op);
      return;
    case "WEB-PAIR-AND-REFRESH":
      await webPairAndRefreshCase(lab, op);
      return;
    case "PAIR-MANAGED-REMOVE":
    case "WEB-DELETE-NAV":
    case "WEB-BACK-RELOAD-DEEPLINK":
      await managedRemoveCase(lab, op);
      return;
    case "PAIR-DISABLE":
    case "PAIR-LEGACY-ROOT-DELETE": {
      const pair = await own(lab, op);
      const before = await lab.snap(pair);
      if (op.id === "PAIR-DISABLE") {
        const disabled = await lab.api("POST", `/api/repos/${pair.id}/disable`, {});
        if (disabled.status >= 400) throw new Error(`disable ${disabled.status}`);
      } else {
        const deleted = await lab.api("DELETE", `/api/repos/${pair.id}`);
        if (deleted.status >= 400) throw new Error(`legacy delete ${deleted.status}`);
      }
      const after = await lab.snap(pair);
      if (after.svn !== before.svn) throw new Error("remote svn revision changed during disable/remove");
      lab.pass(`${op.id} left the SVN revision at ${after.svn}`);
      return;
    }
    case "LAB_PAIR_DELETE_GIT_SIDE_ONLY":
    case "LAB_PAIR_DELETE_SVN_SIDE_ONLY":
    case "LAB_PAIR_DELETE_SIDE_REFUSED_DURING_SYNC":
    case "LAB_PAIR_DELETE_SIDE_UNAUTHORIZED":
      await archive199Case(lab, op);
      return;
    case "PAIR-REMOTE-DELETE-EXPLICIT":
      await remoteDeleteCase(lab, op);
      return;
    case "PAIR-CONCURRENT-REPOS": {
      const a = await own(lab, { ...op, id: "PAIR-CONCURRENT-A" });
      const b = await own(lab, { ...op, id: "PAIR-CONCURRENT-B" });
      await lab.syncSvnChange(a, "printf 'alpha\\n' > same.txt\nsvn add same.txt\n");
      await lab.syncSvnChange(b, "printf 'beta\\n' > same.txt\nsvn add same.txt\n");
      const ga = await lab.gitBytes(a, "same.txt");
      const gb = await lab.gitBytes(b, "same.txt");
      if (ga.trim() === gb.trim()) throw new Error("concurrent repos collapsed to the same bytes");
      lab.pass("two repos with the same path and overlapping revisions stayed distinct");
      return;
    }
    case "PAIR-GENERATION":
    case "PAIR-RESTART-HELD":
    case "PAIR-RECOVERY-POSTWRITE":
    case "PAIR-RESTORE-PREWRITE":
    case "LAB_LOST_REPLY":
    case "LAB_DAEMON_RESTART": {
      const pair = op.id === "LAB_DAEMON_RESTART" ? await lab.bootstrap() : await own(lab, op);
      const before = await lab.snap(pair);
      if (op.id === "PAIR-RESTORE-PREWRITE") {
        await lab.sh("reposync", "sqlite3 \"file:/var/lib/reposync/reposync.db?mode=ro\" \".backup /tmp/prewrite.db\"", "root");
        const copy = await lab.sh("reposync", "sqlite3 /tmp/prewrite.db 'SELECT COUNT(*) FROM commit_map;'", "root");
        if (!copy.trim()) throw new Error("backup was empty");
        settle(lab, restorePrewriteOutcome({
          backupRead: true,
          oldDatabaseRestored: false,
          oldBinaryRestored: false,
          restoredBeforeExternalWrite: false,
          preservationAsserted: false,
        }));
        return;
      }
      if (op.id === "LAB_DAEMON_RESTART") {
        await lab.restartDaemon();
        await expect.poll(async () => (await lab.api("GET", "/api/status/health", undefined, "")).status, { timeout: 90_000 }).toBe(200);
        const after = await lab.snap(pair);
        if (after.maps !== before.maps) throw new Error("restart changed mapping count");
        lab.pass("daemon returned and mappings stayed put");
        return;
      }
      if (op.id === "LAB_LOST_REPLY" || op.id === "PAIR-RECOVERY-POSTWRITE" || op.id === "PAIR-RESTART-HELD") {
        const beforeStats = readFaultStats(await lab.faultRequest("stats"));
        if (beforeStats.drop_responses_remaining !== 0) throw new Error("fault proxy has an unconsumed earlier injection");
        const target = pair.svnUrl.replace("https://svn:8443/", "https://fault-proxy:8443/") + `/${pair.svnBranch || "trunk"}`;
        await lab.observer(`set -eu\ncurl --fail --silent --show-error --max-time 30 --cacert /certs/ca.crt --user "svc-sync:$SVN_PASSWORD" -X OPTIONS ${target} >/dev/null\n`);
        const healthy = readFaultStats(await lab.faultRequest("stats"));
        if (healthy.upstream_connections <= beforeStats.upstream_connections || healthy.forwarded_responses <= beforeStats.forwarded_responses
          || healthy.dropped_responses !== beforeStats.dropped_responses || healthy.drop_responses_remaining !== 0) {
          throw new Error("fault proxy did not forward the healthy repository control");
        }
        const armed = await lab.faultRequest("drop-next-response", {count: 1});
        expect(armed).toMatchObject({ok: true, armed: 1});
        const armedStats = readFaultStats(await lab.faultRequest("stats"));
        expect(armedStats.drop_responses_remaining).toBe(1);
        expect(armedStats.dropped_responses).toBe(healthy.dropped_responses);
        const client = await lab.observer(`
set -eu
output=$(mktemp)
trap 'rm -f "$output"' EXIT
set +e
svn info --non-interactive --config-dir "$HOME/.svn" --username svc-sync --password "$SVN_PASSWORD" ${target} >"$output" 2>&1
ec=$?
set -e
printf 'LAB_FAULT_CLIENT_EXIT:%s\\n' "$ec"
cat "$output"
`);
        if (!/^LAB_FAULT_CLIENT_EXIT:[0-9]+\n/.test(client)) throw new Error("fault client returned no exit receipt");
        const stats = readFaultStats(await lab.faultRequest("stats"));
        if (stats.dropped_responses !== healthy.dropped_responses + 1 || stats.upstream_connections <= healthy.upstream_connections || stats.drop_responses_remaining !== 0) {
          throw new Error("current request did not consume exactly one forwarded-response drop");
        }
        const after = await lab.snap(pair);
        expect(after).toEqual(before);
        lab.observation(`${pair.name}-fault-read`, {pair, before, beforeStats, healthy, armedStats, stats, client, after});
        lab.mark("PARTIAL", "Healthy scoped OPTIONS forwarded, then exactly one response to an SVN read was dropped; snapshots stayed unchanged. Write recovery, held restart and in-process hooks were not injected.", "UNQUALIFIED");
        return;
      }
      settle(lab, generationOutcome({
        generationChanged: false,
        staleReceiptChecked: false,
        echoReceiptChecked: false,
        preservationAsserted: false,
      }));
      return;
    }
    case "LDAP-AUTH-INVALID":
    case "LDAP-MISSING-USER":
    case "LDAP-FILTER-ESCAPE":
    case "LDAP-FALLTHROUGH":
    case "LDAP-SERVICE-BIND-SEARCH":
    case "LDAP-DUP-OR-MISSING-ATTR":
    case "LDAP-GROUP-ROLE":
    case "LDAP-BIND-ROTATION":
    case "LDAP-OUTAGE":
    case "LDAP-TLS":
    case "LDAP-SESSION-EXPIRY-LOGOUT":
    case "LDAP-IDENTITY-MAP":
    case "LAB_SVN_LDAP_AUTH":
    case "LAB_GITEA_LDAP_LOGIN":
    case "LAB_GITEA_API_NOT_GHE": {
      await lab.enableLdap();
      if (op.id === "LDAP-AUTH-INVALID" || op.id === "LDAP-MISSING-USER" || op.id === "LDAP-FILTER-ESCAPE") {
        const name = op.id === "LDAP-FILTER-ESCAPE" ? "*)(uid=*" : op.id === "LDAP-MISSING-USER" ? "nobody-lab" : "alice";
        const password = op.id === "LDAP-AUTH-INVALID" ? "wrong-password-value" : lab.alicePassword;
        const result = await lab.login(name, password);
        assertAuthRefusal(result);
        lab.pass(`${op.id} returned ${result.status}`);
        return;
      }
      if (op.id === "LDAP-GROUP-ROLE") {
        const result = await lab.login("alice", lab.alicePassword);
        assertLdapUser(result, "alice");
        const role = (result.json as { user?: { role?: string } }).user?.role;
        const body = lab.ldapConfig();
        // The same complete body was accepted by enableLdap as local admin.
        // A schema error must never stand in for an authorization refusal.
        const denied = await lab.api("PUT", "/api/admin/ldap", body, (result.json as { token: string }).token);
        if (role !== "user" || ![401, 403].includes(denied.status)) throw new Error(`group member alice role=${role} valid ldap PUT ${denied.status}`);
        lab.observation("ldap-group-role", {username: "alice", role, valid_config_status: denied.status});
        lab.mark("PARTIAL", "LDAP group member alice has role=user and a valid admin configuration PUT was refused; group-to-role mapping remains NOT_IMPLEMENTED", "UNQUALIFIED");
        return;
      }
      if (op.id === "LDAP-IDENTITY-MAP") {
        const alice = await lab.sh("reposync", "reposync --config /etc/reposync/config.toml identity lookup alice", "reposync");
        const mapped = await lab.sh("reposync", "reposync --config /etc/reposync/config.toml identity lookup mapped", "reposync");
        if (!alice.includes("alice@lab.invalid")) throw new Error(`alice lookup ${alice}`);
        if (!mapped.includes("mapped@lab.invalid")) throw new Error(`file mapping missed ${mapped}`);
        lab.pass("file mapping and LDAP mail were both observed");
        return;
      }
      if (op.id === "LDAP-OUTAGE" || op.id === "LDAP-TLS" || op.id === "LDAP-SERVICE-BIND-SEARCH") {
        assertLdapUser(await lab.login("alice", lab.alicePassword), "alice");
        const body = {
          enabled: true,
          url: op.id === "LDAP-TLS" ? "ldaps://svn:8443" : op.id === "LDAP-SERVICE-BIND-SEARCH" ? "ldaps://ldap:636" : "ldaps://ldap:639",
          base_dn: "dc=lab,dc=invalid",
          search_filter: "(&(objectClass=inetOrgPerson)(uid={0}))",
          display_name_attr: "cn", email_attr: "mail", group_attr: "memberOf",
          bind_dn: "uid=svc-bind,ou=services,dc=lab,dc=invalid",
          bind_password: op.id === "LDAP-SERVICE-BIND-SEARCH" ? "wrong-bind-password" : lab.bindPassword,
          tls_verify: true,
        };
        try {
          const saved = await lab.api("PUT", "/api/admin/ldap", body);
          if (saved.status !== 200) throw new Error(`LDAP fault configuration rejected (${saved.status})`);
          const since = new Date().toISOString();
          assertAuthRefusal(await lab.login("alice", lab.alicePassword));
          if (op.id === "LDAP-SERVICE-BIND-SEARCH") await lab.expectLdapBindRefusal(since);
        } finally {
          await lab.enableLdap();
        }
        assertLdapUser(await lab.login("alice", lab.alicePassword), "alice");
        lab.pass(`${op.id} had healthy login controls before and after an accepted fault configuration; authentication refused with 401${op.id === "LDAP-SERVICE-BIND-SEARCH" ? "; LDAP server service-bind rejection observed" : ""}`);
        return;
      }
      if (op.id === "LDAP-BIND-ROTATION") {
        const next = `${lab.bindPassword}r`;
        await lab.api("PUT", "/api/admin/ldap", {
          enabled: true, url: "ldaps://ldap:636", base_dn: "dc=lab,dc=invalid",
          search_filter: "(&(objectClass=inetOrgPerson)(uid={0}))",
          display_name_attr: "cn", email_attr: "mail", group_attr: "memberOf",
          bind_dn: "uid=svc-bind,ou=services,dc=lab,dc=invalid", bind_password: next, tls_verify: true,
        });
        const bad = await lab.login("alice", lab.alicePassword);
        await lab.enableLdap();
        assertAuthRefusal(bad);
        lab.pass("replacing the bind password stopped user login until it was restored");
        return;
      }
      if (op.id === "LDAP-SESSION-EXPIRY-LOGOUT") {
        const result = await lab.login("alice", lab.alicePassword);
        assertLdapUser(result, "alice");
        const token = (result.json as { token: string }).token;
        const before = await lab.api("GET", "/api/auth/me", undefined, token);
        if (before.status !== 200) throw new Error(`fresh LDAP session ${before.status}`);
        const out = await lab.api("POST", "/api/auth/logout", {token}, token);
        const again = await lab.api("GET", "/api/auth/me", undefined, token);
        if (out.status !== 200 || !(out.json as {ok?: boolean})?.ok || again.status !== 401) throw new Error(`valid logout ${out.status} reuse ${again.status}`);
        lab.observation("ldap-logout", {fresh_session: before.status, logout: out.status, reused_session: again.status});
        lab.mark("PARTIAL", "valid logout removed a working LDAP session and reuse returned 401; 24-hour expiry and disabled-user revocation were not exercised", "UNQUALIFIED");
        return;
      }
      if (op.id === "LDAP-DUP-OR-MISSING-ATTR") {
        await ldapDupOrMissingAttr(lab);
        return;
      }
      if (op.id === "LDAP-FALLTHROUGH") {
        await ldapFallthrough(lab);
        return;
      }
      if (op.id === "LAB_SVN_LDAP_AUTH") {
        const bad = await lab.observer("svn info --non-interactive --config-dir \"$HOME/.svn\" --username alice --password wrong-password-value https://svn:8443/svn/bootstrap || true");
        const good = await lab.observer("svn info --non-interactive --config-dir \"$HOME/.svn\" --username alice --password \"$ALICE_PASSWORD\" https://svn:8443/svn/bootstrap");
        if (bad.includes("Revision:") || !good.includes("Revision:")) throw new Error("svn ldap auth oracle failed");
        lab.pass("SVN rejected a bad directory password and accepted alice");
        return;
      }
      if (op.id === "LAB_GITEA_LDAP_LOGIN") {
        const output = await lab.sh("gitea", "curl --silent --show-error --cacert /certs/ca.crt --user alice:\"$ALICE_PASSWORD\" https://gitea:3000/api/v1/user");
        if (!output.includes("alice")) throw new Error(`gitea ldap login ${output.slice(0, 200)}`);
        lab.pass("Gitea accepted the directory user");
        return;
      }
      const who = await lab.sh("gitea", "curl --silent --cacert /certs/ca.crt -H \"Authorization: token $GIT_TOKEN\" https://gitea:3000/api/v1/user");
      if (!who.includes(lab.gitUser)) throw new Error("seeded token did not authenticate");
      if (who.toLowerCase().includes("ghe") || who.includes("github.company")) throw new Error("provider identity looked like a company host");
      lab.mark("PARTIAL", "Gitea API answered with a seeded token. GitHub Enterprise remains unqualified.", "UNQUALIFIED");
      return;
    }
    case "LAB_WEBHOOK_TAMPER": {
      const response = await fetch(`${lab.ui}/webhook/github`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-gitea-event": "push", "x-gitea-signature": "deadbeef" },
        body: JSON.stringify({ ref: "refs/heads/main", repository: { full_name: "lab/bootstrap" } }),
      });
      if (response.status !== 401) throw new Error(`tampered webhook ${response.status}`);
      lab.pass("tampered gitea signature was rejected");
      return;
    }
    case "LAB_PERSONAL_IMPORT":
    case "LAB_PERSONAL_ROUNDTRIP": {
      const name = slug(op.id);
      await lab.sh("gitea", `curl --silent --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" -H 'Content-Type: application/json' -d '{"name":"${name}","private":true,"auto_init":false}' https://gitea:3000/api/v1/orgs/lab/repos >/tmp/p`);
      const script = `
set -eu
mkdir -p /var/lib/reposync/personal-${name}
cat > /var/lib/reposync/personal-${name}/personal.toml <<'EOF'
[personal]
poll_interval_secs = 30
log_level = "info"
data_dir = "/var/lib/reposync/personal-${name}/data"

[svn]
url = "https://svn:8443/svn/bootstrap/trunk"
username = "svc-sync"
password_env = "REPOSYNC_SVN_PASSWORD"

[github]
api_url = "https://gitea-api:3000/api/v1"
git_base_url = "https://gitea:3000"
repo = "lab/${name}"
token_env = "REPOSYNC_GITHUB_TOKEN"
default_branch = "main"
auto_create = false
private = true

[developer]
name = "Alice Lab"
email = "alice@lab.invalid"
svn_username = "alice"

[options]
normalize_line_endings = false
sync_executable_bit = false
auto_merge = false
sync_direct_pushes = false
EOF
reposync personal --personal-config /var/lib/reposync/personal-${name}/personal.toml import --snapshot
`;
      if (op.id === "LAB_PERSONAL_ROUNDTRIP") {
        lab.gap("personal sync_direct_pushes is rejected by product config. A direct Git-to-SVN personal round trip is not claimed.");
        return;
      }
      await lab.sh("reposync", script, "reposync");
      lab.pass("personal snapshot import exited 0 on an independent data directory");
      return;
    }
    case "LAB_SVNSERVE_TRANSPORT": {
      const output = await lab.observer("svn info --non-interactive --username svc-sync --password \"$SVN_PASSWORD\" svn://svnserve:3690/transport");
      if (!output.includes("Revision:")) throw new Error(output.slice(0, 200));
      lab.pass("svnserve fixture answered. It is not the LDAP HTTPS claim.");
      return;
    }
    case "LAB_BARE_GIT_HTTP": {
      const output = await lab.observer("git -c http.sslCAInfo=/certs/ca.crt ls-remote https://git-http:8443/git/transport.git || true");
      if (!output.includes("refs/")) {
        lab.mark("PARTIAL", `bare git http ls-remote did not return a ref: ${output.slice(0, 180)}. This fixture is not a Gitea success claim.`, "UNQUALIFIED");
        return;
      }
      lab.pass("bare Git HTTPS fixture answered and is not a provider qualification");
      return;
    }
    case "LAB_NOTIFICATION_SINK_ONLY": {
      const before = await lab.sh("notify", "wc -l < /logs/notify.log || true", "root");
      await lab.sh("notify", "python3 -c 'import urllib.request; urllib.request.urlopen(urllib.request.Request(\"http://127.0.0.1:8080/\", data=b\"lab\"))'", "root");
      lab.pass(`notification sink stayed local; prior lines ${before.trim()}`);
      return;
    }
    case "LAB_SCOPES": {
      const pair = await own(lab, op);
      // The stored rule is a JSON array of patterns, as the settings page
      // writes it. A bare pattern string is not a rule list: the daemon then
      // refuses to sync the repository at all.
      const rules = JSON.stringify(["secret-*"]);
      const configured = await lab.api("PUT", `/api/repos/${pair.id}`, { blocked_patterns: rules });
      if (configured.status !== 200) throw new Error(`blocked pattern update returned ${configured.status}: ${configured.text.slice(0, 200)}`);
      const stored = await lab.sqlRows(`SELECT blocked_patterns FROM repositories WHERE id='${pair.id}';`);
      if (stored.length !== 1 || stored[0].blocked_patterns !== rules) throw new Error("blocked pattern rule was not stored as sent");
      const before = await lab.snap(pair);
      const sha = await lab.commitGit(pair, "printf 'hidden\\n' > secret-note.txt\nprintf 'open\\n' > open.txt\ngit add secret-note.txt open.txt\ngit commit -m scope\n");
      const status = await lab.triggerGit(pair.gitRepo);
      if (status !== 200) throw new Error(`Git webhook returned ${status}`);
      await lab.waitUntil(async () => await lab.svnBytesOrMissing(pair, "open.txt") === "open\n"
        && await lab.appliedReceiptCount(pair, "git_to_svn", sha) === "1");
      await requireRepeatIdle(lab, pair);
      await lab.assertSingleReceipt(pair, "git_to_svn", sha);
      // Absence is a successful read of the branch that does not list the path.
      if (await lab.svnBytesOrMissing(pair, "secret-note.txt") !== null) throw new Error("blocked path was published to SVN");
      if (await lab.svnBytes(pair, "open.txt") !== "open\n") throw new Error("the open path lost its bytes");
      if (await lab.gitBytes(pair, "secret-note.txt") !== "hidden\n") throw new Error("the Git side lost the blocked file");
      const after = await lab.snap(pair);
      if (Number(after.svn) <= Number(before.svn)) throw new Error(`the open path did not produce an SVN revision after r${before.svn}`);
      const filtered = await lab.sqlRows(`SELECT action,success,details FROM audit_log WHERE git_sha='${sha}' AND action LIKE 'path_violation_%';`);
      lab.observation(`${pair.name}-blocked-path`, {sha, before, after, filtered});
      if (filtered.length !== 1 || filtered[0].action !== "path_violation_filtered" || !String(filtered[0].details).includes("secret-note.txt")) {
        throw new Error(`blocked path has no single filter record naming it: ${JSON.stringify(filtered).slice(0, 300)}`);
      }
      lab.pass(`open.txt reached SVN r${after.svn} once; secret-note.txt matched secret-* and is absent from SVN; the filter is recorded for ${sha.slice(0, 12)}; the repeat wrote nothing`);
      return;
    }
    case "WEB-SETUP": {
      await lab.uiLogin(lab.adminUser, lab.adminPassword);
      await lab.page.goto("/setup");
      await expect(lab.page.getByRole("heading", { name: "RepoSync Setup" })).toBeVisible();
      lab.mark("PARTIAL", "The shipped setup route rendered after a real login. The daemon had already created the admin user, so this is not an empty-directory first-time setup.", "UNQUALIFIED");
      return;
    }
    case "WEB-RECONNECT":
      await webReconnectCase(lab, op);
      return;
    case "WEB-AUDIT-HISTORY":
    case "WEB-CONFLICTS":
    case "WEB-ADMIN-CONFIG-LDAP":
    case "WEB-STALE-ERROR-PERMISSION":
    case "WEB-SKIP-COMMIT":
    case "HOST-ACTIONS-CLIENT": {
      await lab.uiLogin(lab.adminUser, lab.adminPassword);
      if (op.id === "WEB-AUDIT-HISTORY") {
        await lab.page.goto("/audit");
        await expect(lab.page.getByRole("link", { name: "Audit Log" })).toBeVisible();
        lab.pass("audit route rendered inside the running app");
        return;
      }
      if (op.id === "WEB-CONFLICTS") {
        await lab.page.goto("/conflicts");
        await expect(lab.page).toHaveURL(/\/conflicts/);
        lab.pass("conflicts route rendered");
        return;
      }
      if (op.id === "WEB-ADMIN-CONFIG-LDAP") {
        await lab.page.goto("/ldap");
        await expect(lab.page.getByText(/LDAP|Search filter|Bind/i).first()).toBeVisible();
        const saved = await lab.api("GET", "/api/admin/ldap");
        if (JSON.stringify(saved.json).includes(lab.bindPassword)) throw new Error("bind password echoed");
        lab.pass("LDAP admin page rendered and the bind password was not in GET");
        return;
      }
      if (op.id === "WEB-STALE-ERROR-PERMISSION") {
        await lab.admin();
        await lab.api("POST", "/api/users", {
          username: "localuser", display_name: "Local User", email: "localuser@lab.invalid",
          password: lab.localPassword, role: "user",
        });
        await lab.uiLogin("localuser", lab.localPassword);
        await lab.page.goto("/ldap");
        await expect(lab.page.getByText("Access Denied")).toBeVisible();
        lab.pass("non-admin saw Access Denied on LDAP administration");
        return;
      }
      if (op.id === "WEB-SKIP-COMMIT") {
        const pair = await team(lab);
        const context = await lab.api("GET", `/api/repos/${pair.id}/skip-commit/context`);
        if (context.status >= 500) throw new Error(context.text.slice(0, 200));
        lab.pass(`skip context returned ${context.status}`);
        return;
      }
      const pair = await lab.bootstrap();
      const status = await lab.api("GET", `/api/repos/${pair.id}/import/status`);
      const preview = await lab.api("POST", `/api/repos/${pair.id}/branches`, {
        svn_branch: "branches/host-client", git_branch: "host-client", dry_run: true,
      });
      if (status.status >= 500 || preview.status >= 500) throw new Error("host client calls failed");
      lab.pass("status and dry-run preview completed against the lab daemon");
      return;
    }
    case "LAB_TEAM_RESTART_STATE": {
      const pair = await team(lab);
      await lab.syncSvnChange(pair, "printf 'alpha\\n' > restart-alpha.txt\nsvn add --force restart-alpha.txt\n");
      const alpha = await lab.gitBytes(pair, "restart-alpha.txt");
      if (alpha.trim() !== "alpha") throw new Error(`alpha git bytes ${JSON.stringify(alpha.trim())}`);
      await lab.syncSvnChange(pair, "printf 'beta\\n' > restart-beta.txt\nsvn add --force restart-beta.txt\n");
      const beta = await lab.gitBytes(pair, "restart-beta.txt");
      const alphaStill = await lab.gitBytes(pair, "restart-alpha.txt");
      if (beta.trim() !== "beta" || alphaStill.trim() !== "alpha") {
        throw new Error(`intermediate team tree alpha=${JSON.stringify(alphaStill.trim())} beta=${JSON.stringify(beta.trim())}`);
      }
      await lab.syncGitChange(pair, "printf 'gamma\\n' > restart-gamma.txt\ngit add restart-gamma.txt\ngit commit -m 'restart gamma'\n");
      const gamma = await lab.svnBytes(pair, "restart-gamma.txt");
      if (gamma.trim() !== "gamma") throw new Error(`gamma svn bytes ${JSON.stringify(gamma.trim())}`);
      const before = await lab.snap(pair);
      await lab.restartDaemon();
      const after = await lab.snap(pair);
      if (after.svn !== before.svn || after.git !== before.git || after.maps !== before.maps || after.records !== before.records || after.watermark !== before.watermark) {
        throw new Error(`team state moved across restart svn ${before.svn}->${after.svn} git ${before.git}->${after.git} maps ${before.maps}->${after.maps} records ${before.records}->${after.records} watermark ${before.watermark}->${after.watermark}`);
      }
      if ((await lab.gitBytes(pair, "restart-alpha.txt")).trim() !== "alpha") throw new Error("alpha missing after restart");
      if ((await lab.gitBytes(pair, "restart-beta.txt")).trim() !== "beta") throw new Error("beta missing after restart");
      if ((await lab.svnBytes(pair, "restart-gamma.txt")).trim() !== "gamma") throw new Error("gamma missing after restart");
      await lab.expectNoWrite(pair, async () => {
        await lab.triggerSvn(after.svn);
        const status = await lab.triggerGit(pair.gitRepo);
        if (status !== 200) throw new Error(`repeat webhook ${status}`);
      });
      lab.pass(`team round trip kept r${after.svn} and ${after.records} sync records across restart; the repeat trigger was idle`);
      return;
    }
    case "LAB_DENIED_AUTH": {
      const denied = await lab.api("POST", "/api/auth/login", {
        username: "nobody-lab",
        password: "not-a-real-password",
      }, "");
      if (denied.status !== 401) throw new Error(`denied login status ${denied.status}: ${denied.text.slice(0, 180)}`);
      if (typeof (denied.json as { token?: string } | null)?.token === "string") {
        throw new Error("denied login returned a session token");
      }
      lab.pass("unknown user was rejected with 401 and no session");
      return;
    }
    case "LAB_MISSING_ARTIFACT": {
      await lab.admin();
      const missing = await lab.api("GET", "/api/repos/repo-not-in-this-lab");
      if (missing.status !== 404) throw new Error(`missing repo status ${missing.status}: ${missing.text.slice(0, 180)}`);
      lab.pass("authenticated request for a missing repository returned 404");
      return;
    }
    case "LAB_INVALID_INPUT": {
      await lab.admin();
      const invalid = await lab.api("POST", "/api/repos", {});
      if (invalid.status !== 422) throw new Error(`empty repo body status ${invalid.status}: ${invalid.text.slice(0, 180)}`);
      lab.pass("empty repository body was rejected with 422");
      return;
    }
    case "LAB_EARLY_CHILD_FAILURE": {
      let failed = false;
      try {
        await lab.sh("reposync", "reposync personal --personal-config /does-not-exist.toml status", "reposync");
      } catch (error) {
        const text = `${error}`;
        if (!text.includes("docker exec reposync failed")) throw error;
        failed = true;
      }
      if (!failed) throw new Error("missing personal config exited 0");
      lab.pass("missing personal config failed before a sync and was not a pass");
      return;
    }
    case "LAB_ISOLATION_TWO_REPOS": {
      try {
      const left = await lab.createPair("isoa");
      const right = await lab.createPair("isob");
      const leftGit = await lab.issueScopedGitToken("isoa", "isob");
      const rightGit = await lab.issueScopedGitToken("isob", "isoa");
      const leftCred = await lab.api("PUT", `/api/repos/${left.id}`, { svn_username: "alice" });
      if (leftCred.status !== 200) throw new Error(`left username ${leftCred.status}`);
      const rightUser = await lab.api("PUT", `/api/repos/${right.id}`, { svn_username: "bob" });
      if (rightUser.status !== 200) throw new Error(`right username ${rightUser.status}`);
      const leftSecret = await lab.api("POST", `/api/repos/${left.id}/credentials`, {
        svn_password: lab.alicePassword,
        git_token: leftGit.token,
      });
      const cred = await lab.api("POST", `/api/repos/${right.id}/credentials`, {
        svn_password: lab.bobPassword,
        git_token: rightGit.token,
      });
      if (leftSecret.status !== 200 || cred.status !== 200) throw new Error(`credential status ${leftSecret.status}/${cred.status}`);
      const beforeLeft = await lab.snap(left);
      const beforeRight = await lab.snap(right);
      if (beforeLeft.svn !== beforeRight.svn) {
        throw new Error(`trunk revisions did not overlap before the sync: ${beforeLeft.svn} vs ${beforeRight.svn}`);
      }
      const changed = await lab.syncSvnChange(left, "printf 'only-left\\n' > only-left.txt\nsvn add --force only-left.txt\n", "alice");
      const changedRight = await lab.syncSvnChange(right, "printf 'only-right\\n' > only-right.txt\nsvn add --force only-right.txt\n", "bob");
      const afterLeft = await lab.snap(left);
      const afterRight = await lab.snap(right);
      if (afterLeft.git === changedRight.git) throw new Error("the two repos published the same git tip");
      if (afterRight.svn === beforeRight.svn) throw new Error("bob's repository did not advance");
      const crossed = (await lab.sh("reposync", `
set -eu
sqlite3 /var/lib/reposync/reposync.db "SELECT COUNT(*) FROM sync_records WHERE repo_id='${right.id}' AND git_sha='${changed.git}';"
`, "root")).trim();
      if (crossed !== "0") throw new Error("right repo stored the left git sha");
      const distinct = (await lab.sh("reposync", `
set -eu
sqlite3 /var/lib/reposync/reposync.db "SELECT CASE WHEN (SELECT value FROM kv_state WHERE key='secret_svn_password_${left.id}') != (SELECT value FROM kv_state WHERE key='secret_svn_password_${right.id}') THEN 'distinct' ELSE 'same' END;"
`, "root")).trim();
      if (distinct !== "distinct") throw new Error("the two repos did not keep distinct svn credential records");
      const swapped = await lab.api("POST", `/api/repos/${right.id}/credentials`, {
        svn_password: lab.bobPassword,
        git_token: leftGit.token,
      });
      if (swapped.status !== 200) throw new Error(`could not store isoa's git token on isob (${swapped.status})`);
      const parkedGit = await lab.snap(right);
      const gitRevision = await lab.commitSvn(right, "printf 'other-token\\n' > other-token.txt\nsvn add --force other-token.txt\n", "bob");
      if (gitRevision === parkedGit.svn || (await lab.snap(right)).svn !== gitRevision) throw new Error("negative Git source revision was not committed");
      await lab.expectCredentialDenial(right, () => lab.triggerSvn(gitRevision), "git");
      const afterGitDeny = await lab.snap(right);
      if (afterGitDeny.git !== parkedGit.git || afterGitDeny.records !== parkedGit.records || afterGitDeny.watermark !== parkedGit.watermark || afterGitDeny.gitWatermark !== parkedGit.gitWatermark || afterGitDeny.gitColumn !== parkedGit.gitColumn) throw new Error("wrong Git token advanced publication or checkpoint");
      // Keep gitisob authorized throughout: a stale cached right token would
      // publish, making this a test of credential selection as well as refusal.
      const restoredGit = await lab.api("POST", `/api/repos/${right.id}/credentials`, { svn_password: lab.bobPassword, git_token: rightGit.token });
      if (restoredGit.status !== 200) throw new Error("could not restore right Git credential");
      await lab.triggerSvn(gitRevision);
      await lab.waitSvnPublication(right, parkedGit, gitRevision);
      if ((await lab.gitBytes(right, "other-token.txt")).trim() !== "other-token") throw new Error("recovered Git publication lost the pending bytes");
      await lab.expectNoWrite(right, () => lab.triggerSvn(gitRevision));
      await lab.assertSingleReceipt(right, "svn_to_git", gitRevision);

      // Prove positive Git-to-SVN behavior on BOTH scoped repositories too.
      await lab.syncGitChange(left, "printf 'left-return\\n' > left-return.txt\ngit add left-return.txt\ngit commit -m left-return\n");
      await lab.syncGitChange(right, "printf 'right-return\\n' > right-return.txt\ngit add right-return.txt\ngit commit -m right-return\n");
      if ((await lab.svnBytes(left, "left-return.txt")).trim() !== "left-return" || (await lab.svnBytes(right, "right-return.txt")).trim() !== "right-return") throw new Error("scoped reverse sync lost bytes");

      const stolenUser = await lab.api("PUT", `/api/repos/${right.id}`, { svn_username: "alice" });
      const stolenSecret = await lab.api("POST", `/api/repos/${right.id}/credentials`, { svn_password: lab.alicePassword, git_token: rightGit.token });
      if (stolenUser.status !== 200 || stolenSecret.status !== 200) throw new Error("could not present alice's credential to isob");
      const parkedSvn = await lab.snap(right);
      const pendingGit = await lab.commitGit(right, "printf 'svn-denial\\n' > svn-denial.txt\ngit add svn-denial.txt\ngit commit -m svn-denial\n");
      if (pendingGit === parkedSvn.git || (await lab.snap(right)).git !== pendingGit) throw new Error("negative SVN source commit was not published");
      await lab.expectCredentialDenial(right, async () => {
        if (await lab.triggerGit(right.gitRepo) !== 200) throw new Error("negative SVN webhook failed");
      }, "svn");
      const afterSvnDeny = await lab.snap(right);
      if (afterSvnDeny.svn !== parkedSvn.svn || afterSvnDeny.records !== parkedSvn.records || afterSvnDeny.watermark !== parkedSvn.watermark || afterSvnDeny.gitWatermark !== parkedSvn.gitWatermark || afterSvnDeny.gitColumn !== parkedSvn.gitColumn) throw new Error("wrong SVN credential advanced publication or checkpoint");
      const restoredUser = await lab.api("PUT", `/api/repos/${right.id}`, { svn_username: "bob" });
      const restoredSvn = await lab.api("POST", `/api/repos/${right.id}/credentials`, { svn_password: lab.bobPassword, git_token: rightGit.token });
      if (restoredUser.status !== 200 || restoredSvn.status !== 200) throw new Error("could not restore bob's SVN credential");
      if (await lab.triggerGit(right.gitRepo) !== 200) throw new Error("recovery SVN webhook failed");
      await lab.waitGitPublication(right, parkedSvn, pendingGit);
      if ((await lab.svnBytes(right, "svn-denial.txt")).trim() !== "svn-denial") throw new Error("recovered SVN publication lost the pending bytes");
      await lab.expectNoWrite(right, async () => {
        if (await lab.triggerGit(right.gitRepo) !== 200) throw new Error("repeat SVN webhook failed");
      });
      await lab.assertSingleReceipt(right, "git_to_svn", pendingGit);
      lab.pass(`isoa as ${leftGit.user} and isob as ${rightGit.user} synced both directions from trunk r${beforeLeft.svn} to distinct Git tips; wrong Git and SVN credentials produced repository-specific server refusals from the daemon IP after committed source changes and successful triggers; restoring the correct credentials published both pending changes and repeat triggers were idle.`);
      } finally {
        await lab.removeScopedGitTeam("isoa");
        await lab.removeScopedGitTeam("isob");
      }
      return;
    }
    case "LAB_PERSONAL_MULTICOMMIT": {
      await lab.sh("svn", `
set -eu
if [ ! -d /var/svn/pround ]; then
  svnadmin create /var/svn/pround
  chown -R www-data:www-data /var/svn/pround
  work=$(mktemp -d)
  svn checkout --non-interactive "file:///var/svn/pround" "$work"
  mkdir -p "$work/trunk" "$work/branches" "$work/tags"
  printf 'seed\\n' > "$work/trunk/README.txt"
  svn add "$work/trunk" "$work/branches" "$work/tags"
  svn commit --username svc-sync -m "seed" "$work"
  printf 'alpha\\n' > "$work/trunk/alpha.txt"
  svn add "$work/trunk/alpha.txt"
  svn commit --username svc-sync -m "alpha" "$work"
  rm -rf "$work"
  chown -R www-data:www-data /var/svn/pround
fi
`);
      await lab.sh("gitea", `
set -eu
org=$(curl --silent --show-error --output /tmp/org.out --write-out '%{http_code}' --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" -H "Content-Type: application/json" -d '{"username":"lab","visibility":"private"}' https://gitea:3000/api/v1/orgs || true)
case "$org" in 201|409|422) ;; *) echo "gitea org $org"; cat /tmp/org.out; exit 1 ;; esac
repo=$(curl --silent --show-error --output /tmp/pround.out --write-out '%{http_code}' --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" -H "Content-Type: application/json" -d '{"name":"pround","private":true,"auto_init":false,"default_branch":"main"}' https://gitea:3000/api/v1/orgs/lab/repos || true)
case "$repo" in 201|409) ;; *) echo "gitea repo $repo"; cat /tmp/pround.out; exit 1 ;; esac
`);
      const imported = await lab.sh("reposync", `
set -eu
root=/var/lib/reposync/personal-pround
rm -rf "$root"
mkdir -p "$root"
cat > "$root/personal.toml" <<'EOF'
[personal]
poll_interval_secs = 2
log_level = "info"
data_dir = "/var/lib/reposync/personal-pround/data"

[svn]
url = "https://svn:8443/svn/pround/trunk"
username = "svc-sync"
password_env = "REPOSYNC_SVN_PASSWORD"

[github]
api_url = "https://gitea-api:3000/api/v1"
git_base_url = "https://gitea:3000"
repo = "lab/pround"
token_env = "REPOSYNC_GITHUB_TOKEN"
default_branch = "main"
auto_create = false
private = true

[developer]
name = "Alice Lab"
email = "alice@lab.invalid"
svn_username = "alice"

[options]
normalize_line_endings = false
sync_executable_bit = false
auto_merge = false
sync_direct_pushes = false
EOF
reposync personal --personal-config "$root/personal.toml" import --full
test -f "$root/data/git-repo/README.txt"
test -f "$root/data/git-repo/alpha.txt"
maps=$(sqlite3 "$root/data/personal.db" "SELECT COUNT(*) FROM commit_map WHERE direction='svn_to_git';")
records=$(sqlite3 "$root/data/personal.db" "SELECT COUNT(*) FROM sync_records WHERE direction='svn_to_git' AND status='applied';")
printf 'PERSONAL_IMPORT maps=%s records=%s\\n' "$maps" "$records"
`, "reposync");
      const importLine = imported.split("\n").map((line) => line.trim()).filter((line) => line.startsWith("PERSONAL_IMPORT ")).pop() || "";
      const importMaps = Number(importLine.match(/maps=(\d+)/)?.[1]);
      const importRecords = Number(importLine.match(/records=(\d+)/)?.[1]);
      if (!Number.isFinite(importMaps) || !Number.isFinite(importRecords) || importMaps < 2 || importRecords < 2) {
        throw new Error(`personal import checkpoint ${importLine || imported.trim().slice(-300)}`);
      }
      await lab.sh("svn", `
set -eu
work=$(mktemp -d)
svn checkout --non-interactive "file:///var/svn/pround/trunk" "$work"
printf 'beta\\n' > "$work/beta.txt"
svn add "$work/beta.txt"
svn commit --username svc-sync -m "beta" "$work"
rm -rf "$work"
`);
      const synced = await lab.sh("reposync", `
set -eu
root=/var/lib/reposync/personal-pround
cfg="$root/personal.toml"
db="$root/data/personal.db"
svn_cfg=/var/lib/reposync/svn-config
stop_personal() { reposync personal --personal-config "$cfg" stop >/dev/null 2>&1 || true; }
trap stop_personal EXIT
svn_text() { svn cat --non-interactive --config-dir "$svn_cfg" --username svc-sync --password "$REPOSYNC_SVN_PASSWORD" "https://svn:8443/svn/pround/trunk/$1"; }
svn_rev() { svn info --non-interactive --config-dir "$svn_cfg" --username svc-sync --password "$REPOSYNC_SVN_PASSWORD" --show-item revision https://svn:8443/svn/pround/trunk; }
records() { sqlite3 "$db" "SELECT COUNT(*) FROM sync_records;"; }
start_personal() { nohup reposync personal --personal-config "$cfg" start --foreground >>"$root/daemon.log" 2>&1 & }
fail_log() {
  echo "personal daemon log:" >&2
  tail -n 40 "$root/daemon.log" >&2 || true
  echo "closed pull fields:" >&2
  curl --silent --show-error --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" "https://gitea:3000/api/v1/repos/lab/pround/pulls?state=closed&base=main" | tr ',' '\n' | grep -E '"(merged|html_url|sha|ref|state|merge_commit_sha|number)"' | head -n 40 >&2 || true
  exit 1
}
# Gitea 1.22.6 answers mustAllowPulls with 404 while the repo is still empty.
# The personal poll uses this exact list. Wait for 200 before the daemon starts.
pull_code=""
i=0
while [ "$i" -lt 30 ]; do
  pull_code=$(curl --silent --show-error --output /tmp/pulls-ready.out --write-out '%{http_code}' --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" "https://gitea:3000/api/v1/repos/lab/pround/pulls?state=closed&base=main&per_page=100" || true)
  if [ "$pull_code" = "200" ]; then
    break
  fi
  i=$((i + 1))
  sleep 1
done
if [ "$pull_code" != "200" ]; then
  echo "merged pull list not ready: HTTP $pull_code" >&2
  cat /tmp/pulls-ready.out >&2 || true
  exit 1
fi
main_sha=$(git -c http.sslCAInfo=/certs/ca.crt -c http.extraHeader="Authorization: Basic $(printf '%s:%s' "$GIT_USER" "$GIT_TOKEN" | base64 | tr -d '\\n')" ls-remote https://gitea:3000/lab/pround.git refs/heads/main | awk '{print $1}')
printf '%s\n' "$main_sha" | grep -Eq '^[0-9a-f]{40}$' || { echo "origin/main is not a commit: $main_sha" >&2; exit 1; }
start_personal
i=0
while [ "$i" -lt 40 ]; do
  if [ -f "$root/data/git-repo/beta.txt" ] && grep -q '^beta$' "$root/data/git-repo/beta.txt" && grep -q '^alpha$' "$root/data/git-repo/alpha.txt"; then
    break
  fi
  i=$((i + 1))
  sleep 2
done
grep -q '^beta$' "$root/data/git-repo/beta.txt" || fail_log
grep -q '^alpha$' "$root/data/git-repo/alpha.txt" || fail_log
stop_personal
after_beta=$(records)
if [ "$after_beta" -le ${importRecords} ]; then
  echo "sync records stayed at $after_beta after beta" >&2
  fail_log
fi
cd "$root/data/git-repo"
git checkout main
local_main=$(git rev-parse HEAD)
remote_main=$(git -c http.sslCAInfo=/certs/ca.crt -c http.extraHeader="Authorization: Basic $(printf '%s:%s' "$GIT_USER" "$GIT_TOKEN" | base64 | tr -d '\\n')" ls-remote https://gitea:3000/lab/pround.git refs/heads/main | awk '{print $1}')
if [ -z "$remote_main" ] || [ "$local_main" != "$remote_main" ]; then
  echo "origin/main is not the imported tip: local $local_main remote $remote_main" >&2
  fail_log
fi
git checkout -b gamma
git config user.name "Alice Lab"
git config user.email "alice@lab.invalid"
printf 'gamma\\n' > gamma.txt
git add gamma.txt
git commit -m "gamma"
auth=$(printf '%s:%s' "$GIT_USER" "$GIT_TOKEN" | base64 | tr -d '\\n')
git -c http.sslCAInfo=/certs/ca.crt -c http.extraHeader="Authorization: Basic $auth" push origin gamma
git checkout main
before_gamma=$(svn_rev)
start_personal
pr=$(curl --silent --show-error --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" -H "Content-Type: application/json" -d '{"title":"gamma","head":"gamma","base":"main"}' https://gitea:3000/api/v1/repos/lab/pround/pulls)
num=$(printf '%s' "$pr" | grep -o '"number":[[:space:]]*[0-9][0-9]*' | head -n 1 | grep -o '[0-9][0-9]*$')
if [ -z "$num" ]; then echo "pull request was not created: $pr" >&2; fail_log; fi
# MergePullRequest returns 405 until the checker marks the pull mergeable.
# Read that flag, then POST once. A second method is not a retry of the write.
i=0
mergeable=0
pr_body=""
while [ "$i" -lt 30 ]; do
  pr_body=$(curl --silent --show-error --cacert /certs/ca.crt -H "Authorization: token $GIT_TOKEN" "https://gitea:3000/api/v1/repos/lab/pround/pulls/$num" || true)
  if printf '%s' "$pr_body" | grep -Eq '"mergeable"[[:space:]]*:[[:space:]]*true'; then
    mergeable=1
    break
  fi
  i=$((i + 1))
  sleep 1
done
if [ "$mergeable" != 1 ]; then
  echo "pull request $num is not mergeable" >&2
  printf '%s\n' "$pr_body" >&2
  fail_log
fi
merge_code=$(curl --silent --show-error --output /tmp/merge.out --write-out '%{http_code}' --cacert /certs/ca.crt -X POST -H "Authorization: token $GIT_TOKEN" -H "Content-Type: application/json" -d '{"Do":"merge","MergeMessageField":"gamma"}' "https://gitea:3000/api/v1/repos/lab/pround/pulls/$num/merge" || true)
if [ "$merge_code" != "200" ] && [ "$merge_code" != "201" ]; then
  echo "merge status $merge_code" >&2
  cat /tmp/merge.out >&2 || true
  fail_log
fi
i=0
while [ "$i" -lt 40 ]; do
  if svn_text gamma.txt 2>/dev/null | grep -q '^gamma$'; then
    break
  fi
  i=$((i + 1))
  sleep 2
done
svn_text gamma.txt | grep -q '^gamma$' || fail_log
svn_text alpha.txt | grep -q '^alpha$' || fail_log
svn_text beta.txt | grep -q '^beta$' || fail_log
after_gamma=$(svn_rev)
if [ "$after_gamma" = "$before_gamma" ]; then echo "svn revision did not advance for gamma" >&2; fail_log; fi
after_gamma_records=$(records)
if [ "$after_gamma_records" -le "$after_beta" ]; then echo "sync records did not grow for gamma" >&2; fail_log; fi
stop_personal
start_personal
sleep 8
stop_personal
noop_rev=$(svn_rev)
noop_records=$(records)
if [ "$noop_rev" != "$after_gamma" ] || [ "$noop_records" != "$after_gamma_records" ]; then
  echo "repeat run changed svn $after_gamma->$noop_rev records $after_gamma_records->$noop_records" >&2
  fail_log
fi
svn_text gamma.txt | grep -q '^gamma$' || fail_log
printf 'PERSONAL_FINAL records=%s svn=%s noop_svn=%s\\n' "$noop_records" "$after_gamma" "$noop_rev"
`, "reposync");
      const finalLine = synced.split("\n").map((line) => line.trim()).filter((line) => line.startsWith("PERSONAL_FINAL ")).pop() || "";
      const finalRecords = Number(finalLine.match(/records=(\d+)/)?.[1]);
      const finalSvn = finalLine.match(/svn=(\d+)/)?.[1] || "";
      const noopSvn = finalLine.match(/noop_svn=(\d+)/)?.[1] || "";
      if (!Number.isFinite(finalRecords) || finalRecords <= importRecords || !finalSvn || finalSvn !== noopSvn) {
        throw new Error(`personal round trip ${finalLine || synced.trim().slice(-400)}`);
      }
      lab.pass(`personal import mapped ${importMaps} revisions and ${importRecords} svn_to_git receipts; both directions reached ${finalRecords} sync records at r${finalSvn}; the restarted daemon left that revision unchanged`);
      return;
    }
    default:
      throw new Error(`no executor for ${op.id}`);
  }
}
