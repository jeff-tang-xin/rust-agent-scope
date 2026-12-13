import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

const mocks = vi.hoisted(() => ({ respond: vi.fn(async () => ({ status: "ok", data: null })), open: vi.fn() }));
vi.mock("@/platform/ipc", async (original) => ({
  ...(await original<object>()),
  commands: { mcpRespond: mocks.respond },
}));
vi.mock("@/workbench/contributions", () => ({ editorService: () => ({ openFile: mocks.open }) }));
import { McpConfirmHost } from "./ConfirmDialog";
import { registerAction } from "@/platform/actions";
import { answerConfirm, denyAll, dropConfirm, handleMcpRequest, useMcpConfirms } from "./requests";

const confirm = {
  type: "confirm",
  client: "test client",
  tool: "execute_run_configuration",
  subject: "Tests",
  project: "/project",
  detail: "npm test",
} as const;
beforeEach(() => {
  vi.clearAllMocks();
  useMcpConfirms.setState({ queue: [] });
});
afterEach(() => {
  cleanup();
  denyAll();
});

describe("MCP confirmations", () => {
  it("queues requests, allows one, and denies the next on Escape", async () => {
    await handleMcpRequest(1, confirm);
    await handleMcpRequest(2, { ...confirm, subject: "Build" });
    render(<McpConfirmHost />);
    expect(screen.getByText("npm test")).toBeTruthy();
    expect(screen.getByText("test client wants to run Tests")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
    await waitFor(() => expect(mocks.respond).toHaveBeenCalledWith(1, true, null, false));
    expect(screen.getByText("test client wants to run Build")).toBeTruthy();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(mocks.respond).toHaveBeenCalledWith(2, false, null, false));
    expect(useMcpConfirms.getState().queue).toEqual([]);
  });
  it("answers always-allow with remember=true", async () => {
    await handleMcpRequest(9, confirm);
    render(<McpConfirmHost />);
    fireEvent.click(screen.getByRole("button", { name: "Always allow" }));
    await waitFor(() => expect(mocks.respond).toHaveBeenCalledWith(9, true, null, true));
    expect(useMcpConfirms.getState().queue).toEqual([]);
  });
  it("denies by default on Enter and denies everything on unload", async () => {
    await handleMcpRequest(3, confirm);
    render(<McpConfirmHost />);
    fireEvent.keyDown(document, { key: "Enter" });
    await waitFor(() => expect(mocks.respond).toHaveBeenCalledWith(3, false, null, false));
    await act(async () => {
      await handleMcpRequest(4, confirm);
      await handleMcpRequest(5, confirm);
      denyAll();
    });
    expect(mocks.respond).toHaveBeenCalledWith(4, false, null, false);
    expect(mocks.respond).toHaveBeenCalledWith(5, false, null, false);
  });
  it("drops expired requests, including failed answers that arrive later", async () => {
    await handleMcpRequest(6, confirm);
    const request = useMcpConfirms.getState().queue[0]!;
    let reject!: (e: Error) => void;
    const sending = new Promise<void>((_, no) => {
      reject = no;
    });
    answerConfirm(request, true, { send: () => sending });
    dropConfirm(6);
    reject(new Error("expired"));
    await Promise.resolve();
    expect(useMcpConfirms.getState().queue).toEqual([]);
  });
  it("opens a file with zero-based UTF-16 coordinates and reports errors", async () => {
    await handleMcpRequest(7, { type: "openFile", path: "/project/a.ts", line: 2, column: 4 });
    expect(mocks.open).toHaveBeenCalledWith("/project/a.ts", { selection: { line: 1, col: 3 }, focus: true });
    expect(mocks.respond).toHaveBeenCalledWith(7, true, null, false);
    mocks.open.mockRejectedValueOnce(new Error("cannot open"));
    await handleMcpRequest(8, { type: "openFile", path: "/project/b.ts", line: null, column: null });
    expect(mocks.respond).toHaveBeenCalledWith(8, false, "Error: cannot open", false);
  });
});

describe("MCP action dispatch", () => {
  const disposers: Array<() => void> = [];
  const ran: unknown[] = [];
  beforeEach(() => {
    ran.length = 0;
    disposers.push(
      registerAction({ id: "test.agentAction", title: "Agent Action", run: (c) => void ran.push(c.arg) }),
      registerAction({ id: "test.alphaOne", title: "Alpha One", run: () => {} }),
      registerAction({ id: "test.alphaTwo", title: "Alpha Two", run: () => {} }),
      registerAction({ id: "test.gated", title: "Gated", when: "editorFocus", run: () => void ran.push("gated") }),
    );
  });
  afterEach(() => {
    disposers.splice(0).forEach((d) => d());
  });
  it("runs a registered action with a parsed JSON argument and answers allow", async () => {
    await handleMcpRequest(10, { type: "executeAction", actionId: "test.agentAction", arg: '{"line":42}' });
    expect(ran).toEqual([{ line: 42 }]);
    expect(mocks.respond).toHaveBeenCalledWith(10, true, null, false);
  });
  it("runs without an argument when arg is null", async () => {
    await handleMcpRequest(11, { type: "executeAction", actionId: "test.agentAction", arg: null });
    expect(ran).toEqual([undefined]);
    expect(mocks.respond).toHaveBeenCalledWith(11, true, null, false);
  });
  it("answers unknown ids with near-match suggestions", async () => {
    await handleMcpRequest(12, { type: "executeAction", actionId: "test.alpha", arg: null });
    expect(mocks.respond).toHaveBeenCalledWith(
      12,
      false,
      "Error: Unknown action: test.alpha; near matches: test.alphaOne, test.alphaTwo",
      false,
    );
  });
  it("answers disabled actions (when clause) as errors without running them", async () => {
    await handleMcpRequest(13, { type: "executeAction", actionId: "test.gated", arg: null });
    expect(ran).toEqual([]);
    expect(mocks.respond).toHaveBeenCalledWith(13, false, "Error: Action unavailable: test.gated", false);
  });
  it("rejects malformed JSON arguments", async () => {
    await handleMcpRequest(14, { type: "executeAction", actionId: "test.agentAction", arg: "{oops" });
    expect(ran).toEqual([]);
    expect(mocks.respond).toHaveBeenCalledWith(14, false, "Error: arg must be valid JSON text", false);
  });
});
