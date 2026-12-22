/** At most one request per resource per minute, however often a tab is reopened. */
export const RETURN_INTERVAL_MS = 60_000;

/**
 * Call `callback` when the user comes back to this page: the tab becomes
 * visible again, or the page is restored from the back/forward cache. Both
 * can fire for one return, so callers throttle. Returns the unsubscriber.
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
