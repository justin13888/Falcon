import { describe, expect, it } from "vitest";

import { SseParser } from "./sse";

const STREAM =
  ': keep-alive\n\nid: 7\nevent: alert\ndata: {"a":1}\n\nid: 8\r\ndata: one\r\ndata: two\r\n\r\n';

describe("SseParser", () => {
  it("reads messages, joining data lines and passing over comments", () => {
    expect(new SseParser().push(STREAM)).toEqual([
      { id: "7", event: "alert", data: '{"a":1}' },
      { id: "8", event: "message", data: "one\ntwo" },
    ]);
  });

  it("reads the same whatever pieces the stream comes in", () => {
    const whole = new SseParser().push(STREAM);
    for (let size = 1; size < STREAM.length; size++) {
      const parser = new SseParser();
      const got = [];
      for (let i = 0; i < STREAM.length; i += size) {
        got.push(...parser.push(STREAM.slice(i, i + size)));
      }
      expect(got, `in pieces of ${size}`).toEqual(whole);
    }
  });

  it("holds back a message that has not ended", () => {
    const parser = new SseParser();
    expect(parser.push("data: half")).toEqual([]);
    expect(parser.push("\n\n")).toHaveLength(1);
  });
});
