import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import { WsStatusBadge } from "./ws-status-badge";

describe("WsStatusBadge", () => {
  it("shows Live when connected", () => {
    render(<WsStatusBadge status="connected" />);
    expect(screen.getByRole("status")).toHaveTextContent("Live");
  });

  it("shows reconnecting after a drop", () => {
    render(<WsStatusBadge status="reconnecting" />);
    expect(screen.getByRole("status")).toHaveTextContent("再接続中...");
  });

  it("shows connecting before the first open", () => {
    render(<WsStatusBadge status="connecting" />);
    expect(screen.getByRole("status")).toHaveTextContent("接続中...");
  });
});
