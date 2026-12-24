import { describe, expect, it } from "vitest";

import { hostOf, scopeName, splitCredentials } from "./camera-form";

describe("splitCredentials", () => {
  it("takes the credentials out of a pasted URL, decoded", () => {
    expect(splitCredentials(" rtsp://admin:p%40ss@cam.lan:554/s?ch=1 ")).toEqual({
      url: "rtsp://cam.lan:554/s?ch=1",
      username: "admin",
      password: "p@ss",
    });
  });

  it("leaves a URL without credentials, and text that is no URL, alone", () => {
    expect(splitCredentials("rtsp://cam.lan/s")).toBeNull();
    expect(splitCredentials("cam.lan")).toBeNull();
  });
});

describe("hostOf", () => {
  it("drops the port of an address", () => {
    const addresses = ["10.0.0.9:3702", "10.0.0.9", "[fe80::1]:3702", "fe80::1"];
    expect(addresses.map(hostOf)).toEqual(["10.0.0.9", "10.0.0.9", "[fe80::1]", "fe80::1"]);
  });
});

describe("scopeName", () => {
  it("prefers the name to the hardware", () => {
    const hardware = "onvif://www.onvif.org/hardware/IPC-T54";
    expect(scopeName([hardware, "onvif://www.onvif.org/name/Front%20Door"])).toBe("Front Door");
    expect(scopeName([hardware])).toBe("IPC-T54");
    expect(scopeName([])).toBeNull();
  });
});
