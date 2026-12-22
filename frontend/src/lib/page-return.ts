/** At most one successful check per resource per minute, however often a tab is reopened. */
export const RETURN_INTERVAL_MS = 60_000;

/**
 * Waits before each attempt after a return. Never immediately, and never just
 * once: iOS Safari fails a `fetch` started right as the page becomes visible
 * (it hangs, then rejects with "Load failed"), and a phone's network may
 * still be waking up.
 */
export const RETURN_ATTEMPT_DELAYS_MS = [500, 2_000, 5_000, 15_000] as const;

/** Give up on a hung attempt; the iOS failure takes 20-40 s to surface. */
export const RETURN_ATTEMPT_TIMEOUT_MS = 5_000;

/**
 * Call `callback` when the user comes back to this page: the tab becomes
 * visible again, or the page is restored from the back/forward cache. Both
 * can fire for one return. Returns the unsubscriber.
 */
export function onPageReturn(callback: () => void): () => void {
  const onVisibility = () => {
    if (document.visibilityState === "visible") callback();
  };
  const onPageShow = (event: PageTransitionEvent) => {
    if (event.persisted) callback();
  };
  document.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("pageshow", onPageShow);
  return () => {
    document.removeEventListener("visibilitychange", onVisibility);
    window.removeEventListener("pageshow", onPageShow);
  };
}

/** `promise`, or a rejection once {@link RETURN_ATTEMPT_TIMEOUT_MS} passes. */
function withTimeout<T>(promise: Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error("timed out")),
      RETURN_ATTEMPT_TIMEOUT_MS,
    );
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

/**
 * Load something again after the user returns, retrying until it works.
 *
 * `load` fetches; `apply` receives the result of the attempt that succeeded
 * (a hung attempt that answers late is dropped). A rejected `load` is
 * retried; only success starts the {@link RETURN_INTERVAL_MS} throttle.
 * `freshAt` is when the data was last known to be current, by `Date.now()`:
 * WebKit's `performance.now()` stands still while the device sleeps.
 */
export function reloadOnReturn<T>(
  load: () => Promise<T>,
  apply: (value: T) => void,
  freshAt: () => number,
): () => void {
  let checkedAt = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  // Bumped by every return and by the unsubscriber: older runs stop.
  let run = 0;

  function schedule(current: number, attempt: number) {
    if (attempt >= RETURN_ATTEMPT_DELAYS_MS.length) return;
    timer = setTimeout(async () => {
      if (document.visibilityState !== "visible") return;
      if (Date.now() - Math.max(checkedAt, freshAt()) < RETURN_INTERVAL_MS)
        return;
      try {
        const value = await withTimeout(load());
        if (current !== run) return;
        checkedAt = Date.now();
        apply(value);
      } catch {
        if (current === run) schedule(current, attempt + 1);
      }
    }, RETURN_ATTEMPT_DELAYS_MS[attempt]);
  }

  const stop = () => {
    run++;
    clearTimeout(timer);
  };
  const unsubscribe = onPageReturn(() => {
    stop();
    schedule(run, 0);
  });
  return () => {
    stop();
    unsubscribe();
  };
}
