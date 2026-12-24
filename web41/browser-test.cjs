// From the workspace root, with Playwright and its browsers installed:
// NO_COLOR=true trunk serve web41/index.html --release --locked --port 8189
// node web41/browser-test.cjs [site URL]
const { chromium, firefox } = require("playwright");
const assert = require("node:assert/strict");
const url = process.argv[2] || "http://127.0.0.1:8189/";
async function test(type) {
  const browser = await type.launch();
  try {
    const page = await browser.newPage({
      viewport: { width: 940, height: 620 },
    });
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    page.on("console", (m) => {
      if (m.type() === "error") errors.push(m.text());
    });
    await page.addInitScript(() => {
      const draw = CanvasRenderingContext2D.prototype.putImageData;
      window.draws = 0;
      CanvasRenderingContext2D.prototype.putImageData = function (
        image,
        ...args
      ) {
        window.lastDraw = {
          width: image.width,
          height: image.height,
          ms: performance.now(),
        };
        if (!window.draws++) window.first = window.lastDraw;
        return draw.call(this, image, ...args);
      };
    });
    await page.goto(url);
    const canvas = page.locator("canvas");
    const state = () => canvas.getAttribute("data-state");
    const wait = (prefix) =>
      page.waitForFunction(
        (prefix) =>
          document.querySelector("canvas").dataset.state?.startsWith(prefix),
        prefix,
        { timeout: 4000 },
      );
    const frame = () =>
      page.evaluate(
        () =>
          new Promise((r) =>
            requestAnimationFrame(() => requestAnimationFrame(() => r())),
          ),
      );
    const count = () => page.evaluate(() => window.draws);
    const enter = async (cmd) => {
      await page.keyboard.type(cmd);
      await page.keyboard.press("Enter");
      await frame();
    };
    await wait("prompt");
    await frame();
    const first = await page.evaluate(() => window.first);
    assert.deepEqual([first.width, first.height], [720, 432]);
    const stats = () =>
      canvas.evaluate((c) => {
        const pixels = c
          .getContext("2d")
          .getImageData(0, 0, c.width, c.height).data;
        let red = 0,
          ink = 0;
        for (let i = 0; i < pixels.length; i += 4) {
          if (pixels[i + 3] !== 255) throw Error("unexpected alpha");
          if (pixels[i] === 255 && pixels[i + 1] === 92 && pixels[i + 2] === 47)
            red++;
          if (pixels[i] || pixels[i + 1] || pixels[i + 2]) ink++;
        }
        return { red, ink, width: c.width };
      });
    const start = await stats();
    assert(start.red > 0);
    assert(
      await page.locator("textarea").evaluate((input) =>
        ["F1", "F5", "F11"].every((key) =>
          input.dispatchEvent(
            new KeyboardEvent("keydown", {
              key,
              code: key,
              cancelable: true,
            }),
          ),
        ),
      ),
    );
    console.log(type.name(), browser.version(), first, start);
    const copy = () =>
      page.locator("textarea").evaluate((input) => {
        const data = new DataTransfer();
        const event = new Event("copy", { cancelable: true });
        Object.defineProperty(event, "clipboardData", { value: data });
        input.dispatchEvent(event);
        return data.getData("text/plain");
      });
    const box = await canvas.boundingBox();
    const title = { x: 4, y: box.height - 81 };
    const drag = async (from, to) => {
      await page.mouse.move(box.x + from.x, box.y + from.y);
      await page.mouse.down();
      await page.mouse.move(box.x + to.x, box.y + to.y, { steps: 4 });
      await page.mouse.up();
      await frame();
    };
    await page.mouse.move(box.x + title.x, box.y + title.y);
    await page.mouse.down();
    await frame();
    const beforeDrag = await count();
    await page.mouse.move(box.x + title.x + 1, box.y + title.y);
    await frame();
    assert.equal(await count(), beforeDrag);
    await page.mouse.move(box.x + 49, box.y + title.y);
    await frame();
    const afterDrag = await count();
    assert(afterDrag > beforeDrag);
    await page.mouse.up();
    await frame();
    assert.equal(await count(), afterDrag);
    assert.equal(await copy(), "term41");
    assert((await stats()).ink > start.ink);
    await canvas.click({ position: title });
    await frame();
    assert.equal(await copy(), "");
    assert.equal((await stats()).ink, start.ink);
    await canvas.dblclick({ position: title });
    assert.equal(await copy(), "term41");
    await canvas.click({
      position: { ...title, x: 126 },
      modifiers: ["Shift"],
    });
    assert.equal(await copy(), "term41    Local");
    await page.mouse.move(box.x + title.x, box.y + title.y);
    await page.mouse.down({ clickCount: 2 });
    await page.mouse.move(box.x + 100, box.y + title.y);
    await page.mouse.up({ clickCount: 2 });
    assert.equal(await copy(), "term41    Local");
    await canvas.click({ position: title, clickCount: 3 });
    assert.equal((await copy()).trim(), "term41    Local terminal demos");
    await canvas.click({ position: title });
    console.log(
      "drag highlighting, copy, clear, word and line selection passed",
    );
    await enter("help");
    assert((await stats()).ink > start.ink);
    for (const [command, result] of Object.entries({
      colors: "colors",
      graphics: "graphics",
      animation: "animation",
      unicode: "unicode",
      query: "DA1",
      selftest: "PASS",
      mouse: "mouse",
    })) {
      await enter(command);
      await wait(result);
      console.log(command, await state());
      if (command === "graphics") assert((await stats()).ink > 2000);
      if (command === "animation") {
        // The first two batches select red and blue. The final batch
        // starts playback driven by the renderer's own image deadlines.
        for (const channel of [0, 2, 0, 2]) {
          await page.waitForFunction(
            (channel) => {
              const ctx = document.querySelector("canvas").getContext("2d");
              return ctx.getImageData(30, 70, 1, 1).data[channel] === 255;
            },
            channel,
            { timeout: 4000 },
          );
        }
      }
      if (command === "mouse") {
        await canvas.click({ position: { x: 20, y: 40 } });
        await wait("\\u{1b}[<0;3;3m");
        await page.mouse.wheel(0, -100);
        await wait("\\u{1b}[<64;3;3M");
        await page.mouse.wheel(0, 100);
        await wait("\\u{1b}[<65;3;3M");
        const wheelReport = await state();
        const sideButtonsIgnored = await canvas.evaluate((c) => {
          const rect = c.getBoundingClientRect();
          return [3, 4].flatMap((button) =>
            ["pointerdown", "pointerup"].map((type) =>
              c.dispatchEvent(
                new PointerEvent(type, {
                  button,
                  buttons: type === "pointerdown" ? 1 << button : 0,
                  clientX: rect.left + 20,
                  clientY: rect.top + 40,
                  pointerType: "mouse",
                  bubbles: true,
                  cancelable: true,
                }),
              ),
            ),
          );
        });
        await frame();
        assert.deepEqual(sideButtonsIgnored, [true, true, true, true]);
        assert.equal(await state(), wheelReport);
        await page.keyboard.down("Shift");
        await drag({ x: 49, y: 9 }, { x: 4, y: 9 });
        await page.keyboard.up("Shift");
        assert.equal(await copy(), "Escape");
      }
      await page.keyboard.press("Escape");
      await wait("prompt");
    }
    await page.locator("textarea").evaluate((el) => {
      el.blur();
      el.focus();
      el.dispatchEvent(new CompositionEvent("compositionstart"));
      el.dispatchEvent(
        new InputEvent("input", { data: "x", isComposing: true }),
      );
      el.value = "\n";
      el.dispatchEvent(
        new InputEvent("input", { inputType: "insertLineBreak" }),
      );
      if (el.value !== "\n") throw Error("composition input was consumed");
      el.dispatchEvent(
        new CompositionEvent("compositionend", { data: "query" }),
      );
      el.dispatchEvent(
        new InputEvent("input", {
          inputType: "insertFromComposition",
          data: "query",
        }),
      );
    });
    await page.keyboard.press("Enter");
    await wait("DA1");
    await page.keyboard.press("Escape");
    await wait("prompt");
    await page.keyboard.press("ArrowUp");
    await page.keyboard.press("Enter");
    await wait("DA1");
    await page.keyboard.press("Escape");
    await enter("clear");
    const bitmap = () => canvas.evaluate((c) => c.toDataURL());
    await enter("help");
    const help = await bitmap();
    for (const backspace of ["physical", "beforeinput", "keyCode 229"]) {
      await enter("clear");
      await page.keyboard.insertText("helpx");
      if (backspace === "physical") {
        await page.keyboard.press("Backspace");
      } else {
        const handled = await page
          .locator("textarea")
          .evaluate((el, method) => {
            if (el.value !== "")
              throw Error("proxy was not cleared after typing");
            if (method === "keyCode 229") {
              const unhandled = el.dispatchEvent(
                new KeyboardEvent("keydown", {
                  key: "Backspace",
                  keyCode: 229,
                  cancelable: true,
                }),
              );
              if (!unhandled)
                throw Error("keyCode 229 should defer to beforeinput");
            }
            return !el.dispatchEvent(
              new InputEvent("beforeinput", {
                inputType: "deleteContentBackward",
                cancelable: true,
              }),
            );
          }, backspace);
        assert(handled);
      }
      await page.keyboard.press("Enter");
      await frame();
      assert.equal(await bitmap(), help, `${backspace} should delete just x`);
    }
    for (const inputType of ["insertLineBreak", "insertParagraph"]) {
      await enter("clear");
      const proxyCleared = await page
        .locator("textarea")
        .evaluate((el, inputType) => {
          for (const text of ["help", "\n"]) {
            el.value = text;
            el.dispatchEvent(
              new InputEvent("input", { inputType: "insertFromPaste" }),
            );
          }
          const unhandled = el.dispatchEvent(
            new KeyboardEvent("keydown", {
              key: "Enter",
              keyCode: 229,
              cancelable: true,
            }),
          );
          el.value = "\n";
          el.dispatchEvent(new InputEvent("input", { inputType }));
          el.dispatchEvent(new InputEvent("input", { inputType }));
          return unhandled && el.value === "";
        }, inputType);
      assert(proxyCleared);
      await frame();
      assert((await bitmap()) === help, `${inputType} should submit help once`);
    }
    await enter("clear");
    await page.keyboard.insertText("界".repeat(42));
    await page.keyboard.press("Control+u");
    await enter("query");
    await wait("DA1");
    await page.keyboard.press("Control+c");
    await wait("prompt");
    const controlKeyHandled = (key, code) =>
      page.locator("textarea").evaluate(
        (input, { key, code }) =>
          !input.dispatchEvent(
            new KeyboardEvent("keydown", {
              key,
              code,
              ctrlKey: true,
              cancelable: true,
            }),
          ),
        { key, code },
      );
    assert.equal(await controlKeyHandled("v", "KeyC"), false);
    await page.keyboard.insertText("junk");
    assert.equal(await controlKeyHandled("u", "KeyC"), true);
    await enter("query");
    await wait("DA1");
    const exitLabel = { x: 5, y: 9 };
    await canvas.dblclick({ position: exitLabel });
    assert.equal(await copy(), "Escape");
    assert.equal(await controlKeyHandled("c", "KeyU"), false);
    assert.equal(await controlKeyHandled("\u0441", "KeyC"), false);
    assert.equal(await copy(), "Escape");
    await canvas.click({ position: exitLabel });
    assert.equal(await controlKeyHandled("c", "KeyU"), true);
    await wait("prompt");
    // A collapsed panel cannot present until layout gives it space again.
    await page
      .locator("main")
      .evaluate((panel) => (panel.style.height = "0px"));
    await frame();
    const collapsed = await page.evaluate(() => window.draws);
    await enter("graphics");
    assert.equal(await page.evaluate(() => window.draws), collapsed);
    await page.locator("main").evaluate((panel) => (panel.style.height = ""));
    await wait("graphics");
    await page.keyboard.press("Escape");
    await wait("prompt");
    await page.setViewportSize({ width: 680, height: 440 });
    await frame();
    assert((await stats()).width < start.width);
    const small = await stats();
    await page.evaluate(() => {
      Object.defineProperty(window, "devicePixelRatio", {
        configurable: true,
        value: 2,
      });
      window.dispatchEvent(new Event("resize"));
    });
    await frame();
    assert.equal((await stats()).width, small.width * 2);
    await enter("query");
    await wait("DA1");
    await canvas.dblclick({ position: { x: 5, y: 9 } });
    assert.equal(await copy(), "Escape");
    await page.keyboard.press("Escape");
    await wait("prompt");
    await page.keyboard.type("anim");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await wait("animation");
    await page.evaluate(() => {
      Object.defineProperty(document, "hidden", {
        configurable: true,
        value: true,
      });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    const hidden = await count();
    await page.waitForTimeout(220);
    assert.equal(await count(), hidden);
    await page.evaluate(() => {
      delete document.hidden;
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await page.waitForFunction((n) => window.draws > n, hidden);
    await page.keyboard.press("Escape");
    await wait("prompt");
    await frame();
    const idle = await count();
    await page.waitForTimeout(1400);
    assert.equal(await count(), idle);
    const beforeRestore = await stats();
    const restoredSize = await canvas.evaluate((c) => {
      // Simulate the bitmap reset at context restoration without resizing.
      c.getContext("2d").clearRect(0, 0, c.width, c.height);
      c.dispatchEvent(new Event("contextrestored"));
      return [c.width, c.height];
    });
    await frame();
    assert.equal(await count(), idle + 1);
    assert.deepEqual(
      await page.evaluate(() => [
        window.lastDraw.width,
        window.lastDraw.height,
      ]),
      restoredSize,
    );
    assert.deepEqual(await stats(), beforeRestore);
    assert.equal(await page.locator("#error").textContent(), "");
    assert.deepEqual(errors, []);
    console.log(
      "composition, history, resize, visibility, cancellation, idle and context restoration passed",
    );
  } finally {
    await browser.close();
  }
}
(async () => {
  for (const type of [chromium, firefox]) await test(type);
})().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
