// @vitest-environment node
import brand from "../../config/brand.json";
import { appName } from "./brand";

describe("brand", () => {
  it("reads the service name from config/brand.json", () => {
    expect(appName()).toBe(brand.name);
  });

  it("rejects names that are not plain text", () => {
    for (const name of [undefined, 1, "", " x", "x ", "a<b", "a&b", "a\nb"])
      expect(() => appName({ name })).toThrow(/brand\.json/);
  });
});
