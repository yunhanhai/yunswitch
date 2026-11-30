// Exercise the actual responsive app switcher, including its overflow menu.
export async function selectClient(cdp, until, name) {
  await until(
    () =>
      cdp.evaluate(`(() => {
      const name = ${JSON.stringify(name)};
      const visible = element => element && !element.disabled && element.getClientRects().length;
      const direct = [...document.querySelectorAll('button[title]')].find(button => button.title === name);
      if (visible(direct)) { direct.click(); return true; }
      const menuItem = [...document.querySelectorAll('[data-radix-popper-content-wrapper] button')].find(button => button.querySelector('span.truncate')?.textContent.trim() === name);
      if (visible(menuItem)) { menuItem.click(); return true; }
      const more = [...document.querySelectorAll('button[title]')].find(button => /^(More apps|更多应用)$/.test(button.title));
      if (visible(more) && more.getAttribute('data-state') !== 'open') more.click();
      return false;
    })()`),
    `select client ${name} through visible tabs or More apps`,
  );
}
