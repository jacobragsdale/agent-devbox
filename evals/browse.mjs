// One page opened as one person: reads {user, url, steps} on stdin, prints what the page says and shows as JSON.
// Everything the browser may reach is the lab, on 127.0.0.1:$PORT. Any other name fails at once, unasked.
import { chromium } from "/opt/perch/tools/node_modules/playwright-core/index.mjs";
let text = "";
for await (const chunk of process.stdin) text += chunk;
const ask = JSON.parse(text);
const lab = ["*.contoso-apps.test", "*.contoso-review.test", "perch.contoso.test"].map((n) => `MAP ${n} 127.0.0.1:${process.env.PORT}`);
const browser = await chromium.launch({ args: ["--disable-dev-shm-usage", "--disable-gpu", `--host-resolver-rules=${[...lab, "MAP * ~NOTFOUND"].join(",")}`] });
// Work signs people in with Windows. The lab's server takes a name instead.
const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1366, height: 900 }, extraHTTPHeaders: { "x-dev-user": ask.user } });
const page = await context.newPage();
const errors = [];
let busy = 0, last = Date.now();
page.on("request", () => { busy += 1; last = Date.now(); });
for (const e of ["requestfinished", "requestfailed"]) page.on(e, () => { busy -= 1; last = Date.now(); });
page.on("pageerror", (e) => errors.push(`page error: ${e.message}`));
page.on("console", (m) => { if (m.type() === "error") errors.push(`console: ${m.text()}`); });
page.on("response", (r) => { if (r.status() >= 400) errors.push(`HTTP ${r.status()} ${r.url()}`); });
const settle = async () => { const end = Date.now() + 12000; while (Date.now() < end && (busy > 0 || Date.now() - last < 600)) await page.waitForTimeout(80); };
const out = { status: 0 };
try {
  const answer = await page.goto(ask.url, { waitUntil: "load", timeout: 30000 });
  out.status = answer?.status() ?? 0;
  await settle();
  for (const s of ask.steps) {
    if (s.click) await page.locator(s.click).first().click({ timeout: 6000 });
    if (s.fill) await page.locator(s.fill).first().fill(s.text, { timeout: 6000 });
    if (s.select) await page.locator(s.select).first().selectOption(s.option, { timeout: 6000 });
    if (s.eval) out.eval = await page.evaluate(s.eval);
    await settle();
  }
} catch (e) { errors.push(`browser: ${e.message.split("\n")[0]}`); }
out.url = page.url(); out.title = await page.title().catch(() => "");
out.text = await page.locator("body").innerText().catch(() => "");
out.errors = errors.slice(0, 20);
out.png = (await page.screenshot({ fullPage: false }).catch(() => Buffer.alloc(0))).toString("base64");
await browser.close();
process.stdout.write(JSON.stringify(out));
