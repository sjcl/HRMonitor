import { type QueryKey, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { ApiError } from "@/lib/http";
import { onPageReturn, RETURN_INTERVAL_MS } from "@/lib/page-return";

/**
 * Bring an already loaded query up to date when the user returns to the tab,
 * so settings changed elsewhere (another device, another person) show up
 * without a reload.
 *
 * Not `refetchOnWindowFocus`: a failed refetch puts the query into its error
 * state, and the pages replace their content on error. A network that is
 * still waking up must not blank a page that was fine, so transient failures
 * are dropped here. A real answer (403 / 404 / 401) goes through the query
 * itself, which then shows it.
 *
 * `queryKey` must be a query whose data is what `fetcher` returns.
 */
export function useRefreshOnReturn<T>(
  queryKey: QueryKey,
  fetcher: () => Promise<T>,
) {
  const queryClient = useQueryClient();
  const latest = useRef({ queryKey, fetcher });
  latest.current = { queryKey, fetcher };
  const keyHash = JSON.stringify(queryKey);

  // biome-ignore lint/correctness/useExhaustiveDependencies: a new key starts its own throttle
  useEffect(() => {
    const { queryKey, fetcher } = latest.current;
    let lastAttempt = Number.NEGATIVE_INFINITY;
    let cancelled = false;

    async function refresh() {
      const before = queryClient.getQueryState(queryKey);
      if (before?.status !== "success" || before.fetchStatus !== "idle") return;
      const now = Date.now();
      if (
        now - Math.max(before.dataUpdatedAt, lastAttempt) <
        RETURN_INTERVAL_MS
      )
        return;
      lastAttempt = now;
      try {
        const data = await fetcher();
        // Anything that touched the query meanwhile (a save invalidating it)
        // is newer than this response.
        if (!cancelled && queryClient.getQueryState(queryKey) === before)
          queryClient.setQueryData(queryKey, data);
      } catch (e) {
        if (!cancelled && e instanceof ApiError && e.status < 500)
          void queryClient.invalidateQueries({ queryKey, exact: true });
      }
    }

    const unsubscribe = onPageReturn(() => void refresh());
    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [queryClient, keyHash]);
}
