import { describe, expect, it } from "vitest";
import { formatEnv, parseEnv, safeParseEnv } from "./agentEnv";

describe("env text", () => {
  it("reads pairs split by semicolons or line breaks, keeping the value's inner separators", () => {
    expect(parseEnv("A=1; B=x=y\n  C = spaced ;\n")).toEqual({ A: "1", B: "x=y", C: "spaced" });
  });

  it("refuses an entry that is not NAME=value", () => {
    expect(() => parseEnv("A=1; broken")).toThrow("Expected NAME=value: broken");
    expect(() => parseEnv("1A=x")).toThrow("Expected NAME=value: 1A=x");
    expect(safeParseEnv("broken")).toBeNull();
    expect(safeParseEnv("A=1")).toEqual({ A: "1" });
  });

  it("round-trips through the text", () => {
    const env = { AGENTSCOPE_MAX_ITERS: "50", OTHER: "a=b" };
    expect(parseEnv(formatEnv(env))).toEqual(env);
    expect(formatEnv({})).toBe("");
  });
});
