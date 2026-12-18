import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { __resetHttpStateForTests } from "../lib/http";
import { ConfirmDialogProvider } from "./confirm-dialog";
import { curlExample, IngestTokens } from "./ingest-tokens";

function res(status: number, body: unknown = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  } as Response;
}

const NOW = Math.floor(Date.now() / 1000);
const existing = {
  id: "t1",
  name: "phone",
  token_prefix: "hrm_AbCdEfGh",
  created_at: NOW - 100,
  last_used_at: null,
  expires_at: null,
};
const RAW = `hrm_${"x".repeat(43)}`;

function renderIt() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <ConfirmDialogProvider>
        <IngestTokens />
      </ConfirmDialogProvider>
    </QueryClientProvider>,
  );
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

describe("IngestTokens", () => {
  it("lists tokens by name and prefix", async () => {
    fetchMock.mockResolvedValue(res(200, [existing]));
    renderIt();
    expect(await screen.findByText("phone")).toBeInTheDocument();
    expect(screen.getByText("hrm_AbCdEfGh…")).toBeInTheDocument();
  });

  it("creates a token, shows the raw value once, and copies it", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    fetchMock
      .mockResolvedValueOnce(res(200, []))
      .mockResolvedValueOnce(
        res(200, { ...existing, id: "t2", name: "strap", token: RAW }),
      )
      .mockResolvedValue(res(200, [{ ...existing, id: "t2", name: "strap" }]));

    renderIt();
    await screen.findByText("トークンはまだありません");

    fireEvent.change(screen.getByLabelText("名前"), {
      target: { value: "  strap " },
    });
    fireEvent.change(screen.getByLabelText("有効期限"), {
      target: { value: "1" },
    });
    fireEvent.click(screen.getByRole("button", { name: "発行" }));

    expect(await screen.findByTestId("new-ingest-token")).toHaveTextContent(
      RAW,
    );
    const [url, init] = fetchMock.mock.calls[1];
    expect(url).toBe("/api/users/me/ingest-tokens");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({
      name: "strap",
      expires_in_days: 30,
    });

    fireEvent.click(screen.getByRole("button", { name: "コピー" }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(RAW));
    expect(
      await screen.findByRole("button", { name: "コピーしました" }),
    ).toBeInTheDocument();

    // A ready-to-run curl sample is shown with the raw token filled in.
    const origin = window.location.origin;
    expect(screen.getByText(/^curl -X POST /)).toHaveTextContent(
      `curl -X POST ${origin}/api/ingest/heart-rates`,
    );
    expect(screen.getByText(/^curl -X POST /)).toHaveTextContent(
      `Authorization: Bearer ${RAW}`,
    );
    fireEvent.click(
      screen.getByRole("button", { name: "curl コマンドをコピー" }),
    );
    await waitFor(() =>
      expect(writeText).toHaveBeenLastCalledWith(curlExample(origin, RAW)),
    );

    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    expect(screen.queryByTestId("new-ingest-token")).not.toBeInTheDocument();
  });

  it("reports a clipboard failure instead of claiming success", async () => {
    const writeText = vi.fn().mockRejectedValue(new Error("denied"));
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    fetchMock
      .mockResolvedValueOnce(res(200, []))
      .mockResolvedValueOnce(res(200, { ...existing, token: RAW }))
      .mockResolvedValue(res(200, [existing]));

    renderIt();
    await screen.findByText("トークンはまだありません");
    fireEvent.change(screen.getByLabelText("名前"), {
      target: { value: "phone" },
    });
    fireEvent.click(screen.getByRole("button", { name: "発行" }));
    await screen.findByTestId("new-ingest-token");

    fireEvent.click(screen.getByRole("button", { name: "コピー" }));
    expect(
      await screen.findByText(/クリップボードにコピーできませんでした/),
    ).toBeInTheDocument();
    expect(screen.getByTestId("new-ingest-token")).toHaveTextContent(RAW);
  });

  it("revokes after confirmation", async () => {
    fetchMock
      .mockResolvedValueOnce(res(200, [existing]))
      .mockResolvedValueOnce(res(204))
      .mockResolvedValue(res(200, []));

    renderIt();
    fireEvent.click(
      await screen.findByRole("button", { name: "phone を失効" }),
    );
    const dialog = await screen.findByRole("alertdialog");
    expect(dialog).toHaveTextContent("トークン「phone」を失効させますか？");
    fireEvent.click(screen.getByRole("button", { name: "失効する" }));

    await screen.findByText("トークンはまだありません");
    const [url, init] = fetchMock.mock.calls[1];
    expect(url).toBe("/api/users/me/ingest-tokens/t1");
    expect(init.method).toBe("DELETE");
  });

  it("does not revoke when the confirmation is cancelled", async () => {
    fetchMock.mockResolvedValue(res(200, [existing]));

    renderIt();
    fireEvent.click(
      await screen.findByRole("button", { name: "phone を失効" }),
    );
    fireEvent.click(await screen.findByRole("button", { name: "キャンセル" }));
    await waitFor(() =>
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument(),
    );
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("disables creation at the 10-token cap", async () => {
    const ten = Array.from({ length: 10 }, (_, i) => ({
      ...existing,
      id: `t${i}`,
      name: `n${i}`,
    }));
    fetchMock.mockResolvedValue(res(200, ten));

    renderIt();
    await screen.findByText("n0");
    fireEvent.change(screen.getByLabelText("名前"), {
      target: { value: "one more" },
    });
    expect(screen.getByRole("button", { name: "発行" })).toBeDisabled();
    expect(screen.getByText(/最大 10 本/)).toBeInTheDocument();
  });

  it("shows the server's error on a failed create", async () => {
    fetchMock
      .mockResolvedValueOnce(res(200, []))
      .mockResolvedValueOnce(
        res(409, { error: "You can have at most 10 active ingest tokens." }),
      );

    renderIt();
    await screen.findByText("トークンはまだありません");
    fireEvent.change(screen.getByLabelText("名前"), { target: { value: "x" } });
    fireEvent.click(screen.getByRole("button", { name: "発行" }));
    expect(await screen.findByText(/at most 10 active/)).toBeInTheDocument();
  });
});

describe("curlExample", () => {
  it("posts one sample with the token as a Bearer header", () => {
    const cmd = curlExample("https://hr.example", "hrm_abc");
    expect(cmd).toContain(
      "curl -X POST https://hr.example/api/ingest/heart-rates",
    );
    expect(cmd).toContain('-H "Authorization: Bearer hrm_abc"');
    expect(cmd).toContain(`-d '{"samples":[{"bpm":72}]}'`);
  });
});
