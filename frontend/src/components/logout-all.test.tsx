import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { __resetHttpStateForTests } from "../lib/http";
import { ConfirmDialogProvider } from "./confirm-dialog";
import { LogoutAll } from "./logout-all";

function res(status: number, body: unknown = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  } as Response;
}

function renderIt() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <ConfirmDialogProvider>
        <LogoutAll />
      </ConfirmDialogProvider>
    </QueryClientProvider>,
  );
}

let fetchMock: ReturnType<typeof vi.fn>;
let assign: ReturnType<typeof vi.fn>;

beforeEach(() => {
  __resetHttpStateForTests();
  fetchMock = vi.fn();
  vi.stubGlobal("fetch", fetchMock);
  assign = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      assign,
      pathname: "/settings",
      search: "",
      href: "http://localhost/settings",
    },
  });
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const openButton = () =>
  screen.getByRole("button", { name: "すべての端末からログアウト" });

describe("LogoutAll", () => {
  it("asks for confirmation and does nothing when cancelled", async () => {
    renderIt();
    fireEvent.click(openButton());

    expect(await screen.findByRole("alertdialog")).toHaveTextContent(
      "すべての端末からログアウトしますか？",
    );
    fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));

    await waitFor(() =>
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument(),
    );
    expect(fetchMock).not.toHaveBeenCalled();
    expect(assign).not.toHaveBeenCalled();
  });

  it("logs out everywhere and goes to the login page once confirmed", async () => {
    fetchMock.mockResolvedValue(res(204));
    renderIt();
    fireEvent.click(openButton());
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(
      Array.from(dialog.querySelectorAll("button")).find(
        (b) => b.textContent === "すべての端末からログアウト",
      )!,
    );

    await waitFor(() => expect(assign).toHaveBeenCalledTimes(1));
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual([
      "/api/auth/logout-all",
    ]);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ method: "POST" });
    expect(assign.mock.calls[0][0]).toMatch(/^\/login/);
    expect(assign.mock.calls[0][0]).not.toContain("error=");
  });

  it("asks for a fresh login, saying nothing was logged out, on 401", async () => {
    fetchMock.mockResolvedValue(res(401));
    renderIt();
    fireEvent.click(openButton());
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(
      Array.from(dialog.querySelectorAll("button")).find(
        (b) => b.textContent === "すべての端末からログアウト",
      )!,
    );

    await waitFor(() => expect(assign).toHaveBeenCalledTimes(1));
    const url = new URL(assign.mock.calls[0][0], "http://localhost");
    expect(url.pathname).toBe("/login");
    // Not the plain post-logout redirect: the login page must say it failed,
    // and bring the user back to settings to try again.
    expect(url.searchParams.get("error")).toBe("logout_all_incomplete");
    expect(url.searchParams.get("return_to")).toBe("/settings");
  });

  it("stays put when the server could not end the sessions", async () => {
    fetchMock.mockResolvedValue(res(503));
    renderIt();
    fireEvent.click(openButton());
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(
      Array.from(dialog.querySelectorAll("button")).find(
        (b) => b.textContent === "すべての端末からログアウト",
      )!,
    );

    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(openButton()).not.toBeDisabled());
    expect(assign).not.toHaveBeenCalled();
  });
});
