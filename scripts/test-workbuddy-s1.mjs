// Synthetic integration smoke: built React UI → isolated bridge → real Rust Core.
// Pass the Rust test executable and an existing directory for screenshots.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { mkdtemp, readFile, stat, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, extname, isAbsolute, join, resolve, sep } from "node:path";
import { once } from "node:events";
import { fileURLToPath } from "node:url";

const [binary, evidence, mode] = process.argv.slice(2);
assert(isAbsolute(binary) && isAbsolute(evidence), "absolute binary and evidence paths required");
const { chromium } = createRequire(import.meta.url)(process.env.TOKENMETER_PLAYWRIGHT_MODULE || "playwright");
const dist = resolve(dirname(fileURLToPath(import.meta.url)), "../dist");
const data = await mkdtemp(join(tmpdir(), "tokenmeter-s1-synthetic-"));
await writeFile(join(data, "synthetic-marker"), "synthetic-workbuddy-s1");
const pending = new Map();
let child, id = 0;
function startCore() {
  child = spawn(binary, ["--ignored", "--exact", "s1_synthetic_tests::browser_bridge", "--nocapture"], {
    env: { ...process.env, TOKENMETER_DATA_DIR: data, TOKENMETER_S1_TEST_DIR: data },
    stdio: ["pipe", "pipe", "inherit"],
  });
  createInterface({ input: child.stdout }).on("line", (line) => {
    const prefix = line.indexOf("S1IPC ");
    if (prefix === -1) return;
    const reply = JSON.parse(line.slice(prefix + 6));
    const complete = pending.get(reply.id);
    pending.delete(reply.id);
    if (complete) complete(reply);
  });
  child.on("exit", () => {
    for (const callback of pending.values()) callback({error: "Synthetic Core exited"});
    pending.clear();
  });
}
async function closeCore() {
  if (child?.exitCode === null) {
    child.stdin.end();
    await once(child, "exit");
  }
}
async function wire(command, args = {}) {
  const request = ++id;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(request);
      reject(new Error("Test IPC timed out for " + command));
    }, 12000);
    pending.set(request, (value) => {
      clearTimeout(timer);
      if ("error" in value) reject(new Error(value.error));
      else resolve(value.value);
    });
    child.stdin.write(JSON.stringify({ id: request, command, args }) + "\n");
  });
}
startCore();

const mime = {".js":"text/javascript",".html":"text/html",".css":"text/css",".woff2":"font/woff2"};
const server = createServer(async (req, res) => {
  try {
    if (req.method === "POST" && req.url === "/synthetic-ipc") {
      const parts = [];
      for await (const part of req) parts.push(part);
      const { command, args } = JSON.parse(Buffer.concat(parts).toString());
      res.setHeader("content-type", "application/json");
      try {
        res.end(JSON.stringify({ value: await wire(command, args) }));
      } catch (error) {
        res.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    const path = new URL(req.url, "http://127.0.0.1").pathname;
    const file = resolve(dist, "." + (path === "/" ? "/index.html" : path));
    assert(file.startsWith(dist + sep));
    res.setHeader("content-type", mime[extname(file)] || "application/octet-stream");
    res.end(await readFile(file));
  } catch {
    res.writeHead(404).end();
  }
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const origin = "http://127.0.0.1:" + server.address().port;
let browser;
try {
  browser = await chromium.launch({
    executablePath: process.env.TOKENMETER_HEADLESS_CHROMIUM || undefined,
    args: ["--disable-background-networking", "--no-first-run"],
  });
} catch (error) {
  await closeCore();
  server.close();
  throw error;
}
const context = await browser.newContext({viewport: {width: 380, height: 800}});
let denied = 0;
await context.route("**/*", (route) => {
  if (route.request().url().startsWith(origin + "/")) return route.continue();
  denied++;
  return route.abort();
});
await context.addInitScript(() => {
  const params = new URL(location.href).searchParams;
  const orbAccount = params.get("orbAccount");
  const callbacks = new Map();
  const listeners = new Map();
  let sequence = 0;
  const emit = (event) => {
    for (const [id, listener] of listeners) {
      if (listener.event === event) callbacks.get(listener.handler)?.({event, id, payload:null});
    }
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {unregisterListener: (_event, id) => listeners.delete(id)};
  window.__TAURI_INTERNALS__ = {
    metadata: {currentWindow: {label: orbAccount ? "floating-orb" : "popover"}},
    transformCallback: (callback) => {
      callbacks.set(++sequence, callback);
      return sequence;
    },
    invoke: async (command, args = {}) => {
      if (command === "plugin:event|listen") {
        listeners.set(++sequence, args);
        return sequence;
      }
      if (command === "plugin:event|unlisten" || command === "resize_panel" ||
          command === "plugin:updater|check" || command === "log_frontend_error") return null;
      if (command === "plugin:window|is_focused") return true;
      if (command === "sync_floating_orb_layout") return null;
      if (command === "debug_auto_panel") return false;
      const response = await fetch("/synthetic-ipc", {
        method: "POST", headers: {"content-type":"application/json"}, body: JSON.stringify({ command, args }),
      });
      const result = await response.json();
      if ("error" in result) throw result.error;
      if (command === "get_account_cards" && params.has("creditsFixture")) {
        const exact = params.get("creditsFixture");
        for (const card of result.value) {
          if (card.primary.unit !== "Credits") continue;
          if (exact === "unknown") delete card.primary.exact_decimal;
          else card.primary.exact_decimal = exact;
          for (const item of card.items) {
            if (item.unit !== "Credits" || item.kind !== "balance") continue;
            if (exact === "unknown") delete item.exact_decimal;
            else item.exact_decimal = exact;
          }
        }
      }
      if (orbAccount && command === "get_settings") {
        result.value.floating_orb.active_account_id = orbAccount;
        if (params.get("orbCollapsed") === "1") result.value.floating_orb.collapsed = true;
      }
      if (["browser_auth_finish", "remove_provider", "on_panel_open"].includes(command)) emit("snapshots-updated");
      return result.value;
    },
  };
});
const page = await context.newPage();
page.setDefaultTimeout(10000);
const runtimeErrors = [];
page.on("pageerror", (error) => runtimeErrors.push(error.message));
const visible = (locator) => locator.waitFor({state:"visible", timeout: 10000});
const button = (name) => page.getByRole("button", {name, exact: true});
const title = (name) => page.getByTitle(name, {exact:true});
const cards = () => wire("get_account_cards");
const waits = async (predicate) => {
  await page.waitForFunction(predicate, null, {timeout:10000});
};
const scenario = (account, fault) => wire("synthetic_scenario", {account, fault});
const select = async (region) => {
  await page.locator(".popover-foot button").click();
  await page.locator('.vendor-group[data-brand="workbuddy"] .vendor-trigger').click();
  await page.getByRole("button", {name: new RegExp("WorkBuddy " + region)}).click();
  await visible(button("浏览器授权登录"));
};
const signIn = async () => button("浏览器授权登录").click();
const box = (accountId) => page.locator('[data-account-id="' + accountId + '"]');
let passed = 0;
function pass(label) { console.log("PASS", ++passed, label); }

async function runDesktopCreditsChecks() {
  await page.goto(origin);
  await visible(page.getByText("还没有添加供应商", {exact:false}));
  await select("国内");
  await signIn();
  await visible(page.locator(".card-name").getByText("WorkBuddy 国内", {exact:true}));
  const [account] = await cards();
  const nickname = "用于验证三套主题下同时显示超长账户昵称、精确积分与状态的合成账户";
  const exact = "9007199254740993.123456789012345678";
  assert.equal(account.primary.exact_decimal, exact);
  await wire("set_account_nickname", {accountId: account.account_id, nickname});
  await scenario(1, 0);
  await select("国内");
  await signIn();
  await waits(() => document.querySelectorAll("[data-account-id]").length === 2);
  await wire("set_card_order", {cardOrder: [account.account_id]});

  const orb = await context.newPage();
  orb.on("pageerror", (error) => runtimeErrors.push(error.message));
  const orbUrl = origin + "/?orbAccount=" + encodeURIComponent(account.account_id);
  const renderedCredits = async (locator, shown, fixture) => {
    await visible(locator);
    const value = locator.locator(".floating-orb-value");
    if (shown === "—") {
      assert.equal(await value.textContent(), shown);
      return;
    }
    assert.equal(await value.locator(":scope > span").allTextContents().then((p) => p.join(" ")), shown);
    for (const attribute of ["title", "aria-label"]) {
      const text = await locator.getAttribute(attribute);
      assert(text.includes(shown));
      assert(!text.includes(fixture));
    }
    const violations = await value.evaluate(async (el) => {
      await document.fonts.ready;
      const wrapper = el.getBoundingClientRect();
      const planet = el.closest(".floating-orb-planet")?.getBoundingClientRect();
      const list = el.closest(".floating-orb-list")?.getBoundingClientRect();
      const marker = document.querySelector('[aria-label="合成 QA 测试数据，非真实余额"]')?.getBoundingClientRect();
      return [...el.children].flatMap(child => {
        const range = document.createRange();
        range.selectNodeContents(child);
        const font = parseFloat(getComputedStyle(child).fontSize);
        return [...range.getClientRects()].filter(line => font < 11 || line.width <= 0 || line.height <= 0
          || line.left < Math.max(wrapper.left, planet?.left ?? 0, list?.left ?? 0, 0) - 1
          || line.right > Math.min(wrapper.right, planet?.right ?? innerWidth, list?.right ?? innerWidth, innerWidth) + 1
          || line.top < 0 || line.bottom > Math.min(planet?.bottom ?? innerHeight, innerHeight)
          || (marker && line.top < marker.bottom && line.right > marker.left && line.left < marker.right))
          .map(line => [child.textContent, font, line.toJSON()]);
      });
    });
    assert.deepEqual(violations, [],
      `readable digits and unit must fit the orb without overlapping the QA marker: ${shown}`);
  };
  const cases = [
    ["0.49", "0"], ["0.5", "1"], ["999.5", "1000"],
    ["7362.65000052", "7363"], [exact, "9007199254740993"],
    ["999999999999999999999.5", "1000000000000000000000"], ["unknown", "—"],
  ];
  for (const theme of ["classic", "parchment", "cyberpunk"]) {
    for (const appearance of ["light", "dark"]) {
      await wire("synthetic_theme", {theme, appearance});
      for (const [fixture, rounded] of cases) {
        const shown = rounded === "—" ? rounded : rounded + " 积分";
        const query = new URLSearchParams({creditsFixture: fixture});
        const screenshot = fixture === "7362.65000052" || fixture === exact || fixture === cases[5][0];
        await page.goto(origin + "/?" + query);
        const card = box(account.account_id);
        await visible(card.getByText(nickname, {exact:true}));
        const main = card.locator(".balance-hero");
        assert.equal(await main.textContent(), shown);
        const details = await card.locator(".metric-row .wrow-pct").allTextContents();
        assert(details.length > 0 && details.every(amount => amount === shown));
        if (rounded !== "—") {
          const titles = await card.locator(".credit-amount").evaluateAll(els => els.map(el => el.title));
          assert(titles.length > 1 && titles.every(help => help === shown));
        }
        assert.equal(await card.locator(".exact-value").count(), 0);
        assert(await card.evaluate(async (el, selected) => {
          await document.fonts.ready;
          const doc = document.documentElement;
          return doc.dataset.theme === selected.theme && doc.dataset.appearance === selected.appearance
            && window.innerWidth === 380 && doc.scrollWidth === 380
            && [...el.querySelectorAll(".balance-hero,.wrow-top")]
              .every(row => row.scrollWidth <= row.clientWidth + 1);
        }, {theme, appearance}), `panel width ${theme}/${appearance}/${fixture}`);
        if (screenshot) await page.screenshot({path:join(evidence, `credits-panel-${theme}-${appearance}-${rounded}.png`)});
        pass(`380px panel ${theme}/${appearance}/${fixture}`);
        await orb.setViewportSize({width:156, height:306});
        await orb.goto(orbUrl + "&" + query);
        await renderedCredits(orb.locator(".floating-orb.large"), shown, fixture);
        await renderedCredits(orb.locator(".floating-orb-list .floating-orb.small"), shown, fixture);
        if (screenshot) await orb.screenshot({path:join(evidence, `credits-expanded-${theme}-${appearance}-${rounded}.png`)});
        pass(`expanded main and side orbs ${theme}/${appearance}/${fixture}`);
        const collapsedSize = {
          classic: {width:104, height:58}, parchment: {width:96, height:66},
          cyberpunk: {width:69, height:67},
        }[theme];
        await orb.setViewportSize(collapsedSize);
        await orb.goto(orbUrl + "&orbCollapsed=1&" + query);
        await renderedCredits(orb.locator(".floating-orb-stage.collapsed .floating-orb.small"), shown, fixture);
        if (screenshot) await orb.screenshot({path:join(evidence, `credits-collapsed-${theme}-${appearance}-${rounded}.png`)});
        pass(`collapsed orb ${theme}/${appearance}/${fixture}`);
      }
    }
  }
  assert.equal((await cards()).find(card => card.account_id === account.account_id).primary.exact_decimal, exact);
  await orb.close();
  assert.deepEqual(runtimeErrors, []);
  assert.equal(denied, 0);
}

async function runExistingChecks() {
  await page.goto(origin);
  await visible(page.getByText("还没有添加供应商", {exact:false}));
  assert.equal((await cards()).length, 0);
  pass("empty store and picker");

  await scenario(0, 1);
  await select("国内");
  await signIn();
  await visible(page.getByText("等待在浏览器完成授权…"));
  await button("取消授权").click();
  await visible(button("浏览器授权登录"));
  assert.equal((await cards()).length, 0);
  await scenario(0, 0);
  await signIn();
  await visible(page.locator(".card-name").getByText("WorkBuddy 国内", {exact:true}));
  const chinese = (await cards())[0].account_id;
  pass("cancel delayed authorization and retry same form");

  const value = box(chinese).locator(".balance-hero .credit-amount");
  await visible(value);
  assert.equal(await value.textContent(), "9007199254740993 积分");
  assert.equal(await value.getAttribute("title"), "9007199254740993 积分");
  assert.equal((await cards())[0].primary.exact_decimal, "9007199254740993.123456789012345678");
  pass("display rounds without changing the exact decimal");

  await title("编辑账号").click();
  await box(chinese).getByTitle("设置账号昵称").click();
  await page.getByRole("textbox", {name:"账号别名"}).fill("合成国内账户");
  await title("保存别名").click();
  await visible(box(chinese).getByText("合成国内账户", {exact:true}));
  await box(chinese).getByTitle("重新授权").click();
  await scenario(1, 0);
  await signIn();
  await visible(page.getByRole("alert").getByText("请选择此账户原来的地区、账号和团队"));
  assert.equal((await cards())[0].account_id, chinese);
  await scenario(0, 0);
  await button("重试浏览器授权").click();
  await visible(box(chinese).getByText("合成国内账户", {exact:true}));
  assert.equal((await cards())[0].account_id, chinese);
  pass("reauthorize original slot, reject different identity, preserve nickname");

  await select("国际");
  await signIn();
  await visible(page.getByText("最近到期积分", {exact:true}));
  assert.match(await page.locator(".metric-row").filter({hasText:"最近到期积分"}).textContent(), /到期/);
  assert.equal(await page.getByText("后重置").count(), 0);
  pass("regional account and resource expiry");

  await select("国内");
  await signIn();
  await visible(page.getByRole("alert").getByText("该账户已添加，请在账号管理中重新授权"));
  await button("返回").click();
  await button("返回").click();
  assert.equal((await cards()).length, 2);
  pass("same-site identity deduplication");

  await scenario(2, 0);
  await select("国际");
  await signIn();
  await visible(page.getByText("团队成员可用积分", {exact:true}));
  assert.equal((await cards()).length, 3);
  pass("team identity remains separate");

  await scenario(0, 2);
  await title("刷新").click();
  await visible(box(chinese).locator(".balance-hero").getByText("1 积分", {exact:true}));
  assert.equal(await wire("synthetic_refresh_count"), 3);
  await scenario(0, 3);
  await title("刷新").click();
  await visible(box(chinese).getByText("刷新失败 · 显示上次数据"));
  assert.equal((await cards()).find((card) => card.account_id === chinese).primary.exact_decimal, "1.000000000000000001");
  pass("401 refresh rotation and 429 last-known balance");

  await scenario(0, 0);
  await closeCore();
  startCore();
  await page.reload();
  await visible(box(chinese).getByText("合成国内账户", {exact:true}));
  assert.equal((await cards()).length, 3);
  const disk = await readFile(join(data, "credentials.json"), "utf8");
  assert(!disk.includes("synthetic-subject") && !disk.includes("synthetic-refresh"));
  for (const file of ["credentials.json", "credentials.key", "settings.json"]) {
    assert.equal((await stat(join(data, file))).mode & 0o777, 0o600);
  }
  pass("separate Rust process reloads encrypted credentials and nickname");

  await scenario(1, 0);
  await select("国内");
  await signIn();
  await waits(() => document.querySelectorAll("[data-account-id]").length === 4);
  const worst = (await cards()).find((card) => card.provider.id === "workbuddy_cn" && card.account_id !== chinese).account_id;
  const longAlias = "用于验证三套主题下同时显示超长账户昵称、精确积分与状态的合成账户";
  await wire("set_account_nickname", {accountId: worst, nickname: longAlias});
  await wire("set_card_order", {cardOrder: [worst]});
  let layouts = 0;
  for (const theme of ["classic", "parchment", "cyberpunk"]) {
    for (const appearance of ["light", "dark"]) {
      await wire("synthetic_theme", {theme, appearance});
      await page.reload();
      await visible(box(worst).getByText(longAlias, {exact:true}));
      const check = await page.evaluate(({ theme, appearance }) => {
        const layout = document.documentElement.dataset;
        const values = [...document.querySelectorAll(".balance-hero,.wrow-pct")];
        const rows = [...document.querySelectorAll(".metric-row .wrow-top")];
        return layout.theme === theme && layout.appearance === appearance
          && window.innerWidth === 380
          && values.length > 0 && values.every(el => el.scrollWidth <= el.clientWidth + 1)
          && rows.every(row => row.scrollWidth <= row.clientWidth + 1)
          && document.documentElement.scrollWidth <= window.innerWidth;
      }, {theme, appearance});
      assert(check, theme + "/" + appearance + " layout at 380px");
      const full = box(worst).locator(".balance-hero .credit-amount");
      await visible(full);
      assert(await full.evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
      await box(worst).evaluate((el) => { el.closest(".popover-scroll").scrollTop = 0; });
      await page.screenshot({path:join(evidence, "synthetic-" + theme + "-" + appearance + ".png")});
      layouts++;
    }
  }
  assert.equal(layouts, 6);
  pass("six themes at 380px with long alias and exact value");

  await title("编辑账号").click();
  await box(chinese).getByTitle("移除供应商").click();
  await button("确认删除").click();
  await box(chinese).waitFor({state:"detached"});
  await wire("on_panel_open");
  assert(!(await cards()).some((card) => card.account_id === chinese));
  const config = await wire("get_settings");
  assert(!Object.hasOwn(config.account_nicknames, chinese));
  pass("delete, remove settings references and refresh");
  const workBuddyChecks = passed;
  if (process.env.TOKENMETER_BAILIAN_QUOTA_FIXTURES === "1") {
    // Feed public-schema quota fixtures into the same Rust card assembly.
    // There is deliberately no fake Bailian sign-in or credential persistence.
    const china = "bailian_coding_plan_cn:synthetic-quota-fixture";
    const intl = "bailian_coding_plan_intl:synthetic-quota-fixture";
    const token = "bailian_token_plan_personal_cn:synthetic-quota-fixture";
    const addable = await wire("list_addable_providers");
    assert(!addable.some((provider) => provider.id.startsWith("bailian_") ||
      provider.id === "tencent_token_plan"));
    pass("Bailian and Tencent legacy subscription entries are closed");

    await wire("synthetic_bailian_quotas", {case: "measured"});
    await wire("set_card_order", {cardOrder: [china, token, intl]});
    await page.reload();
    await visible(box(china).getByText("账单月", {exact:true}));
    await visible(box(intl).getByText("账单月", {exact:true}));
    await visible(box(token).getByText("每周余量", {exact:true}));
    const tokenCard = (await cards()).find((card) => card.account_id === token);
    assert.equal(tokenCard.primary.value, 25);
    assert.deepEqual(tokenCard.items.map((row) => row.used_percent), [0, 75, 25]);
    const tokenLines = box(token).locator(".quota-row");
    assert.equal(await tokenLines.count(), 3);
    assert.equal(await tokenLines.first().locator(".wrow-pct").textContent(), "0%");
    const resets = await tokenLines.locator(".wrow-reset").allTextContents();
    assert.equal(new Set(resets).size, 3);
    assert(resets.every((reset) => reset.includes("重置")));
    pass("standard Coding Plan and Token Plan cards show zero and distinct resets");

    await wire("synthetic_bailian_quotas", {case: "unknown"});
    await page.reload();
    await visible(box(token).getByText("未提供额度余量", {exact:true}));
    assert.equal(await box(token).locator(".balance-hero").textContent(), "—");
    const resetOnly = box(token).locator(".quota-row");
    assert.equal(await resetOnly.count(), 1);
    assert.equal(await resetOnly.locator(".wrow-pct").textContent(), "—");
    assert((await resetOnly.locator(".wrow-reset").textContent()).includes("重置"));
    assert.equal(await resetOnly.locator(".bar i").count(), 0);
    const usedOnly = box(china).locator(".quota-row").filter({hasText:"每周"});
    const capOnly = box(china).locator(".quota-row").filter({hasText:"账单月"});
    assert.equal(await usedOnly.locator(".wrow-pct").textContent(), "60 / —");
    assert.equal(await capOnly.locator(".wrow-pct").textContent(), "— / 8T");
    assert((await capOnly.locator(".wrow-reset").textContent()).includes("重置"));
    await visible(box(china).getByText("5 小时余量", {exact:true}));
    await page.screenshot({path:join(evidence, "synthetic-bailian-partial.png")});
    pass("partial and reset-only standard rows keep known fields without inventing usage");

    await wire("synthetic_bailian_quotas", {case: "measured"});
    const alias = "用于验证中国站账单月用量和长账户标签的合成百炼套餐";
    await wire("set_account_nickname", {accountId: china, nickname:alias});
    for (const theme of ["classic", "parchment", "cyberpunk"]) {
      for (const appearance of ["light", "dark"]) {
        await wire("synthetic_theme", {theme, appearance});
        await page.reload();
        await visible(box(china).getByText(alias, {exact:true}));
        assert.equal(await page.locator("html").getAttribute("data-theme"), theme);
        assert.equal(await page.locator("html").getAttribute("data-appearance"), appearance);
        for (const card of [box(china), box(token), box(intl)]) {
          assert(await card.locator(".wrow-pct,.wrow-top,.balance-hero").evaluateAll(
            (els) => els.every((el) => el.scrollWidth <= el.clientWidth + 1)
          ), theme + "/" + appearance + " quota row layout");
        }
        const monthRow = box(china).locator(".quota-row").filter({hasText:"账单月"});
        await monthRow.scrollIntoViewIfNeeded();
        await page.screenshot({path:join(evidence, "synthetic-bailian-" + theme + "-" + appearance + ".png")});
        layouts++;
      }
    }
    pass("six Bailian layouts at 380px with multi-window quotas and large request counts");
  }
  const bailianChecks = passed - workBuddyChecks;
  if (process.env.TOKENMETER_S3A_QUOTA_FIXTURES === "1") {
    const api = "xai_api:synthetic-fixture";
    const muse = "muse_code:synthetic-fixture";
    const rejected = "xai_api:synthetic-permission";
    const expired = "xai_api:synthetic-expired";
    const addable = await wire("list_addable_providers");
    assert(!addable.some(({id}) => ["xai_api", "grok_subscription", "muse_code"].includes(id)));
    await wire("synthetic_s3a_cards");
    await wire("set_card_order", {cardOrder: [api, muse, rejected, expired]});
    await page.reload();
    const usd = box(api).locator(".balance-hero summary");
    await visible(usd);
    assert.equal(await usd.textContent(), "≈$92.23P");
    await usd.click();
    await visible(box(api).getByText("$92,233,720,368,547,758.08", {exact:true}));
    await usd.click();
    await visible(box(muse).getByText("上次观测", {exact:true}));
    assert((await box(muse).locator(".updated-at").textContent()).includes("1 小时前"));
    assert.equal(await box(muse).locator(".quota-row").count(), 2);
    await visible(box(muse).getByText("10081 分钟", {exact:true}));
    await visible(box(muse).getByText("125%", {exact:true}));
    assert.equal(await box(muse).locator(".balance-hero").textContent(), "0%");
    assert.equal(await box(muse).locator(".quota-row").filter({hasText:"125%"}).locator(".bar i")
      .evaluate((el) => el.style.width), "100%");
    await visible(box(rejected).getByText("凭证权限不足", {exact:true}));
    await visible(box(rejected).getByText("尚无观测", {exact:true}));
    await visible(box(expired).getByText("凭证已失效，请重新授权", {exact:true}));
    assert((await cards()).find((card) => card.account_id === api).primary.exact_decimal === "92233720368547758.08");
    pass("S3a exact USD, last-seen timestamp, and production entry gates");
    for (const theme of ["classic", "parchment", "cyberpunk"]) {
      for (const appearance of ["light", "dark"]) {
        await wire("synthetic_theme", {theme, appearance});
        await page.reload();
        await visible(box(api).locator(".balance-hero"));
        assert(await box(api).locator(".balance-hero").evaluate((el) =>
          el.scrollWidth <= el.clientWidth + 1), theme + "/" + appearance + " exact USD layout");
        for (const account of [muse, rejected, expired]) {
          assert(await box(account).locator(".wrow-top,.balance-meta,.card-foot").evaluateAll(
            (els) => els.every((el) => el.scrollWidth <= el.clientWidth + 1)), theme + "/" + appearance + " S3a error/quota layout");
        }
        await page.screenshot({path:join(evidence, "synthetic-s3a-" + theme + "-" + appearance + ".png")});
        layouts++;
      }
    }
    pass("S3a exact USD layouts across six variants at 380px");
  }
  const s3aChecks = passed - workBuddyChecks - bailianChecks;
  if (process.env.TOKENMETER_S3B_QUOTA_FIXTURES === "1") {
    const gravity = "antigravity:synthetic-tm-s3b";
    const kiro = "kiro_subscription:synthetic-tm-s3b";
    const partial = "kiro_subscription:synthetic-tm-s3b-partial";
    const secondary = "cursor_subscription:synthetic-tm-s3b-secondary";
    const known = ["antigravity", "kiro_subscription", "cursor_team", "cursor_subscription"];
    assert(!(await wire("list_addable_providers")).some(({id}) => known.includes(id)));
    await wire("synthetic_s3b_cards");
    await wire("set_card_order", {cardOrder: [gravity, kiro, partial, secondary]});
    await page.reload();
    await visible(box(kiro).locator(".balance-hero").getByText("9 积分", {exact:true}));
    await visible(box(kiro).getByText("独立试用池剩余", {exact:true}));
    assert.equal(await box(gravity).locator(".balance-hero").textContent(), "—");
    assert.equal(await box(gravity).locator(".quota-row").count(), 5);
    assert.equal(await box(gravity).locator(".quota-row .wrow-pct").allTextContents()
      .then(values => values.join(",")), "25%,—,75%,100%,—");
    await visible(box(gravity).locator(".wrow-label").filter({hasText:/Pro · 每周/}));
    await visible(box(gravity).locator(".wrow-label").filter({hasText:/Flash · 每周/}));
    assert.equal(await box(partial).getByText("3 积分", {exact:true}).count(), 2);
    await visible(box(secondary).locator(".status-dot.neutral"));
    assert.equal(await box(secondary).locator(".balance-hero").textContent(), "—");
    await visible(box(secondary).getByText("100%", {exact:true}));
    pass("S3b separate buckets, partial exact credits, unknown health, and closed entry gates");
    const orbPage = await context.newPage();
    await orbPage.setViewportSize({width:156,height:536});
    orbPage.on("pageerror", (error) => runtimeErrors.push(error.message));
    for (const theme of ["classic", "parchment", "cyberpunk"]) {
      for (const appearance of ["light", "dark"]) {
        await wire("synthetic_theme", {theme, appearance});
        await page.reload();
        await visible(box(gravity).locator(".balance-hero"));
        for (const account of [gravity, kiro, partial, secondary]) {
          assert(await box(account).locator(".wrow-top,.wrow-pct,.balance-hero").evaluateAll(
            (els) => els.every((el) => el.scrollWidth <= el.clientWidth + 1)
          ), theme + "/" + appearance + " S3b quota layout");
        }
        await page.screenshot({path:join(evidence, "synthetic-s3b-" + theme + "-" + appearance + ".png")});
        await orbPage.goto(origin + "/?orbAccount=" + encodeURIComponent(secondary));
        const unknownOrb = orbPage.locator(".floating-orb.large.neutral");
        await visible(unknownOrb);
        assert.equal(await unknownOrb.locator(".floating-orb-value").textContent(), "—");
        assert.equal(await unknownOrb.locator(".floating-orb-water").count(), 0);
        assert.equal(await orbPage.locator("html").getAttribute("data-appearance"), appearance);
        await orbPage.screenshot({path:join(evidence, "synthetic-s3b-orb-" + theme + "-" + appearance + ".png")});
        layouts++;
        layouts++;
      }
    }
    await orbPage.close();
    pass("S3b six standard-card layouts at 380px and neutral orb layouts at 156px");
  }
  const s3bChecks = passed - workBuddyChecks - bailianChecks - s3aChecks;
  if (process.env.TOKENMETER_S4_QUOTA_FIXTURES === "1") {
    const qoder = "qoder_organization:synthetic-tm-s4";
    const go = "opencode_go:synthetic-tm-s4";
    const cline = "cline_pass:synthetic-tm-s4";
    const ollama = "ollama_cloud:synthetic-tm-s4";
    const deniedOllama = "ollama_cloud:synthetic-tm-s4-denied";
    const legacyOllama = "ollama_cloud:synthetic-tm-s4-legacy";
    const extremeOllama = "ollama_cloud:synthetic-tm-s4-extreme";
    const copilot = "github_copilot_billing:synthetic-tm-s4";
    const scope = [qoder, go, cline, ollama, copilot];
    const hidden = scope.map((id) => id.split(":")[0]);
    assert(!(await wire("list_addable_providers")).some(({id}) => hidden.includes(id)));
    await wire("synthetic_s4_cards");
    const nickname = "同名 · 合成的较长昵称用于检查凭证查询范围与精确余额共同显示";
    const notice = "凭证查询范围 · 账号和共享池未核实";
    for (const id of [go, ollama, deniedOllama, extremeOllama]) {
      await wire("set_account_nickname", {accountId: id, nickname});
    }
    const allS4 = [...scope, deniedOllama, legacyOllama, extremeOllama];
    await wire("set_card_order", {cardOrder: allS4});
    await page.reload();
    for (const id of [go, ollama, deniedOllama]) {
      await visible(box(id).getByText(notice, {exact:true}));
      assert.equal(await box(id).locator(".account-label").textContent(), nickname);
    }
    await visible(box(deniedOllama).getByText("凭证权限不足", {exact:true}));
    await visible(box(ollama).locator(".status-dot.lv4"));
    await visible(box(legacyOllama).locator(".status-dot.neutral"));
    assert.equal(await box(cline).getByText(notice, {exact:true}).count(), 0);
    await visible(box(qoder).getByText(/合成的团队积分资源包/));
    await visible(box(qoder).locator(".status-dot.neutral"));
    await visible(box(go).locator(".balance-hero").getByText("0%", {exact:true}));
    assert.equal(await box(go).locator(".quota-row").count(), 3);
    assert.equal(await box(cline).locator(".quota-row .wrow-pct").allTextContents()
      .then((values) => values.join(",")), "0%,13%,—");
    await visible(box(ollama).getByText("另购剩余用量积分", {exact:true}));
    const amount = box(ollama).locator(".balance-hero summary");
    await visible(amount);
    assert.equal(await amount.textContent(), "≈$12.3456");
    await amount.click();
    await visible(box(ollama).getByText("$12.34567890123456789", {exact:true}));
    await amount.click();
    await visible(box(copilot).getByText("个人账单本月 AI 用量", {exact:true}));
    await visible(box(copilot).locator(".status-dot.neutral"));
    for (const id of [qoder, copilot]) assert.equal(await box(id).locator(".balance-hero").textContent(), "—");
    pass("S4 exact balances, independent report and quota rows, and closed entry gates");
    const orbPage = await context.newPage();
    orbPage.on("pageerror", (error) => runtimeErrors.push(error.message));
    await orbPage.setViewportSize({width:156,height:536});
    for (const theme of ["classic", "parchment", "cyberpunk"]) {
      for (const appearance of ["light", "dark"]) {
        await wire("synthetic_theme", {theme, appearance});
        await page.reload();
        await visible(box(copilot).locator(".balance-hero"));
        assert.equal(await page.locator("html").getAttribute("data-theme"), theme);
        assert.equal(await page.locator("html").getAttribute("data-appearance"), appearance);
        for (const id of allS4) {
          assert(await box(id).locator(".wrow-top,.wrow-pct,.balance-hero,.card-query-scope").evaluateAll(
            (els) => els.every((el) => el.scrollWidth <= el.clientWidth + 1)
          ), theme + "/" + appearance + " S4 standard-card layout " + id);
        }
        await box(ollama).scrollIntoViewIfNeeded();
        await page.screenshot({path:join(evidence, `synthetic-s4-panel-${theme}-${appearance}.png`)});
        await orbPage.goto(origin + "/?orbAccount=" + encodeURIComponent(ollama));
        const sizedOrb = orbPage.locator(".floating-orb.large.lv4");
        const orb = sizedOrb.locator(".floating-orb-value");
        await visible(orb);
        assert.equal(await orb.textContent(), "≈$12.34");
        assert((await sizedOrb.getAttribute("title")).includes(notice));
        assert((await sizedOrb.getAttribute("aria-label")).includes(notice));
        assert(await orb.evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
        await orbPage.screenshot({path:join(evidence, `synthetic-s4-orb-${theme}-${appearance}.png`)});
        await orbPage.goto(origin + "/?orbAccount=" + encodeURIComponent(legacyOllama));
        const legacyOrb = orbPage.locator(".floating-orb.large.neutral");
        await visible(legacyOrb);
        assert.equal(await legacyOrb.locator(".floating-orb-water").count(), 0);
        assert.equal(await legacyOrb.locator(".floating-orb-value").textContent(), "0%");
        assert((await legacyOrb.getAttribute("aria-label")).includes(notice));
        await orbPage.screenshot({path:join(evidence, `synthetic-s4-orb-legacy-${theme}-${appearance}.png`)});
        const extremeValue = "$999,999,999,999,999,999,999.999999999999999999";
        const extremeSummary = box(extremeOllama).locator(".balance-hero summary");
        await extremeSummary.click();
        const fullAmount = box(extremeOllama).getByText(extremeValue, {exact:true});
        await visible(fullAmount);
        await visible(box(extremeOllama).getByText(notice, {exact:true}));
        assert(await fullAmount.evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
        await page.screenshot({path:join(evidence, `synthetic-s4-extreme-${theme}-${appearance}.png`)});
        const extremeSide = orbPage.locator(".floating-orb.small").filter({
          has: orbPage.getByText("≈$999E", {exact:true}),
        });
        await visible(extremeSide);
        assert((await extremeSide.getAttribute("title")).includes(extremeValue));
        assert((await extremeSide.getAttribute("aria-label")).includes(notice));
        assert(await extremeSide.locator(".floating-orb-value").evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
        await orbPage.goto(origin + "/?orbAccount=" + encodeURIComponent(extremeOllama) + "&orbCollapsed=1");
        const small = orbPage.locator(".floating-orb-stage.collapsed .floating-orb.small");
        await visible(small);
        assert((await small.getAttribute("aria-label")).includes(notice));
        assert((await small.getAttribute("title")).includes(extremeValue));
        assert(await small.locator(".floating-orb-value").evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
        await orbPage.screenshot({path:join(evidence, `synthetic-s4-orb-collapsed-${theme}-${appearance}.png`)});
        layouts += 5;
      }
    }
    await orbPage.close();
    pass("S4 six appearances: scoped 380px cards, health parity, exact amounts and expanded/collapsed orbs");
  }
  assert.deepEqual(runtimeErrors, []);
  assert.equal(denied, 0);
  console.log("SYNTHETIC_GUI_PASS count=" + passed + " layout=" + layouts + " external_requests=" + denied
    + " workbuddy_checks=" + workBuddyChecks + " bailian_checks=" + bailianChecks + " s3a_checks=" + s3aChecks
    + " s3b_checks=" + s3bChecks + " s4_checks=" + (passed - workBuddyChecks - bailianChecks - s3aChecks - s3bChecks));
}

try {
  if (mode === "--desktop-d01" || mode === "--desktop-credits") {
    await runDesktopCreditsChecks();
    console.log("CREDITS_BROWSER_PASS count=" + passed + " external_requests=" + denied);
  } else {
    await runExistingChecks();
  }
} catch (error) {
  console.error(error);
  await page.screenshot({path:join(evidence, "synthetic-failure.png")}).catch(() => {});
  throw error;
} finally {
  await browser.close();
  await closeCore();
  server.close();
  console.log("SYNTHETIC_DATA_DIR " + data);
}
