import assert from "node:assert/strict";
import test from "node:test";
import {
  cases,
  replayCapabilityNames,
  terminfoTableSize,
} from "./vt_cases.mjs";

test("replay reads table names from the capability group", () => {
  const names = Array.from({ length: terminfoTableSize }, (_, i) => `cap${i}`);
  const probes = cases(names);
  const cap = probes.filter((probe) => probe.group === "cap");
  const other = probes.filter((probe) => probe.group !== "cap");
  const records = [other[0], cap[0], ...other.slice(1), ...cap.slice(1)].map(
    (probe) => ({ probe }),
  );

  assert.deepEqual(replayCapabilityNames(records), names);
  assert.deepEqual(cases(replayCapabilityNames(records)), probes);
});
