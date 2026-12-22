import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";
import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError, TransientError } from "../lib/http";
import { useRefreshOnReturn } from "./use-refresh-on-return";

const KEY = ["thing"];
let fetcher: ReturnType<typeof vi.fn<() => Promise<string>>>;
let client: QueryClient;

function Probe() {
  const { data, status } = useQuery({
    queryKey: KEY,
    queryFn: () => fetcher(),
    retry: false,
  });
  useRefreshOnReturn(KEY, () => fetcher());
  return <p>{`${status}:${data}`}</p>;
}

const advance = (ms: number) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
const comeBack = async () => {
  document.dispatchEvent(new Event("visibilitychange"));
  await advance(600);
};

beforeEach(async () => {
  vi.useFakeTimers();
  fetcher = vi.fn<() => Promise<string>>().mockResolvedValue("old");
  client = new QueryClient();
  render(
    <QueryClientProvider client={client}>
      <Probe />
    </QueryClientProvider>,
  );
  await advance(10);
});

afterEach(() => {
  vi.useRealTimers();
});

it("picks up a change on return, at most once a minute", async () => {
  fetcher.mockResolvedValue("new");
  await comeBack();
  expect(fetcher).toHaveBeenCalledTimes(1);

  await advance(61_000);
  await comeBack();
  screen.getByText("success:new");
  await comeBack();
  expect(fetcher).toHaveBeenCalledTimes(2);
});

it("keeps the page on a transient failure and retries", async () => {
  await advance(61_000);
  fetcher.mockRejectedValue(new TransientError());
  await comeBack();
  expect(fetcher).toHaveBeenCalledTimes(2);
  screen.getByText("success:old");

  fetcher.mockResolvedValue("new");
  await advance(2_100);
  screen.getByText("success:new");
});

it("does not fetch in the same moment the page becomes visible", async () => {
  await advance(61_000);
  document.dispatchEvent(new Event("visibilitychange"));
  await advance(100);
  expect(fetcher).toHaveBeenCalledTimes(1);
});

it("gives up on a hung request and tries again", async () => {
  await advance(61_000);
  fetcher.mockReturnValueOnce(new Promise(() => {}));
  fetcher.mockResolvedValue("new");
  await comeBack();
  screen.getByText("success:old");
  await advance(7_100);
  screen.getByText("success:new");
});

it("stops retrying eventually", async () => {
  await advance(61_000);
  fetcher.mockRejectedValue(new TransientError());
  await comeBack();
  await advance(120_000);
  expect(fetcher).toHaveBeenCalledTimes(5);
  screen.getByText("success:old");
});

it("shows a revoked permission", async () => {
  await advance(61_000);
  fetcher.mockRejectedValue(new ApiError(403, "no"));
  await comeBack();
  screen.getByText("error:old");
});

it("does not overwrite data saved while it was in flight", async () => {
  await advance(61_000);
  let resolve: (v: string) => void = () => {};
  fetcher.mockReturnValue(
    new Promise((r) => {
      resolve = r;
    }),
  );
  await comeBack();
  act(() => {
    client.setQueryData(KEY, "saved");
  });
  resolve("stale");
  await advance(10);
  screen.getByText("success:saved");
});
