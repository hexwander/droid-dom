#!/usr/bin/env node
/**
 * DroidDOM End-to-End MCP Protocol & Real Hardware Verification Suite
 * Verifies:
 *   1. Legacy Content-Length Header JSON-RPC (handshake enforcement, initialize, ping, 20 tools)
 *   2. Strict JSON-RPC 2.0 envelope & MCP tool argument validation (scalar/no-ID rejection,
 *      pre-init rejection, missing `action` rejection across tool families)
 *   3. Standard Newline-Delimited MCP 2025-03-26 against a live Android phone (unless
 *      `--protocol-only` is passed): passive `android_list_devices`, `android_control_status`,
 *      explicit-serial `android_open`, `android_snapshot`, and `android_click` invalid-ref check
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");
const BIN =
  process.env.DROIDDOM_BIN ||
  path.resolve(REPO_ROOT, "target", "release", process.platform === "win32" ? "droiddom.exe" : "droiddom");
const PROTOCOL_ONLY = process.argv.includes("--protocol-only") || process.env.DROIDDOM_E2E_PROTOCOL_ONLY === "1";

function readCargoVersion() {
  const toml = fs.readFileSync(path.join(REPO_ROOT, "Cargo.toml"), "utf8");
  const m = toml.match(/^version\s*=\s*"([^"]+)"/m);
  if (!m) {
    throw new Error("Could not parse version from Cargo.toml");
  }
  return m[1];
}

const EXPECTED_VERSION = readCargoVersion();

function assert(cond, msg) {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${msg}`);
  }
}

async function closeChildGracefully(proc) {
  try {
    proc.stdin.end();
  } catch {
    // ignore
  }
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      try {
        proc.kill();
      } catch {
        // ignore
      }
      resolve();
    }, 3000);
    proc.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

async function testContentLengthFramingAndValidation() {
  console.log("[1/2] Testing Content-Length MCP framing, handshake & strict validation...");
  const proc = spawn(BIN, ["mcp", "--headless"], { stdio: ["pipe", "pipe", "pipe"] });
  let stderr = "";
  proc.stderr.setEncoding("utf8");
  proc.stderr.on("data", (d) => {
    stderr += d;
  });

  let buf = Buffer.alloc(0);
  const queue = [];
  const waiters = [];

  const dispatchMessage = (msg) => {
    if (waiters.length > 0) {
      const next = waiters.shift();
      next(msg);
    } else {
      queue.push(msg);
    }
  };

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
      dispatchMessage(JSON.parse(jsonStr));
    }
  });

  const nextResponse = (label, timeoutMs = 10000) => {
    if (queue.length > 0) {
      return Promise.resolve(queue.shift());
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`Timeout waiting for Content-Length response (${label}); stderr=${stderr}`));
      }, timeoutMs);
      waiters.push((msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
    });
  };

  const sendCL = (obj) => {
    const body = JSON.stringify(obj);
    proc.stdin.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
  };

  try {
    // 1. Pre-init tools/list MUST be rejected with -32002
    sendCL({ jsonrpc: "2.0", id: 100, method: "tools/list" });
    const preInitResp = await nextResponse("pre-init tools/list");
    assert(preInitResp.id === 100, `Expected id=100, got ${preInitResp.id}`);
    assert(preInitResp.error?.code === -32002, `Expected -32002 before initialize, got ${JSON.stringify(preInitResp)}`);

    // 2. Malformed no-ID object and scalar JSON MUST return -32600
    sendCL({ jsonrpc: "2.0" });
    const badObjResp = await nextResponse("malformed no-id object");
    assert(badObjResp.error?.code === -32600, `Expected -32600 for malformed no-ID object, got ${JSON.stringify(badObjResp)}`);

    sendCL(42);
    const scalarResp = await nextResponse("scalar payload");
    assert(scalarResp.error?.code === -32600, `Expected -32600 for scalar payload, got ${JSON.stringify(scalarResp)}`);

    // 3. Complete MCP initialize + notifications/initialized handshake
    sendCL({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2024-11-05" } });
    const initResp = await nextResponse("initialize");
    assert(initResp.id === 1, "initialize id mismatch");
    assert(initResp.result?.serverInfo?.name === "droiddom", "initialize serverInfo.name mismatch");
    assert(
      initResp.result?.serverInfo?.version === EXPECTED_VERSION,
      `Expected serverInfo.version=${EXPECTED_VERSION}, got ${initResp.result?.serverInfo?.version}`
    );

    sendCL({ jsonrpc: "2.0", method: "notifications/initialized" });

    sendCL({ jsonrpc: "2.0", id: 2, method: "ping" });
    const pingResp = await nextResponse("ping");
    assert(pingResp.id === 2 && pingResp.result !== undefined, "ping failed");

    sendCL({ jsonrpc: "2.0", id: 3, method: "tools/list" });
    const listResp = await nextResponse("tools/list");
    assert(listResp.id === 3, "tools/list id mismatch");
    assert(listResp.result?.tools?.length === 20, `Expected 20 MCP tools, got ${listResp.result?.tools?.length}`);
    const toolNames = new Set(listResp.result.tools.map((t) => t.name));
    assert(toolNames.has("android_control_status"), "Missing android_control_status tool");
    assert(toolNames.has("android_wake"), "Missing android_wake tool");

    const listDevTool = listResp.result.tools.find((t) => t.name === "android_list_devices");
    assert(
      listDevTool?.inputSchema?.properties?.probe?.type === "boolean",
      "android_list_devices missing boolean `probe` property"
    );

    const sysTool = listResp.result.tools.find((t) => t.name === "android_system");
    const sysActions = new Set(sysTool?.inputSchema?.properties?.action?.enum || []);
    assert(sysActions.has("screen_off"), "android_system missing screen_off action");
    assert(sysActions.has("screen_on"), "android_system missing screen_on action");
    assert(sysActions.has("rotate"), "android_system missing rotate action");

    const wifiTool = listResp.result.tools.find((t) => t.name === "android_wifi_adb");
    const wifiActions = new Set(wifiTool?.inputSchema?.properties?.action?.enum || []);
    assert(wifiActions.has("disable"), "android_wifi_adb missing disable action");

    // 4. Strict validation: missing `action` MUST fail loudly (never silently default)
    const validationCases = [
      { id: 10, name: "android_app", arguments: { serial: "FAKE_SER" } },
      { id: 11, name: "android_file", arguments: { serial: "FAKE_SER" } },
      { id: 12, name: "android_wifi_adb", arguments: {} },
      { id: 13, name: "android_system", arguments: { serial: "FAKE_SER" } },
      { id: 14, name: "android_system", arguments: { serial: "FAKE_SER", action: "rotate", target: "45" } },
    ];
    for (const tc of validationCases) {
      sendCL({ jsonrpc: "2.0", id: tc.id, method: "tools/call", params: { name: tc.name, arguments: tc.arguments } });
      const r = await nextResponse(`validate ${tc.name}`);
      assert(r.id === tc.id, `Validation response id mismatch for ${tc.name}`);
      assert(r.result?.isError === true, `Expected isError=true for ${tc.name} with ${JSON.stringify(tc.arguments)}`);
    }

    console.log(
      `  ✓ Content-Length framing, handshake, v${EXPECTED_VERSION} serverInfo, 20 tools & strict validation OK`
    );
  } finally {
    await closeChildGracefully(proc);
  }
}

async function testNewlineMcpLiveHardware() {
  console.log("[2/2] Testing Standard Newline MCP 2025-03-26 + Live Android Hardware...");
  const proc = spawn(BIN, ["mcp", "--headless"], { stdio: ["pipe", "pipe", "pipe"] });
  let stderr = "";
  proc.stderr.setEncoding("utf8");
  proc.stderr.on("data", (d) => {
    stderr += d;
  });

  let lineBuf = "";
  const pending = new Map();
  const unnamed = [];
  const unnamedWaiters = [];

  proc.stdout.setEncoding("utf8");
  proc.stdout.on("data", (chunk) => {
    lineBuf += chunk;
    let idx;
    while ((idx = lineBuf.indexOf("\n")) !== -1) {
      const line = lineBuf.slice(0, idx).trim();
      lineBuf = lineBuf.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.id !== undefined && msg.id !== null && pending.has(msg.id)) {
        pending.get(msg.id)(msg);
        pending.delete(msg.id);
      } else if (unnamedWaiters.length > 0) {
        unnamedWaiters.shift()(msg);
      } else {
        unnamed.push(msg);
      }
    }
  });

  let nextId = 1;
  const callRpc = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      const timer = setTimeout(
        () => reject(new Error(`Timeout waiting for ${method}; stderr=${stderr}`)),
        12000
      );
      pending.set(id, (msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
      proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });

  const awaitUnnamed = (label) => {
    if (unnamed.length > 0) return Promise.resolve(unnamed.shift());
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`Timeout waiting for ${label}`)), 5000);
      unnamedWaiters.push((msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
    });
  };

  try {
    // Verify newline scalar JSON returns JSON-RPC -32600 (not -32700 parse error)
    proc.stdin.write("true\n");
    const scalarRes = await awaitUnnamed("newline scalar");
    assert(
      scalarRes.error?.code === -32600,
      `Expected -32600 for newline scalar JSON, got ${JSON.stringify(scalarRes)}`
    );

    const initRes = await callRpc("initialize", { protocolVersion: "2025-03-26" });
    assert(initRes.result?.protocolVersion === "2025-03-26", "Protocol negotiation failed");
    assert(initRes.result?.serverInfo?.version === EXPECTED_VERSION, "Newline initialize version mismatch");
    proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");

    const pingRes = await callRpc("ping");
    assert(pingRes.result !== undefined, "ping failed");

    if (PROTOCOL_ONLY) {
      console.log("  ✓ Newline MCP 2025-03-26 protocol checks OK (--protocol-only; live device checks skipped)");
      return;
    }

    // Passive default `android_list_devices` (must NOT spawn daemons; returns probed: false)
    const devRes = await callRpc("tools/call", { name: "android_list_devices", arguments: {} });
    assert(!devRes.result?.isError, `android_list_devices failed: ${devRes.result?.content?.[0]?.text}`);
    const parsed = JSON.parse(devRes.result.content[0].text);
    assert(
      parsed && typeof parsed.adb === "object" && typeof parsed.adb.path === "string" && parsed.adb.path.length > 0,
      "Missing adb.path in android_list_devices response"
    );
    assert(
      typeof parsed.adb.source === "string" && parsed.adb.source.length > 0,
      "Missing adb.source in android_list_devices response"
    );
    assert(parsed.probed === false, `Expected passive android_list_devices probed=false, got ${parsed.probed}`);
    assert(
      Array.isArray(parsed.devices) && parsed.devices.length >= 1,
      "No Android device found for live test (pass --protocol-only to run without a device)"
    );
    const onlineDev = parsed.devices.find((d) => d.state === "device");
    assert(onlineDev, "No online ADB device (state='device') attached for live test");
    assert(
      onlineDev.transport === "usb" || onlineDev.transport === "wifi",
      `Expected transport usb|wifi, got ${onlineDev.transport}`
    );
    console.log(
      `  ✓ android_list_devices (passive) [adb=${parsed.adb.source}:${parsed.adb.path}] -> ${onlineDev.serial} [${onlineDev.transport}/${onlineDev.state}] (${onlineDev.model}, Android ${onlineDev.android_version || "?"})`
    );

    // Control status with explicit serial
    const ctrlRes = await callRpc("tools/call", {
      name: "android_control_status",
      arguments: { serial: onlineDev.serial },
    });
    assert(!ctrlRes.result?.isError, `android_control_status failed: ${ctrlRes.result?.content?.[0]?.text}`);
    const ctrl = JSON.parse(ctrlRes.result.content[0].text);
    assert(ctrl.serial === onlineDev.serial, "android_control_status serial mismatch");
    assert(typeof ctrl.mode === "string" && typeof ctrl.agent_allowed === "boolean", "Invalid android_control_status shape");
    console.log(`  ✓ android_control_status (${ctrl.serial}) -> mode=${ctrl.mode}, agent_allowed=${ctrl.agent_allowed}`);

    // Verify android_system rotate validation fails cleanly on invalid orientation
    const badRotRes = await callRpc("tools/call", {
      name: "android_system",
      arguments: { serial: onlineDev.serial, action: "rotate", target: "45" },
    });
    assert(badRotRes.result?.isError === true, "Expected invalid rotate mode to return isError=true");
    console.log("  ✓ android_system rotate input validation OK");

    // Open Display Settings with explicit serial
    const openRes = await callRpc("tools/call", {
      name: "android_open",
      arguments: { serial: onlineDev.serial, target: "display", label: "Open Display Settings" },
    });
    assert(!openRes.result?.isError, `android_open failed: ${openRes.result?.content?.[0]?.text}`);
    await new Promise((r) => setTimeout(r, 600));

    // Snapshot with explicit serial
    const t0 = performance.now();
    const snapRes = await callRpc("tools/call", {
      name: "android_snapshot",
      arguments: { serial: onlineDev.serial, wake_if_needed: true },
    });
    assert(!snapRes.result?.isError, `android_snapshot failed: ${snapRes.result?.content?.[0]?.text}`);
    const snapMs = (performance.now() - t0).toFixed(1);
    const domText = snapRes.result.content[0].text;
    assert(domText.includes("[DroidDOM"), "Snapshot header missing");
    console.log(`  ✓ android_snapshot (${snapMs} ms) -> ${domText.split("\n")[0]}`);

    const matchClickable = domText.match(/@(\d+)\s+\[[^\]]*click[^\]]*\]/);
    assert(matchClickable, "Expected at least one clickable @ref in Display Settings");
    console.log(`  ✓ Verified snapshot clickable @ref present (@${matchClickable[1]})`);

    // Verify in-memory @ref lookup rejects nonexistent ref cleanly with explicit serial
    const badClickRes = await callRpc("tools/call", {
      name: "android_click",
      arguments: { serial: onlineDev.serial, ref_id: "@999999" },
    });
    assert(badClickRes.result?.isError === true, "Expected invalid @999999 click to return isError=true");
    console.log("  ✓ android_click unknown @ref error handling OK");
  } finally {
    await closeChildGracefully(proc);
  }
}

await testContentLengthFramingAndValidation();
await testNewlineMcpLiveHardware();
console.log("ALL MCP E2E CHECKS PASSED!");
