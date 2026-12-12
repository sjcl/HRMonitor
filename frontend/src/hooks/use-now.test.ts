import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useNow } from "./use-now";

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date(1_800_000_000_500));
});

afterEach(() => {
  vi.useRealTimers();
});

describe("useNow", () => {
  it("returns whole Unix seconds", () => {
    const { result } = renderHook(() => useNow());
    expect(result.current).toBe(1_800_000_000);
  });

  it("only updates on the 10 s tick", () => {
    let renders = 0;
    const { result } = renderHook(() => {
      renders++;
      return useNow();
    });
    const initialRenders = renders;

    act(() => vi.advanceTimersByTime(9_999));
    expect(result.current).toBe(1_800_000_000);
    expect(renders).toBe(initialRenders);

    act(() => vi.advanceTimersByTime(1));
    expect(result.current).toBe(1_800_000_010);
  });

  it("re-reads the clock at once when the interval changes", () => {
    const { result, rerender } = renderHook(({ ms }) => useNow(ms), {
      initialProps: { ms: 60_000 },
    });
    act(() => vi.advanceTimersByTime(50_000));
    expect(result.current).toBe(1_800_000_000);

    rerender({ ms: 2_000 });
    act(() => vi.advanceTimersByTime(0));
    expect(result.current).toBe(1_800_000_050);
  });

  it("stops ticking after unmount", () => {
    const { unmount } = renderHook(() => useNow());
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });
});
