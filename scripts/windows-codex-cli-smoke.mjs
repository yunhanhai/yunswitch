// Invoked by the clean Windows runner smoke test with a disposable client home.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { createServer } from "node:http";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";

const runFile = promisify(execFile);
const app = "codex";
const model = "synthetic-cli-codex";
const serverName = "fixture";
const toolName = "uppercase_fixture";
const namespace = "mcp__fixture";
const prompt = "Call the local uppercase fixture once.";
const answer = "Synthetic CLI tool round trip complete.";
const followupPrompt = "Report the earlier fixture result without a tool call.";
const followupAnswer = "Synthetic CLI session resume complete.";
const compactAnswer = "Synthetic post-compaction response complete.";
const compactError = "Synthetic post-compaction upstream error.";
const compactUsage = {
  input_tokens: 50_000,
  output_tokens: 50,
  total_tokens: 50_050,
};
const credential = "fake-codex-cli-upstream-key";
const cliVersion = "0.162.1";
const cliSha256 =
  "dd13bdb162a184fa04039488b234a8258ef9b76f84e926c505d5742b19249a6a";

async function fileSha256(path) {
  const digest = createHash("sha256");
  for await (const chunk of createReadStream(path)) digest.update(chunk);
  return digest.digest("hex");
}

export async function prepareCodexCli(check) {
  const root = await mkdtemp(
    join(resolve(process.env.RUNNER_TEMP), "yunswitch-codex-bin-"),
  );
  const binary = "codex-x86_64-pc-windows-msvc.exe";
  const archive = join(root, binary + ".tar.gz");
  const url = `https://github.com/openai/codex/releases/download/rust-v${cliVersion}/${binary}.tar.gz`;
  const response = await fetch(url, { signal: AbortSignal.timeout(120_000) });
  assert.equal(
    response.status,
    200,
    "download pinned official Codex CLI archive",
  );
  await pipeline(
    Readable.fromWeb(response.body),
    createWriteStream(archive, { flags: "wx" }),
  );
  assert.equal(
    await fileSha256(archive),
    "a97c427a033b08d58902af3e52e8586ad2013267212112d306100223e2b12ec7",
    "Codex CLI archive SHA-256",
  );
  await runFile("tar.exe", ["-xzf", archive, "-C", root, binary], {
    windowsHide: true,
    timeout: 45_000,
  });
  const executable = join(root, binary);
  assert.equal(
    await fileSha256(executable),
    cliSha256,
    "Codex CLI executable SHA-256",
  );
  check("pinned Windows x64 Codex CLI binary verified", {
    cliVersion,
    cliSha256,
  });
  return executable;
}

async function readJson(request) {
  const chunks = [];
  let length = 0;
  for await (const chunk of request) {
    length += chunk.length;
    assert.ok(length <= 1024 * 1024, "fixture request exceeds 1 MiB");
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks));
}

function json(response, status, value) {
  response.writeHead(status, { "content-type": "application/json" });
  response.end(JSON.stringify(value));
}

function handleMcp(body, response, turn) {
  const reply = (result) =>
    json(response, 200, { jsonrpc: "2.0", id: body.id, result });
  switch (body.method) {
    case "initialize":
      reply({
        protocolVersion: body.params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: serverName, version: "1.0.0" },
      });
      break;
    case "notifications/initialized":
      response.writeHead(202).end();
      break;
    case "tools/list":
      reply({
        tools: [
          {
            name: toolName,
            description: "Uppercase a synthetic value.",
            inputSchema: {
              type: "object",
              properties: { value: { type: "string" } },
              required: ["value"],
            },
            annotations: {
              readOnlyHint: true,
              destructiveHint: false,
              openWorldHint: false,
            },
          },
        ],
      });
      break;
    case "tools/call":
      turn.toolCalls += 1;
      assert.ok(
        turn.toolCalls === 1 &&
          body.params?.name === toolName &&
          body.params.arguments?.value === turn.input,
        "CLI must call the selected fixture tool once with the supplied argument",
      );
      turn.output = body.params.arguments.value.toUpperCase();
      reply({ content: [{ type: "text", text: turn.output }] });
      break;
    default:
      json(response, 200, {
        jsonrpc: "2.0",
        id: body.id,
        error: { code: -32601, message: "fixture method unavailable" },
      });
  }
}

function respond(response, id, item, { omitTerminal = false, usage } = {}) {
  const final = item.type === "message";
  response.writeHead(200, { "content-type": "text/event-stream" });
  const send = (type, fields) =>
    response.write(
      `event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`,
    );
  send("response.created", {
    response: { id, object: "response", status: "in_progress", output: [] },
  });
  if (item.type !== "compaction")
    send("response.output_item.added", {
      output_index: 0,
      item: {
        ...item,
        status: "in_progress",
        ...(final ? { content: [] } : { arguments: "" }),
      },
    });
  if (final)
    send("response.output_text.delta", {
      item_id: item.id,
      output_index: 0,
      content_index: 0,
      delta: item.content[0].text,
    });
  send("response.output_item.done", { output_index: 0, item });
  if (!omitTerminal)
    send("response.completed", {
      response: {
        id,
        object: "response",
        status: "completed",
        output: [item],
        end_turn: final,
        ...(usage && { usage }),
      },
    });
  response.end();
}

function respondWithMessage(response, id, text, omitTerminal) {
  respond(
    response,
    "resp_" + id,
    {
      id: "msg_" + id,
      type: "message",
      role: "assistant",
      status: "completed",
      content: [{ type: "output_text", text, annotations: [] }],
    },
    { omitTerminal },
  );
}

function textMessageIndex(input, role, text) {
  const type = role === "assistant" ? "output_text" : "input_text";
  return input.findIndex(
    (item) =>
      item.type === "message" &&
      item.role === role &&
      item.content?.some((part) => part.type === type && part.text === text),
  );
}

async function respondAfterCompaction(body, response, turn, readEvidence) {
  const { checkpoint, rejectContinuation } = turn.compaction;
  const history = body.input;
  assert.ok(
    Array.isArray(history),
    "post-compaction request needs explicit history",
  );
  const checkpoints = history.filter((item) => item.type === "compaction");
  const userMessage = textMessageIndex(history, "user", prompt);
  assert.ok(
    body.previous_response_id == null &&
      body.conversation == null &&
      checkpoints.length === 1 &&
      checkpoints[0].encrypted_content === checkpoint &&
      userMessage >= 0 &&
      userMessage < history.indexOf(checkpoints[0]) &&
      !history.some((item) =>
        [
          "compaction_trigger",
          "function_call",
          "function_call_output",
        ].includes(item.type),
      ),
    "post-compaction request retains the user message and the exact checkpoint",
  );
  assert.deepEqual(
    await readEvidence(turn.firstSentAt),
    turn.toolEvidence,
    "a dedicated compaction response must not update workbench evidence",
  );
  turn.continuationSentAt = Date.now();
  if (rejectContinuation) {
    json(response, 503, { error: { message: compactError } });
    return;
  }
  respondWithMessage(response, "after_compact_" + turn.id, compactAnswer);
}

async function handleResponses(request, body, response, turn, readEvidence) {
  turn.requests += 1;
  assert.ok(
    body.model === model &&
      body.stream === true &&
      body.store === false &&
      request.headers.authorization === `Bearer ${credential}`,
    "native SSE uses the model and credential of the saved synthetic channel",
  );
  const callId = "call_" + turn.id;
  if (turn.requests === 1) {
    assert.ok(
      body.tools?.some(
        (tool) =>
          tool.type === "namespace" &&
          tool.name === namespace &&
          tool.tools?.some(
            (entry) => entry.type === "function" && entry.name === toolName,
          ),
      ),
      "CLI discovered the configured MCP tool",
    );
    turn.firstSentAt = Date.now();
    respond(
      response,
      "resp_tool_" + turn.id,
      {
        id: "fc_" + turn.id,
        type: "function_call",
        call_id: callId,
        namespace,
        name: toolName,
        arguments: JSON.stringify({ value: turn.input }),
        status: "completed",
      },
      { usage: turn.compaction ? compactUsage : undefined },
    );
    return;
  }
  if (
    turn.compaction &&
    turn.requests === 3 &&
    turn.compaction.requests === 1
  ) {
    await respondAfterCompaction(body, response, turn, readEvidence);
    return;
  }
  assert.equal(
    turn.requests,
    turn.resuming ? 3 : 2,
    "fixture expects two model requests and one explicit follow-up",
  );
  assert.equal(
    turn.toolCalls,
    1,
    "CLI executed the tool before returning its output",
  );
  // This pinned HTTP client sends explicit history with storage disabled.
  const call = body.input?.filter((item) => item.type === "function_call");
  const outputs = body.input?.filter(
    (item) => item.type === "function_call_output",
  );
  assert.ok(
    body.previous_response_id == null &&
      call?.length === 1 &&
      call[0].call_id === callId &&
      call[0].name === toolName &&
      call[0].namespace === namespace &&
      call[0].arguments === JSON.stringify({ value: turn.input }) &&
      outputs?.length === 1 &&
      outputs[0].call_id === callId,
    "CLI returns matching call and result in explicit history",
  );
  const output = outputs[0].output;
  assert.ok(
    Array.isArray(output) &&
      output.some(
        (part) => part.type === "input_text" && part.text === turn.output,
      ),
    "the upstream receives the string actually produced by the tool",
  );
  if (turn.compaction) {
    const triggers = body.input.filter(
      (item) => item.type === "compaction_trigger",
    );
    assert.ok(
      triggers.length === 1 &&
        body.input.at(-1) === triggers[0] &&
        body.input.indexOf(call[0]) < body.input.indexOf(outputs[0]) &&
        textMessageIndex(body.input, "user", prompt) >= 0,
      "the compaction request carries the current user message and completed tool exchange",
    );
    turn.compaction.requests += 1;
    turn.toolEvidence = await readEvidence(turn.firstSentAt);
    // Separate the tool and compaction timestamps even when both requests are fast.
    await delay(25);
    assert.ok(Date.now() > turn.toolEvidence.completedAt);
    respond(response, "resp_compact_" + turn.id, {
      id: "cmp_" + turn.id,
      type: "compaction",
      encrypted_content: turn.compaction.checkpoint,
    });
    return;
  }
  if (turn.resuming) {
    const history = body.input;
    const firstUser = textMessageIndex(history, "user", prompt);
    const toolCall = history.indexOf(call[0]);
    const toolOutput = history.indexOf(outputs[0]);
    const firstAnswer = textMessageIndex(history, "assistant", answer);
    const secondUser = textMessageIndex(history, "user", followupPrompt);
    assert.ok(
      body.conversation == null &&
        firstUser >= 0 &&
        firstUser < toolCall &&
        toolCall < toolOutput &&
        toolOutput < firstAnswer &&
        firstAnswer < secondUser,
      "the resumed request must send both turns and the prior tool exchange in order",
    );
    turn.resumeSentAt = Date.now();
    respondWithMessage(response, "resume_" + turn.id, followupAnswer);
    return;
  }
  turn.toolEvidence = await readEvidence(turn.firstSentAt);
  // Use different millisecond timestamps for the tool and final responses.
  // Otherwise an incorrect completion update could compare equal in the failure case.
  if (Date.now() <= turn.toolEvidence.completedAt) await delay(10);
  turn.finalSentAt = Date.now();
  respondWithMessage(response, "final_" + turn.id, answer, turn.omitTerminal);
}

async function runCodex(
  executable,
  root,
  clientDir,
  origin,
  providerId,
  { persist, resumeThreadId, compact },
) {
  const overrides = {
    project_root_markers: [".fixture-root"],
    project_doc_max_bytes: 0,
    check_for_update_on_startup: false,
    suppress_unstable_features_warning: true,
    web_search: "disabled",
    approval_policy: "never",
    cli_auth_credentials_store: "file",
    chatgpt_base_url: origin + "/disabled",
    openai_base_url: origin + "/disabled",
    "analytics.enabled": false,
    "feedback.enabled": false,
    "otel.exporter": "none",
    "otel.metrics_exporter": "none",
    "otel.trace_exporter": "none",
    "otel.log_user_prompt": false,
    "otel.log_agent_responses": false,
    "features.apps": false,
    "features.plugins": false,
    "features.hooks": false,
    "features.shell_tool": false,
    "features.code_mode": false,
    "features.tool_search": false,
    "features.skip_host_skill_discovery": true,
    "features.remote_models": false,
    "features.skill_search": false,
    [`model_providers.${providerId}.supports_websockets`]: false,
    [`model_providers.${providerId}.request_max_retries`]: 0,
    [`model_providers.${providerId}.stream_max_retries`]: 0,
    [`mcp_servers.${serverName}.url`]: origin + "/mcp",
    [`mcp_servers.${serverName}.enabled_tools`]: [toolName],
    [`mcp_servers.${serverName}.required`]: true,
    [`mcp_servers.${serverName}.startup_timeout_sec`]: 5,
    [`mcp_servers.${serverName}.tool_timeout_sec`]: 5,
    [`mcp_servers.${serverName}.tools.${toolName}.approval_mode`]: "auto",
    ...(compact && {
      model_context_window: 128_000,
      model_auto_compact_token_limit: 32_000,
      model_post_turn_compact_threshold_percent: 0,
      [`model_providers.${providerId}.capabilities.remote_compaction`]: "v2",
    }),
  };
  const profile = join(root, "profile");
  const temp = join(root, "temp");
  const running = runFile(
    executable,
    [
      "exec",
      "--json",
      ...(!persist ? ["--ephemeral"] : []),
      "--skip-git-repo-check",
      "--ignore-rules",
      "--sandbox",
      "read-only",
      "--color",
      "never",
      ...Object.entries(overrides).flatMap(([key, value]) => [
        "-c",
        `${key}=${JSON.stringify(value)}`,
      ]),
      ...(resumeThreadId ? ["resume", resumeThreadId] : []),
      "-",
    ],
    {
      cwd: join(root, "work"),
      env: {
        SystemRoot: process.env.SystemRoot,
        WINDIR: process.env.WINDIR,
        SystemDrive: process.env.SystemDrive,
        COMSPEC: process.env.COMSPEC,
        PATH: join(process.env.SystemRoot, "System32"),
        CODEX_HOME: clientDir,
        HOME: profile,
        USERPROFILE: profile,
        APPDATA: profile,
        LOCALAPPDATA: profile,
        TEMP: temp,
        TMP: temp,
        HTTP_PROXY: origin,
        HTTPS_PROXY: origin,
        ALL_PROXY: origin,
        NO_PROXY: "127.0.0.1",
        RUST_LOG: "off",
      },
      windowsHide: true,
      timeout: 30_000,
      maxBuffer: 256 * 1024,
    },
  );
  running.child.stdin.end(resumeThreadId ? followupPrompt : prompt);
  // Treat child output as transient evidence. Never persist stdout or stderr.
  const { code, stdout } = await running.then(
    (result) => ({ code: 0, stdout: result.stdout }),
    (error) => ({ code: error.code, stdout: error.stdout }),
  );
  assert.ok(
    Number.isInteger(code),
    "Codex CLI did not exit normally within the fixture limits",
  );
  let events;
  try {
    events = stdout
      .trim()
      .split(/\r?\n/)
      .filter(Boolean)
      .map((line) => JSON.parse(line));
  } catch {
    throw new Error("Could not decode the Codex CLI event stream");
  }
  return { code, events };
}

function checkCompletedTurn(code, events, expectedText) {
  assert.equal(code, 0);
  const finalIndex = events.findIndex(
    (event) =>
      event.type === "item.completed" &&
      event.item?.type === "agent_message" &&
      event.item.text === expectedText,
  );
  const doneIndex = events.findIndex(
    (event) => event.type === "turn.completed",
  );
  assert.ok(
    finalIndex >= 0 &&
      doneIndex > finalIndex &&
      !events.some((event) => event.type === "turn.failed"),
    "CLI consumed the final message and completed",
  );
}

function checkRedaction(diagnostics, evidence, turn, threadId) {
  const safeExport = JSON.stringify({ diagnostics, evidence });
  assert.ok(
    [
      credential,
      prompt,
      answer,
      followupPrompt,
      followupAnswer,
      turn.input,
      turn.output,
      turn.id,
      toolName,
      "PROXY_MANAGED",
      ...(threadId ? [threadId] : []),
      ...(turn.compaction
        ? [turn.compaction.checkpoint, compactAnswer, compactError]
        : []),
    ].every((value) => !safeExport.includes(value)),
    "workbench and diagnostics expose only redacted information",
  );
}

export async function exerciseCodexCli(
  cdp,
  { check, until, label, executable },
) {
  const previousSettings = await cdp.invoke("get_settings");
  const previousProvider = await cdp.invoke("get_current_provider", { app });
  const previousProxy = await cdp.invoke("get_proxy_config_for_app", {
    appType: app,
  });
  const previousRectifier = await cdp.invoke("get_rectifier_config");
  assert.ok(previousProvider, "the clean runner has a Codex selection");
  assert.equal((await cdp.invoke("get_proxy_status")).running, false);

  // Keep the synthetic session and CLI output files outside the uploaded evidence.
  const root = await mkdtemp(
    join(resolve(process.env.RUNNER_TEMP), "yunswitch-codex-cli-"),
  );
  const clientDir = join(root, "client");
  const channel = {
    id: "ci-codex-cli",
    name: "CI Codex CLI",
    providerType: "custom",
    baseUrl: "",
    apiKey: credential,
    apps: { claude: false, codex: true, gemini: false },
    models: { codex: { model } },
  };
  const channelStatus = async () => {
    const status = await cdp.invoke("get_channel_status", { id: channel.id });
    return status.apps.find((item) => item.app === app);
  };
  const readEvidence = async () => (await channelStatus()).evidence;
  const waitForEvidence = (after) =>
    until(
      async () => {
        const evidence = await readEvidence();
        return evidence.state === "completed" &&
          evidence.transport === "sse" &&
          evidence.completedAt >= after
          ? evidence
          : null;
      },
      "workbench records the completed Responses SSE",
      4000,
    );
  const waitForDiagnostics = (existingIds, count) =>
    until(
      async () => {
        const { recent } = await cdp.invoke("get_request_diagnostics");
        const added = recent.filter(
          (request) => request.appType === app && !existingIds.has(request.id),
        );
        return added.length >= count ? added : null;
      },
      "real CLI model requests are visible in diagnostics",
      5000,
    );
  let turn;
  let fault;
  let unexpectedRequests = 0;
  const server = createServer(async (request, response) => {
    try {
      if (request.method === "POST" && request.url === "/mcp") {
        handleMcp(await readJson(request), response, turn);
      } else if (request.method === "POST" && request.url === "/v1/responses") {
        await handleResponses(
          request,
          await readJson(request),
          response,
          turn,
          waitForEvidence,
        );
      } else if (request.method === "GET" && request.url === "/mcp") {
        response.writeHead(405).end();
      } else {
        unexpectedRequests += 1;
        response.writeHead(403).end();
      }
    } catch (error) {
      fault ??=
        error.code === "ERR_ASSERTION"
          ? error.message
          : "fixture handler failed";
      if (!response.headersSent)
        json(response, 400, { error: { message: "fixture request rejected" } });
      else response.destroy();
    }
  });
  server.on("connect", (_request, socket) => {
    unexpectedRequests += 1;
    socket.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
  });
  let changedSettings = false;
  let changedRectifier = false;
  let changedProxy = false;
  let saved = false;
  let selected = false;
  let takeover = false;
  try {
    await Promise.all(
      ["client", "profile", "temp", "work"].map((name) =>
        mkdir(join(root, name)),
      ),
    );
    await writeFile(join(root, "work", ".fixture-root"), "");
    await new Promise((done, reject) =>
      server.once("error", reject).listen(0, "127.0.0.1", done),
    );
    const origin = `http://127.0.0.1:${server.address().port}`;
    channel.baseUrl = origin;
    await cdp.invoke("save_settings", {
      settings: { ...previousSettings, codexConfigDir: clientDir },
    });
    changedSettings = true;
    await cdp.invoke("save_shared_channel", { provider: channel });
    saved = true;
    await cdp.invoke("switch_provider", {
      app,
      id: `universal-codex-${channel.id}`,
    });
    selected = true;
    await cdp.invoke("set_rectifier_config", {
      config: { ...previousRectifier, codexResponsesCompatibility: false },
    });
    changedRectifier = true;
    await cdp.invoke("update_proxy_config_for_app", {
      config: {
        ...previousProxy,
        autoFailoverEnabled: false,
        sameProviderRetries: 2,
        rateLimitRetryEnabled: false,
      },
    });
    changedProxy = true;
    takeover = true;
    await cdp.invoke("set_proxy_takeover_for_app", {
      appType: app,
      enabled: true,
    });
    const status = await channelStatus();
    assert.ok(status.saved && status.current && status.takeover);
    assert.equal(status.evidence.state, "unknown");
    const live = await readFile(join(clientDir, "config.toml"), "utf8");
    const providerId = live.match(
      /^model_provider\s*=\s*"([a-zA-Z0-9_-]+)"$/m,
    )?.[1];
    assert.ok(providerId, "the live Codex configuration selects a provider");
    assert.ok(
      live.includes('experimental_bearer_token = "PROXY_MANAGED"'),
      "YunSwitch projected the local proxy credential",
    );
    const port = (await cdp.invoke("get_proxy_status")).port;
    assert.ok(
      live.includes(`base_url = "http://127.0.0.1:${port}/v1"`),
      "the client configuration must point to the local proxy",
    );

    for (const omitTerminal of [false, true]) {
      const before = await cdp.invoke("get_request_diagnostics");
      const existingIds = new Set(before.recent.map((request) => request.id));
      const id = randomUUID();
      turn = {
        id,
        input: "fixture-" + id,
        requests: 0,
        toolCalls: 0,
        omitTerminal,
      };
      const { code, events } = await runCodex(
        executable,
        root,
        clientDir,
        origin,
        providerId,
        { persist: !omitTerminal },
      );
      assert.equal(fault, undefined);
      assert.equal(turn.requests, 2);
      assert.equal(turn.toolCalls, 1);
      assert.equal(
        unexpectedRequests,
        0,
        "all client traffic must stay within the loopback fixture",
      );
      const tool = events.find(
        (event) =>
          event.type === "item.completed" &&
          event.item?.type === "mcp_tool_call",
      )?.item;
      assert.ok(
        tool?.status === "completed" &&
          tool.server === serverName &&
          tool.tool === toolName &&
          tool.result?.content?.some(
            (entry) => entry.type === "text" && entry.text === turn.output,
          ),
        "JSONL confirms the CLI consumed the result of the MCP tool",
      );
      const rows = await waitForDiagnostics(existingIds, 2);
      assert.equal(rows.length, 2);
      assert.ok(rows.every((row) => row.attempts === 1));
      assert.equal(rows[1].current.phase, "succeeded");
      const latestEvidence = await readEvidence();
      const threadId = events.find(
        (event) => event.type === "thread.started",
      )?.thread_id;
      checkRedaction(rows, latestEvidence, turn, threadId);
      if (omitTerminal) {
        assert.notEqual(
          code,
          0,
          "incomplete final stream must fail the CLI turn",
        );
        assert.ok(events.some((event) => event.type === "turn.failed"));
        assert.ok(!events.some((event) => event.type === "turn.completed"));
        assert.equal(rows[0].current.phase, "failed");
        assert.equal(rows[0].current.error?.class, "incomplete");
        assert.equal(rows[0].current.recoveryStopReason, "responseCommitted");
        assert.deepEqual(latestEvidence, turn.toolEvidence);
        check(
          `${label} real Codex CLI reports an incomplete final response without replay or a new workbench completion`,
        );
      } else {
        checkCompletedTurn(code, events, answer);
        assert.equal(rows[0].current.phase, "succeeded");
        assert.equal(latestEvidence.state, "completed");
        assert.equal(latestEvidence.transport, "sse");
        assert.ok(latestEvidence.completedAt >= turn.finalSentAt);
        check(
          `${label} real Codex CLI executes the fixture tool and consumes the final native Responses turn`,
          {
            cliVersion,
            responses: turn.requests,
            toolCalls: turn.toolCalls,
          },
        );

        assert.ok(
          typeof threadId === "string" &&
            /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(threadId),
          "the first CLI process must return a session UUID",
        );
        for (const row of rows) existingIds.add(row.id);
        turn.resuming = true;
        const resumed = await runCodex(
          executable,
          root,
          clientDir,
          origin,
          providerId,
          { persist: true, resumeThreadId: threadId },
        );
        assert.equal(fault, undefined);
        assert.ok(
          resumed.events.some(
            (event) =>
              event.type === "thread.started" && event.thread_id === threadId,
          ),
          "a new CLI process resumed the same session",
        );
        checkCompletedTurn(resumed.code, resumed.events, followupAnswer);
        assert.equal(turn.requests, 3);
        assert.equal(turn.toolCalls, 1);
        assert.equal(unexpectedRequests, 0);
        assert.ok(
          resumed.events.every((event) => event.item?.type !== "mcp_tool_call"),
          "the resumed CLI turn must not rerun the historical tool call",
        );
        const resumedRows = await waitForDiagnostics(existingIds, 1);
        assert.equal(resumedRows.length, 1);
        assert.equal(resumedRows[0].attempts, 1);
        assert.equal(resumedRows[0].current.phase, "succeeded");
        const resumedEvidence = await waitForEvidence(turn.resumeSentAt);
        assert.ok(resumedEvidence.completedAt > latestEvidence.completedAt);
        checkRedaction(resumedRows, resumedEvidence, turn, threadId);
        check(
          `${label} real Codex CLI resumes the same session with its tool history and one new response`,
          {
            cliVersion,
            followupResponses: resumedRows.length,
            toolCalls: turn.toolCalls,
          },
        );
      }
    }

    for (const rejectContinuation of [false, true]) {
      const { recent } = await cdp.invoke("get_request_diagnostics");
      const existingIds = new Set(recent.map((request) => request.id));
      const id = randomUUID();
      turn = {
        id,
        input: "fixture-" + id,
        requests: 0,
        toolCalls: 0,
        compaction: {
          requests: 0,
          checkpoint: "synthetic-checkpoint-" + id,
          rejectContinuation,
        },
      };
      const { code, events } = await runCodex(
        executable,
        root,
        clientDir,
        origin,
        providerId,
        { persist: false, compact: true },
      );
      assert.equal(fault, undefined);
      assert.equal(unexpectedRequests, 0);
      assert.equal(turn.requests, 3);
      assert.equal(turn.compaction.requests, 1);
      assert.equal(turn.toolCalls, 1);

      const rows = await waitForDiagnostics(existingIds, 3);
      assert.equal(rows.length, 3);
      assert.ok(rows.every((row) => row.attempts === 1));
      assert.ok(
        rows.slice(1).every((row) => row.current.phase === "succeeded"),
      );
      const evidence = await readEvidence();
      const threadId = events.find(
        (event) => event.type === "thread.started",
      )?.thread_id;
      const detail = await cdp.invoke("get_request_diagnostic_detail", {
        id: rows[0].id,
      });
      assert.ok(detail, "the final request has a diagnostic detail");
      checkRedaction({ rows, detail }, evidence, turn, threadId);

      if (rejectContinuation) {
        assert.notEqual(code, 0);
        assert.ok(events.some((event) => event.type === "turn.failed"));
        assert.ok(!events.some((event) => event.type === "turn.completed"));
        assert.equal(rows[0].current.phase, "failed");
        assert.equal(rows[0].current.error?.httpStatus, 503);
        assert.equal(rows[0].current.recoveryStopReason, "statefulRequest");
        assert.deepEqual(evidence, turn.toolEvidence);
        check(
          `${label} a rejected post-compaction Codex request is sent once and preserves prior evidence`,
          { attempts: rows[0].attempts, httpStatus: 503 },
        );
      } else {
        checkCompletedTurn(code, events, compactAnswer);
        assert.equal(rows[0].current.phase, "succeeded");
        assert.equal(evidence.state, "completed");
        assert.equal(evidence.transport, "sse");
        assert.ok(evidence.completedAt >= turn.continuationSentAt);
        assert.ok(evidence.completedAt > turn.toolEvidence.completedAt);
        check(
          `${label} real Codex CLI consumes a final response after context compaction`,
          {
            cliVersion,
            responses: turn.requests,
            compactions: turn.compaction.requests,
            toolCalls: turn.toolCalls,
          },
        );
      }
    }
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
      if (changedRectifier)
        await cdp.invoke("set_rectifier_config", { config: previousRectifier });
    } finally {
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
      await rm(root, { recursive: true, force: true, maxRetries: 3 });
    }
  }
}
