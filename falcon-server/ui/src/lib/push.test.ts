import { expect, test } from "vitest";

import { deviceName, isApplePhone } from "./push";

const IPHONE =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 26_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const MAC = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15";
const ANDROID = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 Chrome/140.0.0.0 Mobile";

test("an iPad is told from the Mac it says it is", () => {
  expect(isApplePhone(IPHONE, 5)).toBe(true);
  expect(isApplePhone(MAC, 5)).toBe(true);
  expect(isApplePhone(MAC, 0)).toBe(false);
  expect(isApplePhone(ANDROID, 5)).toBe(false);
});

test("a device is named for what it is", () => {
  expect(deviceName(IPHONE, 5)).toBe("iPhone");
  expect(deviceName(MAC, 5)).toBe("iPad");
  expect(deviceName(MAC, 0)).toBe("Mac");
  expect(deviceName(ANDROID, 5)).toBe("Android");
  expect(deviceName("something else", 0)).toBe("Browser");
});
