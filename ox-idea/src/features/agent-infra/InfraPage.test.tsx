import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { BlackboardEntry, InfraSource, McpServerEntry, McpToolInfo, MemoryFile, SkillEntry } from "@/bindings";
import { setLocale } from "@/platform/i18n";
import { MessagesHost } from "@/workbench/messages";
import { InfraPage } from "./InfraPage";
import type { InfraBackend } from "./backend";

class FakeInfra implements InfraBackend {
  skills = vi.fn(async (): Promise<SkillEntry[]> => []);
  deleteSkill = vi.fn(async (_source: InfraSource, _name: string): Promise<void> => {});
  memoryList = vi.fn(async (): Promise<MemoryFile[]> => []);
  memoryRead = vi.fn(async (_name: string): Promise<string> => "");
  memoryWrite = vi.fn(async (_name: string, _content: string): Promise<void> => {});
  memoryDelete = vi.fn(async (_name: string): Promise<void> => {});
  blackboard = vi.fn(async (): Promise<{ entries: BlackboardEntry[] }> => ({ entries: [] }));
  blackboardUpdate = vi.fn(async (_id: number, _content: string): Promise<void> => {});
  blackboardDelete = vi.fn(async (_id: number): Promise<void> => {});
  mcpServers = vi.fn(async (): Promise<McpServerEntry[]> => []);
  mcpToggle = vi.fn(async (_source: InfraSource, _name: string, _enabled: boolean): Promise<void> => {});
  mcpRemove = vi.fn(async (_source: InfraSource, _name: string): Promise<void> => {});
  mcpAdd = vi.fn(async (_source: InfraSource, _name: string, _configJson: string): Promise<void> => {});
  mcpTools = vi.fn(async (_source: InfraSource, _name: string): Promise<McpToolInfo[]> => []);
}

const skill = (name: string, source: InfraSource, partial: Partial<SkillEntry> = {}): SkillEntry => ({
  name,
  description: "",
  source,
  modelInvocable: true,
  ...partial,
});

const entry = (id: number, content: string, partial: Partial<BlackboardEntry> = {}): BlackboardEntry => ({
  id,
  ts: 1_700_000_000_000,
  kind: "finding",
  author: "agent-1",
  content,
  ...partial,
});

const mcpServer = (name: string, source: InfraSource, partial: Partial<McpServerEntry> = {}): McpServerEntry => ({
  name,
  source,
  command: null,
  args: [],
  url: null,
  env: [],
  enabled: true,
  trusted: false,
  ...partial,
});

const renderPage = (backend: InfraBackend) =>
  render(
    <>
      <InfraPage backend={backend} />
      <MessagesHost />
    </>,
  );

beforeEach(async () => {
  await act(async () => {
    await setLocale("en");
  });
});

describe("InfraPage", () => {
  it("lists skills from both sources, flagging ones the model cannot invoke", async () => {
    const backend = new FakeInfra();
    backend.skills.mockResolvedValue([
      skill("triage", "user"),
      skill("wip-guard", "project", { modelInvocable: false, description: "Guard the WIP" }),
    ]);
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "Skills" });
    expect(within(list).getByText("triage")).toBeInTheDocument();
    expect(within(list).getByText("wip-guard")).toBeInTheDocument();
    expect(within(list).getAllByText("User")).not.toHaveLength(0);
    expect(within(list).getByText("Project")).toBeInTheDocument();
    expect(within(list).getByText("Guard the WIP")).toBeInTheDocument();
    expect(within(list).getByText("User-invoked only")).toBeInTheDocument();
  });

  it("asks before deleting a skill, and does not delete on cancel", async () => {
    const backend = new FakeInfra();
    backend.skills.mockResolvedValue([skill("triage", "user")]);
    renderPage(backend);
    const list = await screen.findByRole("list", { name: "Skills" });
    const row = () => within(list).getByRole("listitem");

    fireEvent.click(within(row()).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("triage");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(backend.deleteSkill).not.toHaveBeenCalled();

    fireEvent.click(within(row()).getByRole("button", { name: "Delete" }));
    fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(backend.deleteSkill).toHaveBeenCalledWith("user", "triage"));
  });

  it("lists MCP servers with their run line, env keys and trust state", async () => {
    const backend = new FakeInfra();
    backend.mcpServers.mockResolvedValue([
      mcpServer("fs", "user", {
        command: "npx",
        args: ["-y", "@mcp/server-filesystem"],
        env: ["API_KEY"],
        trusted: true,
      }),
      mcpServer("web", "project", { url: "https://mcp.example.com", enabled: false }),
    ]);
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "MCP servers" });
    expect(within(list).getByText("npx -y @mcp/server-filesystem")).toBeInTheDocument();
    expect(within(list).getByText("env: API_KEY")).toBeInTheDocument();
    expect(within(list).getByText("https://mcp.example.com")).toBeInTheDocument();
    expect(within(list).getByText("Enabled")).toBeInTheDocument();
    expect(within(list).getByText("Disabled")).toBeInTheDocument();
    expect(within(list).getByText("Trusted")).toBeInTheDocument();
    expect(within(list).getByText("Confirm per call")).toBeInTheDocument();
  });

  it("toggles a server's enabled state without confirmation", async () => {
    const backend = new FakeInfra();
    backend.mcpServers.mockResolvedValue([mcpServer("fs", "user")]);
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "MCP servers" });
    fireEvent.click(within(list).getByRole("button", { name: "Disable" }));
    await waitFor(() => expect(backend.mcpToggle).toHaveBeenCalledWith("user", "fs", false));
  });

  it("asks before removing a server, and does not remove on cancel", async () => {
    const backend = new FakeInfra();
    backend.mcpServers.mockResolvedValue([mcpServer("fs", "user")]);
    renderPage(backend);
    const list = await screen.findByRole("list", { name: "MCP servers" });

    fireEvent.click(within(list).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("fs");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(backend.mcpRemove).not.toHaveBeenCalled();

    fireEvent.click(within(list).getByRole("button", { name: "Delete" }));
    fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(backend.mcpRemove).toHaveBeenCalledWith("user", "fs"));
  });

  it("adds every entry of a pasted mcpServers block", async () => {
    const backend = new FakeInfra();
    renderPage(backend);

    fireEvent.click(await screen.findByRole("button", { name: "Add server" }));
    fireEvent.change(screen.getByLabelText("Server config (JSON)"), {
      target: {
        value: JSON.stringify({
          mcpServers: { fs: { command: "npx" }, web: { url: "https://mcp.example.com" } },
        }),
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add" }));

    await waitFor(() => expect(backend.mcpAdd).toHaveBeenCalledTimes(2));
    expect(backend.mcpAdd).toHaveBeenNthCalledWith(1, "user", "fs", JSON.stringify({ command: "npx" }));
    expect(backend.mcpAdd).toHaveBeenNthCalledWith(
      2,
      "user",
      "web",
      JSON.stringify({ url: "https://mcp.example.com" }),
    );
  });

  it("adds a single server object under the given name", async () => {
    const backend = new FakeInfra();
    renderPage(backend);

    fireEvent.click(await screen.findByRole("button", { name: "Add server" }));
    fireEvent.change(screen.getByLabelText("Server name"), { target: { value: "fs" } });
    fireEvent.change(screen.getByLabelText("Server config (JSON)"), { target: { value: '{"command":"npx"}' } });
    fireEvent.click(screen.getByRole("button", { name: "Add" }));

    await waitFor(() => expect(backend.mcpAdd).toHaveBeenCalledWith("user", "fs", '{"command":"npx"}'));
  });

  it("probes a server and lists its tools", async () => {
    const backend = new FakeInfra();
    backend.mcpServers.mockResolvedValue([mcpServer("fs", "user")]);
    backend.mcpTools.mockResolvedValue([
      { name: "read_file", description: "Read a file", readOnly: true },
      { name: "write_file", description: "", readOnly: false },
    ]);
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "MCP servers" });
    fireEvent.click(within(list).getByRole("button", { name: "Tools" }));

    const tools = await screen.findByRole("list", { name: "Tools of fs" });
    expect(within(tools).getByText("read_file")).toBeInTheDocument();
    expect(within(tools).getByText("write_file")).toBeInTheDocument();
    expect(within(tools).getByText("Read a file")).toBeInTheDocument();
    expect(backend.mcpTools).toHaveBeenCalledWith("user", "fs");
  });

  it("shows memory files and saves an edit", async () => {
    const backend = new FakeInfra();
    backend.memoryList.mockResolvedValue([
      { name: "MEMORY.md", bytes: 1200, modifiedMs: 1_700_000_000_000 },
      { name: "memory/2026-01-01.md", bytes: 80, modifiedMs: null },
    ]);
    backend.memoryRead.mockResolvedValue("- keep the bullets");
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "Memory files" });
    expect(within(list).getByText("MEMORY.md")).toBeInTheDocument();
    expect(within(list).getByText("memory/2026-01-01.md")).toBeInTheDocument();
    // MEMORY.md is the agent's long-term memory: no delete button.
    const [memoryRow] = within(list).getAllByRole("listitem");
    if (!memoryRow) throw new Error("expected the MEMORY.md row");
    expect(within(memoryRow).queryByRole("button", { name: "Delete" })).toBeNull();

    fireEvent.click(within(memoryRow).getByRole("button", { name: "Edit" }));
    const editor = await within(list).findByRole("textbox");
    expect(editor).toHaveValue("- keep the bullets");
    fireEvent.change(editor, { target: { value: "- keep the bullets\n- and more" } });
    fireEvent.click(within(memoryRow).getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(backend.memoryWrite).toHaveBeenCalledWith("MEMORY.md", "- keep the bullets\n- and more"),
    );
  });

  it("asks before deleting a daily memory note", async () => {
    const backend = new FakeInfra();
    backend.memoryList.mockResolvedValue([{ name: "memory/2026-01-01.md", bytes: 80, modifiedMs: null }]);
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "Memory files" });
    fireEvent.click(within(list).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(backend.memoryDelete).not.toHaveBeenCalled();

    fireEvent.click(within(list).getByRole("button", { name: "Delete" }));
    fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(backend.memoryDelete).toHaveBeenCalledWith("memory/2026-01-01.md"));
  });

  it("shows blackboard entries newest first and fixes one", async () => {
    const backend = new FakeInfra();
    backend.blackboard.mockResolvedValue({
      entries: [entry(1, "first posted"), entry(2, "second posted")],
    });
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "Blackboard entries" });
    const [newest, oldest] = within(list).getAllByRole("listitem");
    if (!newest || !oldest) throw new Error("expected two blackboard rows");
    expect(newest).toHaveTextContent("second posted");
    expect(oldest).toHaveTextContent("first posted");

    fireEvent.click(within(oldest).getByRole("button", { name: "Fix" }));
    const editor = await within(oldest).findByRole("textbox");
    fireEvent.change(editor, { target: { value: "first posted (corrected)" } });
    fireEvent.click(within(oldest).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(backend.blackboardUpdate).toHaveBeenCalledWith(1, "first posted (corrected)"));
  });

  it("asks before deleting a blackboard entry", async () => {
    const backend = new FakeInfra();
    backend.blackboard.mockResolvedValue({ entries: [entry(7, "stale")] });
    renderPage(backend);

    const list = await screen.findByRole("list", { name: "Blackboard entries" });
    fireEvent.click(within(list).getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("#7");
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(backend.blackboardDelete).toHaveBeenCalledWith(7));
  });

  it("shows empty states when nothing is stored yet", async () => {
    const backend = new FakeInfra();
    renderPage(backend);
    expect(await screen.findByText("No skills installed.")).toBeInTheDocument();
    expect(await screen.findByText("No MCP servers configured.")).toBeInTheDocument();
    expect(await screen.findByText("No memory files yet.")).toBeInTheDocument();
    expect(await screen.findByText("The blackboard is empty.")).toBeInTheDocument();
  });
});
