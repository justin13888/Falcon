import type { Attachment } from "svelte/attachments";

/** Run `start` while the element is on or near the screen, and what it returned when it leaves. */
export function whileVisible(start: () => (() => void) | void): Attachment {
  return (element) => {
    let stop: (() => void) | void;
    let running = false;
    const observer = new IntersectionObserver(
      (entries) => {
        const visible = entries.at(-1)?.isIntersecting ?? false;
        if (visible === running) return;
        running = visible;
        if (visible) {
          stop = start();
        } else {
          stop?.();
          stop = undefined;
        }
      },
      { rootMargin: "200px" },
    );
    observer.observe(element);
    return () => {
      observer.disconnect();
      stop?.();
    };
  };
}
