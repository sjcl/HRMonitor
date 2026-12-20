import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HeartRateZoneSettings } from "../lib/api";
import { __resetHttpStateForTests } from "../lib/http";
import { ZoneSettings } from "./zone-settings";

function res(status: number, body: unknown = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  } as Response;
}

function user(zones: HeartRateZoneSettings | null) {
  return {
    id: "u1",
    display_name: "Alice",
    avatar_url: null,
    timezone: "Asia/Tokyo",
    heart_rate_visibility: "group_default",
    heart_rate_zones: zones,
  };
}

let fetchMock: ReturnType<typeof vi.fn>;

beforeEach(() => {
  __resetHttpStateForTests();
  fetchMock = vi.fn();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function renderIt() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <ZoneSettings />
    </QueryClientProvider>,
  );
}

const patchBodies = () =>
  fetchMock.mock.calls
    .filter(([, init]) => init?.method === "PATCH")
    .map(([, init]) => JSON.parse(init.body as string));

describe("ZoneSettings", () => {
  it("saves edited names and thresholds", async () => {
    fetchMock.mockImplementation(async (_url, init) =>
      init?.method === "PATCH"
        ? res(200, user(JSON.parse(init.body).heart_rate_zones))
        : res(200, user(null)),
    );
    renderIt();

    const name = await screen.findByLabelText("ゾーン 1 の名前");
    expect(name).toHaveProperty("value", "安静");
    fireEvent.change(name, { target: { value: "のんびり" } });
    fireEvent.change(screen.getByLabelText("ゾーン 2 の下限 (BPM)"), {
      target: { value: "70" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() =>
      expect(patchBodies()).toEqual([
        {
          heart_rate_zones: {
            labels: ["のんびり", "通常", "有酸素", "高強度"],
            thresholds: [70, 110, 150],
          },
        },
      ]),
    );
  });

  it("blocks saving thresholds that are out of order", async () => {
    fetchMock.mockResolvedValue(res(200, user(null)));
    renderIt();

    fireEvent.change(await screen.findByLabelText("ゾーン 3 の下限 (BPM)"), {
      target: { value: "100" },
    });
    fireEvent.change(screen.getByLabelText("ゾーン 2 の下限 (BPM)"), {
      target: { value: "120" },
    });
    expect(screen.getByRole("alert").textContent).toContain("低い順");
    expect(
      (screen.getByRole("button", { name: "保存" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
  });

  it("stores the defaults as unset", async () => {
    const custom: HeartRateZoneSettings = {
      labels: ["a", "b", "c", "d"],
      thresholds: [60, 90, 130],
    };
    fetchMock.mockImplementation(async (_url, init) =>
      init?.method === "PATCH" ? res(200, user(null)) : res(200, user(custom)),
    );
    renderIt();

    fireEvent.click(
      await screen.findByRole("button", { name: "既定値に戻す" }),
    );
    expect(screen.getByLabelText("ゾーン 1 の名前")).toHaveProperty(
      "value",
      "安静",
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() =>
      expect(patchBodies()).toEqual([{ heart_rate_zones: null }]),
    );
  });
});
