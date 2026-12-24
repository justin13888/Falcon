// One thing a screen does that can be under way and can fail: a form being
// sent, a list being read. The screen shows `error` and holds its buttons
// while `busy`.
import { describeError } from "./api";

export class Task {
  busy = $state(false);
  error = $state<string | null>(null);

  /** Do `work`. Whether it succeeded; why it did not is in `error`. */
  async run(work: () => Promise<unknown>): Promise<boolean> {
    this.busy = true;
    this.error = null;
    try {
      await work();
      return true;
    } catch (e) {
      this.error = describeError(e);
      return false;
    } finally {
      this.busy = false;
    }
  }
}
