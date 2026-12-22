import { describe, expect, it } from "vitest";
import {
  addEffort,
  advancedKey,
  assertSaveableProfiles,
  formatAdvanced,
  listProblem,
  maxInputTokensOf,
  modelOf,
  newProfile,
  parseAdvanced,
  profileTitle,
  profilesFromEnv,
  PROFILES_ENV,
  profilesJson,
  providerOf,
  reasoningOf,
  removeEffort,
  setEffort,
  setField,
  setKey,
  setMaxInputTokens,
  setReasoning,
  slug,
  validateProfiles,
  withAdvanced,
  withProfiles,
  type ModelProfile,
} from "./modelProfiles";

const profile = (fields: Record<string, unknown>): ModelProfile => ({
  id: "glm",
  name: "",
  vendor: "",
  provider: "",
  model: "",
  url: "",
  apiKey: "",
  ...fields,
});

/** The single group of variables from before profiles existed. */
const LEGACY = {
  AGENTSCOPE_PROVIDER: "openai",
  AGENTSCOPE_MODEL: "gpt-4.1",
  AGENTSCOPE_API_KEY: "sk-x",
  AGENTSCOPE_BASE_URL: "https://api.example.com/v1",
  AGENTSCOPE_EXTRA_BODY: '{"reasoning_effort":"low"}',
};

const none = { profiles: [], legacy: false, problem: null };

/** WorkBuddy's shape, as pasted. */
const GLM = {
  id: "glm-5.3",
  name: "GLM-5.3",
  vendor: "GLM Coding Plan",
  url: "https://open.bigmodel.cn/api/coding/paas/v4",
  apiKey: "sk-glm",
  supportsImages: false,
  reasoning: {
    defaultEffort: "max",
    effortParam: "reasoning_effort",
    supportedEfforts: ["low", "max", { effort: "off", label: "关闭思考", params: { enable_thinking: false } }],
  },
  maxInputTokens: 1000000,
  temperature: 0,
};

describe("profilesFromEnv", () => {
  it("reads nothing when no model variable is set", () => {
    expect(profilesFromEnv({})).toEqual(none);
    expect(profilesFromEnv({ AGENTSCOPE_MAX_ITERS: "50" })).toEqual(none);
  });

  it("folds the old single group into one default profile", () => {
    expect(profilesFromEnv({ ...LEGACY, AGENTSCOPE_MAX_ITERS: "50" })).toEqual({
      profiles: [
        profile({
          id: "default",
          provider: "openai",
          model: "gpt-4.1",
          apiKey: "sk-x",
          url: "https://api.example.com/v1",
          extraBody: { reasoning_effort: "low" },
        }),
      ],
      legacy: true,
      problem: null,
    });
  });

  it("reads the old group's provider as dashscope when unset, and skips an extra_body that is not an object", () => {
    expect(profilesFromEnv({ AGENTSCOPE_MODEL: "qwen-max", AGENTSCOPE_EXTRA_BODY: "[1]" })).toEqual({
      profiles: [profile({ id: "default", provider: "dashscope", model: "qwen-max" })],
      legacy: true,
      problem: null,
    });
  });

  it("reads a pasted WorkBuddy entry as written, in every key", () => {
    const { profiles, legacy, problem } = profilesFromEnv({ [PROFILES_ENV]: JSON.stringify([GLM]) });
    expect([legacy, problem]).toEqual([false, null]);
    expect(profiles).toEqual([profile({ ...GLM, provider: "", model: "" })]);
    expect(providerOf(profiles[0]!)).toBe("openai");
    expect(modelOf(profiles[0]!)).toBe("glm-5.3");
  });

  it("reports a profiles variable that is not a JSON array of objects instead of showing cards", () => {
    expect(profilesFromEnv({ [PROFILES_ENV]: "nope" })).toEqual({
      profiles: [],
      legacy: false,
      problem: "AGENTSCOPE_MODEL_PROFILES is not valid JSON",
    });
    for (const text of ['{"id":"a"}', "[1]"])
      expect(profilesFromEnv({ [PROFILES_ENV]: text }).problem).toBe(
        "AGENTSCOPE_MODEL_PROFILES must be a JSON array of profile objects",
      );
  });

  it("finds the variables whatever their case, as the backend does", () => {
    expect(profilesFromEnv({ agentscope_model: "qwen-max" }).profiles).toEqual([
      profile({ id: "default", provider: "dashscope", model: "qwen-max" }),
    ]);
  });
});

describe("withProfiles", () => {
  it("writes one compact variable in place of the old single group, leaving the other variables alone", () => {
    const next = withProfiles(
      { AGENTSCOPE_MODEL: "gpt-4.1", AGENTSCOPE_MAX_ITERS: "50", AGENTSCOPE_API_KEY: "sk-x", OTHER: "1" },
      [profile({ model: "glm-5.3" })],
    );
    expect(next).toEqual({
      [PROFILES_ENV]: '[{"id":"glm","model":"glm-5.3"}]',
      AGENTSCOPE_MAX_ITERS: "50",
      OTHER: "1",
    });
    expect(Object.keys(next)).toEqual([PROFILES_ENV, "AGENTSCOPE_MAX_ITERS", "OTHER"]);
  });

  it("leaves blank inputs out and writes the keys in a fixed order", () => {
    const next = withProfiles({}, [
      profile({
        name: "GLM",
        provider: "openai",
        apiKeyEnv: "ZHIPU_API_KEY",
        extraBody: { enable_thinking: false },
        temperature: 0.3,
        maxOutputTokens: 131072,
        future: true,
      }),
    ]);
    expect(next[PROFILES_ENV]).toBe(
      '[{"id":"glm","name":"GLM","provider":"openai","apiKeyEnv":"ZHIPU_API_KEY","extraBody":{"enable_thinking":false},' +
        '"maxOutputTokens":131072,"temperature":0.3,"future":true}]',
    );
  });

  it("writes a pasted entry back as it came, keys and all", () => {
    expect(profilesJson([profile(GLM)])).toBe(JSON.stringify([GLM]));
  });

  it("writes a semicolon inside a value as a JSON escape, so it cannot split the env text", () => {
    const next = withProfiles({}, [profile({ extraBody: { stop: "a;b" } })]);
    expect(next[PROFILES_ENV]).not.toContain(";");
    expect(profilesFromEnv(next).profiles).toEqual([profile({ extraBody: { stop: "a;b" } })]);
  });

  it("removes the variable with the last profile", () => {
    expect(withProfiles({ OTHER: "1", [PROFILES_ENV]: "[]" }, [])).toEqual({ OTHER: "1" });
  });

  it("reads back what it wrote", () => {
    const list = [profile(GLM), newProfile(["glm-5.3"])];
    expect(profilesFromEnv(withProfiles({ AGENTSCOPE_MAX_ITERS: "50" }, list))).toEqual({
      profiles: list,
      legacy: false,
      problem: null,
    });
  });
});

describe("defaults and ids", () => {
  it("slug", () => {
    expect(slug("Qwen3 Coder Plus")).toBe("qwen3-coder-plus");
    expect(slug("  gpt://4.1 ")).toBe("gpt-4-1");
    expect(slug("模型")).toBe("profile");
  });

  it("the model falls back to the id, the adapter to openai, the title to the model", () => {
    const p = profile({});
    expect([modelOf(p), providerOf(p), profileTitle(p)]).toEqual(["glm", "openai", "glm"]);
    expect(profileTitle(profile({ name: " GLM " }))).toBe("GLM");
    expect(profileTitle(profile({ id: " ", name: " " }))).toBe("");
  });

  it("lets the id follow the model until the user names it", () => {
    let p = newProfile();
    expect(p.id).toBe("new-model");
    p = setField(p, "model", "GLM 5.3");
    expect(p.id).toBe("glm-5-3");
    p = setField(p, "model", "GLM 5.3 Air");
    expect(p.id).toBe("glm-5-3-air");
    p = setField(p, "id", "mine");
    expect(setField(p, "model", "gpt-4.1").id).toBe("mine");
    // Clearing the model of a generated profile gives the id back its placeholder.
    expect(setField(newProfile(), "model", "").id).toBe("new-model");
  });

  it("keeps the id of a pasted entry unless it was made from its model", () => {
    expect(setField(profile({ id: "glm-5.3", model: "glm-5.3" }), "model", "glm-5.3-air").id).toBe("glm-5.3");
    expect(setField(profile({ id: "gpt-4", model: "gpt-4" }), "model", "gpt-5").id).toBe("gpt-5");
  });

  it("keeps a generated id clear of the other profiles' ids, and following", () => {
    const taken = ["glm-5-3"];
    const p = setField(newProfile(taken), "model", "GLM 5.3", taken);
    expect(p.id).toBe("glm-5-3-2");
    expect(setField(p, "model", "GLM 5.3 Air", taken).id).toBe("glm-5-3-air");
  });

  it("numbers a new id past the taken ones", () => {
    expect(newProfile(["new-model", "new-model-2"]).id).toBe("new-model-3");
  });
});

describe("advanced text area", () => {
  const p = profile({
    name: "GLM",
    apiKey: "sk-1",
    extraBody: { enable_thinking: false },
    maxOutputTokens: 131072,
    supportsImages: false,
    reasoning: { supportedEfforts: ["low"] },
  });

  it("shows what has no control of its own: not the inputs, the toggles, or a reasoning the levels edit", () => {
    expect(formatAdvanced(p)).toBe(
      '{\n  "extraBody": {\n    "enable_thinking": false\n  },\n  "maxOutputTokens": 131072\n}',
    );
    expect(formatAdvanced(profile({}))).toBe("{}");
    // A reasoning the levels cannot show stays in the text, so it can be fixed there.
    expect(formatAdvanced(profile({ reasoning: "low" }))).toBe('{\n  "reasoning": "low"\n}');
  });

  it("reads blank as nothing and refuses what is not a JSON object", () => {
    expect(parseAdvanced("  ")).toEqual({ ok: true, fields: {} });
    expect(parseAdvanced('{"maxOutputTokens":8192}')).toEqual({ ok: true, fields: { maxOutputTokens: 8192 } });
    for (const text of ["[1]", "{", '"x"']) expect(parseAdvanced(text).ok).toBe(false);
  });

  it("lets the inputs and the toggles win over their keys in the JSON, and keeps the rest as written", () => {
    const next = withAdvanced(p, {
      model: "other",
      apiKey: "other",
      supportsImages: true,
      temperature: 0.3,
      future: [1],
    });
    // What the text does not hold is gone (extraBody, maxOutputTokens); the toggles' and the levels' keys are not the text's.
    expect(next).toEqual(
      profile({
        name: "GLM",
        apiKey: "sk-1",
        supportsImages: false,
        reasoning: { supportedEfforts: ["low"] },
        temperature: 0.3,
        future: [1],
      }),
    );
    expect(advancedKey(next)).not.toBe(advancedKey(p));
    // A reasoning that is not an object is the text's to fix; one the levels edit is theirs.
    expect(
      withAdvanced(profile({ reasoning: "low" }), { reasoning: { supportedEfforts: ["high"] } }).reasoning,
    ).toEqual({
      supportedEfforts: ["high"],
    });
    expect(withAdvanced(p, { reasoning: "low" }).reasoning).toEqual({ supportedEfforts: ["low"] });
  });

  it("sets and unsets one advanced key", () => {
    const on = setKey(profile({}), "supportsImages", false);
    expect(on).toEqual(profile({ supportsImages: false }));
    expect(setKey(on, "supportsImages", undefined)).toEqual(profile({}));
  });

  it("edits the context window as a number of its own, saved as a number", () => {
    let p = setMaxInputTokens(profile({}), "1048576");
    expect(p.maxInputTokens).toBe(1048576);
    expect(maxInputTokensOf(p)).toBe("1048576");
    // 一等控件：高级 JSON 不再列它，JSON 里写进来的也被控件赢；改别的字段不丢它。
    expect(formatAdvanced(p)).toBe("{}");
    expect(withAdvanced(p, { maxInputTokens: 1, temperature: 0.3 }).maxInputTokens).toBe(1048576);
    expect(setMaxInputTokens(p, " 1000000 ").maxInputTokens).toBe(1000000);
    // 非正整数原样留着，让校验指到它自己的输入框。
    p = setMaxInputTokens(p, "1m");
    expect(p.maxInputTokens).toBe("1m");
    expect(validateProfiles([p])[0]).toEqual([
      { field: "maxInputTokens", message: "maxInputTokens must be a positive integer" },
    ]);
    // 清空就不写这个键，窗口回到适配器的值。
    expect(setMaxInputTokens(p, "  ")).not.toHaveProperty("maxInputTokens");
  });
});

describe("reasoning levels", () => {
  it("reads strings and objects, keeping what else a level holds", () => {
    expect(reasoningOf(profile(GLM))).toEqual({
      defaultEffort: "max",
      effortParam: "reasoning_effort",
      supportedEfforts: [
        { effort: "low", label: "" },
        { effort: "max", label: "" },
        { effort: "off", label: "关闭思考", params: { enable_thinking: false } },
      ],
    });
    expect(
      reasoningOf(profile({ reasoning: { supportedEfforts: [{ effort: "x", note: 1 }] } }))?.supportedEfforts,
    ).toEqual([{ effort: "x", label: "", note: 1 }]);
    expect(reasoningOf(profile({}))).toBeNull();
    expect(reasoningOf(profile({ reasoning: "low" }))).toBeNull();
  });

  it("adds levels with ids of their own, and writes a level as a string while it is only an effort", () => {
    let p = addEffort(profile({}));
    p = addEffort(p);
    p = addEffort(p);
    p = addEffort(p);
    expect(reasoningOf(p)?.supportedEfforts.map((e) => e.effort)).toEqual(["low", "medium", "high", "level-4"]);
    p = setEffort(p, 1, { label: "Medium", params: { reasoning_effort: "medium" } });
    expect(JSON.parse(profilesJson([p]))[0]).toEqual({
      id: "glm",
      reasoning: {
        supportedEfforts: [
          "low",
          { effort: "medium", label: "Medium", params: { reasoning_effort: "medium" } },
          "high",
          "level-4",
        ],
      },
    });
  });

  it("removes levels, and with the last one the reasoning and a default that pointed at it", () => {
    let p = setReasoning(addEffort(addEffort(addEffort(profile({})))), {
      defaultEffort: "high",
      effortParam: "reasoning_effort",
    });
    p = removeEffort(p, 0);
    expect(reasoningOf(p)).toEqual({
      defaultEffort: "high",
      effortParam: "reasoning_effort",
      supportedEfforts: [
        { effort: "medium", label: "" },
        { effort: "high", label: "" },
      ],
    });
    p = removeEffort(p, 1);
    expect(reasoningOf(p)?.defaultEffort).toBe("");
    p = removeEffort(p, 0);
    expect(p.reasoning).toBeUndefined();
    const other = removeEffort(setReasoning(addEffort(addEffort(profile({}))), { defaultEffort: "medium" }), 1);
    expect(reasoningOf(other)?.defaultEffort).toBe("");
  });

  it("ignores levels that are not there", () => {
    const p = profile({});
    expect(setEffort(p, 0, { label: "x" })).toBe(p);
    expect(removeEffort(p, 0)).toBe(p);
  });
});

describe("validateProfiles", () => {
  const messages = (list: ModelProfile[]) => validateProfiles(list).map((problems) => problems.map((p) => p.message));

  it("requires an id that is unique, and a known adapter when one is named", () => {
    expect(
      messages([profile({ id: " ", model: "" }), profile({ id: "glm " }), profile({ provider: "azure" })]),
    ).toEqual([
      ["ID is required", "Model is required"],
      ["Duplicate ID: glm"],
      ["Duplicate ID: glm", "Unknown provider: azure"],
    ]);
    expect(messages([profile({ id: "a", provider: "openai" }), profile({ id: "b", provider: "anthropic" })])).toEqual([
      [],
      [],
    ]);
  });

  it("checks the advanced fields", () => {
    expect(
      messages([
        profile({
          extraBody: [1],
          apiKeyEnv: "not a name",
          supportsToolCall: 1,
          supportsImages: "yes",
          onlyReasoning: "no",
          maxInputTokens: 128000.5,
          maxOutputTokens: 0,
          temperature: -1,
          auxModel: "nope",
        }),
      ])[0],
    ).toEqual([
      "extraBody must be a JSON object",
      "apiKeyEnv must be an environment variable name",
      "supportsToolCall must be true or false",
      "supportsImages must be true or false",
      "onlyReasoning must be true or false",
      "maxInputTokens must be a positive integer",
      "maxOutputTokens must be a positive integer",
      "temperature must be 0 or more",
      "auxModel nope does not exist",
    ]);
    // Zero is a temperature; a helper profile must exist, support images, and not be the profile.
    expect(messages([profile({ id: "main", temperature: 0, auxModel: "vl" }), profile({ id: "vl" })])).toEqual([
      [],
      [],
    ]);
    expect(messages([profile({ id: "main", auxModel: "main" })])[0]).toEqual([
      "auxModel must not be the profile itself",
    ]);
    expect(
      messages([profile({ id: "main", auxModel: "vl" }), profile({ id: "vl", supportsImages: false })])[0],
    ).toEqual(["auxModel vl must support images"]);
  });

  it("checks the reasoning levels where they are wrong", () => {
    expect(messages([profile({ reasoning: "low" })])[0]).toEqual(["reasoning must be a JSON object"]);
    expect(messages([profile({ reasoning: { supportedEfforts: "low" } })])[0]).toEqual([
      "reasoning.supportedEfforts must be an array",
    ]);
    expect(messages([profile({ reasoning: {} })])[0]).toEqual(["reasoning.supportedEfforts must be an array"]);
    expect(messages([profile({ reasoning: { supportedEfforts: [] } })])[0]).toEqual([
      "reasoning.supportedEfforts cannot be empty",
    ]);
    const bad = profile({
      reasoning: {
        defaultEffort: "max",
        supportedEfforts: ["low", 5, { effort: " " }, { effort: "low" }, { effort: "off", params: "x" }],
      },
    });
    expect(validateProfiles([bad])[0]).toEqual([
      { field: "effort", index: 1, input: "effort", message: "reasoning level 2 must be a string or an object" },
      { field: "effort", index: 2, input: "effort", message: "Effort is required" },
      { field: "effort", index: 3, input: "effort", message: "Effort low is listed twice" },
      { field: "effort", index: 4, input: "params", message: "params must be a JSON object" },
      { field: "reasoning", input: "defaultEffort", message: "defaultEffort max is not one of the efforts" },
    ]);
    // Switched off, the levels are not looked into.
    expect(messages([profile({ ...bad, supportsReasoning: false })])[0]).toEqual([]);
  });

  it("accepts the documented shape", () => {
    const ok = profile({
      ...GLM,
      provider: "openai",
      model: "glm-5.3",
      apiKeyEnv: "ZHIPU_API_KEY",
      supportsToolCall: true,
      supportsReasoning: true,
      onlyReasoning: true,
      canDisableThinking: false,
      maxOutputTokens: 131072,
      vendor: null,
    });
    expect(messages([ok])).toEqual([[]]);
    expect(listProblem([ok, profile({ id: "vl", auxiliary: true })])).toBeNull();
    expect(listProblem([profile({ id: "vl", auxiliary: true })])).toBe(
      "At least one profile must be a main model (not auxiliary)",
    );
  });
});

describe("assertSaveableProfiles", () => {
  it("throws for the first bad profile, naming it", () => {
    const env = withProfiles({}, [profile({ id: "glm", model: "glm-5.3" }), profile({ id: "ds", provider: "x" })]);
    expect(() => assertSaveableProfiles(env)).toThrow("Profile ds: Unknown provider: x");
    expect(() => assertSaveableProfiles({ [PROFILES_ENV]: "{" })).toThrow(
      "AGENTSCOPE_MODEL_PROFILES is not valid JSON",
    );
    expect(() => assertSaveableProfiles(withProfiles({}, [profile({ auxiliary: true })]))).toThrow(
      "At least one profile must be a main model (not auxiliary)",
    );
  });

  it("passes for what can be saved: profiles, the old single group, or no model configuration", () => {
    expect(() => assertSaveableProfiles(withProfiles({}, [profile(GLM)]))).not.toThrow();
    expect(() => assertSaveableProfiles(LEGACY)).not.toThrow();
    expect(() => assertSaveableProfiles({ AGENTSCOPE_MAX_ITERS: "50" })).not.toThrow();
  });
});
