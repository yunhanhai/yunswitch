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
    });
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
  const send = async (path) => {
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
      }),
      signal: AbortSignal.timeout(10_000),
    });
    assert.equal(response.status, 200);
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
      const button = [...document.querySelectorAll('h3')].find(h => h.textContent === ${JSON.stringify(channel.name)})
        ?.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)');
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
  } finally {
    try {
      if (port) await cdp.invoke("stop_proxy_server");
      await cdp.invoke("switch_provider", { app, id: prior });
      await cdp.invoke("update_proxy_config_for_app", { config: priorConfig });
      if (await cdp.invoke("get_universal_provider", { id: channel.id }))
        await cdp.invoke("delete_universal_provider", { id: channel.id });
      await cdp.evaluate("location.reload()");
    } finally {
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
    }
  }
}
