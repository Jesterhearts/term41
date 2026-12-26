const error = document.querySelector("#error");
function fail(e) {
  error.textContent = String(e?.reason ?? e?.message ?? e);
}
window.addEventListener("error", fail);
window.addEventListener("unhandledrejection", fail);
window.addEventListener(
  "TrunkApplicationStarted",
  () => mount(window.wasmBindings),
  { once: true },
);
function mount({ BrowserTerminal }) {
  const canvas = document.querySelector("canvas"),
    input = document.querySelector("textarea"),
    panel = document.querySelector("main");
  const app = new BrowserTerminal(canvas, devicePixelRatio),
    controller = new AbortController();
  let timer,
    raf,
    epoch = 0,
    composing = false,
    pendingResize = false;
  function listen(el, type, fn) {
    el.addEventListener(type, fn, { signal: controller.signal });
  }
  function cancel() {
    epoch++;
    clearTimeout(timer);
    cancelAnimationFrame(raf);
    raf = 0;
  }
  function request() {
    clearTimeout(timer);
    if (!raf && !document.hidden) raf = requestAnimationFrame(render);
  }
  function render() {
    raf = 0;
    if (!panel.clientWidth || !panel.clientHeight || document.hidden) return;
    const scale = devicePixelRatio;
    if (pendingResize) {
      app.resize(panel.clientWidth * scale, panel.clientHeight * scale, scale);
      pendingResize = false;
    }
    const delay = app.draw();
    canvas.style.width = `${canvas.width / scale}px`;
    canvas.style.height = `${canvas.height / scale}px`;
    canvas.dataset.state = app.state();
    if (delay >= 0) {
      const current = epoch;
      timer = setTimeout(() => {
        if (current === epoch) request();
      }, Math.ceil(delay));
    }
  }
  function resize() {
    pendingResize = true;
    request();
  }
  function watchScale() {
    matchMedia(`(resolution: ${devicePixelRatio}dppx)`).addEventListener(
      "change",
      () => {
        watchScale();
        resize();
      },
      { once: true, signal: controller.signal },
    );
  }
  watchScale();
  const observer = new ResizeObserver(resize);
  observer.observe(panel);
  listen(window, "resize", resize);
  listen(canvas, "contextrestored", () => {
    app.context_restored();
    request();
  });
  listen(document, "visibilitychange", () => {
    cancel();
    app.hidden(document.hidden);
    request();
  });
  listen(canvas, "focus", () => input.focus({ preventScroll: true }));
  listen(input, "focus", () => {
    app.focus(true);
    request();
  });
  listen(input, "blur", () => {
    composing = false;
    app.focus(false);
    request();
  });
  listen(input, "compositionstart", () => (composing = true));
  listen(input, "copy", (e) => {
    const text = app.selected_text();
    if (!text || !e.clipboardData) return;
    e.clipboardData.setData("text/plain", text);
    e.preventDefault();
  });
  listen(input, "compositionend", (e) => {
    composing = false;
    app.text(e.data || "");
    input.value = "";
    request();
  });
  function virtualKey(key) {
    const init = { key, code: key };
    if (!app.key(new KeyboardEvent("keydown", init))) return false;
    app.key(new KeyboardEvent("keyup", init));
    return true;
  }
  listen(input, "beforeinput", (e) => {
    // Deleting from the empty proxy does not produce an input event.
    // A handled physical Backspace already cancels the browser edit.
    if (
      composing ||
      e.isComposing ||
      e.inputType !== "deleteContentBackward" ||
      input.value !== ""
    )
      return;
    if (virtualKey("Backspace")) {
      e.preventDefault();
      request();
    }
  });
  listen(input, "input", (e) => {
    if (composing || e.isComposing) return;
    // Some engines also send an input notification after compositionend.
    // Only consume text still present in the proxy after the commit.
    const text = input.value;
    input.value = "";
    if (!text || e.inputType === "insertFromComposition") return;
    // A virtual keyboard can commit Enter without a usable keydown.
    // A handled physical keydown prevents this input event.
    if (
      text === "\n" &&
      (e.inputType === "insertLineBreak" || e.inputType === "insertParagraph")
    ) {
      virtualKey("Enter");
    } else {
      app.text(text);
    }
    request();
  });
  function forwardKey(e) {
    if (app.key(e)) {
      e.preventDefault();
      request();
    }
  }
  // Only tracked presses can emit releases. Their shortcut modifiers may
  // have changed since keydown.
  listen(input, "keyup", forwardKey);
  listen(input, "keydown", (e) => {
    if (
      composing ||
      e.isComposing ||
      e.keyCode === 229 ||
      e.metaKey ||
      e.altKey ||
      /^F\d+$/.test(e.key) ||
      (e.shiftKey && e.key === "Tab")
    )
      return;
    // Only intercept the local cancel and erase-line shortcuts.
    if (e.ctrlKey) {
      if (e.shiftKey) return;
      const byte = app.control_byte(e);
      if (byte !== 0x03 && byte !== 0x15) return;
      if (
        byte === 0x03 &&
        (app.has_selection() || window.getSelection()?.toString())
      )
        return;
    }
    if (e.key === "Escape") cancel();
    forwardKey(e);
  });
  listen(panel, "pointerdown", () => input.focus({ preventScroll: true }));
  listen(canvas, "contextmenu", (e) => {
    if (app.mouse_active()) e.preventDefault();
  });
  let selecting;
  listen(canvas, "lostpointercapture", (e) => {
    if (selecting === e.pointerId) selecting = undefined;
  });
  function position(e) {
    const r = canvas.getBoundingClientRect();
    if (!r.width || !r.height) return;
    const pixel = (offset, length, size) =>
      Math.min(size - 1, Math.max(0, (offset * size) / length));
    return [
      pixel(e.clientX - r.left, r.width, canvas.width),
      pixel(e.clientY - r.top, r.height, canvas.height),
    ];
  }
  // Mouse presses include the click count, so a double-click drag can
  // expand by whole words from the moment the second press lands.
  listen(canvas, "mousedown", (e) => {
    if (selecting === undefined || e.button !== 0) return;
    const point = position(e);
    if (!point) return;
    const changed = app.select(
      ...point,
      Math.max(1, e.detail),
      e.shiftKey && !app.mouse_active(),
      e.altKey,
    );
    e.preventDefault();
    if (changed) request();
  });
  for (const type of ["pointerdown", "pointerup", "pointermove", "wheel"])
    listen(canvas, type, (e) => {
      // DOM side buttons use the same numbers as the terminal's wheel codes.
      if (
        (type === "pointerdown" || type === "pointerup") &&
        (e.button < 0 || e.button > 2)
      )
        return;
      const reporting = app.mouse_active();
      if (
        type === "pointerdown" &&
        e.button === 0 &&
        (!reporting || e.shiftKey)
      )
        selecting = e.pointerId;
      const local = selecting !== undefined && selecting === e.pointerId;
      if (!reporting && !local) return;
      if (type === "wheel" && !e.deltaY) return;
      const point = position(e);
      if (!point) return;
      if (type === "pointerdown") canvas.setPointerCapture(e.pointerId);
      if (local) {
        if (type === "pointerdown" && e.pointerType === "mouse") return;
        const changed = app.select(
          ...point,
          type === "pointerdown" ? 1 : 0,
          false,
          type === "pointerdown" && e.altKey,
        );
        if (type === "pointerup") selecting = undefined;
        e.preventDefault();
        if (changed) request();
        return;
      }
      const button =
        type === "wheel"
          ? e.deltaY < 0
            ? 3
            : 4
          : type === "pointermove"
            ? e.buttons & 1
              ? 0
              : e.buttons & 2
                ? 2
                : e.buttons & 4
                  ? 1
                  : -1
            : e.button;
      app.pointer(type, button, ...point, e.shiftKey, e.altKey, e.ctrlKey);
      e.preventDefault();
      request();
    });
  listen(window, "pagehide", (e) => {
    cancel();
    if (!e.persisted) {
      observer.disconnect();
      controller.abort();
      app.free();
    }
  });
  listen(window, "pageshow", resize);
  error.textContent = "";
  render();
  input.focus({ preventScroll: true });
}
