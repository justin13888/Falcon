// Server-sent events, parsed from the text of a stream (WHATWG HTML 9.2).
// `EventSource` does not say why a stream was refused, which is how an ended
// session shows, so lib/events.ts reads it with `fetch` and this does the
// rest.

export interface SseMessage {
  id: string | null;
  event: string;
  data: string;
}

/** Splits a stream that arrives in arbitrary pieces into its messages. */
export class SseParser {
  #rest = "";
  #data: string[] = [];
  #event = "message";
  #id: string | null = null;

  /** The messages `text` completes. */
  push(text: string): SseMessage[] {
    const messages: SseMessage[] = [];
    this.#rest += text;
    // A `\r` that ends the piece may be half of a `\r\n`.
    const lines = this.#rest.split(/\r\n|\n|\r(?!$)/);
    this.#rest = lines.pop() ?? "";
    for (const line of lines) {
      if (line === "") {
        if (this.#data.length > 0) {
          messages.push({ id: this.#id, event: this.#event, data: this.#data.join("\n") });
        }
        this.#data = [];
        this.#event = "message";
        continue;
      }
      const colon = line.indexOf(":");
      const field = colon === -1 ? line : line.slice(0, colon);
      const value = colon === -1 ? "" : line.slice(colon + 1).replace(/^ /, "");
      if (field === "data") this.#data.push(value);
      else if (field === "event") this.#event = value;
      else if (field === "id") this.#id = value;
    }
    return messages;
  }
}
