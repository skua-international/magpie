import { create } from "@bufbuild/protobuf";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  DesiredState,
  ListServersResponseSchema,
  ServerInfoSchema,
} from "../../../generated/ts/controller/v1/controller_pb";
import { ListModSourcesResponseSchema } from "../../../generated/ts/registry/v1/registry_pb";

const clients = vi.hoisted(() => ({
  modSources: { listModSources: vi.fn() },
  servers: {
    listServers: vi.fn(),
    getServer: vi.fn(),
    getServerHealth: vi.fn(),
    updateServer: vi.fn(),
  },
}));
vi.mock("../api/clients", () => ({
  ...clients,
  errorMessage: (err: unknown) => (err instanceof Error ? err.message : String(err)),
}));

import { Servers } from "./Servers";

const server = (desiredState: DesiredState) =>
  create(ServerInfoSchema, { id: "training", name: "training", desiredState });

const confirm = vi.fn();

// `listed` is what the page loaded; `current` is the state by the time the
// button is pressed.
async function open(listed: DesiredState, current = listed) {
  clients.servers.listServers.mockResolvedValue(
    create(ListServersResponseSchema, { servers: [server(listed)] }),
  );
  clients.servers.getServer.mockResolvedValue(server(current));
  render(<Servers />);
  await screen.findByRole("button", { name: "Resync" });
}

beforeEach(() => {
  vi.clearAllMocks();
  window.confirm = confirm;
  clients.modSources.listModSources.mockResolvedValue(create(ListModSourcesResponseSchema, {}));
  clients.servers.getServerHealth.mockRejectedValue(new Error("not under test"));
  clients.servers.updateServer.mockResolvedValue(server(DesiredState.RUNNING));
});

describe("resyncing a server", () => {
  it("does nothing to a running server when declined", async () => {
    confirm.mockReturnValue(false);
    await open(DesiredState.RUNNING);
    await userEvent.click(screen.getByRole("button", { name: "Resync" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledOnce());
    expect(confirm.mock.calls[0]![0]).toContain("disconnects everyone");
    expect(clients.servers.updateServer).not.toHaveBeenCalled();
  });

  it("resyncs a running server once confirmed", async () => {
    confirm.mockReturnValue(true);
    await open(DesiredState.RUNNING);
    await userEvent.click(screen.getByRole("button", { name: "Resync" }));
    await waitFor(() =>
      expect(clients.servers.updateServer).toHaveBeenCalledWith({ id: "training" }),
    );
  });

  it("doesn't ask about a stopped server", async () => {
    await open(DesiredState.STOPPED);
    await userEvent.click(screen.getByRole("button", { name: "Resync" }));
    await waitFor(() => expect(clients.servers.updateServer).toHaveBeenCalledOnce());
    expect(confirm).not.toHaveBeenCalled();
  });

  it("asks when the server was started after the page loaded", async () => {
    confirm.mockReturnValue(false);
    await open(DesiredState.STOPPED, DesiredState.RUNNING);
    await userEvent.click(screen.getByRole("button", { name: "Resync" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledOnce());
    expect(clients.servers.updateServer).not.toHaveBeenCalled();
  });

  it("doesn't resync when the state can't be checked", async () => {
    await open(DesiredState.RUNNING);
    clients.servers.getServer.mockRejectedValue(new Error("gateway unreachable"));
    await userEvent.click(screen.getByRole("button", { name: "Resync" }));
    expect(await screen.findByText("gateway unreachable")).toBeTruthy();
    expect(clients.servers.updateServer).not.toHaveBeenCalled();
  });

  it("keeps the edit form and its changes when saving is declined", async () => {
    confirm.mockReturnValue(false);
    await open(DesiredState.RUNNING);
    await userEvent.click(screen.getByRole("button", { name: "Edit" }));
    await userEvent.click(screen.getByText("Add metadata"));
    await userEvent.type(screen.getByPlaceholderText("key"), "note");
    await userEvent.click(screen.getByRole("button", { name: "Save and resync" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledOnce());
    expect(clients.servers.updateServer).not.toHaveBeenCalled();
    expect(screen.getByDisplayValue("note")).toBeTruthy();
    expect(clients.servers.listServers).toHaveBeenCalledOnce();
  });
});
