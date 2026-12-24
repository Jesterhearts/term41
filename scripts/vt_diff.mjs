// Run from the repository root. See scripts/vt_diff.md for prerequisites.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { cases, replayCapabilityNames } from "./vt_cases.mjs";

const [directory, output, baseline] = process.argv.slice(2);
const replay = directory === "--replay";
if (!output || (replay && !baseline))
  throw Error(
    "usage: node scripts/vt_diff.mjs assets output.json [baseline.json] or --replay output.json baseline.json",
  );
function pinned(file, digest) {
  const data = readFileSync(join(directory, file));
  assert.equal(createHash("sha256").update(data).digest("hex"), digest, file);
  return data;
}
async function loadReference() {
  const wasm = pinned(
    "ghostty-vt.wasm",
    "80f79cd42e11d1d82caecb53c550aeea58a09d454882877041f82f9b216aae29",
  );
  const source = pinned(
    "vt.js",
    "fbf0e7202e85f3a97e73bd775ad7e6ad045a88650f5f990dd8037e1c87b0d7fc",
  ).toString();

  // Extend the pinned adapter's grid walk while its temporary grid references
  // are valid. SCREEN begins at the oldest history row. The site's original
  // CODEPOINT getter loses everything after the first scalar.
  const adapter = source
    // libghostty only answers OSC 7501 when the host accepts status events.
    .replace(
      "this.callbacks = {",
      "this.callbacks = { PROGRAM_STATUS: register(3, 0, () => {}),",
    )
    .replace(
      'enumValue("GhosttyPointTag", "ACTIVE")',
      'enumValue("GhosttyPointTag", "SCREEN")',
    )
    .replace(
      "row.push({ text, wide, style: cellStyle });",
      `
  vt.check(x.ghostty_cell_get(raw,vt.enumValue("GhosttyCellData","PROTECTED"),out),"protected");
  cellStyle.protected=Boolean(vt.mem()[out]);
  cellStyle.ul=readColor(vt,vt.view(),style+vt.field("GhosttyStyle","underline_color").offset,colors);
  if(hasText){
    vt.check(x.ghostty_grid_ref_graphemes(ref,out+4,12,out),"graphemes");
    const count=vt.view().getUint32(out,true);
    text=String.fromCodePoint(...new Uint32Array(vt.x.memory.buffer,out+4,count));
  }
  row.push({text,wide,style:cellStyle});
`,
    );
  const { loadVt } = await import(
    `data:text/javascript;base64,${Buffer.from(adapter).toString("base64")}`
  );
  return loadVt(wasm);
}
const vt = replay ? null : await loadReference();
const x = vt?.x;
const get32 = (view, p) => view.getUint32(p, true);

function withHandle(name, fn) {
  return vt.withScratch(4, (p) => {
    vt.check(x[`ghostty_${name}_new`](0, p), name);
    const handle = get32(vt.view(), p);
    try {
      return fn(handle);
    } finally {
      x[`ghostty_${name}_free`](handle);
    }
  });
}

function encode(term, step) {
  const kind = step.key ? "key" : "mouse";
  function call(operation, ...args) {
    const name = `ghostty_${kind}_${operation}`;
    vt.check(x[name](...args), name);
  }
  return withHandle(`${kind}_encoder`, (encoder) =>
    withHandle(`${kind}_event`, (event) =>
      vt.withScratch(128, (p) => {
        call("encoder_set_from_terminal", encoder, term.ptr);
        call("event_set_mods", event, step.mods);
        if (step.key) {
          call(
            "event_set_action",
            event,
            vt.enumValue("GhosttyKeyAction", "PRESS"),
          );
          call("event_set_key", event, vt.enumValue("GhosttyKey", step.key));
        } else {
          const size = vt.sizeOf("GhosttyMouseEncoderSize");
          const view = vt.view();
          for (const [field, value] of Object.entries({
            size,
            screen_width: term.cols * 6,
            screen_height: term.rows * 13,
            cell_width: 6,
            cell_height: 13,
          })) {
            view.setUint32(
              p + vt.field("GhosttyMouseEncoderSize", field).offset,
              value,
              true,
            );
          }
          call(
            "encoder_set",
            encoder,
            vt.enumValue("GhosttyMouseEncoderOption", "SIZE"),
            p,
          );
          vt.mem()[p] = Number(step.mouse === "MOTION");
          call(
            "encoder_set",
            encoder,
            vt.enumValue("GhosttyMouseEncoderOption", "ANY_BUTTON_PRESSED"),
            p,
          );
          call(
            "event_set_action",
            event,
            vt.enumValue("GhosttyMouseAction", step.mouse),
          );
          call(
            "event_set_button",
            event,
            vt.enumValue("GhosttyMouseButton", "LEFT"),
          );
          vt.view().setFloat32(p, step.position[0], true);
          vt.view().setFloat32(p + 4, step.position[1], true);
          call("event_set_position", event, p);
        }
        call("encoder_encode", encoder, event, p + 4, 124, p);
        return [...vt.mem().slice(p + 4, p + 4 + get32(vt.view(), p))];
      }),
    ),
  );
}

function cell({ text, wide, style }) {
  const flags = [
    "bold",
    "faint",
    "italic",
    "inverse",
    "invisible",
    "blink",
    "strikethrough",
    "overline",
    "protected",
  ].filter((k) => style[k]);
  const { fg, bg, ul, link } = style;
  return {
    text: wide === "SPACER_TAIL" ? "" : text || " ",
    flags,
    fg,
    bg,
    ul,
    link,
    underline: vt.enumValue("GhosttySgrUnderline", style.underline),
  };
}

function setTerminfoName(term) {
  const name = Buffer.from("xterm-ghostty");
  const size = vt.sizeOf("GhosttyString");
  vt.withScratch(size + name.length, (p) => {
    vt.mem().set(name, p + size);
    vt.view().setUint32(
      p + vt.field("GhosttyString", "ptr").offset,
      p + size,
      true,
    );
    vt.view().setUint32(
      p + vt.field("GhosttyString", "len").offset,
      name.length,
      true,
    );
    vt.check(
      x.ghostty_terminal_set(
        term.ptr,
        vt.enumValue("GhosttyTerminalOption", "TERMINFO_NAME"),
        p,
      ),
      "TERMINFO_NAME",
    );
  });
}

function ghostty(probe, split) {
  if (probe.group === "graphics") {
    const input = probe.steps.join("");
    return JSON.parse(
      execFileSync(
        join(directory, "vt_graphics_static"),
        [split ? "byte" : "whole", String(probe.storage)],
        {
          input,
        },
      ),
    );
  }
  const term = vt.terminal(probe.cols, probe.rows);
  try {
    setTerminfoName(term);
    const events = [];
    for (const step of probe.steps) {
      if (typeof step === "string") {
        const bytes = Buffer.from(step);
        if (split) for (const byte of bytes) term.write([byte]);
        else term.write(bytes);
      } else if (step.resize) {
        [term.cols, term.rows] = step.resize;
        vt.check(
          x.ghostty_terminal_resize(term.ptr, term.cols, term.rows, 6, 13),
          "resize",
        );
      } else events.push(encode(term, step));
    }
    const result = { events, reply: [...term.reply()] };
    if (probe.grid) {
      const { x, y } = term.cursor();
      result.cursor = [x, y];
      result.alt = Boolean(term.get("ACTIVE_SCREEN", 4, get32));
      const count = term.get("SCROLLBACK_ROWS", 4, get32);
      term.rows += count;
      const rows = term.screen().rows.map((row) => row.map(cell));
      result.history = rows.slice(0, count);
      result.screen = rows.slice(count);
    }
    for (const field of probe.observations ?? []) {
      switch (field) {
        case "title":
          result.title = term.title();
          break;
        case "pointer":
          result.pointer = term.pointer();
          break;
        case "atPrompt":
          result.atPrompt = term.get("CURSOR_AT_PROMPT", 1, (v, p) =>
            Boolean(v.getUint8(p)),
          );
          break;
        default:
          throw Error(`unknown probe observation: ${field}`);
      }
    }
    return result;
  } finally {
    term.free();
  }
}

function capability(name, reply) {
  if (!reply.length) return null;
  const bytes = Buffer.from(reply).toString("latin1");
  if (bytes === "\x1bP0+r\x1b\\") return false;
  const match =
    /^\x1bP1\+r((?:[\da-f]{2})+)(?:=((?:[\da-f]{2})*))?\x1b\\$/i.exec(bytes);
  assert.ok(match, `${name}: malformed response ${JSON.stringify(bytes)}`);
  assert.equal(Buffer.from(match[1], "hex").toString(), name);
  return match[2] === undefined
    ? true
    : Buffer.from(match[2], "hex").toString("latin1");
}

function compare(probe, term41, reference) {
  if (probe.group === "cap") {
    for (const result of [term41, reference])
      result.value = capability(probe.name, result.reply);
    return term41.value === reference.value ? [] : ["value"];
  }
  const fields = new Set([...Object.keys(term41), ...Object.keys(reference)]);
  return [...fields].filter(
    (field) => !isDeepStrictEqual(term41[field], reference[field]),
  );
}

function capabilityNames() {
  const table = pinned(
    "ghostty.zig",
    "766e7aa0b9ae55aa6ae01cee4d29652a27dceffcadc9e306b7c17eb0343a39b3",
  ).toString();
  return [...table.matchAll(/^\s*\.\{ \.name = "([^"]+)"/gm)].map((m) => m[1]);
}

function validateObservations(probe, result, adapter) {
  for (const field of probe.observations ?? []) {
    assert.ok(
      Object.hasOwn(result, field) && result[field] !== undefined,
      `${probe.group}/${probe.name}: ${adapter} missing observation ${field}`,
    );
  }
}

// Check representative effects on both sides. Equal empty observations would
// otherwise hide a missing callback, a disabled feature or a broken grid walk.
function checkObservations(records, engine) {
  const results = new Map(
    records.map((r) => [`${r.probe.group}/${r.probe.name}`, r[engine]]),
  );
  assert.equal(results.get("cap/RGB").value, "8");
  assert.equal(typeof results.get("cap/TN").value, "string");
  assert.ok(
    Buffer.from(results.get("osc/program").reply)
      .toString()
      .startsWith("\x1b]7501;?"),
  );
  assert.deepEqual(
    results
      .get("edit/REP-3")
      .screen.map((row) => row.map((c) => c.text).join("")),
    ["   AA", "AA   "],
  );
  assert.equal(
    results.get("unicode/accent/initial").screen[0][1].text,
    "e\u0301",
  );
  assert.equal(
    results.get("style/protect").screen[0][0].flags.includes("protected"),
    true,
  );
  assert.equal(results.get("resize/history").history.length, 2);
  assert.equal(results.get("alt/1049/inside").alt, true);
  assert.equal(results.get("osc/link").screen[0][0].link, true);
  assert.deepEqual(results.get("key/legacy/ARROW_UP/0").events, [[27, 91, 65]]);
  assert.deepEqual(results.get("mouse/1000/1006/0").events[0], [
    ...Buffer.from("\x1b[<0;4;3M"),
  ]);
  assert.deepEqual(results.get("graphics/select").graphics, {
    placements: 1,
    pixels: [0, 255, 0, 255],
  });
}

const expected = baseline ? JSON.parse(readFileSync(baseline, "utf8")) : null;
// The helper is statically linked to Ghostty. Native builds vary by toolchain,
// so pin the executable to the transcript used for regression checks.
const nativeSha256 = replay
  ? null
  : createHash("sha256")
      .update(readFileSync(join(directory, "vt_graphics_static")))
      .digest("hex");
if (!replay && expected) {
  assert.equal(
    nativeSha256,
    expected.find((r) => r.probe.group === "graphics").nativeSha256,
    "native graphics adapter changed",
  );
}
const probes = cases(
  replay ? replayCapabilityNames(expected) : capabilityNames(),
);
// Observations are adapter instructions. Keep the external transcript schema.
const recordedProbes = probes.map(({ observations, ...probe }) => probe);
if (expected)
  assert.deepEqual(
    recordedProbes,
    expected.map((r) => r.probe),
    "baseline cases changed",
  );
const input =
  probes
    .flatMap((p) =>
      [false, true].map((split) => JSON.stringify({ ...p, split })),
    )
    .join("\n") + "\n";
const local = execFileSync(
  "cargo",
  ["run", "--quiet", "--locked", "--example", "vt_probe"],
  { input, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
)
  .trimEnd()
  .split("\n")
  .map((line) => JSON.parse(line));
assert.equal(local.length, 2 * probes.length);
const records = probes.map((probe, i) => {
  const id = `${probe.group}/${probe.name}`;
  const term41 = local[i * 2];
  const reference = replay
    ? structuredClone(expected[i].reference)
    : ghostty(probe, false);
  validateObservations(probe, term41, "term41 whole");
  validateObservations(probe, local[i * 2 + 1], "term41 byte");
  validateObservations(probe, reference, replay ? "baseline" : "Ghostty whole");
  assert.deepEqual(local[i * 2 + 1], term41, `${id}: term41 chunking`);
  if (!replay) {
    const split = ghostty(probe, true);
    validateObservations(probe, split, "Ghostty byte");
    assert.deepEqual(split, reference, `${id}: Ghostty chunking`);
  }
  const differences = compare(probe, term41, reference);
  const record = { probe: recordedProbes[i], differences, term41, reference };
  if (probe.group === "graphics")
    record.nativeSha256 = replay ? expected[i].nativeSha256 : nativeSha256;
  return record;
});
assert.equal(
  new Set(records.map((r) => `${r.probe.group}/${r.probe.name}`)).size,
  records.length,
);
checkObservations(records, "term41");
checkObservations(records, "reference");
writeFileSync(output, JSON.stringify(records) + "\n", { flag: "wx" });
for (const [group, rows] of Object.entries(
  Object.groupBy(records, (r) => r.probe.group),
)) {
  console.log(
    group,
    rows.length,
    "cases,",
    rows.filter((r) => r.differences.length).length,
    "differences",
  );
}
if (expected) {
  records.forEach((record, i) =>
    assert.deepEqual(
      record,
      expected[i],
      `${record.probe.group}/${record.probe.name} changed`,
    ),
  );
}
