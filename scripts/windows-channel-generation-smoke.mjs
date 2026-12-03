// Called only from the guarded fresh Windows package acceptance entry point.
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { selectClient } from "./windows-client-navigation.mjs";

export async function exerciseChannelGeneration(cdp, { check, until, label }) {
  const requests = [];
  let mode = "success";
  const pending = new Set();
  const server = createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    requests.push({
      path: request.url,
      authorization: request.headers.authorization,
      body,
    });
    assert.equal(body.stream, false);
    assert.equal(body.tools, undefined);
    assert.equal(body.previous_response_id, undefined);
    assert.ok(
      JSON.stringify(body).includes("Reply with exactly YUNSWITCH_OK."),
    );
    if (mode === "wait") {
      pending.add(response);
      response.once("close", () => pending.delete(response));
      return;
    }
    if (mode === "redirect") {
      response.writeHead(307, {
        location: `http://127.0.0.1:${server.address().port}/unexpected`,
      });
      response.end();
      return;
    }
    if (mode === "rate") {
      response.writeHead(429, {
        "content-type": "application/json",
        "retry-after": "1",
      });
      response.end('{"error":{"message":"synthetic-private-upstream-error"}}');
      return;
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(
      JSON.stringify(
        request.url.includes("messages")
          ? {
              type: "message",
              role: "assistant",
              stop_reason: "end_turn",
              content: [
                { type: "text", text: "YUNSWITCH_OK synthetic-private-output" },
              ],
            }
          : {
              object: "response",
              status: "completed",
              output: [
                {
                  type: "message",
                  role: "assistant",
                  content: [
                    {
                      type: "output_text",
                      text: "YUNSWITCH_OK synthetic-private-output",
                    },
                  ],
                },
              ],
            },
      ),
    );
  });
  await new Promise((done, reject) =>
    server.once("error", reject).listen(0, "127.0.0.1", done),
  );
  const channel = {
    id: "ci-generation-verification",
    name: "CI explicit generation",
    providerType: "custom",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: "fake-explicit-generation-key",
    apps: { claude: true, codex: true, gemini: false },
    models: {
      claude: { model: "synthetic-claude-check" },
      codex: { model: "synthetic-codex-check" },
    },
  };
  const preview = (app) =>
    cdp.invoke("preview_channel_generation", { id: channel.id, appType: app });
  const run = (id) => cdp.invoke("run_channel_generation", { id });
  const status = () => cdp.invoke("get_channel_status", { id: channel.id });
  const click = (selector) =>
    until(
      () =>
        cdp.evaluate(
          `(() => { const b=document.querySelector(${JSON.stringify(selector)});if(!b||b.disabled||!b.getClientRects().length)return false;b.click();return true; })()`,
        ),
      `click ${selector}`,
    );
  try {
    await cdp.invoke("save_shared_channel", { provider: channel });
    const current = {
      claude: await cdp.invoke("get_current_provider", { app: "claude" }),
      codex: await cdp.invoke("get_current_provider", { app: "codex" }),
    };
    const prepared = await preview("codex");
    assert.equal(requests.length, 0);
    assert.equal(prepared.maxOutputTokens, 64);
    assert.equal(prepared.timeoutSeconds, 30);
    assert.ok(!JSON.stringify(prepared).includes(channel.apiKey));
    await cdp.invoke("cancel_channel_generation", { id: prepared.id });
    await assert.rejects(run(prepared.id));
    assert.equal(requests.length, 0);
    check(
      `${label} generation preview explains the bounded request without sending and cancellation consumes consent`,
    );

    for (const app of ["claude", "codex"]) {
      const plan = await preview(app);
      const result = await run(plan.id);
      assert.equal(result.outcome, "succeeded");
      await assert.rejects(run(plan.id));
    }
    assert.equal(requests.length, 2);
    assert.equal(requests[0].body.max_tokens, 64);
    assert.equal(requests[1].body.max_output_tokens, 64);
    assert.equal(requests[1].body.store, false);
    assert.ok(
      (await status()).apps.every(
        (app) =>
          app.generation.state === "current" &&
          app.generation.result.outcome === "succeeded",
      ),
    );
    assert.ok(
      !JSON.stringify(await status()).includes("synthetic-private-output"),
    );
    for (const app of ["claude", "codex"])
      assert.equal(
        await cdp.invoke("get_current_provider", { app }),
        current[app],
      );
    check(
      `${label} native Claude and Codex generation checks send once and retain only scoped redacted evidence`,
    );

    const stale = await preview("codex");
    const updated = { ...channel, apiKey: "fake-explicit-rotated-key" };
    await cdp.invoke("save_shared_channel", { provider: updated });
    await assert.rejects(run(stale.id));
    assert.equal(requests.length, 2);
    assert.ok(
      (await status()).apps.every((app) => app.generation.state === "stale"),
    );
    check(
      `${label} channel edits invalidate confirmation and prior success before any new send`,
    );

    for (const [next, expected] of [
      ["redirect", "redirect"],
      ["rate", "rateLimited"],
    ]) {
      mode = next;
      const before = requests.length;
      const p = await preview("codex");
      const result = await run(p.id);
      assert.equal(result.outcome, expected);
      assert.equal(requests.length, before + 1);
      assert.ok(
        !JSON.stringify(result).includes("synthetic-private-upstream-error"),
      );
    }
    mode = "wait";
    const p = await preview("codex");
    const before = requests.length;
    const waiting = run(p.id);
    await until(
      () => requests.length === before + 1,
      "upstream receives pending verification",
    );
    await cdp.invoke("cancel_channel_generation", { id: p.id });
    assert.equal((await waiting).outcome, "cancelled");
    assert.equal(requests.length, before + 1);
    check(
      `${label} generation redirects and rate limits never replay and cancellation stops the local wait`,
    );

    mode = "success";
    await cdp.evaluate("location.reload()");
    await until(
      () =>
        cdp.evaluate(
          `(() => {const back=[...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1);if(back){back.click();return false;}return !!document.querySelector('button[title="Add New Provider"],button[title="添加供应商"]');})()`,
        ),
      "return to providers",
    );
    await selectClient(cdp, until, "Claude Code");
    await click('[data-testid="channel-workbench-open"]');
    await until(
      () =>
        cdp.evaluate(
          `(() => {const h=[...document.querySelectorAll('h3')].find(e=>e.textContent==='CI explicit generation'&&e.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)'));const b=h?.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)');if(!b)return false;b.click();return true;})()`,
        ),
      "open explicit generation status",
    );
    const beforeUi = requests.length;
    await click(
      '[data-channel-client="codex"] [data-testid="channel-generation-checks"] > summary',
    );
    await click('[data-testid="generation-prepare-codex"]');
    await until(
      () =>
        cdp.evaluate(
          "!!document.querySelector('[data-testid=generation-send]')",
        ),
      "generation confirmation visible",
    );
    const text = await cdp.evaluate(
      "document.querySelector('[data-testid=generation-confirmation]').innerText",
    );
    assert.ok(text.includes("Reply with exactly YUNSWITCH_OK."));
    assert.ok(!text.includes(updated.apiKey));
    assert.equal(requests.length, beforeUi);
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-generation-confirmation.png`,
    );
    await click('[data-testid="generation-send"]');
    await until(
      async () =>
        requests.length === beforeUi + 1 &&
        (await status()).apps.find((a) => a.app === "codex").generation.result
          ?.outcome === "succeeded",
      "packaged UI confirmed one generation",
    );
    await until(
      () =>
        cdp.evaluate(
          "!document.querySelector('[data-testid=generation-confirmation]')",
        ),
      "confirmation closes after result",
    );
    await cdp.evaluate(
      "document.querySelector('[data-generation-app=codex]')?.scrollIntoView({block:'center'})",
    );
    await cdp.screenshot(`${label.replaceAll(" ", "-")}-generation-result.png`);
    check(
      `${label} packaged generation UI requires explicit consent and displays current scoped evidence`,
    );
  } finally {
    for (const response of pending) response.destroy();
    server.closeAllConnections();
    await new Promise((done) => server.close(done));
    await cdp.invoke("delete_universal_provider", { id: channel.id });
    await cdp.evaluate("location.reload()");
  }
}
