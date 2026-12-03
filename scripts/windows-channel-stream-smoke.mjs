// Synthetic loopback checks, called only by the guarded clean Windows runner.
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { selectClient } from "./windows-client-navigation.mjs";

export async function exerciseChannelStream(cdp, { check, until, label }) {
  let scenario = "success";
  let requests = 0;
  const pending = new Set();
  const frame = (value) =>
    `event: ${value.type}\r\ndata: ${JSON.stringify(value)}\r\n\r\n`;
  const prefix = [
    {
      type: "response.created",
      response: {
        id: "synthetic-stream",
        object: "response",
        status: "in_progress",
      },
    },
    {
      type: "response.output_item.added",
      output_index: 0,
      item: { id: "synthetic-item", type: "message", role: "assistant" },
    },
    {
      type: "response.output_text.delta",
      output_index: 0,
      content_index: 0,
      item_id: "synthetic-item",
      delta: "synthetic-private-流式",
    },
  ]
    .map(frame)
    .join("");
  const terminal = frame({
    type: "response.completed",
    response: {
      id: "synthetic-stream",
      object: "response",
      status: "completed",
      output: [
        {
          id: "synthetic-item",
          type: "message",
          role: "assistant",
          status: "completed",
          content: [{ type: "output_text", text: "synthetic-private-output" }],
        },
      ],
    },
  });
  const server = createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    requests++;
    assert.equal(body.stream, true);
    assert.equal(body.store, false);
    assert.equal(body.max_output_tokens, 64);
    assert.equal(body.tools, undefined);
    assert.equal(body.previous_response_id, undefined);
    assert.ok(
      JSON.stringify(body).includes("Reply with exactly YUNSWITCH_OK."),
    );
    if (scenario === "rate" || scenario === "redirect") {
      response.writeHead(scenario === "rate" ? 429 : 307, {
        "retry-after": "1",
        location: `http://127.0.0.1:${server.address().port}/unexpected`,
      });
      response.end("synthetic-private-error");
      return;
    }
    response.writeHead(200, {
      "content-type": "text/event-stream; charset=utf-8",
    });
    // Split CRLF and UTF-8 across writes to exercise the real package parser.
    const bytes = Buffer.from(prefix);
    for (let i = 0; i < bytes.length; i += 7)
      response.write(bytes.subarray(i, i + 7));
    if (scenario === "success") response.write(terminal);
    else if (scenario === "error") {
      response.end(
        frame({ type: "error", message: "synthetic-private-error" }),
      );
      return;
    } else if (scenario === "eof") {
      response.end();
      return;
    }
    pending.add(response);
    response.once("close", () => pending.delete(response));
  });
  await new Promise((done, reject) =>
    server.once("error", reject).listen(0, "127.0.0.1", done),
  );
  const channel = {
    id: "ci-stream-verification",
    name: "CI streaming verification",
    providerType: "custom",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: "fake-stream-key",
    apps: { claude: true, codex: true, gemini: false },
    models: {
      claude: { model: "synthetic-claude" },
      codex: { model: "synthetic-codex-stream" },
    },
  };
  const preview = () =>
    cdp.invoke("preview_channel_generation", {
      id: channel.id,
      appType: "codex",
      mode: "stream",
    });
  const run = (id) => cdp.invoke("run_channel_generation", { id });
  const status = async () =>
    (await cdp.invoke("get_channel_status", { id: channel.id })).apps.find(
      (app) => app.app === "codex",
    );
  const click = (selector) =>
    until(
      () =>
        cdp.evaluate(
          `(() => {const b=document.querySelector(${JSON.stringify(selector)});if(!b||b.disabled||!b.getClientRects().length)return false;b.click();return true;})()`,
        ),
      `click ${selector}`,
    );
  try {
    await cdp.invoke("save_shared_channel", { provider: channel });
    const plan = await preview();
    assert.equal(plan.mode, "stream");
    assert.equal(requests, 0);
    await cdp.invoke("cancel_channel_generation", { id: plan.id });
    await assert.rejects(run(plan.id));
    await assert.rejects(
      cdp.invoke("preview_channel_generation", {
        id: channel.id,
        appType: "claude",
        mode: "stream",
      }),
    );
    assert.equal(requests, 0);
    check(
      `${label} stream preparation is scoped consent with no send and cancellation consumes it`,
    );

    const success = await preview();
    const result = await run(success.id);
    assert.equal(result.outcome, "succeeded");
    assert.equal(result.mode, "stream");
    assert.ok(result.stream.firstTextMs >= 0);
    assert.equal(result.stream.terminal, "completed");
    await assert.rejects(run(success.id));
    assert.equal(requests, 1);
    assert.equal((await status()).generation.state, "unknown");
    assert.equal((await status()).streamGeneration.state, "current");
    assert.ok(!JSON.stringify(await status()).includes("synthetic-private"));
    check(
      `${label} fragmented Responses text and a correlated terminal complete once without waiting for EOF`,
    );

    const stale = await preview();
    await cdp.invoke("save_shared_channel", {
      provider: { ...channel, apiKey: "fake-rotated-stream-key" },
    });
    await assert.rejects(run(stale.id));
    assert.equal(requests, 1);
    assert.equal((await status()).streamGeneration.state, "stale");
    check(
      `${label} stream configuration changes invalidate consent and evidence independently of text checks`,
    );

    for (const [next, expected] of [
      ["eof", "unconfirmed"],
      ["error", "upstreamError"],
      ["rate", "rateLimited"],
      ["redirect", "redirect"],
    ]) {
      scenario = next;
      const before = requests;
      const p = await preview();
      const observed = await run(p.id);
      assert.equal(observed.outcome, expected);
      assert.equal(requests, before + 1);
      if (next === "eof" || next === "error")
        assert.ok(observed.stream.firstTextMs !== null);
      assert.ok(!JSON.stringify(observed).includes("synthetic-private"));
    }
    check(
      `${label} partial EOF and stream errors remain unconfirmed and rate limits or redirects never replay`,
    );

    scenario = "wait";
    await cdp.evaluate("location.reload()");
    await until(
      () =>
        cdp.evaluate(
          `(() => {const back=[...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1);if(back){back.click();return false;}return !!document.querySelector('[data-testid=channel-workbench-open]');})()`,
        ),
      "return to client page",
    );
    await selectClient(cdp, until, "Claude Code");
    await click('[data-testid="channel-workbench-open"]');
    await until(
      () =>
        cdp.evaluate(
          `(() => {const h=[...document.querySelectorAll('h3')].find(e=>e.textContent==='CI streaming verification'&&e.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)'));const b=h?.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)');if(!b)return false;b.click();return true;})()`,
        ),
      "open stream status",
    );
    const before = requests;
    await click(
      '[data-channel-client="codex"] [data-testid="channel-generation-checks"] > summary',
    );
    await click('[data-testid="generation-prepare-codex-stream"]');
    await until(
      () =>
        cdp.evaluate(
          "!!document.querySelector('[data-testid=generation-send]')",
        ),
      "stream consent visible",
    );
    assert.equal(requests, before);
    const consent = await cdp.evaluate(
      "document.querySelector('[role=dialog]').innerText",
    );
    assert.ok(consent.includes("Responses"));
    assert.ok(consent.includes("Reply with exactly YUNSWITCH_OK."));
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-stream-confirmation.png`,
    );
    await click('[data-testid="generation-send"]');
    await until(
      async () =>
        (await status()).streamGeneration.progress?.firstTextMs != null,
      "packaged stream first text",
    );
    await until(
      () =>
        cdp.evaluate(
          `document.querySelector('[role=dialog]')?.innerText.includes('completion is not confirmed yet')`,
        ),
      "UI first text awaits terminal",
    );
    await cdp.evaluate(
      `document.querySelector('[role=dialog] [role=status]:last-child')?.scrollIntoView({block:'nearest'})`,
    );
    await cdp.screenshot(`${label.replaceAll(" ", "-")}-stream-running.png`);
    await until(
      () =>
        cdp.evaluate(
          `(() => {const b=[...document.querySelectorAll('[role=dialog] button')].find(e=>e.textContent.trim()==='Cancel wait');if(!b||b.disabled)return false;b.click();return true;})()`,
        ),
      "cancel the actual visible stream wait",
    );
    await until(
      async () =>
        (await status()).streamGeneration.result?.outcome === "cancelled",
      "packaged stream cancellation",
    );
    assert.equal(requests, before + 1);
    const cancelled = (await status()).streamGeneration.result;
    assert.ok(cancelled.stream.firstTextMs !== null);
    assert.equal(cancelled.stream.terminal, null);
    check(
      `${label} actual stream UI waits for consent and cancellation preserves first text without replay`,
    );

    scenario = "success";
    await until(
      () => cdp.evaluate("!document.querySelector('[role=dialog]')"),
      "stream dialog closed",
    );
    await click('[data-testid="generation-prepare-codex-stream"]');
    await click('[data-testid="generation-send"]');
    await until(
      async () =>
        (await status()).streamGeneration.result?.outcome === "succeeded",
      "UI stream success",
    );
    await until(
      () => cdp.evaluate("!document.querySelector('[role=dialog]')"),
      "stream result visible",
    );
    await cdp.evaluate(
      "document.querySelector('[data-generation-app=codex-stream]')?.scrollIntoView({block:'center'})",
    );
    await cdp.screenshot(`${label.replaceAll(" ", "-")}-stream-result.png`);
    assert.equal(requests, before + 2);
    check(
      `${label} packaged stream result separates first text terminal and unknown client traffic`,
    );
  } finally {
    for (const response of pending) response.destroy();
    server.closeAllConnections();
    await new Promise((done) => server.close(done));
    await cdp.invoke("delete_universal_provider", { id: channel.id });
    await cdp.evaluate("location.reload()");
  }
}
