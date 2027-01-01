// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Run by test-aes70-route.sh: Anyway Route's page, without a browser. Its
// own Network finds and reads the devices, its own buildView makes the
// Clocks tab, and setClockRole is what its role selector calls.
// node test-aes70-route.mjs PAGE-FOLDER WS-URL
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [folder, homeUrl] = process.argv.slice(2);
const file = (name) => join(resolve(folder), name);
const { Network, buildView, clockRole, useCore } = await import(pathToFileURL(file("page.mjs")).href);
const glue = await import(pathToFileURL(file("anyway_control_web.js")).href);
const first = glue.initSync({ module: readFileSync(file("anyway_control_web_bg.wasm")) });
const rest = new WebAssembly.Module(readFileSync(file("anyway_control_web_rest.wasm")));
new WebAssembly.Instance(rest, { [WebAssembly.Module.imports(rest)[0].module]: first });
useCore(glue);

let fails = 0;
const ok = (good, what) => {
  console.log(`${good ? "ok  " : "FAIL"} ${what}`);
  if (!good) fails += 1;
};
async function until(what, test, ms = 30000) {
  const t0 = performance.now();
  for (;;) {
    let last;
    try {
      last = test();
      if (last) return ok(true, `${what} (${((performance.now() - t0) / 1000).toFixed(1)} s)`);
    } catch (e) {
      last = e;
    }
    if (performance.now() - t0 > ms) {
      console.log(JSON.stringify(tab(), null, 1));
      return ok(false, `${what}: not within ${ms / 1000} s (${last})`);
    }
    await sleep(100);
  }
}

// The engine serves its page a moment after it starts.
for (let i = 0; i < 100; i += 1) {
  if (await fetch(homeUrl.replace("ws:", "http:")).then((r) => r.ok, () => false)) break;
  await sleep(200);
}
const network = new Network({ homeUrl, glue, WebSocketImpl: WebSocket, now: () => performance.now(), onChange: () => {} });
// What draws the page also follows what its engines find.
const beat = setInterval(() => network.tick?.(), 250);
for (const p of network.peers.values()) if (!p.sock) p.start?.();
const tab = () => buildView(network.snapshots(), { now: Date.now() }).clocks;
const item = (name) => tab().find((c) => c.name === name);
const clock = (name) => network.snapshots().find((p) => (p.identity?.name ?? p.name) === name)?.clock;
const key = (name) => item(name).key;

await until("the clock is on the Clocks tab by itself", () => item("Roof clock"));
await until("it leads", () => item("Roof clock").summary.state === "Leader");
const seen = item("Roof clock");
ok(JSON.stringify(seen.rows).includes("class 248"), "its class is the one it has: 248, no reference");
ok(seen.role === "auto", "its role is automatic");
// Route's pages up to 0.1.0-beta.15 offer the selector on audio engines only
// (docs/aes70-face.md, "What Anyway Route needs"); the call behind it works.
console.log(seen.settable ? "ok   the page offers its role selector" : "note this page shows the role and offers no selector for it");

await network.setClockRole(key("Roof clock"), "primary");
ok(readFileSync(process.env.ROLE_FILE, "utf8") === "primary\n", "primary is kept on the clock's disk");
await until("the page shows it pinned and in force", () => item("Roof clock").role === "primary" && /priority1 1\b/.test(JSON.stringify(item("Roof clock").rows)));

await network.setClockRole(key("Console"), "primary");
await until("another primary unpins it, as with engines", () => clockRole(clock("Roof clock")) === "auto");
ok(readFileSync(process.env.ROLE_FILE, "utf8") === "auto\n", "and that is kept too");
await network.setClockRole(key("Roof clock"), "backup");
await until("backup is in force", () => item("Roof clock").role === "backup" && /priority1 2\b/.test(JSON.stringify(item("Roof clock").rows)));
ok(readFileSync(process.env.ROLE_FILE, "utf8") === "backup\n", "and kept");

process.kill(Number(process.env.FACE_PID), "SIGTERM");
await until("a face that stops leaves the page", () => !item("Roof clock") || !/Leader|Follower|Locking/.test(item("Roof clock").summary.state), 15000);
clearInterval(beat);
console.log(fails ? `test-aes70-route: ${fails} failed` : "test-aes70-route: all passed");
process.exit(fails ? 1 : 0);
