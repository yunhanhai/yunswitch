// Called only by the guarded clean Windows runner acceptance entry point.
import assert from "node:assert/strict";
import { readFile, writeFile, mkdir, rm, rmdir } from "node:fs/promises";
import { join } from "node:path";
import { homedir } from "node:os";
import { selectClient } from "./windows-client-navigation.mjs";

export async function exerciseChannelWorkbench(cdp, { check, until, label }) {
  const apps = ["claude", "codex"];
  const original = Object.fromEntries(
    await Promise.all(
      apps.map(async (app) => [
        app,
        await cdp.invoke("get_current_provider", { app }),
      ]),
    ),
  );
  const channel = {
    id: "ci-workbench",
    name: "CI channel workbench",
    providerType: "custom",
    baseUrl: "http://127.0.0.1:18888",
    apiKey: "fake-workbench-key",
    apps: { claude: true, codex: true, gemini: false },
    models: {
      claude: { model: "synthetic-claude" },
      codex: { model: "synthetic-codex" },
    },
  };
  const childId = (app) => `universal-${app}-${channel.id}`;
  const status = () => cdp.invoke("get_channel_status", { id: channel.id });
  const preview = (provider) =>
    cdp.invoke("preview_channel_change", { provider });
  const apply = (provider, token) =>
    cdp.invoke("apply_channel_change", { provider, token });
  const claudePath = join(homedir(), ".claude", "settings.json");
  const codexPath = join(homedir(), ".codex", "config.toml");
  let blocked = false;
  const click = async (selector) =>
    until(
      () =>
        cdp.evaluate(
          `(() => { const b = document.querySelector(${JSON.stringify(selector)}); if (!b || b.disabled || !b.getClientRects().length) return false; b.click(); return true; })()`,
        ),
      `click ${selector}`,
    );
  try {
    const p = await preview(channel);
    assert.ok(!JSON.stringify(p).includes(channel.apiKey));
    assert.equal(
      await cdp.invoke("get_universal_provider", { id: channel.id }),
      null,
    );
    assert.deepEqual(
      p.apps.map((app) => app.action),
      ["create", "create"],
    );
    await apply(channel, p.token);
    for (const app of apps)
      assert.equal(
        await cdp.invoke("get_current_provider", { app }),
        original[app],
      );
    let snapshot = await status();
    assert.ok(snapshot.observedAt > 0);
    assert.ok(
      snapshot.apps.every(
        (app) =>
          app.saved &&
          app.sync === "notCurrent" &&
          app.evidence.state === "unknown",
      ),
    );
    check(
      `${label} channel workbench preview is redacted and read-only; apply saves without selecting clients`,
    );

    for (const app of apps)
      await cdp.invoke("switch_provider", { app, id: childId(app) });
    snapshot = await status();
    assert.ok(
      snapshot.apps.every((app) => app.current && app.sync === "matched"),
    );
    const draft = { ...channel, apiKey: "fake-workbench-rotated-key" };
    const stale = await preview(draft);
    const codex = (await cdp.invoke("get_providers", { app: "codex" }))[
      childId("codex")
    ];
    await cdp.invoke("update_provider", {
      app: "codex",
      provider: { ...codex, notes: "retained independent note" },
    });
    await assert.rejects(apply(draft, stale.token));
    assert.equal(
      (await cdp.invoke("get_universal_provider", { id: channel.id })).apiKey,
      channel.apiKey,
    );
    check(
      `${label} channel workbench detects current direct connections and rejects a stale preview without applying the draft`,
    );

    const fresh = await preview(draft);
    await apply(draft, fresh.token);
    assert.equal(
      (await cdp.invoke("get_providers", { app: "codex" }))[childId("codex")]
        .notes,
      "retained independent note",
    );
    assert.ok(
      (await status()).apps.every(
        (app) => app.sync === "matched" && app.evidence.state === "unknown",
      ),
    );
    check(
      `${label} channel workbench rotation preserves independent settings and keeps service evidence unknown`,
    );

    // Replace only this synthetic runner file with a directory to reproduce a
    // genuine target write failure, then restore it before cleanup.
    const claude = await readFile(claudePath);
    await rm(claudePath);
    await mkdir(claudePath);
    blocked = true;
    const failingDraft = { ...draft, apiKey: "fake-workbench-final-key" };
    const failingPreview = await preview(failingDraft);
    const result = await apply(failingDraft, failingPreview.token);
    assert.deepEqual(result.failedApps, ["claude"]);
    assert.deepEqual(result.syncedApps, ["codex"]);
    const external =
      (await readFile(codexPath, "utf8")) + "\n# synthetic external note\n";
    await writeFile(codexPath, external);
    await rmdir(claudePath);
    blocked = false;
    await writeFile(claudePath, claude);
    const retried = await cdp.invoke("retry_channel_client", {
      id: channel.id,
      appType: "claude",
    });
    assert.deepEqual(retried.failedApps, []);
    assert.equal(await readFile(codexPath, "utf8"), external);
    assert.ok((await status()).apps.every((app) => app.sync === "matched"));
    check(
      `${label} channel workbench reports a real partial write failure and retries only the failed client`,
    );

    await cdp.evaluate("location.reload()");
    await until(
      () =>
        cdp.evaluate(
          `(() => { const back = [...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1); if (back) { back.click(); return false; } return !!document.querySelector('[data-testid=channel-workbench-open]'); })()`,
        ),
      "return to client list",
    );
    await selectClient(cdp, until, "Claude Code");
    await click('[data-testid="channel-workbench-open"]');
    await until(
      () =>
        cdp.evaluate(
          "document.body.innerText.includes('CI channel workbench')",
        ),
      "workbench channel visible",
    );
    // The outgoing client list keeps its headings until the view transition
    // finishes. Wait for the actual channel container, not a matching heading.
    await until(
      () =>
        cdp.evaluate(
          `(() => { const heading = [...document.querySelectorAll('h3')].find(e => e.textContent === 'CI channel workbench' && e.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)')); const button = heading?.closest('div.rounded-xl')?.querySelector('button:has(svg.lucide-refresh-cw)'); if (!button) return false; button.click(); return true; })()`,
        ),
      "open the channel status after the view transition",
    );
    await until(
      () =>
        cdp.evaluate(
          "document.querySelectorAll('[data-channel-client]').length === 2",
        ),
      "both client status rows",
    );
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-workbench-status.png`,
    );
    const rendered = await cdp.evaluate(
      "document.querySelector('[data-testid=channel-workbench-status]').innerText",
    );
    assert.ok(/Unknown|未知/.test(rendered));
    assert.ok(!rendered.includes(failingDraft.apiKey));
    check(
      `${label} packaged workbench exposes per-client status, unknown evidence and recovery actions`,
    );
  } finally {
    if (blocked) await rmdir(claudePath);
    for (const app of apps)
      if (original[app])
        await cdp.invoke("switch_provider", { app, id: original[app] });
    if (await cdp.invoke("get_universal_provider", { id: channel.id }))
      await cdp.invoke("delete_universal_provider", { id: channel.id });
    await cdp.evaluate("location.reload()");
  }
}
