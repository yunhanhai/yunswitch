// Called from the clean Windows runner with an isolated Claude Code profile.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { promisify } from "node:util";
import { selectClient } from "./windows-client-navigation.mjs";

const runFile = promisify(execFile);
const version = "2.1.258";
const cliSha256 =
  "22f5f3a44093e14c75a4d1c8ce25c730b21dd634318fbe3268e9057d12b17c41";
const npmPackage = "claude-code-win32-x64";
const app = "claude";
const model = "synthetic-claude-cli-evidence";
const key = "fake-claude-cli-evidence-key";
const prompt = "Synthetic Claude Messages verification prompt.";
const answer = "Synthetic Claude Messages verification response.";
const messageId = "msg_synthetic_claude_evidence";

export async function assertClaudeCliLogsRedacted(directory) {
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    if (!entry.isFile() || !entry.name.endsWith(".log")) continue;
    const text = await readFile(join(directory, entry.name), "utf8");
    assert.ok(
      [
        key,
        "fake-rotated-claude-cli-key",
        prompt,
        answer,
        messageId,
        "PROXY_MANAGED",
      ].every((value) => !text.includes(value)),
      "Claude CLI fixture content must stay out of packaged application logs",
    );
  }
}

async function fileDigest(path, algorithm, encoding) {
  const hash = createHash(algorithm);
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest(encoding);
}

export async function prepareClaudeCli(check) {
  const root = await mkdtemp(
    join(resolve(process.env.RUNNER_TEMP), "yunswitch-claude-bin-"),
  );
  const archive = join(root, "claude-cli.tgz");
  const response = await fetch(
    `https://registry.npmjs.org/@anthropic-ai/${npmPackage}/-/${npmPackage}-${version}.tgz`,
    { signal: AbortSignal.timeout(120_000) },
  );
  assert.equal(response.status, 200, "download the pinned Claude Code binary");
  await pipeline(Readable.fromWeb(response.body), createWriteStream(archive));
  assert.equal(
    await fileDigest(archive, "sha512", "base64"),
    "sRIJKxr56ljbYxWJKC2R1pdYWjkIvwqW/LJyOC/5kw2uyBIxRMYmntxYduenUS7aQSNmjraCbIqX7kDe9bJpxg==",
    "official npm archive integrity",
  );
  await runFile(
    "tar.exe",
    ["-xzf", archive, "-C", root, "package/claude.exe"],
    {
      windowsHide: true,
      timeout: 45_000,
    },
  );
  const executable = join(root, "package", "claude.exe");
  assert.equal(await fileDigest(executable, "sha256", "hex"), cliSha256);
  check("pinned Windows x64 Claude Code binary verified", {
    cliVersion: version,
    cliSha256,
  });
  return executable;
}

async function runClaude(
  executable,
  root,
  settings,
  proxyOrigin,
  selectedModel,
) {
  const profile = join(root, "profile");
  const temp = join(root, "temp");
  const cwd = join(root, "work");
  const env = {
    SystemRoot: process.env.SystemRoot,
    WINDIR: process.env.WINDIR,
    COMSPEC: process.env.COMSPEC,
    PATH: join(process.env.SystemRoot, "System32"),
    HOME: profile,
    USERPROFILE: profile,
    APPDATA: profile,
    LOCALAPPDATA: profile,
    CLAUDE_CONFIG_DIR: join(root, "client"),
    TEMP: temp,
    TMP: temp,
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    DISABLE_AUTOUPDATER: "1",
    DISABLE_TELEMETRY: "1",
    DISABLE_ERROR_REPORTING: "1",
    HTTP_PROXY: "http://127.0.0.1:1",
    HTTPS_PROXY: "http://127.0.0.1:1",
    ALL_PROXY: "http://127.0.0.1:1",
    NO_PROXY: new URL(proxyOrigin).hostname,
  };
  // The fixed executable reads only the disposable settings passed here.
  // Parse transient stdout and discard stderr, including on errors.
  try {
    const { stdout } = await runFile(
      executable,
      [
        "--bare",
        "--settings",
        settings,
        "--strict-mcp-config",
        "--no-session-persistence",
        "--tools",
        "",
        "--model",
        selectedModel,
        "--print",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        prompt,
      ],
      { cwd, env, windowsHide: true, timeout: 30_000, maxBuffer: 256 * 1024 },
    );
    return stdout
      .trim()
      .split(/\r?\n/)
      .filter(Boolean)
      .map((line) => JSON.parse(line));
  } catch {
    throw new Error(
      "Claude Code did not return the expected fixture event stream",
    );
  }
}

function sendMessages(response, complete) {
  const events = [
    {
      type: "message_start",
      message: {
        id: messageId,
        type: "message",
        role: "assistant",
        model,
        content: [],
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 10, output_tokens: 1 },
      },
    },
    {
      type: "content_block_start",
      index: 0,
      content_block: { type: "text", text: "" },
    },
    {
      type: "content_block_delta",
      index: 0,
      delta: { type: "text_delta", text: answer },
    },
    { type: "content_block_stop", index: 0 },
  ];
  if (complete)
    events.push(
      {
        type: "message_delta",
        delta: { stop_reason: "end_turn", stop_sequence: null },
        usage: { output_tokens: 6 },
      },
      { type: "message_stop" },
    );
  response.writeHead(200, { "content-type": "text/event-stream" });
  for (const event of events) {
    response.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
  }
  response.end();
}

export async function exerciseClaudeCli(
  cdp,
  { check, until, label, executable },
) {
  const previousSettings = await cdp.invoke("get_settings");
  const previousProvider = await cdp.invoke("get_current_provider", { app });
  const previousProxy = await cdp.invoke("get_proxy_config_for_app", {
    appType: app,
  });
  assert.ok(previousProvider, "the clean runner has a Claude Code selection");
  assert.equal((await cdp.invoke("get_proxy_status")).running, false);
  const root = await mkdtemp(
    join(resolve(process.env.RUNNER_TEMP), "yunswitch-claude-cli-"),
  );
  const client = join(root, "client");
  const settings = join(client, "settings.json");
  const channel = {
    id: "ci-native-claude-evidence",
    name: "CI Claude Code evidence",
    providerType: "custom",
    baseUrl: "",
    apiKey: key,
    apps: { claude: true, codex: true, gemini: false },
    models: { claude: { model }, codex: { model: "synthetic-codex-sibling" } },
    connections: { claude: { apiKeyField: "ANTHROPIC_API_KEY" } },
  };
  const unknown = { state: "unknown" };
  const status = () => cdp.invoke("get_channel_status", { id: channel.id });
  const claudeStatus = async () =>
    (await status()).apps.find((item) => item.app === app);
  let sendCount = 0;
  let invalidRequests = 0;
  let complete = false;
  const upstream = createServer(async (request, response) => {
    try {
      assert.equal(request.method, "POST");
      assert.equal(request.url, "/v1/messages?beta=true");
      assert.ok(
        request.headers["x-api-key"] === key && !request.headers.authorization,
      );
      let length = 0;
      const chunks = [];
      for await (const chunk of request) {
        length += chunk.length;
        assert.ok(length <= 1024 * 1024);
        chunks.push(chunk);
      }
      const body = JSON.parse(Buffer.concat(chunks));
      assert.ok(
        body.model === model &&
          body.stream === true &&
          body.messages.some(
            (message) =>
              message.role === "user" &&
              JSON.stringify(message.content).includes(prompt),
          ),
        "final wire request matches the saved channel",
      );
      sendCount++;
      sendMessages(response, complete);
    } catch {
      invalidRequests++;
      response.destroy();
    }
  });
  let changedSettings = false;
  let saved = false;
  let selected = false;
  let changedProxy = false;
  let takeover = false;
  try {
    await Promise.all(
      ["client", "profile", "temp", "work"].map((name) =>
        mkdir(join(root, name)),
      ),
    );
    await new Promise((done, reject) =>
      upstream.once("error", reject).listen(0, "127.0.0.1", done),
    );
    channel.baseUrl = `http://127.0.0.1:${upstream.address().port}`;
    changedSettings = true;
    await cdp.invoke("save_settings", {
      settings: { ...previousSettings, claudeConfigDir: client },
    });
    saved = true;
    await cdp.invoke("save_shared_channel", { provider: channel });
    selected = true;
    await cdp.invoke("switch_provider", {
      app,
      id: `universal-claude-${channel.id}`,
    });
    changedProxy = true;
    await cdp.invoke("update_proxy_config_for_app", {
      config: {
        ...previousProxy,
        autoFailoverEnabled: false,
        sameProviderRetries: 2,
        rateLimitRetryEnabled: false,
      },
    });
    takeover = true;
    await cdp.invoke("set_proxy_takeover_for_app", {
      appType: app,
      enabled: true,
    });
    const initial = await claudeStatus();
    assert.ok(initial.saved && initial.current && initial.takeover);
    assert.deepEqual(initial.evidence, unknown);
    const port = (await cdp.invoke("get_proxy_status")).port;
    const origin = `http://127.0.0.1:${port}`;
    const { env } = JSON.parse(await readFile(settings, "utf8"));
    assert.ok(
      env.ANTHROPIC_BASE_URL === origin,
      "Claude settings point to the disposable proxy",
    );
    assert.ok(
      env.ANTHROPIC_API_KEY === "PROXY_MANAGED",
      "Claude settings use the local placeholder",
    );
    const selectedModel = env.ANTHROPIC_DEFAULT_SONNET_MODEL;
    assert.ok(
      typeof selectedModel === "string" &&
        selectedModel.startsWith("claude-sonnet-"),
    );

    async function turn(withTerminal) {
      complete = withTerminal;
      const { recent } = await cdp.invoke("get_request_diagnostics");
      const previousIds = new Set(recent.map((request) => request.id));
      const before = sendCount;
      const startedAt = Date.now();
      const events = await runClaude(
        executable,
        root,
        settings,
        origin,
        selectedModel,
      );
      const phases = events
        .filter((event) => event.type === "stream_event")
        .map((event) => event.event);
      assert.ok(
        phases.some(
          (phase) =>
            phase.type === "content_block_delta" &&
            phase.delta?.text === answer,
        ),
      );
      assert.equal(
        phases.some((phase) => phase.type === "message_stop"),
        withTerminal,
      );
      const result = events.find((event) => event.type === "result");
      assert.ok(result, "Claude Code emitted a result");
      if (withTerminal) {
        assert.ok(
          result.is_error === false && result.result === answer,
          "Claude Code consumed the completed text",
        );
      }
      assert.equal(sendCount, before + 1);
      assert.equal(invalidRequests, 0);
      const finished = await until(
        async () => {
          const snapshot = await cdp.invoke("get_request_diagnostics");
          return snapshot.recent.find(
            (request) =>
              request.appType === app && !previousIds.has(request.id),
          );
        },
        "Claude Code request finishes in diagnostics",
        5000,
      );
      assert.equal(finished.attempts, 1);
      assert.equal(
        finished.current.phase,
        withTerminal ? "succeeded" : "failed",
      );
      if (!withTerminal) {
        assert.equal(finished.current.error?.class, "incomplete");
        assert.equal(finished.current.recoveryStopReason, "responseCommitted");
      }
      return { startedAt, finished, sessionId: result.session_id };
    }
    await turn(false);
    assert.deepEqual((await claudeStatus()).evidence, unknown);
    const success = await turn(true);
    const evidence = (await claudeStatus()).evidence;
    assert.equal(evidence.state, "completed");
    assert.equal(evidence.transport, "messagesSse");
    assert.ok(evidence.completedAt >= success.startedAt);
    assert.deepEqual(
      (await status()).apps.find((item) => item.app === "codex").evidence,
      unknown,
    );
    check(
      `${label} real Claude Code consumes a native Messages stream with a saved completion`,
      {
        cliVersion: version,
        requests: 1,
        terminal: "message_stop",
      },
    );
    const partial = await turn(false);
    assert.deepEqual((await claudeStatus()).evidence, evidence);
    const detail = await cdp.invoke("get_request_diagnostic_detail", {
      id: partial.finished.id,
    });
    const exported = JSON.stringify({ status: await status(), detail });
    assert.ok(
      [
        key,
        prompt,
        answer,
        messageId,
        "PROXY_MANAGED",
        success.sessionId,
        partial.sessionId,
      ]
        .filter(Boolean)
        .every((value) => !exported.includes(value)),
      "CLI text, identities and credentials stay out of diagnostic evidence",
    );
    check(
      `${label} missing Messages terminal preserves prior evidence and never replays`,
      { requests: 1 },
    );

    await cdp.evaluate("location.reload()");
    const entry = "[data-testid=channel-workbench-open]";
    await until(
      () =>
        cdp.evaluate(`(() => {
      const back = [...document.querySelectorAll("button:has(svg.lucide-arrow-left)")].at(-1);
      if (back) { back.click(); return false; }
      return !!document.querySelector(${JSON.stringify(entry)});
    })()`),
      "return to the client list",
    );
    await selectClient(cdp, until, "Claude Code");
    const activate = (selector) =>
      until(
        () =>
          cdp.evaluate(`(() => {
      const button = document.querySelector(${JSON.stringify(selector)});
      if (!button || button.disabled || !button.getClientRects().length) return false;
      button.click(); return true;
    })()`),
        `open ${selector}`,
      );
    await activate(entry);
    const card = `[data-channel-id="${channel.id}"]`;
    await activate(`${card} [data-channel-open-client="claude"]`);
    const row = `${card} [data-channel-client="claude"] [data-testid="channel-proxy-evidence"]`;
    const expectedTime = new Date(evidence.completedAt).toISOString();
    const screen = `${label.replaceAll(" ", "-")}-claude-messages`;
    await until(
      () =>
        cdp.evaluate(`(() => {
      const row = document.querySelector(${JSON.stringify(row)});
      if (!row?.textContent.includes("Messages SSE") || row.querySelector("time")?.dateTime !== ${JSON.stringify(expectedTime)}) return false;
      row.scrollIntoView({block: "center"}); return true;
    })()`),
      "workbench displays Messages SSE and the observed time",
    );
    await cdp.screenshot(`${screen}-completed.png`);
    await cdp.invoke("save_shared_channel", {
      provider: { ...channel, apiKey: "fake-rotated-claude-cli-key" },
    });
    assert.deepEqual((await claudeStatus()).evidence, unknown);
    await cdp.invoke("save_shared_channel", { provider: channel });
    assert.deepEqual((await claudeStatus()).evidence, unknown);
    await until(
      () =>
        cdp.evaluate(`(() => {
      const row = document.querySelector(${JSON.stringify(row)});
      if (!row || row.querySelector("time") || !/Unknown|未知/.test(row.textContent)) return false;
      row.scrollIntoView({block: "center"}); return true;
    })()`),
      "workbench clears Messages evidence after rotation",
    );
    await cdp.screenshot(`${screen}-unknown.png`);
    assert.equal(sendCount, 3);
    assert.equal(invalidRequests, 0);
    check(
      `${label} packaged Claude status clears a timestamp after the saved channel changes`,
    );
  } finally {
    try {
      if (takeover) await cdp.invoke("stop_proxy_with_restore");
      if (selected)
        await cdp.invoke("switch_provider", { app, id: previousProvider });
      if (changedSettings)
        await cdp.invoke("save_settings", { settings: previousSettings });
      if (saved)
        await cdp.invoke("delete_universal_provider", { id: channel.id });
      if (changedProxy)
        await cdp.invoke("update_proxy_config_for_app", {
          config: previousProxy,
        });
    } finally {
      upstream.closeAllConnections();
      await new Promise((done) => upstream.close(done));
      await rm(root, { recursive: true, force: true, maxRetries: 3 });
    }
  }
}
