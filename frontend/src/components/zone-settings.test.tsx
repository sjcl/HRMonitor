import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HeartRateZoneSettings } from "../lib/api";
import { __resetHttpStateForTests } from "../lib/http";
import { ProfileSection } from "../pages/settings";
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
  // Radix (profile section) measures with it; jsdom has none.
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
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

  it("keeps unsaved edits in the other section when one section saves", async () => {
    let current = user(null);
    fetchMock.mockImplementation(async (_url, init) => {
      if (init?.method === "PATCH") {
        current = { ...current, ...JSON.parse(init.body as string) };
      }
      return res(200, current);
    });
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={client}>
        <ProfileSection />
        <ZoneSettings />
      </QueryClientProvider>,
    );

    // Unsaved profile edit, then save the zones.
    const name = await screen.findByLabelText("表示名");
    fireEvent.change(name, { target: { value: "Bob" } });
    fireEvent.change(screen.getByLabelText("ゾーン 4 の名前"), {
      target: { value: "全力" },
    });
    const [saveProfile, saveZones] = screen.getAllByRole("button", {
      name: "保存",
    });
    fireEvent.click(saveZones);
    await waitFor(() => expect(current.heart_rate_zones).not.toBeNull());
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.filter(([, i]) => !i?.method || i.method === "GET")
          .length,
      ).toBeGreaterThan(1),
    );
    expect(name).toHaveProperty("value", "Bob");

    // Unsaved zone edit, then save the profile.
    const zone1 = screen.getByLabelText("ゾーン 1 の名前");
    fireEvent.change(zone1, { target: { value: "休憩" } });
    fireEvent.click(saveProfile);
    await waitFor(() => expect(current.display_name).toBe("Bob"));
    await waitFor(() => expect(name).toHaveProperty("value", "Bob"));
    expect(zone1).toHaveProperty("value", "休憩");
  });
});
