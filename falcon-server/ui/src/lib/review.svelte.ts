// A list of review items read a page at a time under one filter.
import { api, ok, type Schemas } from "./api";
import { Task } from "./task.svelte";

export type ReviewFilter = NonNullable<
  import("../api/client").operations["search_review_items"]["parameters"]["query"]
>;

type Item = Schemas["ReviewItem"];

export class ReviewList {
  entries = $state<Schemas["ReviewedItem"][]>([]);
  /** Whether the filter was read at least once. */
  read = $state(false);
  cursor = $state<string | null>(null);
  readonly task = new Task();
  #filter: ReviewFilter = {};
  /** Counts the filters, so an answer to an earlier one is dropped. */
  #asked = 0;
  /** What was last heard of the items the server is being asked about, by id. */
  readonly #arriving = new Map<string, Item>();

  /** Start over under `filter`. */
  async search(filter: ReviewFilter): Promise<void> {
    this.#filter = filter;
    this.#asked++;
    this.cursor = null;
    await this.#page(true);
  }

  async more(): Promise<void> {
    await this.#page(false);
  }

  async #page(first: boolean): Promise<void> {
    const asked = this.#asked;
    const cursor = first ? {} : { cursor: this.cursor ?? "" };
    await this.task.run(async () => {
      const query = { limit: 24, ...this.#filter, ...cursor };
      const page = await ok(api.GET("/api/review/search", { params: { query } }));
      if (asked !== this.#asked) return;
      this.entries = first ? page.items : [...this.entries, ...page.items];
      this.cursor = page.next_cursor ?? null;
      this.read = true;
    });
  }

  /** Show `entry` as it is now. */
  replace(entry: Schemas["ReviewedItem"]): void {
    this.entries = this.entries.map((known) => (known.item.id === entry.item.id ? entry : known));
  }

  /** Take in an item the event stream brought: news of one listed, or a new one. */
  take(item: Item, wanted: boolean): void {
    const known = this.entries.find((entry) => entry.item.id === item.id);
    if (known !== undefined) this.replace({ ...known, item: withMarks(item, known.item) });
    else if (this.#arriving.has(item.id)) this.#arriving.set(item.id, item);
    else if (wanted && this.read) void this.#admit(item);
  }

  /**
   * List an item that is not, if the server finds it under the filter: what
   * the stream brings does not say that the caller reviewed it, or that it
   * was marked, and was left out for that.
   */
  async #admit(item: Item): Promise<void> {
    const asked = this.#asked;
    this.#arriving.set(item.id, item);
    // Shown as new when the server does not answer, rather than missed.
    let found: Schemas["ReviewedItem"] | undefined = { item, reviewed_at: null };
    try {
      // To the millisecond, as the server's instants are finer than a Date.
      const start = Date.parse(item.started_at);
      const query = {
        ...this.#filter,
        camera_id: [item.camera_id],
        since: new Date(start).toISOString(),
        until: new Date(start + 1).toISOString(),
      };
      const page = await ok(api.GET("/api/review/search", { params: { query } }));
      found = page.items.find((entry) => entry.item.id === item.id);
    } catch {
      // As above.
    }
    const latest = this.#arriving.get(item.id) ?? item;
    this.#arriving.delete(item.id);
    const listed = this.entries.some((entry) => entry.item.id === item.id);
    if (listed || asked !== this.#asked) this.take(latest, false);
    else if (found !== undefined) {
      this.entries = [{ ...found, item: withMarks(latest, found.item) }, ...this.entries];
    }
  }
}

/**
 * `item` as the event stream brought it, which never has marks or a
 * description, with those `known` has.
 */
const withMarks = (item: Item, known: Item): Item => ({
  ...item,
  description: item.description ?? known.description ?? null,
  acknowledged_at: item.acknowledged_at ?? known.acknowledged_at ?? null,
  bookmarked_at: item.bookmarked_at ?? known.bookmarked_at ?? null,
  false_positive_at: item.false_positive_at ?? known.false_positive_at ?? null,
});
