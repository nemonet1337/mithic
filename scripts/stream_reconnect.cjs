// Isolated local test only. Pass the wasm-bindgen web output directory as argv[2].
const { chromium } = require("playwright");
(async () => {
  const browser = await chromium.launch({
    executablePath: "/usr/bin/chromium",
    headless: true,
  });
  try {
    const page = await browser.newPage();
    const host = "http://127.0.0.1:17303";
    await page.context().grantPermissions(["local-network-access"], { origin: host });
    const name = "recovered" + Date.now();
    const r = await page.request.post(host + "/api/v1/auth/register", {
      data: {
        handle: "usr" + Date.now(),
        password: require("crypto").randomUUID(),
      },
      timeout: 90000,
    });
    if (!r.ok()) throw Error("register " + r.status());
    const { accessToken } = await r.json();
    await page.addInitScript((token) => {
      localStorage.setItem("mithic.auth.token", JSON.stringify(token));
      window.WebSocket = class extends WebSocket {
        constructor(...args) {
          super(...args);
          window.currentSocket = this;
        }
      };
    }, accessToken);
    await page.route(host + "/global", (route) =>
      route.fulfill({
        contentType: "text/html",
        body: '<html><body><script type="module">import init from "/frontend.js";await init();</script></body></html>',
      }),
    );
    for (const file of ["frontend.js", "frontend_bg.wasm"])
      await page.route(host + "/" + file, (route) =>
        route.fulfill({ path: require("path").join(process.argv[2], file) }),
      );
    let count = 0;
    page.on("response", (r) => {
      if (r.url().includes("/timelines/global")) {
        count++;
        console.log("timeline", count, r.status());
      }
    });
    page.on("pageerror", (e) => console.log(e.message.substring(0, 80)));
    await page.goto(host + "/global");
    await page.waitForFunction(() => window.currentSocket?.readyState === 1);
    await page.waitForTimeout(400);
    await page.evaluate(() => window.currentSocket.close());
    const resp = await page.request.post(host + "/api/v1/notes", {
      headers: { Authorization: "Bearer " + accessToken },
      data: {
        text: name,
        visibility: "public",
        isNsfw: false,
        fileIds: [],
        pollChoices: [],
      },
    });
    if (!resp.ok()) throw Error("post " + resp.status());
    await page
      .getByText(name, { exact: true })
      .first()
      .waitFor({ timeout: 12000 });
    await page.waitForFunction(() => window.currentSocket?.readyState === 1);
    if (count < 2) throw Error("no resync");
    console.log(
      "recovered",
      await page
        .locator("body")
        .innerText()
        .then((x) => x.includes(name)),
    );
  } finally {
    await browser.close();
  }
})().catch((e) => {
  console.error(e.message.slice(0, 130));
  process.exitCode = 1;
});
