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
    baseUrl: "http://127.0.0.1:18888/synthetic-path?token=synthetic-query",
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
  const card = `[data-channel-id="${channel.id}"]`;
  const edit = `${card} [data-testid=shared-channel-edit]`;
  const nameField = "[data-testid=shared-channel-name]";
  const keyField = "[data-testid=shared-channel-api-key]";
  const submit = "[data-testid=shared-channel-submit]";
  const review = "[data-testid=channel-change-preview]";
  const statusToggle = `${card} [data-testid=channel-workbench-toggle-status]`;
  const codexStatus = `${card} [data-channel-client="codex"]`;
  const claudeStatus = `${card} [data-channel-client="claude"]`;
  const undoButton = (row) => `${row} [data-testid=channel-sync-undo-open]`;
  const undoDialog = "[data-testid=channel-sync-undo-dialog]";
  const undoConfirm = "[data-testid=channel-sync-undo-confirm]";
  const undoError = `${undoDialog} [role=alert]`;
  const focused = (selector) =>
    cdp.evaluate(
      `document.activeElement?.matches(${JSON.stringify(selector)})`,
    );
  const focus = async (selector) => {
    await until(
      () =>
        cdp.evaluate(`(() => {
          const item = document.querySelector(${JSON.stringify(selector)});
          item?.focus();
          return !!item && document.activeElement === item;
        })()`),
      `focus workbench control ${selector}`,
    );
  };
  const press = async (key, windowsVirtualKeyCode, modifiers = 0) => {
    const event = { key, code: key, windowsVirtualKeyCode, modifiers };
    const text = key === "Enter" ? "\r" : "";
    await cdp.send("Input.dispatchKeyEvent", {
      ...event,
      type: text ? "keyDown" : "rawKeyDown",
      text,
      unmodifiedText: text,
    });
    await cdp.send("Input.dispatchKeyEvent", { ...event, type: "keyUp" });
  };
  const setInput = async (selector, value) => {
    await focus(selector);
    await cdp.evaluate(
      `document.querySelector(${JSON.stringify(selector)}).select()`,
    );
    await cdp.send("Input.insertText", { text: value });
    await until(
      () =>
        cdp.evaluate(
          `document.querySelector(${JSON.stringify(selector)})?.value === ${JSON.stringify(value)}`,
        ),
      "workbench draft input",
    );
  };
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

    await cdp.evaluate("location.reload()");
    await until(
      () =>
        cdp.evaluate(
          `(() => { const back = [...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1); if (back) { back.click(); return false; } return !!document.querySelector('[data-testid=channel-workbench-open]'); })()`,
        ),
      "return to client list",
    );
    await selectClient(cdp, until, "Claude Code");
    await focus('[data-testid="channel-workbench-open"]');
    await press("Enter", 13);
    await until(
      () => focused("header button:has(svg.lucide-arrow-left)"),
      "focus the workbench header",
    );
    await until(
      () => cdp.evaluate(`!!document.querySelector(${JSON.stringify(edit)})`),
      "workbench channel visible after navigation",
    );
    const search = "[role=search] input";
    await setInput(search, "no matching synthetic channel");
    await until(
      () => cdp.evaluate(`!document.querySelector(${JSON.stringify(edit)})`),
      "filter out the non-matching channel",
    );
    await press("Escape", 27);
    await focus(edit);
    assert.equal(
      await cdp.evaluate("document.querySelector('[role=search] input').value"),
      "",
    );
    check(`${label} packaged channel name search and Escape clearing`);

    const codexShortcut = `${card} [data-channel-open-client="codex"]`;
    assert.equal(
      await cdp.evaluate(
        `document.querySelector(${JSON.stringify(card)}).innerText.includes('127.0.0.1:18888') &&
          !/synthetic-path|synthetic-query/.test(document.querySelector(${JSON.stringify(card)}).innerText)`,
      ),
      true,
    );
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-workbench-client-entries.png`,
    );
    await focus(codexShortcut);
    await press("Enter", 13);
    await until(
      () => focused(`${codexStatus} h4`),
      "focus the requested Codex status",
    );
    assert.equal(
      await cdp.invoke("get_current_provider", { app: "codex" }),
      childId("codex"),
    );
    check(
      `${label} packaged channel shortcut reaches Codex by keyboard and hides URL path and query`,
    );

    await focus(edit);
    await press("Enter", 13);
    const editorTitle = '[role="dialog"][aria-modal=true] h2';
    await until(() => focused(editorTitle), "focus the named channel editor");
    await press("Tab", 9);
    assert.equal(await focused(nameField), true);
    await press("Tab", 9, 8);
    assert.equal(
      await focused('[role="dialog"] button:has(svg.lucide-arrow-left)'),
      true,
    );
    await press("Tab", 9, 8);
    assert.equal(await focused(submit), true);
    await press("Tab", 9);
    assert.equal(
      await focused('[role="dialog"] button:has(svg.lucide-arrow-left)'),
      true,
    );
    await setInput(nameField, "Unapplied runner draft");
    await press("Enter", 13);
    await until(
      () => focused(`${review} h3`),
      "Enter previews and focuses the review",
    );
    const renderedPreview = await cdp.evaluate(
      `document.querySelector(${JSON.stringify(review)}).innerText`,
    );
    assert.match(renderedPreview, /Claude Code/);
    assert.match(renderedPreview, /Codex/);
    assert.ok(!renderedPreview.includes(draft.apiKey));
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-workbench-keyboard-preview.png`,
    );
    await press("Escape", 27);
    await until(
      () => focused(edit),
      "Escape cancels and restores the edit trigger",
    );
    assert.equal(
      (await cdp.invoke("get_universal_provider", { id: channel.id })).name,
      channel.name,
    );
    check(
      `${label} packaged workbench keyboard focus, redacted preview and cancel without applying`,
    );

    await press("Enter", 13);
    await until(() => focused(editorTitle), "reopen the same saved channel");
    // The clean runner owns this synthetic file and its original contents.
    const claude = await readFile(claudePath);
    await rm(claudePath);
    await mkdir(claudePath);
    blocked = true;
    const nextKey = "fake-workbench-final-key";
    await setInput(keyField, nextKey);
    await press("Enter", 13);
    await until(() => focused(`${review} h3`), "review the key rotation");
    await focus(submit);
    await press("Enter", 13);
    const failure = '[role="dialog"] [role=status]';
    await until(
      () => focused(failure),
      "focus the partial synchronization feedback",
    );
    const partial = await cdp.evaluate(
      `document.querySelector(${JSON.stringify(failure)}).innerText`,
    );
    assert.match(partial, /Claude Code/);
    assert.doesNotMatch(partial, /Codex/);
    assert.equal(
      await cdp.evaluate(
        `!document.querySelector(${JSON.stringify(keyField)})`,
      ),
      true,
    );
    assert.equal(
      (await cdp.invoke("get_universal_provider", { id: channel.id })).apiKey,
      nextKey,
    );
    const applied = await status();
    assert.equal(
      applied.apps.find((item) => item.app === "codex").sync,
      "matched",
    );
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-workbench-partial.png`,
    );
    const external =
      (await readFile(codexPath, "utf8")) + "\n# synthetic external note\n";
    await writeFile(codexPath, external);
    await rmdir(claudePath);
    blocked = false;
    await writeFile(claudePath, claude);
    await focus(submit);
    await press("Enter", 13);
    await until(
      () => focused(statusToggle),
      "retry only the failed client and focus the status",
    );
    assert.equal(await readFile(codexPath, "utf8"), external);
    assert.ok((await status()).apps.every((app) => app.sync === "matched"));
    check(
      `${label} channel workbench reports a real partial write failure and retries only the failed client`,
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
    assert.ok(!rendered.includes(nextKey));
    check(
      `${label} packaged workbench exposes per-client status, unknown evidence and recovery actions`,
    );

    const beforeModels = {
      claude: await readFile(claudePath),
      codex: await readFile(codexPath, "utf8"),
    };
    assert.ok((await status()).apps.every((app) => app.syncUndo === undefined));
    const modelDraft = {
      ...draft,
      apiKey: nextKey,
      models: {
        claude: { model: "synthetic-claude-model-next" },
        codex: { model: "synthetic-codex-model-next", reasoningEffort: "low" },
      },
    };
    const modelReview = await preview(modelDraft);
    const modelResult = await apply(modelDraft, modelReview.token);
    assert.deepEqual(modelResult.failedApps, []);
    const appliedCodex = await readFile(codexPath, "utf8");
    const appliedClaude = await readFile(claudePath);
    await focus(undoButton(codexStatus));
    await press("Enter", 13);
    await until(
      () => focused(`${undoDialog} h2`),
      "focus Codex undo preview title",
    );
    await until(
      () =>
        cdp.evaluate(
          `!!document.querySelector(${JSON.stringify(undoConfirm)})`,
        ),
      "show the Codex model diff",
    );
    const undoText = await cdp.evaluate(
      `document.querySelector(${JSON.stringify(undoDialog)}).innerText`,
    );
    assert.match(undoText, /synthetic-codex-model-next/);
    assert.match(undoText, /synthetic-codex(\s|$)/);
    assert.ok(
      !undoText.includes(nextKey) && !undoText.includes(channel.baseUrl),
    );
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-undo-preview.png`,
    );
    await press("Escape", 27);
    await until(
      () => focused(undoButton(codexStatus)),
      "focus the undo trigger after cancelling",
    );
    assert.equal(await readFile(codexPath, "utf8"), appliedCodex);
    assert.deepEqual(await readFile(claudePath), appliedClaude);
    check(
      `${label} keyboard undo preview redacts connection details and Escape writes nothing`,
    );

    await press("Enter", 13);
    await focus(undoConfirm);
    await press("Enter", 13);
    const reapply = `${codexStatus} [data-testid=channel-sync-retry]`;
    await until(() => focused(reapply), "focus saved sync after Codex restore");
    assert.match(
      await readFile(codexPath, "utf8"),
      /^model = "synthetic-codex"$/m,
    );
    assert.notEqual(beforeModels.codex, appliedCodex);
    assert.deepEqual(await readFile(claudePath), appliedClaude);
    assert.notDeepEqual(beforeModels.claude, appliedClaude);
    assert.deepEqual(
      (await cdp.invoke("get_universal_provider", { id: channel.id })).models,
      modelDraft.models,
    );
    const restored = (await status()).apps.find((app) => app.app === "codex");
    assert.equal(restored.syncUndo.state, "restored");
    assert.equal(restored.sync, "drifted");
    assert.equal(restored.evidence.state, "unknown");
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-undo-restored.png`,
    );
    check(
      `${label} Codex undo restores the prior local model and preserves Claude and the saved channel`,
    );

    await focus(undoButton(claudeStatus));
    await press("Enter", 13);
    await focus(undoConfirm);
    const changedClaude = JSON.parse(appliedClaude);
    changedClaude.permissions = { defaultMode: "default" };
    const externalClaude = JSON.stringify(changedClaude, null, 2) + "\n";
    await writeFile(claudePath, externalClaude);
    await press("Enter", 13);
    await until(() => focused(undoError), "focus the external-edit error");
    assert.equal(await readFile(claudePath, "utf8"), externalClaude);
    const conflict = (await status()).apps.find((app) => app.app === "claude");
    assert.equal(conflict.syncUndo.state, "conflict");
    await cdp.screenshot(
      `${label.replaceAll(" ", "-")}-channel-undo-conflict.png`,
    );
    await press("Escape", 27);
    await until(
      () => focused(`${claudeStatus} [data-testid=channel-sync-retry]`),
      "focus client sync after undo is blocked",
    );
    check(
      `${label} Claude undo detects a concurrent external file edit and preserves it`,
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
