import { expect, test } from "vitest";
import { deviceOptions, meter } from "./callDevices";

test("the device chosen is offered while it is not connected", () => {
  const a = { id: "a", name: "A" };
  const b = { id: "b", name: "B" };
  expect(deviceOptions(undefined, [a]).map((d) => d.id)).toEqual(["a"]);
  expect(deviceOptions(a, [a, b]).map((d) => d.connected)).toEqual([true, true]);
  expect(deviceOptions(b, [a])).toEqual([{ ...a, connected: true }, { ...b, connected: false }]);
});

test("the meter spans 60 dB", () => {
  expect(meter(0)).toBe(0);
  expect(meter(0.0001)).toBe(0);
  expect(meter(0.0316)).toBeCloseTo(0.5, 2);
  expect(meter(1)).toBe(1);
});
