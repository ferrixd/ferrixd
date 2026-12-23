/** What `check-site.mjs` expects of the site: budgets, searches, behaviour. */

/** Per page, as transferred (gzip), without what is prefetched for later. */
export const BUDGET = { kilobytes: 250, shift: 0.02 };

/** Query → the page that has to be among its first three results. */
export const QUERIES = [
  ['install', 'guide/installation'],
  ['docker', 'guide/installation'],
  ['certificate', 'guide/tls'],
  ['acme', 'guide/tls'],
  ['backup', 'guide/persistence'],
  ['federation', 'guide/federation'],
  ['passkey', 'guide/accounts'],
  ['register channel', 'guide/channels'],
  ['prometheus', 'guide/monitoring'],
  ['plugin', 'guide/plugins'],
  ['draft/metadata-3', 'reference/commands'],
  ['max_clients_per_ip', 'reference/config'],
  ['METADATA', 'reference/commands'],
  ['CHATHISTORY', 'reference/chathistory'],
  ['TARGMAX', 'reference/modes'],
  ['irctest', 'reference/conformance'],
  ['push notifications', 'guide/web-push'],
  ['known limitations', 'guide/known-limitations'],
  ['upgrade', 'guide/updates'],
  ['kline', 'guide/operators'],
  ['instalation', 'guide/installation'], // a typing error
];

/** `[what, context options, async (tab) => …]`; a step throws if it fails. */
export const steps = ({ url, expect, playwright, engine, axe, tags }) => {
  const violations = (tab) =>
    tab.evaluate((source) => globalThis.axe ?? globalThis.eval(source), axe).then(() =>
      tab.evaluate((only) => globalThis.axe.run(document, { runOnly: only }).then((r) => r.violations.map((v) => `${v.id}: ${v.nodes[0].target}`)), tags),
    );
  const phone = (name) => {
    const { defaultBrowserType: _, isMobile, ...device } = playwright.devices[name];
    // (Firefox cannot emulate the mobile viewport.)
    return engine === 'firefox' ? device : { ...device, isMobile };
  };
  const open = async (tab, page) => {
    const response = await tab.goto(url(page), { waitUntil: 'networkidle' });
    return response.status();
  };

  return [
    ['search works with the keyboard alone', {}, async (tab) => {
      await open(tab, 'guide/configuration');
      await tab.keyboard.press('Control+k');
      await tab.locator('#localsearch-input').waitFor();
      expect((await violations(tab)).length === 0, `search box: ${await violations(tab)}`);
      await tab.keyboard.type('passkey');
      await tab.locator('.VPLocalSearchBox .result').first().waitFor();
      await tab.keyboard.press('Enter');
      await tab.waitForURL('**/guide/accounts*');
      await tab.keyboard.press('/');
      await tab.locator('#localsearch-input').waitFor();
      await tab.keyboard.press('Escape');
      await tab.locator('.VPLocalSearchBox').waitFor({ state: 'detached' });
    }],

    ['the theme follows the system and can be switched', { colorScheme: 'dark' }, async (tab) => {
      await open(tab, 'guide/tls');
      const dark = () => tab.evaluate(() => document.documentElement.classList.contains('dark'));
      expect(await dark(), 'dark system, light page');
      await tab.locator('.VPNavBarAppearance button').click();
      expect(!(await dark()), 'the switch does nothing');
      await tab.reload({ waitUntil: 'networkidle' });
      expect(!(await dark()), 'the choice is forgotten');
    }],

    ['a page says where it is and what follows', {}, async (tab) => {
      await open(tab, 'guide/federation');
      const crumbs = (await tab.locator('nav[aria-label=Breadcrumb]').innerText()).replace(/\s+/g, ' ');
      expect(/Home .*Run a server .*Federation/.test(crumbs), `breadcrumb: ${crumbs}`);
      expect((await tab.locator('.fx-page-head .fx-maturity').innerText()).includes('Stable'), 'no maturity label');
      expect((await tab.locator('.VPSidebar [aria-current=page]').innerText()) === 'Federation (S2S)', 'the sidebar does not mark the page');
      expect((await tab.locator('.pager-link').count()) === 2, 'no previous and next page');
      expect((await tab.locator('.VPDocAsideOutline a').count()) > 5, 'no table of contents');
      expect((await tab.locator('.edit-link-button').getAttribute('href')).endsWith('/edit/main/docs/guide/federation.md'), 'edit link');
      const issue = new URL(await tab.locator('.fx-report a').getAttribute('href'));
      expect(issue.searchParams.get('location').startsWith('docs/guide/federation.md'), 'issue link');
    }],

    ['a group of the sidebar opens and closes with the keyboard', {}, async (tab) => {
      await open(tab, 'guide/tls');
      const group = tab.getByRole('button', { name: 'Plugins', exact: true }).and(tab.locator('.VPSidebar button'));
      expect((await group.getAttribute('aria-expanded')) === 'false', 'open from the start');
      await group.focus();
      await tab.keyboard.press('Space');
      expect((await group.getAttribute('aria-expanded')) === 'true', 'Space does not open it');
      await tab.locator('.VPSidebar').getByRole('link', { name: 'Plugin ABI' }).click();
      await tab.waitForURL('**/reference/plugin-abi');
    }],

    ['tabs switch with the keyboard, and a block can be copied', {}, async (tab) => {
      await open(tab, 'guide/installation');
      const group = tab.locator('.vp-code-group').first();
      await group.locator('input').first().focus();
      await tab.keyboard.press('ArrowRight');
      await group.locator('.language-powershell').waitFor({ state: 'visible' });
      expect((await group.locator('.language-powershell button.copy').count()) === 1, 'no copy button');
    }],

    ['an address with a heading leads to that heading', {}, async (tab) => {
      await open(tab, 'reference/commands#metadata');
      await tab.waitForTimeout(300);
      const { top, bar } = await tab.evaluate(() => ({ top: document.getElementById('metadata').getBoundingClientRect().top, bar: document.querySelector('.VPNav').getBoundingClientRect().bottom }));
      expect(top >= bar && top < 400, `heading at ${top}, below a bar that ends at ${bar}`);
    }],

    ['an old address leads to the new page', {}, async (tab) => {
      await tab.goto(url('guide/'));
      await tab.waitForURL('**/guide/what-is-ferrixd');
    }],

    ['an unknown address gets a useful page', {}, async (tab) => {
      const status = await open(tab, 'guide/nothing-here');
      expect(status === 404, `status ${status}`);
      await tab.locator('main h1').waitFor();
      expect((await tab.locator('main nav a').count()) >= 4, 'no way on');
      const wrong = await violations(tab);
      expect(wrong.length === 0, String(wrong));
      await tab.keyboard.press('/');
      await tab.locator('#localsearch-input').waitFor();
    }],

    ['on paper there is the text only', {}, async (tab) => {
      await open(tab, 'guide/installation');
      await tab.emulateMedia({ media: 'print', colorScheme: 'dark' });
      for (const part of ['.VPNav', '.VPSidebar', '.VPDocFooter', '.VPDoc .aside']) expect(!(await tab.locator(part).first().isVisible()), `${part} is printed`);
      expect(await tab.locator('.vp-code-group').first().locator('.language-powershell').isVisible(), 'the second tab is not printed');
      const background = await tab.evaluate(() => getComputedStyle(document.body).backgroundColor);
      expect(background === 'rgb(255, 255, 255)', `prints on ${background}`);
    }],

    ['the session on the start page can be paused', { reducedMotion: 'no-preference' }, async (tab) => {
      await open(tab, '');
      const button = tab.locator('.fx-term button');
      await button.scrollIntoViewIfNeeded();
      await tab.locator('.fx-line').first().waitFor();
      await button.click();
      expect((await button.innerText()) === 'Continue', 'no pause');
      const lines = () => tab.locator('.fx-term-body').innerText();
      const before = await lines();
      await tab.waitForTimeout(700);
      expect((await lines()) === before, 'it goes on');
    }],

    ...['Pixel 7', 'iPhone 15'].map((name) => [`${name} (emulated): menu, table of contents, no sideways scrolling`, phone(name), async (tab) => {
      await open(tab, 'reference/config');
      await tab.getByRole('button', { name: 'Menu', exact: true }).click();
      const link = tab.locator('.VPSidebar').getByRole('link', { name: 'Metrics', exact: true });
      await link.waitFor();
      const wrong = await violations(tab);
      expect(wrong.length === 0, `menu: ${wrong}`);
      await link.click();
      await tab.waitForURL('**/reference/metrics');
      await tab.getByRole('button', { name: 'On this page' }).click();
      await tab.locator('.VPLocalNavOutlineDropdown .outline-link').nth(2).click();
      await tab.waitForURL('**/reference/metrics#*');
      await tab.locator('.VPNavBarHamburger').click();
      await tab.locator('.VPNavScreen').getByRole('link', { name: 'Get started' }).waitFor();
      const screen = await violations(tab);
      expect(screen.length === 0, `navigation: ${screen}`);
      const wide = await tab.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      expect(wide <= 0, `scrolls sideways by ${wide} px`);
    }]),
  ];
};
