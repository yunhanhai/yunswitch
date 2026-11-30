// Runs only inside the fresh Windows runner guarded by windows-release-smoke.mjs.
// Local import/sync/ZIP/backup checks use the packaged Rust commands and disk.
// Online update/discovery responses are synthetic IPC fixtures, never downloads.
import assert from "node:assert/strict";
import { selectClient } from "./windows-client-navigation.mjs";
import { mkdir, readFile, writeFile, stat } from "node:fs/promises";
import { join } from "node:path";

export async function exerciseSkills(cdp, { check, until, label, powershell }) {
  assert.equal(process.platform, "win32");
  assert.equal(process.env.GITHUB_ACTIONS, "true");
  assert.equal(process.env.RUNNER_ENVIRONMENT, "github-hosted");
  assert.ok(process.env.USERPROFILE && process.env.RUNNER_TEMP);
  const suffix = label.replaceAll(" ", "-").toLowerCase();
  const directory = `ci-skills-${suffix}`;
  const otherDirectory = `${directory}-unselected`;
  const zipDirectory = `${directory}-zip`;
  const name = `CI local skill ${suffix}`;
  const otherName = `CI unselected skill ${suffix}`;
  const zipName = `CI ZIP skill ${suffix}`;
  const appPath = (app, dir) =>
    join(process.env.USERPROFILE, `.${app}`, "skills", dir);
  const managedPath = (dir) =>
    join(process.env.USERPROFILE, ".yunswitch", "skills", dir);
  const exists = (path) =>
    stat(path).then(
      () => true,
      () => false,
    );
  const manifest = (title, marker) =>
    `---\nname: ${title}\ndescription: Synthetic runner fixture only\n---\n\n${marker}\n`;
  const sourceContent = manifest(name, "SYNTHETIC-MANAGED-CONTENT");
  const oldClientContent = manifest(name, "SYNTHETIC-CLIENT-LOCAL-EDIT");
  const zipContent = manifest(zipName, "SYNTHETIC-ZIP-CONTENT");
  const skillFile = (path) => join(path, "SKILL.md");
  const installed = () => cdp.invoke("get_installed_skills");
  const selectedSkill = async () =>
    (await installed()).find((skill) => skill.directory === directory);
  const dialogSelector = '[role="dialog"][data-state="open"]';
  const click = async (selector) => {
    await until(
      () =>
        cdp.evaluate(`(() => {
        const item=document.querySelector(${JSON.stringify(selector)});
        if(!item || item.disabled) return false;
        item.scrollIntoView({block:'center'}); item.focus(); item.click(); return true;
      })()`),
      `click Skills control ${selector}`,
    );
  };
  const clickText = async (pattern, scope = "button") => {
    await until(
      () =>
        cdp.evaluate(`(() => {
        const candidates=${JSON.stringify(scope)}===${JSON.stringify(`${dialogSelector} button`)}
          ? [...document.querySelectorAll('${dialogSelector}')].at(-1)?.querySelectorAll('button')||[]
          : document.querySelectorAll(${JSON.stringify(scope)});
        const item=[...candidates]
          .find(element=>new RegExp(${JSON.stringify(pattern)}).test(element.textContent.trim()));
        if(!item || item.disabled)return false;
        item.scrollIntoView({block:'center'}); item.focus(); item.click(); return true;
      })()`),
      `click Skills text ${pattern}`,
    );
  };
  const input = async (selector, text) => {
    await click(selector);
    await cdp.evaluate(
      `document.querySelector(${JSON.stringify(selector)}).select()`,
    );
    await cdp.send("Input.insertText", { text });
    await until(
      () =>
        cdp.evaluate(
          `document.querySelector(${JSON.stringify(selector)})?.value === ${JSON.stringify(text)}`,
        ),
      "retain Skills search",
    );
  };
  const topDialogText = () =>
    cdp.evaluate(
      `document.querySelectorAll('${dialogSelector}').item(document.querySelectorAll('${dialogSelector}').length-1)?.innerText || ''`,
    );
  const expectDialog = async (pattern) => {
    await until(
      async () => new RegExp(pattern).test(await topDialogText()),
      pattern,
    );
  };
  const cancel = () => clickText("^(Cancel|取消)$", `${dialogSelector} button`);
  const noDialogs = () =>
    until(
      () => cdp.evaluate(`!document.querySelector('${dialogSelector}')`),
      "close Skills dialog",
    );
  const clickRow = async (selector) => {
    await until(
      () =>
        cdp.evaluate(`(() => {
        const text=[...document.querySelectorAll('[data-testid="skills-library"] span')]
          .find(item=>item.textContent.trim()===${JSON.stringify(name)});
        const button=text?.closest('div.group')?.querySelector(${JSON.stringify(selector)});
        if(!button || button.disabled)return false;
        button.scrollIntoView({block:'center'});button.focus();button.click();return true;
      })()`),
      `click ${name} ${selector}`,
    );
  };
  const chooseBackup = () =>
    until(
      () =>
        cdp.evaluate(`(() => {
    const name=[...document.querySelectorAll('${dialogSelector} .font-medium')].find(item=>item.textContent.trim()===${JSON.stringify(name)});
    const row=name?.closest('div.rounded-xl');
    const button=[...(row?.querySelectorAll('button')||[])].find(item=>/^(Restore|恢复)$/.test(item.textContent.trim()));
    if(!button||button.disabled)return false;button.click();return true;
  })()`),
      "choose backup to restore",
    );
  const showProviders = async () => {
    await until(
      () =>
        cdp.evaluate(`(() => {
        if(document.querySelector('button[title="Add New Provider"],button[title="添加供应商"]'))return true;
        [...document.querySelectorAll('button:has(svg.lucide-arrow-left)')].at(-1)?.click();return false;
      })()`),
      "return from Skills to providers",
    );
  };
  const psQuote = (value) => `'${value.replaceAll("'", "''")}'`;
  for (const dir of [directory, otherDirectory, zipDirectory]) {
    assert.equal(await exists(appPath("claude", dir)), false);
    assert.equal(await exists(appPath("codex", dir)), false);
    assert.equal(await exists(managedPath(dir)), false);
  }
  assert.equal(
    (await cdp.invoke("get_settings")).skillStorageLocation ?? "cc_switch",
    "cc_switch",
  );
  await mkdir(appPath("claude", directory), { recursive: true });
  await mkdir(appPath("claude", otherDirectory), { recursive: true });
  await writeFile(skillFile(appPath("claude", directory)), sourceContent);
  await writeFile(
    skillFile(appPath("claude", otherDirectory)),
    manifest(otherName, "SYNTHETIC-UNSELECTED"),
  );
  const zipRoot = join(process.env.RUNNER_TEMP, `yunswitch-${zipDirectory}`);
  const zipPath = `${zipRoot}.zip`;
  await mkdir(join(zipRoot, zipDirectory), { recursive: true });
  await writeFile(skillFile(join(zipRoot, zipDirectory)), zipContent);
  await powershell(
    `Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::CreateFromDirectory(${psQuote(zipRoot)}, ${psQuote(zipPath)})`,
  );

  await showProviders();
  await selectClient(cdp, until, "Claude Code");
  // Observe real writes and replace only remote-dependent/read-picker IPCs.
  await cdp.evaluate(`(() => {
    const original=window.fetch;
    const reply=(value,ok=true)=>new Response(JSON.stringify(value),{headers:{'Content-Type':'application/json','Tauri-Response':ok?'ok':'error'}});
    const probe={original,calls:{},updates:[],zipPath:${JSON.stringify(zipPath)}};
    window.__skillsProbe=probe;
    window.fetch=function(input,...rest){
      const url=new URL(typeof input==='string'?input:input.url);
      if(url.hostname==='ipc.localhost'){
        const command=url.pathname.slice(1);
        probe.calls[command]=(probe.calls[command]||0)+1;
        if(command==='open_zip_file_dialog')return Promise.resolve(reply(probe.zipPath));
        if(command==='check_skill_updates')return Promise.resolve(reply(probe.updates));
        if(command==='update_skill')return new Promise(resolve=>{probe.releaseUpdate=()=>resolve(reply('Synthetic update rejection; no files changed',false));});
        if(command==='discover_available_skills')return Promise.resolve(reply([]));
        if(command==='get_skill_repos')return Promise.resolve(reply([]));
        if(command==='search_skills_sh')return Promise.resolve(reply({skills:[],totalCount:0,query:''}));
      }
      return original.call(this,input,...rest);
    };
  })()`);
  const calls = (command) =>
    cdp.evaluate(`window.__skillsProbe.calls[${JSON.stringify(command)}]||0`);
  try {
    await click('button[title="Skills"]');
    await until(
      () =>
        cdp.evaluate(
          '!!document.querySelector("[data-testid=skills-library]")',
        ),
      "Skills library",
    );
    assert.equal(
      await cdp.evaluate(`!!document.querySelector('${dialogSelector}')`),
      false,
    );
    await click('[data-testid="skills-help"]');
    await expectDialog("Working with skills|如何管理技能");
    assert.match(await topDialogText(), /SKILL\.md/);
    assert.equal(await calls("import_skills_from_apps"), 0);
    await cdp.screenshot(`${suffix}-skills-help.png`);
    await clickText("^(Close|关闭)$", `${dialogSelector} button`);
    await noDialogs();
    check(`${label} Skills help opens on demand and closes without writes`);

    await click('[data-testid="skills-scan-local"]');
    await expectDialog("Scan local skills|扫描本地技能");
    const uncheckedNames = await cdp.evaluate(
      `[...document.querySelectorAll('${dialogSelector} input[type="checkbox"]')].filter(item=>item.checked && item.getAttribute('aria-label')!==${JSON.stringify(name)}).map(item=>item.getAttribute('aria-label'))`,
    );
    for (const uncheckedName of uncheckedNames) {
      await click(`input[type="checkbox"][aria-label="${uncheckedName}"]`);
      await until(
        () =>
          cdp.evaluate(
            `!document.querySelector(${JSON.stringify(`input[type="checkbox"][aria-label="${uncheckedName}"]`)})?.checked`,
          ),
        "deselect each unrelated synthetic skill",
      );
    }
    await input(
      `${dialogSelector} [role="search"] input`,
      appPath("claude", directory),
    );
    assert.equal(
      await cdp.evaluate(
        `!!document.querySelector('input[aria-label="${name}"]')`,
      ),
      true,
    );
    await input(`${dialogSelector} [role="search"] input`, name);
    assert.equal(
      await cdp.evaluate(
        `!!document.querySelector('input[aria-label="${otherName}"]')`,
      ),
      false,
    );
    await cdp.screenshot(`${suffix}-skills-local-search.png`);
    await clickText("^(Import Selected|导入已选)", `${dialogSelector} button`);
    await expectDialog("Confirm local import|确认导入本地技能");
    assert.equal(await calls("import_skills_from_apps"), 0);
    await cancel();
    assert.equal(await selectedSkill(), undefined);
    assert.equal(await exists(managedPath(directory)), false);
    await clickText("^(Import Selected|导入已选)", `${dialogSelector} button`);
    await clickText("^(Confirm import|确认导入)$", `${dialogSelector} button`);
    await noDialogs();
    await until(selectedSkill, "import real local skill");
    assert.equal(await calls("import_skills_from_apps"), 1);
    assert.equal(
      await readFile(skillFile(managedPath(directory)), "utf8"),
      sourceContent,
    );
    assert.equal(
      (await installed()).some((skill) => skill.directory === otherDirectory),
      false,
    );
    check(
      `${label} local Skills search and import require confirmation and preserve unselected files`,
    );

    await mkdir(appPath("codex", directory), { recursive: true });
    await writeFile(skillFile(appPath("codex", directory)), oldClientContent);
    await clickRow('button[aria-label="Codex"]');
    await expectDialog("Confirm skill sync|确认同步技能");
    assert.match(await topDialogText(), /Codex/);
    assert.match(await topDialogText(), /replaced|替换/);
    assert.equal(await calls("toggle_skill_app"), 0);
    await cdp.screenshot(`${suffix}-skills-replacement-confirmation.png`);
    await cancel();
    assert.equal(
      await readFile(skillFile(appPath("codex", directory)), "utf8"),
      oldClientContent,
    );
    assert.equal((await selectedSkill()).apps.codex, false);
    await clickRow('button[aria-label="Codex"]');
    await clickText("^(Confirm sync|确认同步)$", `${dialogSelector} button`);
    await noDialogs();
    await until(
      async () => (await selectedSkill()).apps.codex,
      "sync confirmed skill to Codex",
    );
    assert.equal(await calls("toggle_skill_app"), 1);
    assert.equal(
      await readFile(skillFile(appPath("codex", directory)), "utf8"),
      sourceContent,
    );
    assert.match(
      await readFile(skillFile(appPath("claude", otherDirectory)), "utf8"),
      /SYNTHETIC-UNSELECTED/,
    );
    check(
      `${label} cancelling Skill replacement preserves client edits and confirming replaces only the selected copy`,
    );

    const skill = await selectedSkill();
    await cdp.evaluate(
      `window.__skillsProbe.updates=${JSON.stringify([{ id: skill.id, name: skill.name, remoteHash: "synthetic-remote-hash" }])}`,
    );
    await clickText("^(Check Updates|检查更新)$");
    await clickRow('button[title="Update"],button[title="更新"]');
    await expectDialog("Skill files will be replaced|即将替换技能内容");
    assert.match(await topDialogText(), /Claude/);
    assert.match(await topDialogText(), /Codex/);
    await cancel();
    assert.equal(await calls("update_skill"), 0);
    assert.equal(
      await readFile(skillFile(managedPath(directory)), "utf8"),
      sourceContent,
    );
    await clickRow('button[title="Update"],button[title="更新"]');
    await clickText(
      "^(Confirm replacement|确认替换)$",
      `${dialogSelector} button`,
    );
    await until(
      () =>
        cdp.evaluate("typeof window.__skillsProbe.releaseUpdate==='function'"),
      "hold synthetic update",
    );
    await cdp.send("Input.dispatchKeyEvent", {
      type: "keyDown",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27,
    });
    await cdp.send("Input.dispatchKeyEvent", {
      type: "keyUp",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27,
    });
    assert.equal(
      await cdp.evaluate(
        `[...document.querySelectorAll('${dialogSelector} button')].every(button=>button.disabled)`,
      ),
      true,
    );
    assert.equal(await calls("update_skill"), 1);
    await cdp.evaluate("window.__skillsProbe.releaseUpdate()");
    await until(
      () =>
        cdp.evaluate(
          `[...document.querySelectorAll('${dialogSelector} button')].some(button=>!button.disabled)`,
        ),
      "allow retry after synthetic update rejection",
    );
    await cancel();
    assert.equal(
      await readFile(skillFile(managedPath(directory)), "utf8"),
      sourceContent,
    );
    check(
      `${label} synthetic update IPC requires replacement confirmation, blocks dismissal while pending and recovers from failure`,
    );

    await clickText("^(Install from ZIP|从 ZIP 安装)$");
    await expectDialog("Confirm ZIP installation|确认从 ZIP 安装");
    assert.match(await topDialogText(), new RegExp(zipDirectory));
    await cancel();
    assert.equal(await calls("install_skills_from_zip"), 0);
    assert.equal(await exists(managedPath(zipDirectory)), false);
    await clickText("^(Install from ZIP|从 ZIP 安装)$");
    await clickText(
      "^(Confirm installation|确认安装)$",
      `${dialogSelector} button`,
    );
    await noDialogs();
    await until(
      async () =>
        (await installed()).some((item) => item.directory === zipDirectory),
      "install real synthetic ZIP",
    );
    assert.equal(await calls("install_skills_from_zip"), 1);
    assert.equal(
      await readFile(skillFile(managedPath(zipDirectory)), "utf8"),
      zipContent,
    );
    assert.equal(
      await readFile(skillFile(appPath("claude", zipDirectory)), "utf8"),
      zipContent,
    );
    check(
      `${label} ZIP picker is synthetic and confirmed ZIP installation uses the real packaged backend`,
    );

    await clickRow('button[title="Uninstall"],button[title="卸载"]');
    await expectDialog("uninstall|卸载");
    await clickText("^(Confirm|确认)$", `${dialogSelector} button`);
    await noDialogs();
    await until(
      async () => !(await selectedSkill()),
      "uninstall creates a real backup",
    );
    const backup = (await cdp.invoke("get_skill_backups")).find(
      (item) => item.skill.id === skill.id,
    );
    assert.ok(backup);
    assert.equal(
      await readFile(join(backup.backupPath, "skill", "SKILL.md"), "utf8"),
      sourceContent,
    );
    await clickText("^(Restore Backup|从备份中恢复)$");
    await expectDialog("Restore From Backup|从备份中恢复");
    await chooseBackup();
    await expectDialog("Confirm skill restore|确认恢复技能");
    await cancel();
    assert.equal(await calls("restore_skill_backup"), 0);
    assert.equal(await selectedSkill(), undefined);
    await chooseBackup();
    await clickText("^(Confirm restore|确认恢复)$", `${dialogSelector} button`);
    await noDialogs();
    await until(selectedSkill, "restore backup through packaged backend");
    assert.equal(await calls("restore_skill_backup"), 1);
    assert.equal(
      await readFile(skillFile(managedPath(directory)), "utf8"),
      sourceContent,
    );
    assert.equal(
      await readFile(skillFile(appPath("claude", directory)), "utf8"),
      sourceContent,
    );
    assert.equal((await selectedSkill()).apps.codex, false);
    assert.equal(await exists(appPath("codex", directory)), false);
    await cdp.screenshot(`${suffix}-skills-restored.png`);
    check(
      `${label} real Skill backup restore requires confirmation and enables only the reviewed app`,
    );
    await showProviders();
  } finally {
    await cdp
      .evaluate(
        "if(window.__skillsProbe){window.fetch=window.__skillsProbe.original;delete window.__skillsProbe}",
      )
      .catch(() => {});
  }
}
