import { useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useRef } from "react";
import { useLocation } from "react-router";
import { AUTH_PROXY_REDIRECT, isAuthProxyRedirect } from "@/lib/http";
import { onPageReturn, reloadOnReturn } from "@/lib/page-return";

/** The hashed files a document loads, or `null` for a dev or foreign page. */
export function buildId(doc: Document): string | null {
  const script = doc.querySelector('script[type="module"][src^="/assets/"]');
  if (!script) return null;
  const css = doc.querySelector('link[rel="stylesheet"][href^="/assets/"]');
  return `${script.getAttribute("src")}|${css?.getAttribute("href") ?? ""}`;
}

/**
 * Build served right now; `null` if the answer is not our page (a proxy's
 * login). Rejects when the server cannot be reached, so it is tried again.
 */
async function fetchBuildId(): Promise<string | null> {
  const res = await fetch("/", {
    cache: "no-store",
    redirect: AUTH_PROXY_REDIRECT,
  });
  if (isAuthProxyRedirect(res)) return null;
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return buildId(
    new DOMParser().parseFromString(await res.text(), "text/html"),
  );
}

/** Pages whose unsaved input (or one-time token) a reload would throw away. */
function isFormPage(pathname: string) {
  return pathname === "/settings" || pathname.startsWith("/invite/");
}

function isInteracting() {
  return (
    document.querySelector('[role="dialog"], [role="alertdialog"]') !== null ||
    document.activeElement?.matches("input, textarea, select") === true
  );
}

/**
 * Reload a tab left open across a deploy, which would otherwise keep running
 * the old bundle for as long as it lives.
 *
 * Checked only when the user returns to the tab, never on a timer. While a
 * reload could lose input it is put off until the next navigation or return.
 * A page younger than the interval is not checked, so a server that keeps
 * disagreeing with itself cannot cause a reload loop.
 */
export function useAppUpdate() {
  const { pathname } = useLocation();
  const queryClient = useQueryClient();
  const pathRef = useRef(pathname);
  pathRef.current = pathname;
  const outdated = useRef(false);

  const reloadIfSafe = useCallback(() => {
    if (!outdated.current) return;
    if (isFormPage(pathRef.current) || isInteracting()) return;
    if (queryClient.isMutating() > 0) return;
    outdated.current = false;
    window.location.reload();
  }, [queryClient]);

  useEffect(() => {
    const running = buildId(document);
    if (!running) return;
    const loadedAt = Date.now();
    // Already known to be outdated, but put off.
    const stopWaiting = onPageReturn(reloadIfSafe);
    const stopChecking = reloadOnReturn(
      fetchBuildId,
      (served) => {
        if (!served || served === running) return;
        outdated.current = true;
        reloadIfSafe();
      },
      () => loadedAt,
    );
    return () => {
      stopWaiting();
      stopChecking();
    };
  }, [reloadIfSafe]);

  // biome-ignore lint/correctness/useExhaustiveDependencies: leaving a form page is the trigger
  useEffect(() => {
    reloadIfSafe();
  }, [pathname, reloadIfSafe]);
}
