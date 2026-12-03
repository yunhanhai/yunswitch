// Synthetic loopback traffic, only from the guarded clean Windows runner.
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { selectClient } from "./windows-client-navigation.mjs";

export async function exerciseChannelProxyEvidence(
  cdp,
  { check, until, label },
) {
  const app = "codex";
  const prior = await cdp.invoke("get_current_provider", { app });
  const priorConfig = await cdp.invoke("get_proxy_config_for_app", {
    appType: app,
  });
  const priorRectifier = await cdp.invoke("get_rectifier_config");
  let changedRectifier = false;
  assert.ok(prior, "The disposable runner has a saved Codex selection");
  assert.equal((await cdp.invoke("get_proxy_status")).running, false);
  const secret = "fake-passive-evidence-key";
  const model = "synthetic-passive-codex";
  const completed = {
    id: "private-synthetic-response-id",
    object: "response",
    status: "completed",
    output: [],
  };
  const frame = (value) => `data: ${JSON.stringify(value)}\n\n`;
  const terminal = frame({ type: "response.completed", response: completed });
  const prefix = frame({
    type: "response.output_text.delta",
    delta: "synthetic-private-text",
  });
  const tool = {
    type: "function",
    name: "uppercase_fixture",
    parameters: {
      type: "object",
      properties: { value: { type: "string" } },
      required: ["value"],
      additionalProperties: false,
    },
  };
  const toolValue = "synthetic-private-tool-argument";
  const toolOutput = toolValue.toUpperCase();
  const toolResponse = "resp_synthetic_tool_call";
  const rejectedCursor = "resp_synthetic_rejected_tool";
  const rejectedCall = "call_synthetic_rejected_tool";
  const toolCall = {
    type: "function_call",
    id: "fc_synthetic_tool_item",
    call_id: "call_synthetic_tool_pair",
    name: tool.name,
    arguments: JSON.stringify({ value: toolValue }),
    status: "completed",
  };
  const toolFrames = [
    {
      type: "response.created",
      response: { id: toolResponse, object: "response", status: "in_progress" },
    },
    {
      type: "response.output_item.added",
      output_index: 0,
      item: { ...toolCall, status: "in_progress", arguments: "" },
    },
    {
      type: "response.function_call_arguments.delta",
      item_id: toolCall.id,
      output_index: 0,
      delta: toolCall.arguments,
    },
    { type: "response.output_item.done", output_index: 0, item: toolCall },
  ];
  const toolTerminal = {
    type: "response.completed",
    response: { ...completed, id: toolResponse, output: [toolCall] },
  };
  const finalResponse = {
    ...completed,
    id: "resp_synthetic_tool_final",
    output: [
      {
        id: "msg_synthetic_tool_final",
        type: "message",
        role: "assistant",
        status: "completed",
        content: [
          { type: "output_text", text: "synthetic-private-final-text" },
        ],
      },
    ],
  };
  let mode = "partial";
  const hits = [];
  const server = createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    hits.push({
      path: request.url,
      credentialMatches: request.headers.authorization === `Bearer ${secret}`,
      modelMatches: body.model === model,
      toolRequestMatches:
        body.tools?.length === 1 &&
        body.tools[0].type === tool.type &&
        body.tools[0].name === tool.name &&
        body.tools[0].parameters?.properties?.value?.type === "string" &&
        body.tool_choice === "required" &&
        body.stream === true &&
        body.store === true,
      toolOutputMatches:
        body.previous_response_id ===
          (mode === "tool-rejected" ? rejectedCursor : toolResponse) &&
        body.input?.length === 1 &&
        body.input[0].type === "function_call_output" &&
        body.input[0].call_id ===
          (mode === "tool-rejected" ? rejectedCall : toolCall.call_id) &&
        body.input[0].output === toolOutput &&
        body.stream === true,
    });
    if (mode === "tool-rejected") {
      response.writeHead(503, { "content-type": "application/json" });
      response.end(
        '{"error":{"code":"server_error","message":"synthetic-private-tool-error"}}',
      );
      return;
    }
    if (mode === "tool-partial" || mode === "tool-call") {
      response.writeHead(200, { "content-type": "text/event-stream" });
      for (const event of toolFrames) response.write(frame(event));
      response.end(mode === "tool-call" ? frame(toolTerminal) : "");
      return;
    }
    if (mode === "tool-result") {
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.write(
        frame({
          type: "response.created",
          response: {
            id: finalResponse.id,
            object: "response",
            status: "in_progress",
          },
        }),
      );
      response.end(
        frame({ type: "response.completed", response: finalResponse }),
      );
      return;
    }
    if (mode === "json") {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify(completed));
      return;
    }
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.write(prefix);
    response.end(mode === "sse" ? terminal : "");
  });
  await new Promise((done, reject) =>
    server.once("error", reject).listen(0, "127.0.0.1", done),
  );
  const channel = {
    id: "ci-channel-proxy-evidence",
    name: "CI proxy completion evidence",
    providerType: "custom",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: secret,
    apps: { claude: true, codex: true, gemini: false },
    models: { claude: { model: "synthetic-claude" }, codex: { model } },
  };
  const snapshot = () => cdp.invoke("get_channel_status", { id: channel.id });
  const status = async () =>
    (await snapshot()).apps.find((item) => item.app === app);
  const child = `universal-codex-${channel.id}`;
  let port;
  const send = async (path, extra = {}, expectedStatus = 200) => {
    const response = await fetch(`http://127.0.0.1:${port}${path}`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer fake-client-placeholder",
      },
      body: JSON.stringify({
        model,
        input: "private-synthetic-input",
        store: false,
        stream: mode !== "json",
        ...extra,
      }),
      signal: AbortSignal.timeout(10_000),
    });
    assert.equal(response.status, expectedStatus);
    return response.text();
  };
  const screen = `${label.replaceAll(" ", "-")}-proxy-evidence`;
  try {
    await cdp.invoke("save_shared_channel", { provider: channel });
    await cdp.invoke("switch_provider", { app, id: child });
    await cdp.invoke("update_proxy_config_for_app", {
      config: {
        ...priorConfig,
        autoFailoverEnabled: false,
        sameProviderRetries: 0,
        rateLimitRetryEnabled: false,
      },
    });
    port = (await cdp.invoke("start_proxy_server")).port;
    const initial = await status();
    assert.equal(initial.takeover, false);
    assert.deepEqual(initial.evidence, { state: "unknown" });
    assert.equal(hits.length, 0);
    assert.match(await send("/v1/responses"), /output_text\.delta/);
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    check(
      `${label} proxy evidence stays unknown for a running proxy and a partial Responses stream`,
    );

    mode = "json";
    const before = Date.now();
    assert.deepEqual(JSON.parse(await send("/v1/responses")), completed);
    const jsonEvidence = (await status()).evidence;
    assert.equal(jsonEvidence.state, "completed");
    assert.equal(jsonEvidence.transport, "json");
    assert.ok(
      jsonEvidence.completedAt >= before &&
        jsonEvidence.completedAt <= Date.now(),
    );
    assert.deepEqual(Object.keys(jsonEvidence).sort(), [
      "completedAt",
      "state",
      "transport",
    ]);
    const fullStatus = await snapshot();
    assert.equal(
      fullStatus.apps.find((item) => item.app === "claude").evidence.state,
      "unknown",
    );
    assert.equal((await status()).generation.state, "unknown");
    assert.equal((await status()).streamGeneration.state, "unknown");
    assert.ok(
      hits.every(
        (hit) =>
          hit.path === "/v1/responses" &&
          hit.credentialMatches &&
          hit.modelMatches,
      ),
    );
    const serialized = JSON.stringify({
      fullStatus,
      diagnostics: await cdp.invoke("get_request_diagnostics"),
    });
    for (const value of [
      secret,
      completed.id,
      "private-synthetic-input",
      "fake-client-placeholder",
      "synthetic-private-text",
    ])
      assert.ok(!serialized.includes(value));
    check(
      `${label} matching native JSON completion exposes only time and transport for the serving channel`,
    );

    mode = "sse";
    assert.match(await send("/v1/responses"), /response\.completed/);
    const sseEvidence = (await status()).evidence;
    assert.equal(sseEvidence.transport, "sse");
    assert.ok(sseEvidence.completedAt >= jsonEvidence.completedAt);
    check(
      `${label} matching Responses SSE updates evidence at the completion frame`,
    );

    await cdp.evaluate("location.reload()");
    await until(
      () =>
        cdp.evaluate(`(() => {
      const back = [...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1);
      if (back) { back.click(); return false; }
      return !!document.querySelector('[data-testid=channel-workbench-open]');
    })()`),
      "return to the client list for proxy completion evidence",
    );
    await selectClient(cdp, until, "Claude Code");
    await until(
      () =>
        cdp.evaluate(`(() => {
      const button = document.querySelector('[data-testid=channel-workbench-open]');
      if (!button || button.disabled || !button.getClientRects().length) return false;
      button.click(); return true;
    })()`),
      "open channel workbench",
    );
    await until(
      () =>
        cdp.evaluate(`(() => {
      const button = document.querySelector(
        ${JSON.stringify(`[data-channel-id="${channel.id}"] [data-channel-open-client="codex"]`)}
      );
      if (!button || button.disabled || !button.getClientRects().length) return false;
      button.click(); return true;
    })()`),
      "open channel status for proxy completion evidence",
    );
    const row =
      '[data-channel-client="codex"] [data-testid="channel-proxy-evidence"]';
    const renderedTime = (iso) =>
      cdp.evaluate(`(() => {
      const row = document.querySelector(${JSON.stringify(row)});
      const time = row?.querySelector('time');
      if (time?.dateTime !== ${JSON.stringify(iso)} || !row.textContent.includes('Responses SSE')) return false;
      row.scrollIntoView({block:'center'});
      return row.textContent;
    })()`);
    const text = await until(
      () => renderedTime(new Date(sseEvidence.completedAt).toISOString()),
      "packaged evidence and terminal timestamp",
    );
    assert.match(text, /Completed via local proxy|经本地代理完成/);
    await cdp.screenshot(`${screen}-completed.png`);
    check(
      `${label} packaged channel status displays the proxy path and completion timestamp`,
    );

    await cdp.invoke("save_shared_channel", {
      provider: { ...channel, apiKey: "fake-rotated-evidence-key" },
    });
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    await cdp.invoke("save_shared_channel", { provider: channel });
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    await until(
      () =>
        cdp.evaluate(`(() => {
      const row = document.querySelector(${JSON.stringify(row)});
      if (!row || row.querySelector('time') || !/Unknown|未知/.test(row.textContent)) return false;
      row.scrollIntoView({block:'center'}); return true;
    })()`),
      "workbench automatically clears evidence after configuration change",
    );
    await cdp.screenshot(`${screen}-unknown.png`);
    assert.match(await send("/v1/responses/compact"), /response\.completed/);
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    check(
      `${label} saved rotation and restoration clear evidence and compact cannot replace it`,
    );

    await send("/v1/responses");
    assert.equal((await status()).evidence.state, "completed");
    await cdp.invoke("stop_proxy_server");
    port = undefined;
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    port = (await cdp.invoke("start_proxy_server")).port;
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    assert.equal(hits.length, 5);
    check(
      `${label} proxy restart retires the existing completion and status polling sends nothing`,
    );

    // A previous packaged check deliberately leaves encrypted-history repair
    // enabled. A native continuation uses the original upstream resource.
    if (priorRectifier.codexResponsesCompatibility) {
      changedRectifier = true;
      await cdp.invoke("set_rectifier_config", {
        config: { ...priorRectifier, codexResponsesCompatibility: false },
      });
    }
    assert.equal(
      (await cdp.invoke("get_rectifier_config")).codexResponsesCompatibility,
      false,
    );
    await cdp.invoke("update_proxy_config_for_app", {
      config: {
        ...priorConfig,
        autoFailoverEnabled: false,
        sameProviderRetries: 2,
        rateLimitRetryEnabled: false,
      },
    });
    const native = "/v1/responses";
    const toolRequest = { tools: [tool], tool_choice: "required", store: true };
    const readFrames = (text) =>
      text
        .trim()
        .split(/\r?\n\r?\n/)
        .map((record) => {
          const data = record
            .split(/\r?\n/)
            .find((line) => line.startsWith("data:"));
          assert.ok(data, "the native Responses frame has data");
          return JSON.parse(data.slice(5));
        });
    const latest = async () => {
      const data = await cdp.invoke("get_request_diagnostics");
      assert.equal(data.recent[0]?.appType, app);
      assert.equal(data.recent[0].attempts, 1);
      return cdp.invoke("get_request_diagnostic_detail", {
        id: data.recent[0].id,
      });
    };

    mode = "tool-partial";
    const partialTool = readFrames(await send(native, toolRequest));
    assert.ok(
      partialTool.some((event) => event.type === "response.output_item.done"),
    );
    assert.ok(
      !partialTool.some((event) => event.type === "response.completed"),
    );
    assert.equal(hits.length, 6);
    assert.ok(hits.at(-1).toolRequestMatches);
    const missingTerminal = await latest();
    assert.equal(missingTerminal.current.phase, "failed");
    assert.equal(missingTerminal.current.error.class, "incomplete");
    assert.equal(
      missingTerminal.current.recoveryStopReason,
      "responseCommitted",
    );
    assert.deepEqual((await status()).evidence, { state: "unknown" });
    check(
      `${label} a delivered tool call without a Responses terminal stays unknown and is never replayed`,
    );

    mode = "tool-call";
    const events = readFrames(await send(native, toolRequest));
    const argumentsDelta = events.find(
      (event) => event.type === "response.function_call_arguments.delta",
    );
    const done = events.find(
      (event) => event.type === "response.output_item.done",
    );
    const callTerminal = events.at(-1);
    const call = done?.item;
    assert.equal(hits.length, 7);
    assert.ok(hits.at(-1).toolRequestMatches);
    assert.equal(call?.type, "function_call");
    assert.equal(call?.name, tool.name);
    assert.ok(
      argumentsDelta?.item_id === call.id &&
        argumentsDelta.delta === call.arguments,
    );
    assert.ok(call.call_id === toolCall.call_id);
    assert.equal(callTerminal.type, "response.completed");
    assert.ok(callTerminal.response.id === toolResponse);
    assert.ok(callTerminal.response.output[0].call_id === call.call_id);
    const successfulCall = await latest();
    assert.equal(successfulCall.current.phase, "succeeded");
    check(
      `${label} native Responses delivers the synthetic function call and arguments with its first terminal`,
    );

    const toolResult = {
      previous_response_id: callTerminal.response.id,
      input: [
        {
          type: "function_call_output",
          call_id: call.call_id,
          output: JSON.parse(call.arguments).value.toUpperCase(),
        },
      ],
    };
    mode = "tool-result";
    const reportedAt = Date.now();
    const final = readFrames(await send(native, toolResult)).at(-1);
    assert.equal(hits.length, 8);
    assert.ok(hits.at(-1).toolOutputMatches);
    assert.equal(final.type, "response.completed");
    assert.ok(final.response.id === finalResponse.id);
    assert.equal(final.response.status, "completed");
    assert.ok(
      final.response.output[0].content[0].text ===
        finalResponse.output[0].content[0].text,
    );
    const successfulResult = await latest();
    assert.equal(successfulResult.current.phase, "succeeded");
    const completion = (await status()).evidence;
    assert.equal(completion.state, "completed");
    assert.equal(completion.transport, "sse");
    assert.ok(completion.completedAt >= reportedAt);
    check(
      `${label} stateful tool result reaches the same saved Codex channel once and returns a final Responses terminal`,
    );

    mode = "tool-rejected";
    await send(
      native,
      {
        previous_response_id: rejectedCursor,
        input: [{ ...toolResult.input[0], call_id: rejectedCall }],
      },
      503,
    );
    assert.equal(
      hits.length,
      9,
      "the stateful tool result must not be replayed",
    );
    assert.ok(hits.at(-1).toolOutputMatches);
    const rejectedResult = await latest();
    assert.equal(rejectedResult.current.phase, "failed");
    assert.equal(rejectedResult.current.recoveryStopReason, "statefulRequest");
    const finalStatus = await snapshot();
    assert.deepEqual(
      finalStatus.apps.find((item) => item.app === app).evidence,
      completion,
    );
    assert.ok(
      hits
        .slice(5)
        .every(
          (hit) =>
            hit.path === native && hit.modelMatches && hit.credentialMatches,
        ),
    );
    const evidenceExport = JSON.stringify({
      finalStatus,
      diagnostics: await cdp.invoke("get_request_diagnostics"),
      missingTerminal,
      successfulCall,
      successfulResult,
      rejectedResult,
    });
    for (const value of [
      secret,
      "fake-client-placeholder",
      "private-synthetic-input",
      toolValue,
      toolOutput,
      tool.name,
      toolResponse,
      toolCall.id,
      toolCall.call_id,
      rejectedCursor,
      rejectedCall,
      finalResponse.id,
      finalResponse.output[0].id,
      finalResponse.output[0].content[0].text,
      "synthetic-private-tool-error",
    ]) {
      assert.ok(
        !evidenceExport.includes(value),
        "tool evidence contains request data",
      );
    }
    check(
      `${label} rejected tool result is not replayed and tool content stays out of diagnostics`,
    );
  } finally {
    try {
      if (port) await cdp.invoke("stop_proxy_server");
      await cdp.invoke("switch_provider", { app, id: prior });
      await cdp.invoke("update_proxy_config_for_app", { config: priorConfig });
      if (await cdp.invoke("get_universal_provider", { id: channel.id }))
        await cdp.invoke("delete_universal_provider", { id: channel.id });
      await cdp.evaluate("location.reload()");
    } finally {
      try {
        if (changedRectifier)
          await cdp.invoke("set_rectifier_config", { config: priorRectifier });
      } finally {
        server.closeAllConnections();
        await new Promise((done) => server.close(done));
      }
    }
  }
}
