// A list of review items read a page at a time under one filter.
import { api, ok, type Schemas } from "./api";
import { Task } from "./task.svelte";

export type ReviewFilter = NonNullable<
  import("../api/client").operations["search_review_items"]["parameters"]["query"]
>;

export class ReviewList {
  entries = $state<Schemas["ReviewedItem"][]>([]);
  /** Whether the filter was read at least once. */
  read = $state(false);
  cursor = $state<string | null>(null);
  readonly task = new Task();
  #filter: ReviewFilter = {};
  /** Counts the filters, so an answer to an earlier one is dropped. */
  #asked = 0;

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
  take(item: Schemas["ReviewItem"], wanted: boolean): void {
    const known = this.entries.find((entry) => entry.item.id === item.id);
    if (known !== undefined) this.replace({ ...known, item });
    else if (wanted && this.read) this.entries = [{ item, reviewed_at: null }, ...this.entries];
  }
}
