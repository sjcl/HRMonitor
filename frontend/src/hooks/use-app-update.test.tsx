import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { Link, MemoryRouter } from "react-router";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { useAppUpdate } from "./use-app-update";

const html = (v: string) =>
  `<!doctype html><head><script type="module" crossorigin src="/assets/index-${v}.js"></script><link rel="stylesheet" href="/assets/index-a.css"></head>`;

let fetchMock: ReturnType<typeof vi.fn>;
let reload: ReturnType<typeof vi.fn>;

function Probe() {
  useAppUpdate();
  return (
    <>
      <Link to="/me">me</Link>
      <input aria-label="field" />
    </>
  );
}

function renderAt(path: string) {
  render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={[path]}>
        <Probe />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

const advance = (ms: number) =>
  act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
const comeBack = async () => {
  document.dispatchEvent(new Event("visibilitychange"));
  await advance(600);
};

beforeEach(() => {
  vi.useFakeTimers();
  document.head.innerHTML = html("a").replace(/<\/?(!doctype html|head)>/g, "");
  // WebKit: does not advance while the device sleeps.
  vi.spyOn(performance, "now").mockReturnValue(20_000);
  fetchMock = vi.fn(async () => new Response(html("b")));
  vi.stubGlobal("fetch", fetchMock);
  reload = vi.fn();
  vi.stubGlobal("location", { reload, pathname: "/me" });
});

afterEach(() => {
  document.head.innerHTML = "";
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("reloads when a new build is served", async () => {
  renderAt("/me");
  await advance(61_000);
  await comeBack();
  expect(reload).toHaveBeenCalledTimes(1);
});

it("does nothing for the same build, and checks at most once a minute", async () => {
  fetchMock.mockImplementation(async () => new Response(html("a")));
  renderAt("/me");
  await advance(61_000);
  await comeBack();
  await comeBack();
  expect(fetchMock).toHaveBeenCalledTimes(1);
  await advance(61_000);
  await comeBack();
  expect(fetchMock).toHaveBeenCalledTimes(2);
  expect(reload).not.toHaveBeenCalled();
});

it("does not check a page that has just loaded", async () => {
  renderAt("/me");
  await comeBack();
  expect(fetchMock).not.toHaveBeenCalled();
});

it.each([
  ["an outage", async () => new Response("", { status: 502 })],
  ["a page that is not ours", async () => new Response("<p>login</p>")],
  ["no network", async () => Promise.reject(new TypeError("offline"))],
])("ignores %s", async (_name, impl) => {
  fetchMock.mockImplementation(impl);
  renderAt("/me");
  await advance(61_000);
  await comeBack();
  expect(reload).not.toHaveBeenCalled();
});

it("waits until the settings page is left", async () => {
  renderAt("/settings");
  await advance(61_000);
  await comeBack();
  expect(reload).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText("me"));
  expect(reload).toHaveBeenCalledTimes(1);
});

it("waits while a field is focused", async () => {
  renderAt("/me");
  await advance(61_000);
  screen.getByLabelText("field").focus();
  await comeBack();
  expect(reload).not.toHaveBeenCalled();
  screen.getByLabelText("field").blur();
  await comeBack();
  expect(reload).toHaveBeenCalledTimes(1);
});

it("retries when the first request after waking fails", async () => {
  fetchMock.mockRejectedValueOnce(new TypeError("Load failed"));
  renderAt("/me");
  await advance(61_000);
  await comeBack();
  expect(reload).not.toHaveBeenCalled();
  await advance(2_100);
  expect(reload).toHaveBeenCalledTimes(1);
});
