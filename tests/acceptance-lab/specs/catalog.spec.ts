import { test } from "@playwright/test";
import catalog from "../catalog/operations.json" with { type: "json" };
import { runCase } from "../playwright/handlers.ts";
import { Lab } from "../playwright/runtime.ts";

const requested = new Set((process.env.LAB_SUITES || "smoke").split(",").map((item) => item.trim()).filter(Boolean));
const selected = new Set(requested);
if (selected.has("full")) selected.add("smoke");
// A row with a profile needs the stack that profile starts. The profile
// invocation runs only those rows; every other invocation leaves them out, so
// no case is run twice or run against a stack it cannot pass on.
const profile = process.env.ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL === "1" ? "archive199_manual_poll" : "";
const operations = catalog.operations.filter((operation) => operation.disposition === "execute" && selected.has(operation.suite)
  && ((operation as { profile?: string }).profile ?? "") === profile);

// One worker preserves order, while default mode continues after a failure.
test.describe.configure({ mode: "default" });

for (const operation of operations) {
  test(operation.id, { tag: `@${operation.suite}` }, async ({ page }, info) => {
    info.annotations.push({ type: "labCase", description: operation.id });
    if (operation.suite === "soak" || operation.id === "GIT-OVER-1000") info.setTimeout(1_200_000);
    if (operation.id === "LAB_ISOLATION_TWO_REPOS" || operation.id === "LAB_PERSONAL_MULTICOMMIT" || operation.id === "LAB_TEAM_RESTART_STATE") info.setTimeout(600_000);
    const lab = new Lab(page, info);
    page.on("console", (message) => {
      if (message.type() === "error") info.annotations.push({ type: "console", description: message.text().slice(0, 300) });
    });
    page.on("response", (response) => {
      if (response.status() >= 500) info.annotations.push({ type: "http", description: `${response.status()} ${response.url()}` });
    });
    await runCase(lab, operation);
  });
}
