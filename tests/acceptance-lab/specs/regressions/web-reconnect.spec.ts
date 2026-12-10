import {createHash} from "node:crypto";
import {createServer, type Server} from "node:http";
import type {AddressInfo, Socket} from "node:net";
import {test, expect, type Page} from "@playwright/test";
import {Lab, type Pair, type Snap} from "../../playwright/runtime.ts";
import {runCase} from "../../playwright/handlers.ts";

const pair: Pair = {id: "reconnect-fixture", name: "pwebreconnect", svnUrl: "https://unused/svn/pwebreconnect", gitRepo: "lab/pwebreconnect"};
const token = "fixture-session-token";
const hashes = ["a".repeat(40), "b".repeat(40)];

// A stand-in for the daemon and its page. The page polls GET /api/status and
// renders the position region. `stale` is a page that stops asking after its
// first failed request, as a page without recovery would.
async function daemon(stale: boolean) {
  const state = {revision: 4, hash: hashes[0], down: false};
  const sockets = new Set<Socket>();
  const page = `<!doctype html><title>fixture</title><section data-rs-region="position"><h2>Sync Position</h2>
<div><span>Last SVN Revision</span><p id="revision">Unknown</p></div><div><span>Last Git Hash</span><p id="hash">Unknown</p></div></section><script>
let stopped = false;
async function poll() {
  if (stopped) return;
  try {
    const body = await (await fetch("/api/status?repo_id=${pair.id}")).json();
    document.getElementById("revision").textContent = "r" + body.last_svn_revision;
    document.getElementById("hash").textContent = body.last_git_hash.substring(0, 12);
  } catch { stopped = ${stale ? "true" : "false"}; }
}
poll(); setInterval(poll, 200);
</script>`;
  const server: Server = createServer((request, response) => {
    if (state.down) { request.socket.destroy(); return; }
    if (request.url?.startsWith("/api/status")) {
      response.writeHead(200, {"content-type": "application/json"});
      response.end(JSON.stringify({last_svn_revision: state.revision, last_git_hash: state.hash}));
      return;
    }
    response.writeHead(200, {"content-type": "text/html"});
    response.end(page);
  });
  server.on("connection", socket => { sockets.add(socket); socket.on("close", () => sockets.delete(socket)); });
  // The smallest /ws: one masked text frame in, one text frame out.
  server.on("upgrade", (request, socket) => {
    if (state.down || request.url !== "/ws") { socket.destroy(); return; }
    const accept = createHash("sha1").update(`${request.headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    socket.once("data", frame => {
      const length = frame[1] & 0x7f;
      const mask = frame.subarray(2, 6);
      const text = Buffer.from(frame.subarray(6, 6 + length).map((byte: number, index: number) => byte ^ mask[index % 4])).toString("utf8");
      const admitted = JSON.parse(text).type === "auth" && JSON.parse(text).token === token;
      const answer = Buffer.from(JSON.stringify({type: admitted ? "connected" : "error"}));
      socket.write(Buffer.concat([Buffer.from([0x81, answer.length]), answer]));
    });
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  return {
    state,
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    restart: async () => {
      state.down = true;
      for (const socket of sockets) socket.destroy();
      await new Promise(resolve => setTimeout(resolve, 700));
      state.down = false;
    },
    close: () => new Promise<void>(resolve => { for (const socket of sockets) socket.destroy(); server.close(() => resolve()); }),
  };
}

function reconnectLab(page: Page, fixture: Awaited<ReturnType<typeof daemon>>, fault: "none" | "reload" = "none") {
  const snap = (): Snap => ({svn: String(fixture.state.revision), git: fixture.state.hash, maps: "1", records: String(fixture.state.revision),
    watermark: String(fixture.state.revision), gitWatermark: fixture.state.hash, gitColumn: fixture.state.hash});
  let marked: {status: string; reason: string; qualification: string} | null = null;
  const receipts: string[] = [];
  const fake: any = {
    page, ui: fixture.url, adminUser: "admin", adminPassword: "unused", reconnectWaitTimeout: 4_000,
    createPair: async () => pair,
    uiLogin: async () => { await page.goto(`${fixture.url}/login`); return {status: 200, json: {token}}; },
    api: async (_method: string, path: string) => {
      if (!path.startsWith("/api/status?repo_id=")) throw new Error(`unexpected request ${path}`);
      return {status: 200, json: {last_svn_revision: fixture.state.revision, last_git_hash: fixture.state.hash}, text: ""};
    },
    snap: async () => snap(),
    restartDaemon: async () => { await fixture.restart(); },
    syncSvnChange: async () => {
      fixture.state.revision += 1; fixture.state.hash = hashes[1];
      // A harness that reloads the page would hide a page that cannot recover.
      if (fault === "reload") await page.reload();
      return snap();
    },
    assertSingleReceipt: async (_pair: Pair, direction: string, source: string) => { receipts.push(`${direction}:${source}`); },
    waitUntil: (read: () => Promise<boolean>, timeout?: number) => Lab.prototype.waitUntil.call(fake, read, timeout),
    observation: () => undefined,
    // The row is NOT_IMPLEMENTED: the UI has no WebSocket client. No run of
    // this case may end in PASS.
    pass: () => { throw new Error("the reconnect case must not pass: the product has no WebSocket reconnect"); },
    mark: (status: string, reason: string, qualification = "") => { marked = {status, reason, qualification}; },
    gap: (reason: string) => { throw new Error(reason); },
    marked: () => marked,
    receipts: () => receipts,
  };
  return fake;
}

const operation = {id: "WEB-RECONNECT", title: "fixture", suite: "full"};

test("WEB-RECONNECT is PARTIAL, not PASS, when the open page shows the state recorded after the restart", async ({page}) => {
  const fixture = await daemon(false);
  try {
    const fake = reconnectLab(page, fixture);
    await runCase(fake, operation);
    const verdict = fake.marked();
    expect(verdict?.status).toBe("PARTIAL");
    expect(verdict?.qualification).toBe("UNQUALIFIED");
    // What was verified, and what the product lacks.
    expect(verdict?.reason).toMatch(/r4 before the restart .* r5 and b{12} after it/);
    expect(verdict?.reason).toMatch(/by HTTP polling/);
    expect(verdict?.reason).toMatch(/no WebSocket client/);
    expect(verdict?.reason).toMatch(/no disconnected state/);
    expect(verdict?.reason).toMatch(/NOT_IMPLEMENTED/);
    expect(verdict?.reason).not.toMatch(/replayed/);
    expect(fake.receipts()).toEqual(["svn_to_git:5"]);
    await expect(page.locator("#revision")).toHaveText("r5");
  } finally { await fixture.close(); }
});

test("WEB-RECONNECT fails when the open page does not recover after the restart", async ({page}) => {
  const fixture = await daemon(true);
  try {
    const fake = reconnectLab(page, fixture);
    await expect(runCase(fake, operation)).rejects.toThrow(/did not show the position recorded after the restart \(r5, b{12}\) without a reload/);
    expect(fake.marked()).toBeNull();
    // The stand-in daemon did move on; only the page stayed behind.
    expect(fixture.state.revision).toBe(5);
    await expect(page.locator("#revision")).toHaveText("r4");
  } finally { await fixture.close(); }
});

test("WEB-RECONNECT fails when the fresh state appears only because the page was reloaded", async ({page}) => {
  const fixture = await daemon(true);
  try {
    const fake = reconnectLab(page, fixture, "reload");
    await expect(runCase(fake, operation)).rejects.toThrow(/reloaded or navigated/);
    expect(fake.marked()).toBeNull();
  } finally { await fixture.close(); }
});
