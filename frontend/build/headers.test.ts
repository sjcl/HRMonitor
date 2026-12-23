// @vitest-environment node
import policy from "../../config/security-headers.json";
import { nginxHeaders, renderHeaders, securityHeaders } from "./headers";

describe("security headers", () => {
  it("keeps HSTS conditional in nginx and literal on Workers", () => {
    const { map, snippet } = nginxHeaders();
    const hsts = policy["Strict-Transport-Security"];
    expect(map).toContain(`https "${hsts}";`);
    expect(map).toContain('default "";');
    expect(snippet).toContain(
      "add_header Strict-Transport-Security $hsts always;",
    );
    expect(renderHeaders(securityHeaders(policy), [])).toContain(
      `Strict-Transport-Security: ${hsts}`,
    );
  });

  it("rejects incomplete or ambiguous configuration", () => {
    expect(() => securityHeaders({})).toThrow(/Missing/);
    const invalid: Record<string, string>[] = [
      { "X-Test": "" },
      { "X-Test": "$variable" },
      { "X-Test": "one\ntwo" },
      { "X-Test": 'a"b' },
      { "x-frame-options": "DENY" },
      { "Cache-Control": "public" },
    ];
    for (const extra of invalid)
      expect(() => securityHeaders({ ...policy, ...extra })).toThrow(/Invalid/);
  });

  it("rejects lines that exceed the Workers header limit", () => {
    expect(() =>
      renderHeaders([{ name: "X-Test", value: "x".repeat(2000) }], []),
    ).toThrow(/over 2000/);
  });
});
