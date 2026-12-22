import { describe, expect, it } from "vitest";
import type { GroupMemberInfo } from "@/lib/groups-api";
import { MEMBER_COLORS, memberColors } from "./group-heart-rate-chart";

const member = (user_id: string, sharing: boolean): GroupMemberInfo => ({
  user_id,
  display_name: user_id,
  avatar_url: null,
  role: "member",
  sharing,
  heart_rate_zones: null,
});

describe("memberColors", () => {
  it("assigns colours by position among all members, sharing or not", () => {
    const colors = memberColors([
      member("a", true),
      member("b", false),
      member("c", true),
    ]);
    expect(colors.get("a")).toBe(MEMBER_COLORS[0]);
    expect(colors.get("b")).toBe(MEMBER_COLORS[1]);
    expect(colors.get("c")).toBe(MEMBER_COLORS[2]);
  });

  it("keeps later members' colours when someone stops sharing", () => {
    const before = memberColors([member("a", true), member("b", true)]);
    const after = memberColors([member("a", false), member("b", true)]);
    expect(after.get("b")).toBe(before.get("b"));
  });
});
