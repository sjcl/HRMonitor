import { type QueryKey, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef } from "react";
import { ApiError } from "@/lib/http";
import { reloadOnReturn } from "@/lib/page-return";

/**
 * Bring an already loaded query up to date when the user returns to the tab,
 * so settings changed elsewhere (another device, another person) show up
 * without a reload.
 *
 * Not `refetchOnWindowFocus`: a failed refetch puts the query into its error
 * state, and the pages replace their content on error. A network that is
 * still waking up must not blank a page that was fine, so transient failures
 * are retried quietly here (see `reloadOnReturn`). A real answer (403 / 404 / 401) goes through the query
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
    const queryState = () => queryClient.getQueryState(queryKey);

    return reloadOnReturn(
      async () => {
        const before = queryState();
        // Never loaded, showing an error, or already loading: not ours.
        if (before?.status !== "success" || before.fetchStatus !== "idle")
          return () => {};
        try {
          const data = await fetcher();
          return () => {
            // Anything that touched the query meanwhile (a save invalidating
            // it) is newer than this response.
            if (queryState() === before)
              queryClient.setQueryData(queryKey, data);
          };
        } catch (e) {
          if (!(e instanceof ApiError) || e.status >= 500) throw e;
          return () =>
            void queryClient.invalidateQueries({ queryKey, exact: true });
        }
      },
      (apply) => apply(),
      () => queryState()?.dataUpdatedAt ?? 0,
    );
  }, [queryClient, keyHash]);
}
