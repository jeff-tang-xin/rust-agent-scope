/**
 * Pure helpers for the OX agent's model profiles: profile objects ↔ env entries ↔ the
 * JSON of a card's advanced text area, and the checks that keep a list saveable. The
 * JSON is shaped like WorkBuddy's models.json (camelCase; an entry can be pasted as
 * is) and is read by the backend's `profiles_from_env` (agentscope-acp `profile.rs`).
 */
import { tx } from "@/platform/i18n";

/** One JSON array of profiles: the model configuration of the in-process OX agent. */
export const PROFILES_ENV = "AGENTSCOPE_MODEL_PROFILES";

/**
 * The single group of variables before profiles existed (`AGENTSCOPE_PROVIDER` is
 * dashscope when unset). Read as one `default` profile; removed once profiles are saved.
 */
export const LEGACY_MODEL_ENV = [
  "AGENTSCOPE_PROVIDER",
  "AGENTSCOPE_API_KEY",
  "AGENTSCOPE_MODEL",
  "AGENTSCOPE_BASE_URL",
  "AGENTSCOPE_EXTRA_BODY",
] as const;

/** The protocol adapters the backend builds a model for (the values of `provider`). */
export const MODEL_PROVIDERS = ["dashscope", "openai", "anthropic", "gemini", "ollama"] as const;
/** The adapter of a profile that does not name one. */
export const DEFAULT_PROVIDER = "openai";
/** The adapter of the old single group when `AGENTSCOPE_PROVIDER` is unset. */
const LEGACY_PROVIDER = "dashscope";

/**
 * One profile as its card edits it. The input fields ({@link FIELDS}) are strings,
 * empty when unset; every other key is kept as written for the backend and for the
 * card's controls: `apiKeyEnv`, `extraBody`, `supportsToolCall`, `supportsImages`,
 * `supportsReasoning`, `reasoning`, `onlyReasoning`, `canDisableThinking`,
 * `maxInputTokens`, `maxOutputTokens`, `temperature`, `auxModel`, `auxiliary`.
 */
export interface ModelProfile {
  /** Stable id: the value of the composer's model option. Unique, not empty. */
  id: string;
  /** Display name; empty shows the model. */
  name: string;
  /** Vendor label, shown only. */
  vendor: string;
  /** Protocol adapter; empty reads as {@link DEFAULT_PROVIDER}. */
  provider: string;
  /** Model name; empty reads as the id. */
  model: string;
  /** Endpoint; empty is the adapter's own. */
  url: string;
  /** Plain key, with the trust level of the env variables; empty when `apiKeyEnv` names one. */
  apiKey: string;
  [key: string]: unknown;
}

/** One thinking level (`reasoning.supportedEfforts` item) as its row edits it. */
export interface Effort {
  /** The level's id: the value of the composer's thought-level option. */
  effort: string;
  /** Menu text; empty shows the effort. */
  label: string;
  /** Vendor parameters sent with the level (a JSON object), or whatever was pasted. */
  params?: unknown;
  [key: string]: unknown;
}

/** `reasoning`: the thought-level menu of the composer. Without it, the menu does not appear. */
export interface Reasoning {
  /** The level a session starts with; empty is the first one. */
  defaultEffort: string;
  /** The parameter a level written as a string is sent as: `"low"` → `{ effortParam: "low" }`. */
  effortParam: string;
  /** In menu order; never empty once saved. */
  supportedEfforts: Effort[];
  [key: string]: unknown;
}

/** The keys edited as inputs; one of them written elsewhere is ignored (the input wins). */
const FIELDS = ["id", "name", "vendor", "provider", "model", "url", "apiKey"] as const;
const FIELD_SET: ReadonlySet<string> = new Set(FIELDS);
export type ProfileField = (typeof FIELDS)[number];

/** The keys the card edits with toggles; the advanced text area leaves them out. */
const TOGGLE_KEYS = ["supportsToolCall", "supportsImages", "supportsReasoning"] as const;
const TOGGLE_SET: ReadonlySet<string> = new Set(TOGGLE_KEYS);

/** The keys the card edits with a number input; a number in the saved JSON, text in the input. */
const NUMBER_KEYS = ["maxInputTokens"] as const;
const NUMBER_SET: ReadonlySet<string> = new Set(NUMBER_KEYS);

const EFFORT_SET: ReadonlySet<string> = new Set(["effort", "label", "params"]);
const REASONING_SET: ReadonlySet<string> = new Set(["defaultEffort", "effortParam", "supportedEfforts"]);

/** The keys written first, in this order; the rest follow as they came. */
const KEY_ORDER = [
  "id",
  "name",
  "vendor",
  "provider",
  "model",
  "url",
  "apiKey",
  "apiKeyEnv",
  "extraBody",
  "supportsToolCall",
  "supportsImages",
  "supportsReasoning",
  "reasoning",
  "onlyReasoning",
  "canDisableThinking",
  "maxInputTokens",
  "maxOutputTokens",
  "temperature",
  "auxModel",
  "auxiliary",
] as const;

const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);
const isSet = (v: unknown) => v !== undefined && v !== null;
/** Unset, or a string of blanks: left out of the saved JSON. */
const blank = (v: unknown) => !isSet(v) || (typeof v === "string" && !v.trim());
/** A scalar as text; anything else counts as absent. */
const scalarText = (v: unknown) =>
  typeof v === "string" ? v : typeof v === "number" || typeof v === "boolean" ? String(v) : "";

/** `Qwen3 Coder Plus` → `qwen3-coder-plus`; `profile` when nothing is left. */
export function slug(value: string): string {
  return (
    value
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "") || "profile"
  );
}

/** The id of a profile before anything is typed into it. */
const NEW_ID = "new-model";

/** `base`, else `base-2`, `base-3`…: clear of the ids in `taken`. */
function freeId(base: string, taken: readonly string[]): string {
  const used = new Set(taken);
  let id = base;
  for (let n = 2; used.has(id); n++) id = `${base}-${n}`;
  return id;
}

/** Whether the id is still the editor's (the placeholder, or made from the model), so it follows the model. */
const isGenerated = (p: ModelProfile) => {
  const id = p.id.trim();
  const made = [NEW_ID, ...(p.model.trim() ? [slug(p.model)] : [])];
  return made.some((base) => id === base || new RegExp(`^${base}-\\d+$`).test(id));
};

/** `source` with its keys in the written order. */
function orderProfile(source: Record<string, unknown>): ModelProfile {
  const out: Record<string, unknown> = {};
  for (const key of KEY_ORDER) if (Object.hasOwn(source, key)) out[key] = source[key];
  for (const [key, value] of Object.entries(source)) if (!Object.hasOwn(out, key)) out[key] = value;
  return out as ModelProfile;
}

/** The profile as a card shows it: input fields as text (absent ones empty), keys ordered. */
function readProfile(value: Record<string, unknown>): ModelProfile {
  return orderProfile({
    ...value,
    id: scalarText(value.id),
    name: scalarText(value.name),
    vendor: scalarText(value.vendor),
    provider: scalarText(value.provider),
    model: scalarText(value.model),
    url: scalarText(value.url),
    apiKey: scalarText(value.apiKey),
  });
}

/** A level as it is saved: a string while it is only an effort, else the object. */
function writtenEffort(e: Effort): string | Record<string, unknown> {
  const extras = Object.fromEntries(Object.entries(e).filter(([key]) => !EFFORT_SET.has(key) && !blank(e[key])));
  if (!e.label.trim() && blank(e.params) && !Object.keys(extras).length) return e.effort.trim();
  const out: Record<string, unknown> = { effort: e.effort.trim() };
  if (e.label.trim()) out.label = e.label;
  if (!blank(e.params)) out.params = e.params;
  return { ...out, ...extras };
}

function writtenReasoning(r: Reasoning): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (r.defaultEffort.trim()) out.defaultEffort = r.defaultEffort.trim();
  if (r.effortParam.trim()) out.effortParam = r.effortParam.trim();
  out.supportedEfforts = r.supportedEfforts.map(writtenEffort);
  for (const [key, value] of Object.entries(r)) if (!REASONING_SET.has(key) && !blank(value)) out[key] = value;
  return out;
}

/** The profile as it is saved: keys in the written order, unset and blank ones left out. */
function writtenProfile(p: ModelProfile): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(orderProfile(p))) {
    if (blank(value)) continue;
    if (key === "id") out.id = p.id.trim();
    else if (key === "reasoning") out.reasoning = isRecord(value) ? writtenReasoning(readReasoning(value)) : value;
    else out[key] = value;
  }
  return out;
}

export interface ModelProfiles {
  profiles: ModelProfile[];
  /** Read from the old single group of variables; not written as profiles yet. */
  legacy: boolean;
  /** Why `AGENTSCOPE_MODEL_PROFILES` cannot be shown as cards; null when it can. */
  problem: string | null;
}

/** The value of the variable `name`, found whatever its case (as the backend's `var` does). */
function envValue(env: Record<string, string>, name: string): string {
  const key = Object.keys(env).find((k) => k.toUpperCase() === name);
  return key === undefined ? "" : (env[key] ?? "");
}

/**
 * The profiles the env configures, read as the backend reads them: the profiles
 * variable, else the old single group as one `default` profile, else none.
 */
export function profilesFromEnv(env: Record<string, string>): ModelProfiles {
  const name = PROFILES_ENV;
  const raw = envValue(env, name);
  if (raw.trim()) {
    let value: unknown;
    try {
      value = JSON.parse(raw);
    } catch {
      return { profiles: [], legacy: false, problem: tx`${name} is not valid JSON` };
    }
    if (!Array.isArray(value) || !value.every(isRecord))
      return { profiles: [], legacy: false, problem: tx`${name} must be a JSON array of profile objects` };
    return { profiles: value.map(readProfile), legacy: false, problem: null };
  }
  const one = (key: string) => envValue(env, key);
  if (!LEGACY_MODEL_ENV.some((key) => one(key).trim())) return { profiles: [], legacy: false, problem: null };
  const extra = parseAdvanced(one("AGENTSCOPE_EXTRA_BODY"));
  return {
    profiles: [
      readProfile({
        id: "default",
        // Unset means dashscope; an extra_body that is not a JSON object is skipped, as the backend skips it.
        provider: one("AGENTSCOPE_PROVIDER") || LEGACY_PROVIDER,
        model: one("AGENTSCOPE_MODEL"),
        apiKey: one("AGENTSCOPE_API_KEY"),
        url: one("AGENTSCOPE_BASE_URL"),
        ...(extra.ok && Object.keys(extra.fields).length ? { extraBody: extra.fields } : {}),
      }),
    ],
    legacy: true,
    problem: null,
  };
}

/**
 * The value of the profiles variable: compact JSON on one line. The env text splits
 * entries at `;` and line breaks, so a `;` inside a value is written as its JSON escape.
 */
export function profilesJson(profiles: readonly ModelProfile[]): string {
  return JSON.stringify(profiles.map(writtenProfile)).replace(/;/g, "\\u003b");
}

const MODEL_KEYS = new Set<string>([PROFILES_ENV, ...LEGACY_MODEL_ENV].map((key) => key.toUpperCase()));

/**
 * The env with its model configuration replaced by `profiles`: one variable, the old
 * single group removed. The other variables keep their place; the profiles variable
 * takes the slot of the key it replaces.
 */
export function withProfiles(env: Record<string, string>, profiles: readonly ModelProfile[]): Record<string, string> {
  const entries: [string, string][] = [];
  let slot = -1;
  for (const [key, value] of Object.entries(env)) {
    if (MODEL_KEYS.has(key.toUpperCase())) slot = slot < 0 ? entries.length : slot;
    else entries.push([key, value]);
  }
  if (profiles.length) entries.splice(slot < 0 ? entries.length : slot, 0, [PROFILES_ENV, profilesJson(profiles)]);
  return Object.fromEntries(entries);
}

/** A new profile with nothing filled in; its id is clear of `takenIds` and follows the model. */
export function newProfile(takenIds: readonly string[] = []): ModelProfile {
  return orderProfile({
    id: freeId(NEW_ID, takenIds),
    name: "",
    vendor: "",
    provider: "",
    model: "",
    url: "",
    apiKey: "",
  });
}

/**
 * The profile with one input changed. While its id is still the editor's, the id
 * follows the model, dodging the other profiles' ids (`takenIds`).
 */
export function setField(
  p: ModelProfile,
  field: ProfileField,
  value: string,
  takenIds: readonly string[] = [],
): ModelProfile {
  const next = orderProfile({ ...p, [field]: value });
  if (field === "model" && isGenerated(p)) next.id = freeId(value.trim() ? slug(value) : NEW_ID, takenIds);
  return next;
}

/** The card's text for `maxInputTokens` (the context window, in tokens): blank when unset. */
export const maxInputTokensOf = (p: ModelProfile) => scalarText(p.maxInputTokens);

/**
 * The profile with its context window changed: blank unsets it, a positive integer is
 * saved as a number; anything else is kept as written so the checks can point at it.
 */
export function setMaxInputTokens(p: ModelProfile, text: string): ModelProfile {
  const value = text.trim();
  if (!value) return setKey(p, "maxInputTokens", undefined);
  return setKey(p, "maxInputTokens", /^\d+$/.test(value) && Number(value) > 0 ? Number(value) : value);
}

/** The adapter the backend builds the model with. */
export const providerOf = (p: ModelProfile) => p.provider.trim() || DEFAULT_PROVIDER;
/** The model name the backend sends; the id when there is none. */
export const modelOf = (p: ModelProfile) => p.model.trim() || p.id.trim();
/** The card's title: the display name, else the model. */
export const profileTitle = (p: ModelProfile) => p.name.trim() || modelOf(p);
/** `auxiliary: true`: a helper profile that the model menu leaves out. */
export const isAuxiliary = (p: ModelProfile) => p.auxiliary === true;
/** The `auxModel` a card edits: the id of the profile that runs lightweight jobs for this one. */
export const auxModelOf = (p: ModelProfile) => (typeof p.auxModel === "string" ? p.auxModel.trim() : "");

/** Whether `key` of the profile is edited as text: not an input's, and not a control's (a `reasoning` the levels cannot show is text). */
const isText = (p: ModelProfile, key: string) =>
  !FIELD_SET.has(key) &&
  !TOGGLE_SET.has(key) &&
  !NUMBER_SET.has(key) &&
  !(key === "reasoning" && isRecord(p.reasoning));

/** Everything the advanced text area shows and edits. */
export function advancedOf(p: ModelProfile): Record<string, unknown> {
  return Object.fromEntries(Object.entries(p).filter(([key]) => isText(p, key)));
}

/** The advanced fields as written: equal keys mean equal advanced fields. */
export const advancedKey = (p: ModelProfile) => JSON.stringify(advancedOf(p));
export const formatAdvanced = (p: ModelProfile) => JSON.stringify(advancedOf(p), null, 2);

export type AdvancedText = { ok: true; fields: Record<string, unknown> } | { ok: false; message: string };

/** The text of the advanced area: blank adds nothing; anything but a JSON object is refused, with `invalid` as the reason. */
export function parseAdvanced(
  source: string,
  invalid = tx`Advanced configuration must be a JSON object`,
): AdvancedText {
  if (!source.trim()) return { ok: true, fields: {} };
  try {
    const value: unknown = JSON.parse(source);
    if (isRecord(value)) return { ok: true, fields: value };
  } catch {
    // Reported like a value that is not an object.
  }
  return { ok: false, message: invalid };
}

/** The profile with `fields` as its advanced fields. Keys of the inputs and the toggles among them are ignored: those controls win. */
export function withAdvanced(p: ModelProfile, fields: Record<string, unknown>): ModelProfile {
  const kept = Object.fromEntries(
    Object.entries(fields).filter(([key]) => !FIELD_SET.has(key) && !TOGGLE_SET.has(key) && !NUMBER_SET.has(key)),
  );
  // The toggles' and the number inputs' keys stay theirs, and so does a reasoning the levels edit; one they cannot
  // show is text until it is an object.
  const controls = Object.fromEntries(
    Object.entries(p).filter(
      ([key]) => TOGGLE_SET.has(key) || NUMBER_SET.has(key) || (key === "reasoning" && isRecord(p.reasoning)),
    ),
  );
  return orderProfile({ ...kept, ...controls, ...Object.fromEntries(FIELDS.map((key) => [key, p[key]])) });
}

/** The profile with one advanced key replaced; `undefined` unsets it. */
export function setKey(p: ModelProfile, key: string, value: unknown): ModelProfile {
  const next: Record<string, unknown> = { ...p };
  if (value === undefined) delete next[key];
  else next[key] = value;
  return orderProfile(next);
}

/** A level as its row shows it: a string is an effort alone; an object keeps what else it holds. */
function readEffort(item: unknown): Effort {
  if (!isRecord(item)) return { effort: scalarText(item), label: "" };
  return {
    ...item,
    effort: scalarText(item.effort),
    label: scalarText(item.label),
    ...(isSet(item.params) ? { params: item.params } : {}),
  };
}

function readReasoning(value: Record<string, unknown>): Reasoning {
  const levels: unknown = value.supportedEfforts;
  return {
    ...value,
    defaultEffort: scalarText(value.defaultEffort),
    effortParam: scalarText(value.effortParam),
    supportedEfforts: Array.isArray(levels) ? levels.map(readEffort) : [],
  };
}

/** `reasoning` as the levels edit it; null without one, or with one they cannot show. */
export function reasoningOf(p: ModelProfile): Reasoning | null {
  return isRecord(p.reasoning) ? readReasoning(p.reasoning) : null;
}

const emptyReasoning = (): Reasoning => ({ defaultEffort: "", effortParam: "", supportedEfforts: [] });

/** `reasoning` replaced by `r`; without levels there is no reasoning to send. */
function withReasoning(p: ModelProfile, r: Reasoning): ModelProfile {
  return r.supportedEfforts.length ? orderProfile({ ...p, reasoning: r }) : setKey(p, "reasoning", undefined);
}

/** The profile with the default level and / or the level parameter changed. */
export function setReasoning(
  p: ModelProfile,
  patch: Partial<Pick<Reasoning, "defaultEffort" | "effortParam">>,
): ModelProfile {
  return withReasoning(p, { ...(reasoningOf(p) ?? emptyReasoning()), ...patch });
}

const EFFORT_IDS = ["low", "medium", "high"];

/** `low`, `medium`, `high`, then `level-4`…: the first level id not among `efforts`. */
export function nextEffortId(efforts: readonly Effort[]): string {
  const taken = new Set(efforts.map((e) => e.effort.trim()));
  const known = EFFORT_IDS.find((id) => !taken.has(id));
  if (known) return known;
  let n = EFFORT_IDS.length + 1;
  while (taken.has(`level-${n}`)) n++;
  return `level-${n}`;
}

/** The profile with one more level at the end of the menu. */
export function addEffort(p: ModelProfile): ModelProfile {
  const r = reasoningOf(p) ?? emptyReasoning();
  return withReasoning(p, {
    ...r,
    supportedEfforts: [...r.supportedEfforts, { effort: nextEffortId(r.supportedEfforts), label: "" }],
  });
}

/** The profile with level `index` changed. */
export function setEffort(p: ModelProfile, index: number, patch: Partial<Effort>): ModelProfile {
  const r = reasoningOf(p);
  if (!r?.supportedEfforts[index]) return p;
  return withReasoning(p, {
    ...r,
    supportedEfforts: r.supportedEfforts.map((effort, i) => (i === index ? { ...effort, ...patch } : effort)),
  });
}

/** The profile without level `index`; with the last one the reasoning goes, and a default that pointed at it too. */
export function removeEffort(p: ModelProfile, index: number): ModelProfile {
  const r = reasoningOf(p);
  if (!r?.supportedEfforts[index]) return p;
  const removed = r.supportedEfforts[index].effort.trim();
  return withReasoning(p, {
    ...r,
    defaultEffort: r.defaultEffort.trim() === removed ? "" : r.defaultEffort,
    supportedEfforts: r.supportedEfforts.filter((_, i) => i !== index),
  });
}

/** A problem shown at one place of a card (`index`: the level row it is about). */
export interface ProfileProblem {
  field: "id" | "model" | "provider" | "capabilities" | "reasoning" | "effort" | "maxInputTokens" | "advanced";
  index?: number;
  /** Which input it is about: one of the level row, or the default level. */
  input?: "effort" | "params" | "defaultEffort";
  message: string;
}

const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
const positiveInteger = (v: unknown) => typeof v === "number" && Number.isInteger(v) && v > 0;

/** What is wrong with a profile's `reasoning`, read as the backend reads it. */
function reasoningProblems(p: ModelProfile): ProfileProblem[] {
  const raw: unknown = p.reasoning;
  if (!isSet(raw)) return [];
  if (!isRecord(raw)) return [{ field: "reasoning", message: tx`reasoning must be a JSON object` }];
  const levels: unknown = raw.supportedEfforts;
  if (!Array.isArray(levels)) return [{ field: "reasoning", message: tx`reasoning.supportedEfforts must be an array` }];
  const out: ProfileProblem[] = [];
  if (!levels.length) out.push({ field: "reasoning", message: tx`reasoning.supportedEfforts cannot be empty` });
  // `supportsReasoning: false` switches the levels off: what they hold then is not checked, as on the backend.
  if (p.supportsReasoning === false) return out;
  const ids = new Set<string>();
  levels.forEach((level: unknown, i: number) => {
    const n = i + 1;
    const effort = (typeof level === "string" ? level : isRecord(level) ? scalarText(level.effort) : "").trim();
    if (!effort) {
      const message =
        typeof level === "string" || isRecord(level)
          ? tx`Effort is required`
          : tx`reasoning level ${n} must be a string or an object`;
      out.push({ field: "effort", index: i, input: "effort", message });
      return;
    }
    if (ids.has(effort))
      out.push({ field: "effort", index: i, input: "effort", message: tx`Effort ${effort} is listed twice` });
    ids.add(effort);
    const params = isRecord(level) ? level.params : undefined;
    if (isSet(params) && !isRecord(params))
      out.push({ field: "effort", index: i, input: "params", message: tx`params must be a JSON object` });
  });
  const wanted = scalarText(raw.defaultEffort).trim();
  if (wanted && !ids.has(wanted))
    out.push({
      field: "reasoning",
      input: "defaultEffort",
      message: tx`defaultEffort ${wanted} is not one of the efforts`,
    });
  return out;
}

/** What is wrong with a profile's advanced fields, in the order they are written. */
function advancedProblems(p: ModelProfile, all: readonly ModelProfile[]): ProfileProblem[] {
  const out: ProfileProblem[] = [];
  const add = (message: string) => out.push({ field: "advanced", message });
  if (isSet(p.extraBody) && !isRecord(p.extraBody)) add(tx`extraBody must be a JSON object`);
  const keyEnv = p.apiKeyEnv;
  if (isSet(keyEnv) && !(typeof keyEnv === "string" && ENV_NAME.test(keyEnv)))
    add(tx`apiKeyEnv must be an environment variable name`);
  for (const key of TOGGLE_KEYS)
    if (isSet(p[key]) && typeof p[key] !== "boolean")
      out.push({ field: "capabilities", message: tx`${key} must be true or false` });
  for (const key of ["onlyReasoning", "canDisableThinking", "auxiliary"])
    if (isSet(p[key]) && typeof p[key] !== "boolean") add(tx`${key} must be true or false`);
  if (isSet(p.maxInputTokens) && !positiveInteger(p.maxInputTokens))
    out.push({ field: "maxInputTokens", message: tx`maxInputTokens must be a positive integer` });
  if (isSet(p.maxOutputTokens) && !positiveInteger(p.maxOutputTokens))
    add(tx`maxOutputTokens must be a positive integer`);
  if (
    isSet(p.temperature) &&
    !(typeof p.temperature === "number" && Number.isFinite(p.temperature) && p.temperature >= 0)
  )
    add(tx`temperature must be 0 or more`);
  const aux = p.auxModel;
  if (!blank(aux)) {
    const id = typeof aux === "string" ? aux.trim() : "";
    const target = all.find((other) => other.id.trim() === id);
    if (!id) add(tx`auxModel must be a profile id`);
    else if (id === p.id.trim()) add(tx`auxModel must not be the profile itself`);
    else if (!target) add(tx`auxModel ${id} does not exist`);
    else if (target.supportsImages === false) add(tx`auxModel ${id} must support images`);
  }
  return [...out, ...reasoningProblems(p)];
}

/**
 * What keeps each profile from being saved, in the order of `profiles` (empty for a
 * valid one): the backend refuses the whole list over one bad profile.
 */
export function validateProfiles(profiles: readonly ModelProfile[]): ProfileProblem[][] {
  const ids = new Map<string, number>();
  for (const p of profiles) {
    const id = p.id.trim();
    if (id) ids.set(id, (ids.get(id) ?? 0) + 1);
  }
  return profiles.map((p) => {
    const id = p.id.trim();
    const out: ProfileProblem[] = [];
    if (!id) out.push({ field: "id", message: tx`ID is required` });
    else if ((ids.get(id) ?? 0) > 1) out.push({ field: "id", message: tx`Duplicate ID: ${id}` });
    if (!modelOf(p)) out.push({ field: "model", message: tx`Model is required` });
    const provider = p.provider.trim();
    if (provider && !(MODEL_PROVIDERS as readonly string[]).includes(provider))
      out.push({ field: "provider", message: tx`Unknown provider: ${provider}` });
    return [...out, ...advancedProblems(p, profiles)];
  });
}

/** What is wrong with the list as a whole; null when nothing is. */
export function listProblem(profiles: readonly ModelProfile[]): string | null {
  return profiles.length > 0 && profiles.every(isAuxiliary)
    ? tx`At least one profile must be a main model (not auxiliary)`
    : null;
}

/** Throws when the model configuration cannot be saved: unreadable JSON, or the first bad profile (named). */
export function assertSaveableProfiles(env: Record<string, string>): void {
  const { profiles, problem } = profilesFromEnv(env);
  if (problem) throw new Error(problem);
  const whole = listProblem(profiles);
  if (whole) throw new Error(whole);
  for (const [i, problems] of validateProfiles(profiles).entries()) {
    const first = problems[0];
    if (!first) continue;
    const id = profiles[i]?.id.trim() || String(i + 1);
    const message = first.message;
    throw new Error(tx`Profile ${id}: ${message}`);
  }
}
