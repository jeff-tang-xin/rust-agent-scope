import { useEffect, useState } from "react";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ModelProfiles } from "./ModelProfileEditor";
import { PROFILES_ENV } from "./modelProfiles";

/** The env draft as the raw variables field holds it, and back. */
const draft = (env: Record<string, string>) =>
  Object.entries(env)
    .map(([k, v]) => `${k}=${v}`)
    .join("; ");
const vars = (text: string) =>
  Object.fromEntries(
    text.split("; ").map((pair) => [pair.slice(0, pair.indexOf("=")), pair.slice(pair.indexOf("=") + 1)]),
  );

/** A saved profile as the test reads it. */
interface Saved {
  id: string;
  [key: string]: unknown;
}
interface SavedReasoning {
  defaultEffort?: string;
  effortParam?: string;
  supportedEfforts: (string | { effort: string; label?: string; params?: unknown })[];
}
const profiles = (text: string) => JSON.parse(vars(text)[PROFILES_ENV] ?? "[]") as Saved[];
const savedReasoning = (p: Saved | undefined) => p?.reasoning as SavedReasoning | undefined;
const efforts = (p: Saved | undefined) => savedReasoning(p)?.supportedEfforts;

/** The old single group of variables from before profiles existed. */
const LEGACY = {
  AGENTSCOPE_PROVIDER: "openai",
  AGENTSCOPE_MODEL: "gpt-4.1",
  AGENTSCOPE_API_KEY: "sk-x",
  AGENTSCOPE_MAX_ITERS: "50",
};
/** A pasted WorkBuddy entry. */
const GLM = {
  [PROFILES_ENV]: JSON.stringify([
    {
      id: "glm-5.3",
      name: "GLM-5.3",
      supportsImages: false,
      reasoning: {
        effortParam: "reasoning_effort",
        supportedEfforts: ["low", { effort: "off", label: "关闭思考", params: { enable_thinking: false } }],
      },
      maxOutputTokens: 131072,
    },
  ]),
};

/**
 * The editor on a draft that follows what it writes, like the settings form does;
 * `replace` changes the draft from outside (Reset, the raw field).
 */
function setup(initial: Record<string, string>) {
  const onEnvChange = vi.fn();
  const onUnparsable = vi.fn();
  const outside: { replace?: (text: string) => void } = {};
  function Draft() {
    const [text, setText] = useState(draft(initial));
    useEffect(() => {
      outside.replace = setText;
    }, []);
    return (
      <ModelProfiles
        env={vars(text)}
        envText={text}
        saving={false}
        onEnvChange={(next) => {
          onEnvChange(next);
          setText(next);
        }}
        onUnparsable={onUnparsable}
      />
    );
  }
  render(<Draft />);
  return {
    onEnvChange,
    onUnparsable,
    replace: (text: string) => act(() => outside.replace?.(text)),
    /** The profiles of the draft written by call `call`. */
    saved: (call = 0) => profiles(onEnvChange.mock.calls[call]![0] as string),
  };
}

const input = (label: string) => screen.getByLabelText(label) as HTMLInputElement;
const inputs = (label: string) => screen.getAllByLabelText(label) as HTMLInputElement[];
const area = () => input("Advanced configuration");

describe("ModelProfiles", () => {
  it("shows the old single group as one default profile and writes an edit back as the profiles variable", () => {
    const { onEnvChange, saved } = setup(LEGACY);
    expect(screen.getByText("gpt-4.1")).toBeInTheDocument();
    expect(screen.getByText("Default")).toBeInTheDocument();
    expect(input("ID").value).toBe("default");
    expect(screen.getByRole("button", { name: "Provider" })).toHaveTextContent("openai");
    fireEvent.change(input("Model"), { target: { value: "gpt-4.1-mini" } });
    expect(Object.keys(vars(onEnvChange.mock.calls[0]![0] as string))).toEqual([PROFILES_ENV, "AGENTSCOPE_MAX_ITERS"]);
    expect(saved()[0]).toEqual({ id: "default", provider: "openai", model: "gpt-4.1-mini", apiKey: "sk-x" });
    expect(input("Model").value).toBe("gpt-4.1-mini");
  });

  it("shows a pasted entry as it is, the adapter without a name as the default one", () => {
    setup(GLM);
    expect(screen.getByText("GLM-5.3")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Provider" })).toHaveTextContent("Default (openai)");
    expect(input("Model").value).toBe("");
    expect(input("Model").placeholder).toBe("Defaults to the ID");
    // The toggles' and the levels' keys are not the text's.
    expect(area().value).toBe('{\n  "maxOutputTokens": 131072\n}');
  });

  it("edits the context window in its own input, saved as a number", () => {
    const { saved } = setup(GLM);
    expect(input("Context window (tokens)").value).toBe("");
    fireEvent.change(input("Context window (tokens)"), { target: { value: "1048576" } });
    expect(saved()[0]?.maxInputTokens).toBe(1048576);
    // 它不在高级 JSON 里：改高级字段也留得住。
    fireEvent.change(area(), { target: { value: '{"maxOutputTokens": 4096}' } });
    expect(saved(1)[0]).toMatchObject({ maxInputTokens: 1048576, maxOutputTokens: 4096 });
    // 非正整数留在输入里，问题指向它自己。
    fireEvent.change(input("Context window (tokens)"), { target: { value: "1m" } });
    expect(saved(2)[0]?.maxInputTokens).toBe("1m");
    expect(screen.getByText("maxInputTokens must be a positive integer")).toBeInTheDocument();
    // 清空就不写这个键。
    fireEvent.change(input("Context window (tokens)"), { target: { value: "" } });
    expect(saved(3)[0]).not.toHaveProperty("maxInputTokens");
  });

  it("lets a generated id follow the model until the user names it", () => {
    const { saved } = setup({ [PROFILES_ENV]: '[{"id":"glm-5-3","model":"glm-5.3"}]' });
    fireEvent.change(input("Model"), { target: { value: "GLM 5.3 Air" } });
    expect(saved()[0]?.id).toBe("glm-5-3-air");
    fireEvent.change(input("ID"), { target: { value: "mine" } });
    fireEvent.change(input("Model"), { target: { value: "GLM 5.3 Pro" } });
    expect(saved(2)[0]?.id).toBe("mine");
  });

  it("keeps the id of a pasted entry that was not made from its model", () => {
    const { saved } = setup(GLM);
    fireEvent.change(input("Model"), { target: { value: "glm-5.3-air" } });
    expect(saved()[0]?.id).toBe("glm-5.3");
  });

  it("keeps JSON that does not parse out of the draft and reports it until it parses", () => {
    const { onEnvChange, onUnparsable, saved } = setup(GLM);
    fireEvent.change(area(), { target: { value: "{" } });
    expect(area().value).toBe("{");
    expect(onEnvChange).not.toHaveBeenCalled();
    expect(onUnparsable).toHaveBeenLastCalledWith("Profile GLM-5.3: Advanced configuration must be a JSON object");
    const json = '{"maxOutputTokens": 4096, "extraBody": {"enable_thinking": false}}';
    fireEvent.change(area(), { target: { value: json } });
    expect(saved()[0]).toMatchObject({ maxOutputTokens: 4096, extraBody: { enable_thinking: false } });
    expect(onUnparsable).toHaveBeenLastCalledWith(null);
    // Typed text is shown as typed.
    expect(area().value).toBe(json);
  });

  it("leaves an unsaved JSON draft behind when the draft changes from outside", () => {
    const { onEnvChange, onUnparsable, replace } = setup(GLM);
    fireEvent.change(area(), { target: { value: "{" } });
    expect(onUnparsable).toHaveBeenLastCalledWith(expect.stringContaining("must be a JSON object"));
    replace(draft({ ...GLM, AGENTSCOPE_MAX_ITERS: "50" }));
    expect(area().value).toBe('{\n  "maxOutputTokens": 131072\n}');
    expect(onUnparsable).toHaveBeenLastCalledWith(null);
    expect(onEnvChange).not.toHaveBeenCalled();
  });

  it("edits the capabilities as toggles that are on by default", () => {
    const { saved } = setup(GLM);
    const images = screen.getByRole("switch", { name: "Images" });
    expect(images).toHaveAttribute("aria-checked", "false");
    expect(screen.getByRole("switch", { name: "Tool calls" })).toHaveAttribute("aria-checked", "true");
    // On again: the key goes, the default is true. Off: false is written.
    fireEvent.click(images);
    expect(saved()[0]).not.toHaveProperty("supportsImages");
    fireEvent.click(screen.getByRole("switch", { name: "Tool calls" }));
    expect(saved(1)[0]).toMatchObject({ supportsToolCall: false });
  });

  it("edits the thinking levels: labels, params, the default, adding and removing", () => {
    const { onUnparsable, saved } = setup(GLM);
    expect(inputs("Effort").map((e) => e.value)).toEqual(["low", "off"]);
    expect(inputs("Label").map((e) => e.value)).toEqual(["", "关闭思考"]);
    expect(inputs("Params").map((e) => e.value)).toEqual(["", '{"enable_thinking":false}']);
    // A level with a label is written as an object; one without stays a string.
    fireEvent.change(inputs("Label")[0]!, { target: { value: "Fast" } });
    expect(efforts(saved()[0])).toEqual([
      { effort: "low", label: "Fast" },
      { effort: "off", label: "关闭思考", params: { enable_thinking: false } },
    ]);
    // Params that do not parse are kept out of the draft and reported, like the advanced JSON.
    fireEvent.change(inputs("Params")[0]!, { target: { value: "{" } });
    expect(onUnparsable).toHaveBeenLastCalledWith("Profile GLM-5.3: params must be a JSON object");
    fireEvent.change(inputs("Params")[0]!, { target: { value: '{"enable_thinking": true}' } });
    expect(efforts(saved(1)[0])?.[0]).toEqual({ effort: "low", label: "Fast", params: { enable_thinking: true } });
    expect(onUnparsable).toHaveBeenLastCalledWith(null);
    // The default level is picked from the menu.
    fireEvent.click(screen.getByRole("button", { name: "Default effort" }));
    fireEvent.click(screen.getByRole("option", { name: "关闭思考" }));
    expect(savedReasoning(saved(2)[0])?.defaultEffort).toBe("off");
    fireEvent.change(input("Effort param"), { target: { value: "reasoning.effort" } });
    expect(savedReasoning(saved(3)[0])?.effortParam).toBe("reasoning.effort");
    // A new level gets the first id not taken yet.
    fireEvent.click(screen.getByRole("button", { name: "Add level" }));
    expect(efforts(saved(4)[0])?.map((level) => (typeof level === "string" ? level : level.effort))).toEqual([
      "low",
      "off",
      "medium",
    ]);
    // The rows' Remove buttons follow the card's own.
    fireEvent.click(screen.getAllByRole("button", { name: "Remove" })[1]!);
    expect(efforts(saved(5)[0])?.map((level) => (typeof level === "string" ? level : level.effort))).toEqual([
      "off",
      "medium",
    ]);
    // With the last level the reasoning goes.
    fireEvent.click(screen.getAllByRole("button", { name: "Remove" })[2]!);
    fireEvent.click(screen.getAllByRole("button", { name: "Remove" })[1]!);
    expect(saved(7)[0]).not.toHaveProperty("reasoning");
    expect(screen.queryByLabelText("Effort")).not.toBeInTheDocument();
  });

  it("marks what is wrong where it is wrong, and folds an empty advanced area", () => {
    setup({
      [PROFILES_ENV]: JSON.stringify([
        { id: "", model: "" },
        { id: "qwen", provider: "azure", maxOutputTokens: 0, reasoning: { supportedEfforts: [] } },
      ]),
    });
    expect(screen.getByText("New profile")).toBeInTheDocument();
    expect(screen.getByText("ID is required")).toBeInTheDocument();
    expect(screen.getByText("Model is required")).toBeInTheDocument();
    expect(screen.getByText("Unknown provider: azure")).toBeInTheDocument();
    expect(screen.getByText("maxOutputTokens must be a positive integer")).toBeInTheDocument();
    expect(screen.getByText("reasoning.supportedEfforts cannot be empty")).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: /Advanced configuration/ })).toHaveLength(2);
    // Only the card with advanced fields shows its JSON area.
    expect(screen.getAllByLabelText("Advanced configuration")).toHaveLength(1);
  });

  it("tags the first main profile as the default and helper profiles as auxiliary", () => {
    setup({ [PROFILES_ENV]: '[{"id":"vl","auxiliary":true},{"id":"b"},{"id":"c"}]' });
    expect(screen.getByText("Auxiliary")).toBeInTheDocument();
    expect(screen.getByText("Default").parentElement).toHaveTextContent("b");
  });

  it("turning a card into a helper drops its own auxModel, and back leaves a plain main", () => {
    const { saved } = setup({
      [PROFILES_ENV]: '[{"id":"gpt","auxModel":"helper"},{"id":"helper","auxiliary":true}]',
    });
    const role = () => screen.getAllByRole("switch", { name: "Auxiliary" });
    expect(role()[0]).toHaveAttribute("aria-checked", "false");
    expect(role()[1]).toHaveAttribute("aria-checked", "true");
    // On: auxiliary is written and the card's own auxModel goes with it (a helper runs no helper).
    fireEvent.click(role()[0]!);
    expect(saved()[0]).toEqual({ id: "gpt", auxiliary: true });
    expect(saved()[1]).toEqual({ id: "helper", auxiliary: true });
    // Off: a plain main again, without the dropped auxModel.
    fireEvent.click(role()[0]!);
    expect(saved(1)[0]).toEqual({ id: "gpt" });
  });

  it("adds a profile next to the others and removes one", () => {
    const { saved } = setup({
      [PROFILES_ENV]: '[{"id":"qwen","model":"qwen3-coder-plus"},{"id":"gpt","model":"gpt-4.1"}]',
    });
    expect(screen.getAllByText("Default")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Add provider" }));
    expect(saved()[2]).toEqual({ id: "new-model" });
    // Until something is typed, the card is named after its placeholder id.
    expect(screen.getByText("new-model")).toBeInTheDocument();
    fireEvent.change(inputs("Model")[2]!, { target: { value: "DeepSeek Chat" } });
    expect(saved(1).map((p) => p.id)).toEqual(["qwen", "gpt", "deepseek-chat"]);
    fireEvent.click(screen.getAllByRole("button", { name: "Remove" })[0]!);
    expect(saved(2).map((p) => p.id)).toEqual(["gpt", "deepseek-chat"]);
  });

  it("reports a profiles variable it cannot show instead of cards", () => {
    setup({ [PROFILES_ENV]: "nope" });
    expect(screen.getByRole("alert")).toHaveTextContent("AGENTSCOPE_MODEL_PROFILES is not valid JSON");
    expect(screen.queryByRole("button", { name: "Add provider" })).not.toBeInTheDocument();
  });
});
