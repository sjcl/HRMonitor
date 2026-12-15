import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { AvatarStack } from "./user-avatar";

const people = ["A", "B", "C", "D"].map((n) => ({
  user_id: n,
  display_name: n,
  avatar_url: null,
}));

describe("AvatarStack", () => {
  it("fills every slot with a face when everyone fits", async () => {
    render(<AvatarStack people={people.slice(0, 3)} total={3} max={3} />);
    expect(await screen.findByText("A")).toBeInTheDocument();
    expect(screen.getByText("B")).toBeInTheDocument();
    expect(screen.getByText("C")).toBeInTheDocument();
    expect(screen.queryByText(/^\+/)).not.toBeInTheDocument();
  });

  it("turns the last slot into +N when there are more people than slots", async () => {
    render(<AvatarStack people={people.slice(0, 3)} total={5} max={3} />);
    expect(await screen.findByText("A")).toBeInTheDocument();
    expect(screen.getByText("B")).toBeInTheDocument();
    expect(screen.queryByText("C")).not.toBeInTheDocument();
    expect(screen.getByText("+3")).toBeInTheDocument();
  });
});
