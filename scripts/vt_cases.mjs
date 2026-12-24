const esc = "\x1b";
const csi = `${esc}[`;
const st = `${esc}\\`;
const osc = (body) => `${esc}]${body}${st}`;
const kitty = (body) => `${esc}_G${body}${st}`;
export const terminfoTableSize = 270;

export function replayCapabilityNames(records) {
  // The suite appends supplemental queries after the pinned table entries.
  return records
    .filter(({ probe }) => probe.group === "cap")
    .slice(0, terminfoTableSize)
    .map(({ probe }) => probe.name);
}

export function cases(names) {
  const probes = [];
  function add(group, name, steps, cols = 12, rows = 6, options = {}) {
    const grid = !["cap", "key", "mouse", "graphics"].includes(group);
    probes.push({ group, name, steps, cols, rows, grid, ...options });
  }
  if (new Set(names).size !== terminfoTableSize)
    throw Error("unexpected Ghostty terminfo table");
  // Source.zig adds Co, RGB and TN outside the main terminfo table.
  for (const name of new Set([
    ...names,
    "Co",
    "RGB",
    "TN",
    "name",
    "ku",
    "ZZ",
  ])) {
    const hex = Buffer.from(name).toString("hex").toUpperCase();
    add("cap", name, [`${esc}P+q${hex}${st}`]);
  }
  add("edit", "REP-3", [`${csi}1;4HA${csi}3b`], 5, 2);
  for (const sgr of [
    "1;2;3;5;7;8;9;53",
    "38;2;10;20;30;48;2;60;70;80",
    "38:2::1:2:3",
    "38;5;196;48;5;22",
    ...[0, 1, 2, 3, 4, 5].map((n) => `4:${n};58:2::10:20:30`),
  ]) {
    add("style", sgr, [`${csi}${sgr}mA${csi}0mB`]);
  }
  add("style", "protect", [`${csi}1"qA${csi}0"qB${csi}?2K`]);
  add("style", "erase-bg", [`${csi}48;2;12;34;56mABC\r${csi}2K`]);
  for (const [name, text] of Object.entries({
    accent: "e\u0301",
    wide: "\u754c",
    emoji: "\u{1f600}",
    flag: "\u{1f1ef}\u{1f1f5}",
    zwj: "\u{1f469}\u200d\u{1f4bb}",
    tone: "\u{1f44d}\u{1f3fd}",
    variation: "\u2764\ufe0f",
  })) {
    for (const mode of ["", "?2027h", "?2027l"]) {
      add("unicode", `${name}/${mode || "initial"}`, [
        `${mode ? csi + mode : ""}a${text}z${csi}6n`,
      ]);
    }
    add("unicode", `${name}/wrap`, [`${csi}1;5H${text}x${csi}6n`], 5, 3);
  }
  for (const edit of ["P", "@", "X", "K"]) {
    add("edit", edit, [`a\u754cb${csi}1;3H${csi}${edit}`]);
  }
  for (const mode of ["", "?1h", ">1u", ">11u"]) {
    for (const key of ["ARROW_UP", "HOME", "F1", "F6", "DELETE"]) {
      for (let mods = 0; mods < 8; mods++) {
        add("key", `${mode || "legacy"}/${key}/${mods}`, [
          mode ? csi + mode : "",
          { key, mods },
        ]);
      }
    }
  }
  add("key", "vt52", [
    `${csi}>11u`,
    `${csi}?2l`,
    { key: "ARROW_UP", mods: 7 },
    { key: "F1", mods: 0 },
  ]);
  for (const tracking of [9, 1000, 1002, 1003]) {
    for (const format of [0, 1005, 1006, 1015, 1016]) {
      for (const mods of [0, 1, 2, 4, 7]) {
        add("mouse", `${tracking}/${format}/${mods}`, [
          `${csi}?${tracking}h` + (format ? `${csi}?${format}h` : ""),
          ...["PRESS", "MOTION", "RELEASE"].map((mouse) => ({
            mouse,
            mods,
            position: [20, 29],
          })),
        ]);
      }
    }
  }
  for (const position of [
    [0, 0],
    [1, 1],
    [71, 77],
  ]) {
    add("mouse", `pixel/${position.join("/")}`, [
      `${csi}?1000;1016h`,
      { mouse: "PRESS", mods: 0, position },
    ]);
  }
  const lines = "one\r\ntwo\r\nthree\r\nfour\r\nfive";
  const long = "abcdefghijklmno\r\nxyz";
  for (const [name, steps] of Object.entries({
    history: [lines],
    erase: [lines, `${csi}3J`],
    grow: [lines, { resize: [8, 5] }],
    shrink: [lines, { resize: [8, 2] }],
    narrow: [long, { resize: [5, 3] }],
    widen: [long, { resize: [12, 3] }],
    roundtrip: [long, { resize: [4, 3] }, { resize: [8, 3] }],
    wide: ["abc\u754cdef\u754cghi", { resize: [5, 3] }],
    noWrap: [`${csi}?7l${long}`, { resize: [4, 3] }],
  }))
    add("resize", name, steps, 8, 3);
  for (const mode of [47, 1047, 1049]) {
    const enter = `${csi}?${mode}h`,
      leave = `${csi}?${mode}l`;
    add("alt", `${mode}/inside`, [lines, enter, "XY"], 8, 3);
    add("alt", `${mode}/return`, [lines, enter, "XY", leave, "Z"], 8, 3);
    add("alt", `${mode}/reenter`, ["AB", enter, "X", leave, enter, "Y"], 8, 3);
    add(
      "alt",
      `${mode}/resize`,
      [long, enter, "X", { resize: [5, 3] }, leave],
      8,
      3,
    );
  }
  for (const [name, steps, ...fields] of [
    ["title", [osc("2;alpha")]],
    ["icon", [osc("1;beta")]],
    ["stack", [osc("0;old"), `${csi}22;0t`, osc("2;new"), `${csi}23;0t`]],
    ["pointer", [osc("22;crosshair")], "pointer"],
    ["pointerReset", [osc("22;pointer"), osc("22;")], "pointer"],
    ["link", [osc("8;id=x;https://example.org"), "A", osc("8;;"), "B"]],
    ["palette", [osc("4;42;#123456"), osc("4;42;?"), `${csi}38;5;42mX`]],
    ["foreground", [osc("10;#123456"), osc("10;?")]],
    ["background", [osc("11;#abcdef"), osc("11;?")]],
    ["kittyColor", [osc("21;foreground=#abcdef"), osc("21;foreground=?")]],
    ["promptStart", [osc("133;A"), "$ "], "atPrompt"],
    ["promptInput", [osc("133;A"), "$ ", osc("133;B"), "ls"], "atPrompt"],
    [
      "prompt",
      [
        osc("133;A"),
        "$ ",
        osc("133;B"),
        "ls",
        osc("133;C"),
        "ab",
        osc("133;D;0"),
      ],
      "atPrompt",
    ],
    ["program", [osc("7501;?")]],
  ])
    add("osc", name, steps, 12, 6, { observations: ["title", ...fields] });
  const data = "i=1,s=1,v=1,f=32;/wAA/w==";
  const upload = kitty(`a=t,${data}`),
    display = kitty(`a=T,${data}`);
  const frame = kitty("a=f,i=1,s=1,v=1,f=32,z=50;AP8A/w==");
  for (const [name, steps] of Object.entries({
    query: [kitty(`a=q,${data}`)],
    upload: [upload],
    display: [display],
    place: [upload, kitty("a=p,i=1,p=2,c=2,r=1")],
    missing: [kitty("a=p,i=1")],
    remove: [display, kitty("a=d,d=i,i=1")],
    delete: [display, kitty("a=d,d=I,i=1")],
    chunk: [kitty("a=T,i=1,s=1,v=1,f=32,m=1;/wAA"), kitty("m=0;/w==")],
    invalid: [kitty("a=T,i=1,s=1,v=1,f=32;!!!!")],
    short: [kitty("a=T,i=1,s=2,v=2,f=32;/wAA/w==")],
    frame: [display, frame],
    select: [display, frame, kitty("a=a,i=1,c=2")],
  }))
    add("graphics", name, [steps.join("")], 12, 6, { storage: 1048576 });
  for (const storage of [0, 3, 4]) {
    add("graphics", `storage/${storage}`, [upload], 12, 6, { storage });
  }
  return probes;
}
