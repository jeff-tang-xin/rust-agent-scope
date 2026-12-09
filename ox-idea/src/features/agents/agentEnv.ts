/**
 * Pure helpers for the env text of the built-in agent settings: `NAME=value` pairs in
 * one field ↔ a record. The field is the staged draft; the model profiles and the raw
 * text are two views of it.
 */
import { tx } from "@/platform/i18n";

/** `NAME=value` pairs separated by `;` or new lines. */
export function parseEnv(text: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const raw of text.split(/[;\n]/)) {
    const pair = raw.trim();
    if (!pair) continue;
    const eq = pair.indexOf("=");
    const key = eq < 0 ? "" : pair.slice(0, eq).trim();
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(key)) throw new Error(tx`Expected NAME=value: ${pair}`);
    env[key] = pair.slice(eq + 1).trim();
  }
  return env;
}

export const formatEnv = (env: Record<string, string>) =>
  Object.entries(env)
    .map(([k, v]) => `${k}=${v}`)
    .join("; ");

/** parseEnv that tolerates a staged draft with invalid entries instead of throwing. */
export function safeParseEnv(text: string): Record<string, string> | null {
  try {
    return parseEnv(text);
  } catch {
    return null;
  }
}
