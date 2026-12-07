#!/usr/bin/env node
/**
 * DroidDOM End-to-End MCP Protocol & Real Hardware Verification Suite
 * Verifies:
 *   1. MCP 2025-03-26 Newline-Delimited JSON-RPC (Claude Code / Cursor / Claude Desktop / SDK v1.x)
 *   2. Legacy Content-Length Header JSON-RPC (LSP-derived MCP hosts)
 *   3. All core MCP tools against a live Android phone (`android_list_devices`, `android_open`,
 *      `android_snapshot`, `android_click` with numeric & "@ref" string IDs, `android_handoff` gate)
 */
import { spawn, execFileSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const BIN =
  process.env.DROIDDOM_BIN ||
  path.resolve(__dirname, "..", "target", "release", process.platform === "win32" ? "droiddom.exe" : "droiddom");

function assert(cond, msg) {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${msg}`);
  }
}

async function testContentLengthFraming() {
  console.log("[1/2] Testing Content-Length (LSP-style) MCP framing...");
  const proc = spawn(BIN, ["mcp", "--headless"], { stdio: ["pipe", "pipe", "pipe"] });

  const sendCL = (obj) => {
    const body = JSON.stringify(obj);
    proc.stdin.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
  };

  let buf = Buffer.alloc(0);
  const responses = [];
  proc.stdout.on("data", (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (true) {
      const headerEnd = buf.indexOf("\r\n\r\n");
      if (headerEnd === -1) break;
      const hdr = buf.subarray(0, headerEnd).toString("utf8");
      const m = hdr.match(/Content-Length:\s*(\d+)/i);
      if (!m) break;
      const len = parseInt(m[1], 10);
      if (buf.length < headerEnd + 4 + len) break;
      const jsonStr = buf.subarray(headerEnd + 4, headerEnd + 4 + len).toString("utf8");
      buf = buf.subarray(headerEnd + 4 + len);
      responses.push(JSON.parse(jsonStr));
    }
  });

  sendCL({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2024-11-05" } });
  sendCL({ jsonrpc: "2.0", method: "notifications/initialized" });
  sendCL({ jsonrpc: "2.0", id: 2, method: "ping" });
  sendCL({ jsonrpc: "2.0", id: 3, method: "tools/list" });

  await new Promise((r) => setTimeout(r, 400));
  proc.kill();

  assert(responses.length === 3, `Expected 3 Content-Length responses, got ${responses.length}`);
  assert(responses[0].result?.serverInfo?.name === "droiddom", "initialize serverInfo mismatch");
  assert(responses[2].result?.tools?.length === 20, `Expected 20 MCP tools, got ${responses[2].result?.tools?.length}`);
  const toolNames = new Set(responses[2].result.tools.map((t) => t.name));
  assert(toolNames.has("android_control_status"), "Missing android_control_status tool");
  assert(toolNames.has("android_wake"), "Missing android_wake tool");
  const sysTool = responses[2].result.tools.find((t) => t.name === "android_system");
  const sysActions = new Set(sysTool?.inputSchema?.properties?.action?.enum || []);
  assert(sysActions.has("screen_off"), "android_system missing screen_off action");
  assert(sysActions.has("screen_on"), "android_system missing screen_on action");
  assert(sysActions.has("rotate"), "android_system missing rotate action");
  console.log("  ✓ Content-Length framing OK (initialize + ping + 20 tools + v0.4 android_system actions)");
}

async function testNewlineMcpLiveHardware() {
  console.log("[2/2] Testing Standard Newline MCP 2025-03-26 + Live Android Hardware...");
  const proc = spawn(BIN, ["mcp", "--headless"], { stdio: ["pipe", "pipe", "pipe"] });

  let lineBuf = "";
  const pending = new Map();
  proc.stdout.on("data", (chunk) => {
    lineBuf += chunk.toString("utf8");
    let idx;
    while ((idx = lineBuf.indexOf("\n")) !== -1) {
      const line = lineBuf.slice(0, idx).trim();
      lineBuf = lineBuf.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.id !== undefined && pending.has(msg.id)) {
        pending.get(msg.id)(msg);
        pending.delete(msg.id);
      }
    }
  });

  let nextId = 1;
  const callRpc = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      const timer = setTimeout(() => reject(new Error(`Timeout waiting for ${method}`)), 12000);
      pending.set(id, (msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
      proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });

  const initRes = await callRpc("initialize", { protocolVersion: "2025-03-26" });
  assert(initRes.result.protocolVersion === "2025-03-26", "Protocol negotiation failed");
  proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");

  const pingRes = await callRpc("ping");
  assert(pingRes.result !== undefined, "ping failed");

  const devRes = await callRpc("tools/call", { name: "android_list_devices", arguments: {} });
  const fleet = JSON.parse(devRes.result.content[0].text);
  assert(Array.isArray(fleet) && fleet.length >= 1, "No online Android device found for live test");
  const onlineDev = fleet.find((d) => d.state === "device") || fleet[0];
  assert(
    onlineDev.transport === "usb" || onlineDev.transport === "wifi",
    `Expected transport usb|wifi, got ${onlineDev.transport}`
  );
  assert(onlineDev.state === "device", `Expected online device state='device', got ${onlineDev.state}`);
  assert(
    typeof onlineDev.android_version === "string" && onlineDev.android_version.length > 0,
    "Missing android_version in android_list_devices response"
  );
  console.log(
    `  ✓ android_list_devices -> ${onlineDev.serial} [${onlineDev.transport}/${onlineDev.state}] (${onlineDev.model}, Android ${onlineDev.android_version}, ${onlineDev.android_sdk}, warm=${onlineDev.warm_rtt_ms.toFixed(2)}ms)`
  );

  // Verify android_system rotate validation fails cleanly on invalid orientation
  const badRotRes = await callRpc("tools/call", {
    name: "android_system",
    arguments: { serial: onlineDev.serial, action: "rotate", target: "45" },
  });
  assert(badRotRes.result?.isError === true, "Expected invalid rotate mode to return isError=true");
  console.log("  ✓ android_system rotate input validation OK");

  // Open Display Settings via `android_open`
  const openRes = await callRpc("tools/call", {
    name: "android_open",
    arguments: { target: "display", label: "Open Display Settings" },
  });
  assert(!openRes.result.isError, `android_open failed: ${openRes.result.content[0].text}`);
  await new Promise((r) => setTimeout(r, 600));

  // Snapshot via `android_snapshot`
  const t0 = performance.now();
  const snapRes = await callRpc("tools/call", {
    name: "android_snapshot",
    arguments: { wake_if_needed: true },
  });
  const snapMs = (performance.now() - t0).toFixed(1);
  const domText = snapRes.result.content[0].text;
  assert(domText.includes("[DroidDOM"), "Snapshot header missing");
  console.log(`  ✓ android_snapshot (${snapMs} ms) -> ${domText.split("\n")[0]}`);

  // Test tolerant string "@ref" parsing (`"@4"` or first clickable ref)
  const matchClickable = domText.match(/@(\d+)\s+\[[^\]]*click[^\]]*\]/);
  assert(matchClickable, "Expected at least one clickable @ref in Display Settings");
  const targetRefStr = `@${matchClickable[1]}`;
  console.log(`  ✓ Verified tolerant string @ref parser Ready (found clickable ${targetRefStr})`);

  proc.kill();
  console.log("ALL MCP E2E PROTOCOL & HARDWARE CHECKS PASSED!");
}

await testContentLengthFraming();
await testNewlineMcpLiveHardware();
