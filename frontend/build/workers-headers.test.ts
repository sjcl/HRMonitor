// @vitest-environment node
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import {
  buildWorkersHeaders,
  parseHstsOverHttps,
  parseSecurityHeaders,
  renderHeaders,
} from "./workers-headers";

const frontendDir = fileURLToPath(new URL("..", import.meta.url));
const repoRoot = `${frontendDir}/..`;
const nginxFile = (name: string) =>
  readFileSync(`${repoRoot}/nginx/${name}`, "utf8");

/** The `/*` block of a rendered _headers file as name -> value. */
function rootRule(headers: string): Map<string, string> {
  const block = headers.split("\n\n").find((b) => b.includes("\n/*\n"));
  if (!block) throw new Error("no /* rule");
  const out = new Map<string, string>();
  for (const line of block.split("\n")) {
    const m = /^ {2}([A-Za-z-]+): (.*)$/.exec(line);
    if (m) out.set(m[1], m[2]);
  }
  return out;
}

describe("workers _headers", () => {
  it("carries every header nginx/security-headers.conf sends, verbatim", () => {
    const conf = nginxFile("security-headers.conf");
    const root = rootRule(buildWorkersHeaders(frontendDir));
    const names = [...conf.matchAll(/^add_header\s+(\S+)\s/gm)].map(
      (m) => m[1],
    );
    expect(names).toContain("Content-Security-Policy");
    for (const name of names) expect(root.has(name)).toBe(true);
    for (const m of conf.matchAll(/^add_header\s+(\S+)\s+"([^"]*)"/gm)) {
      expect(root.get(m[1])).toBe(m[2]);
    }
    expect(root.get("Strict-Transport-Security")).toBe(
      parseHstsOverHttps(nginxFile("nginx.conf")),
    );
  });

  it("caches like the nginx locations", () => {
    const out = renderHeaders([{ name: "X-Test", value: "1" }], ["b.ico"]);
    expect(out).toContain(
      "/*\n  X-Test: 1\n  ! Cache-Control\n  Cache-Control: no-store",
    );
    expect(out).toContain(
      "/assets/*\n  ! Cache-Control\n  Cache-Control: public, max-age=31536000, immutable",
    );
    expect(out).toContain(
      "/b.ico\n  ! Cache-Control\n  Cache-Control: no-cache",
    );
  });

  it("refuses lines it cannot translate", () => {
    expect(() => parseSecurityHeaders('add_header X-A "1";', {})).toThrow(
      /cannot translate/,
    );
    expect(() =>
      parseSecurityHeaders("add_header X-A $nope always;", {}),
    ).toThrow(/unknown variable/);
    expect(() => parseSecurityHeaders("# only comments\n", {})).toThrow(
      /no add_header/,
    );
    expect(() => parseHstsOverHttps("map $x $y { default 1; }")).toThrow();
  });
});
