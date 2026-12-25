/**
 * The editor for the model profiles of the OX agent's env draft, one card each: its inputs, capability
 * toggles, thinking levels and an advanced JSON area. The cards are a view of the draft
 * (`AGENTSCOPE_MODEL_PROFILES`, see `modelProfiles.ts`): every edit rewrites it, so the
 * raw variables field and Apply stay in step. Only text that cannot be saved (JSON that
 * does not parse) is kept here, and reported through `onUnparsable` so that Apply refuses
 * to drop it.
 */
import { useEffect, useMemo, useState, type ReactNode } from "react";
import clsx from "clsx";
import { tx } from "@/platform/i18n";
import { Button, Icon, IconButton, Input, Select, T, Toggle, type SelectOption } from "@/ui";
import { formatEnv } from "./agentEnv";
import {
  addEffort,
  advancedKey,
  auxModelOf,
  formatAdvanced,
  isAuxiliary,
  DEFAULT_PROVIDER,
  maxInputTokensOf,
  MODEL_PROVIDERS,
  newProfile,
  parseAdvanced,
  profileTitle,
  profilesFromEnv,
  providerOf,
  reasoningOf,
  removeEffort,
  setEffort,
  setField,
  setKey,
  setMaxInputTokens,
  setReasoning,
  validateProfiles,
  withAdvanced,
  withProfiles,
  type Effort,
  type ModelProfile,
  type ProfileField,
  type ProfileProblem,
  type Reasoning,
} from "./modelProfiles";
import styles from "./BuiltinAgents.module.css";

/** The protocol adapters of the backend; the one a profile without `provider` uses comes first. */
const PROVIDER_OPTIONS: SelectOption<string>[] = [
  { value: DEFAULT_PROVIDER, label: "Default (openai)" },
  ...MODEL_PROVIDERS.filter((p) => p !== DEFAULT_PROVIDER).map((p) => ({ value: p, label: p })),
];

/** The capability toggles of a card; checked unless the profile says `false`. */
const TOGGLES = [
  { key: "supportsToolCall", label: "Tool calls" },
  { key: "supportsImages", label: "Images" },
  { key: "supportsReasoning", label: "Reasoning" },
] as const;

/** Text typed into a JSON area that is not in the env draft: not parseable yet, or formatted by hand. */
interface CardDraft {
  /** The draft it was typed into; another text (Reset, the raw field) leaves it behind. */
  base: string;
  /** The value it was typed for, as written (`advancedKey`, or the level's params). */
  key: string;
  text: string;
  /** Why it cannot be saved, when it cannot. */
  invalid?: string;
}

/** What a card keeps outside the env draft: whether its advanced area is open, and its JSON drafts by control. */
interface CardLocal {
  advancedOpen?: boolean;
  /** By control: `advanced`, or `effort:<row>:params`. */
  drafts?: Record<string, CardDraft>;
}

const CLOSED: CardLocal = {};

const effortParams = (p: ModelProfile, row: number) => reasoningOf(p)?.supportedEfforts[row]?.params;
const paramsControl = (row: number) => `effort:${row}:params`;

export function ModelProfiles({
  env,
  envText,
  saving,
  onEnvChange,
  onUnparsable,
}: {
  env: Record<string, string>;
  /** The draft as text: what a card's JSON drafts refer to. */
  envText: string;
  saving: boolean;
  onEnvChange: (text: string) => void;
  onUnparsable: (message: string | null) => void;
}) {
  const { profiles, legacy, problem } = useMemo(() => profilesFromEnv(env), [env]);
  const problems = useMemo(() => validateProfiles(profiles), [profiles]);
  const [locals, setLocals] = useState<CardLocal[]>([]);
  const local = (i: number) => locals[i] ?? CLOSED;
  const setLocal = (i: number, update: (card: CardLocal) => CardLocal) =>
    setLocals((cards) =>
      Array.from({ length: Math.max(cards.length, i + 1) }, (_, j) =>
        j === i ? update(cards[j] ?? CLOSED) : (cards[j] ?? CLOSED),
      ),
    );
  /** The value a control's draft was typed for, as written now; a draft for another value is not shown. */
  const draftKey = (p: ModelProfile, control: string) =>
    control === "advanced" ? advancedKey(p) : JSON.stringify(effortParams(p, Number(control.split(":")[1])));
  /** Makes `next` the draft's profiles. A JSON draft belongs to the text it was typed into, so it follows ours. */
  const commit = (next: ModelProfile[], draft?: { index: number; control: string; value: Omit<CardDraft, "base"> }) => {
    const text = formatEnv(withProfiles(env, next));
    onEnvChange(text);
    setLocals((cards) =>
      cards.map((card) =>
        card.drafts
          ? {
              ...card,
              drafts: Object.fromEntries(
                Object.entries(card.drafts).map(([control, d]) => [control, { ...d, base: text }]),
              ),
            }
          : card,
      ),
    );
    if (draft)
      setLocal(draft.index, (card) => ({
        ...card,
        drafts: { ...card.drafts, [draft.control]: { ...draft.value, base: text } },
      }));
  };
  /** Keeps `text` out of the draft: shown as typed, and reported until it parses. */
  const keepDraft = (i: number, control: string, key: string, text: string, invalid: string) =>
    setLocal(i, (card) => ({ ...card, drafts: { ...card.drafts, [control]: { base: envText, key, text, invalid } } }));
  const others = (i: number) => profiles.filter((_, j) => j !== i).map((p) => p.id.trim());
  const change = (i: number, field: ProfileField, value: string) =>
    commit(profiles.map((p, j) => (j === i ? setField(p, field, value, others(i)) : p)));
  const changeMaxInputTokens = (i: number, text: string) =>
    commit(profiles.map((p, j) => (j === i ? setMaxInputTokens(p, text) : p)));
  const changeAdvanced = (i: number, text: string) => {
    const profile = profiles[i];
    if (!profile) return;
    const parsed = parseAdvanced(text);
    if (!parsed.ok) return keepDraft(i, "advanced", advancedKey(profile), text, parsed.message);
    const next = withAdvanced(profile, parsed.fields);
    commit(
      profiles.map((p, j) => (j === i ? next : p)),
      { index: i, control: "advanced", value: { key: advancedKey(next), text } },
    );
  };
  const changeParams = (i: number, row: number, text: string) => {
    const profile = profiles[i];
    if (!profile) return;
    const parsed = parseAdvanced(text, tx`params must be a JSON object`);
    if (!parsed.ok)
      return keepDraft(i, paramsControl(row), JSON.stringify(effortParams(profile, row)), text, parsed.message);
    const next = setEffort(profile, row, { params: Object.keys(parsed.fields).length ? parsed.fields : undefined });
    commit(
      profiles.map((p, j) => (j === i ? next : p)),
      { index: i, control: paramsControl(row), value: { key: JSON.stringify(effortParams(next, row)), text } },
    );
  };
  /** A JSON area with something in it starts open; an empty one folded. */
  const advancedOpen = (i: number, p: ModelProfile) => local(i).advancedOpen ?? advancedKey(p) !== "{}";
  const add = () => commit([...profiles, newProfile(profiles.map((p) => p.id.trim()))]);
  const remove = (i: number) => {
    commit(profiles.filter((_, j) => j !== i));
    setLocals((cards) => cards.filter((_, j) => j !== i));
  };
  // A JSON area holding text that cannot be saved blocks Apply from saving without it.
  const blocked = profiles.reduce<string | null>((message, p, i) => {
    if (message) return message;
    for (const [control, draft] of Object.entries(local(i).drafts ?? {}))
      if (draft.invalid && draft.base === envText && draft.key === draftKey(p, control))
        return tx`Profile ${profileTitle(p)}: ${draft.invalid}`;
    return null;
  }, null);
  useEffect(() => {
    onUnparsable(blocked);
    return () => onUnparsable(null);
  }, [blocked, onUnparsable]);
  /** What a JSON area shows: what is being typed into it, else the draft's value. */
  const shown = (i: number, control: string, key: string, value: string) => {
    const draft = local(i).drafts?.[control];
    return draft && draft.base === envText && draft.key === key ? draft.text : value;
  };
  const firstPrimary = profiles.findIndex((p) => !isAuxiliary(p));
  if (problem)
    return (
      <p className={styles.error} role="alert">
        {problem}
      </p>
    );
  return (
    <>
      {profiles.length > 0 && (
        <div className={styles.profiles}>
          {profiles.map((p, i) => (
            <ProfileCard
              key={i}
              index={i}
              profile={p}
              first={i === firstPrimary}
              problems={problems[i] ?? []}
              advanced={shown(i, "advanced", advancedKey(p), formatAdvanced(p))}
              advancedOpen={advancedOpen(i, p)}
              paramsText={(row) =>
                shown(i, paramsControl(row), JSON.stringify(effortParams(p, row)), levelParamsText(p, row))
              }
              saving={saving}
              onChange={(field, value) => change(i, field, value)}
              onMaxInputTokens={(text) => changeMaxInputTokens(i, text)}
              onToggle={(key, on) => commit(replace(profiles, i, setKey(p, key, on ? undefined : false)))}
              onReasoning={(patch) => commit(replace(profiles, i, setReasoning(p, patch)))}
              onAddEffort={() => commit(replace(profiles, i, addEffort(p)))}
              onEffort={(row, patch) => commit(replace(profiles, i, setEffort(p, row, patch)))}
              onParams={(row, text) => changeParams(i, row, text)}
              onRemoveEffort={(row) => {
                commit(replace(profiles, i, removeEffort(p, row)));
                // The row's drafts go with it, so an unsaved params text cannot block Apply from nowhere.
                setLocal(i, (card) => ({
                  ...card,
                  drafts: Object.fromEntries(
                    Object.entries(card.drafts ?? {}).filter(([control]) => control !== paramsControl(row)),
                  ),
                }));
              }}
              onToggleAdvanced={() => setLocal(i, (card) => ({ ...card, advancedOpen: !advancedOpen(i, p) }))}
              onAdvancedChange={(text) => changeAdvanced(i, text)}
              onRemove={() => remove(i)}
              candidates={profiles.flatMap((p2, j) => {
                const id = p2.id.trim();
                if (j === i || !id) return [];
                return [{ value: id, label: `${profileTitle(p2)}${isAuxiliary(p2) ? " (helper)" : ""}` }];
              })}
              onAuxiliary={(on) =>
                commit(
                  replace(
                    profiles,
                    i,
                    // A helper runs no helper: turning a card auxiliary drops its own auxModel.
                    on
                      ? setKey(setKey(p, "auxiliary", true), "auxModel", undefined)
                      : setKey(p, "auxiliary", undefined),
                  ),
                )
              }
              onAuxModel={(id) => commit(replace(profiles, i, setKey(p, "auxModel", id || undefined)))}
            />
          ))}
        </div>
      )}
      {profiles.length === 0 && (
        <p className={styles.hint}>
          <T>No model profile yet: new sessions cannot start until you add one.</T>
        </p>
      )}
      {legacy && (
        <p className={styles.hint}>
          <T>
            Imported from the old AGENTSCOPE_PROVIDER / API_KEY / MODEL / BASE_URL variables. Changing a profile and
            applying saves them as profiles.
          </T>
        </p>
      )}
      <Button icon="plus" disabled={saving} onClick={add}>
        Add provider
      </Button>
      <p className={styles.hint}>
        <T>Saved as the environment variable</T> <code>AGENTSCOPE_MODEL_PROFILES</code>.{" "}
        <T>Entries can be pasted as they are from WorkBuddy's models.json.</T>
      </p>
    </>
  );
}

const replace = (profiles: ModelProfile[], i: number, next: ModelProfile) =>
  profiles.map((p, j) => (j === i ? next : p));

/** A level's params as its input shows them (a one-line input: compact); blank when there are none. */
const levelParamsText = (p: ModelProfile, row: number) => {
  const params = effortParams(p, row);
  return params === undefined ? "" : JSON.stringify(params);
};

/** One profile: its inputs, its capabilities, its thinking levels and, folded, its advanced JSON. */
function ProfileCard({
  index,
  profile,
  first,
  problems,
  advanced,
  advancedOpen,
  paramsText,
  saving,
  onChange,
  onMaxInputTokens,
  onToggle,
  onReasoning,
  onAddEffort,
  onEffort,
  onParams,
  onRemoveEffort,
  onToggleAdvanced,
  onAdvancedChange,
  onRemove,
  candidates,
  onAuxiliary,
  onAuxModel,
}: {
  index: number;
  profile: ModelProfile;
  /** The first main profile is what a new session starts with. */
  first: boolean;
  problems: ProfileProblem[];
  advanced: string;
  advancedOpen: boolean;
  paramsText: (row: number) => string;
  saving: boolean;
  onChange: (field: ProfileField, value: string) => void;
  onMaxInputTokens: (text: string) => void;
  /** `on` restores the default (true); off writes `false`. */
  onToggle: (key: (typeof TOGGLES)[number]["key"], on: boolean) => void;
  onReasoning: (patch: Partial<Pick<Reasoning, "defaultEffort" | "effortParam">>) => void;
  onAddEffort: () => void;
  onEffort: (row: number, patch: Partial<Effort>) => void;
  onParams: (row: number, text: string) => void;
  onRemoveEffort: (row: number) => void;
  onToggleAdvanced: () => void;
  onAdvancedChange: (text: string) => void;
  onRemove: () => void;
  /** Other profiles offered as this main model's lightweight helper; empty ids excluded. */
  candidates: SelectOption<string>[];
  onAuxiliary: (on: boolean) => void;
  onAuxModel: (id: string) => void;
}) {
  const base = `ox-profile-${index}`;
  const at = (field: ProfileProblem["field"]) => problems.filter((problem) => problem.field === field);
  const rowProblems = (row: number) =>
    problems.filter((problem) => problem.field === "effort" && problem.index === row);
  // An adapter the backend knows and this list does not yet is still offered, so it is not lost on save.
  const known = MODEL_PROVIDERS.some((p) => p === profile.provider.trim());
  const options =
    !profile.provider.trim() || known
      ? PROVIDER_OPTIONS
      : [{ value: profile.provider, label: profile.provider }, ...PROVIDER_OPTIONS];
  const reasoning = reasoningOf(profile);
  const levels = reasoning?.supportedEfforts ?? [];
  const advancedProblems = at("advanced");
  return (
    <div className={styles.card}>
      <div className={styles.cardHead}>
        <span className={styles.cardTitle} title={profile.id.trim() || undefined}>
          {profileTitle(profile) || <T>New profile</T>}
        </span>
        {first && (
          <span className={styles.tag}>
            <T>Default</T>
          </span>
        )}
        {isAuxiliary(profile) && (
          <span className={styles.tag}>
            <T>Auxiliary</T>
          </span>
        )}
        <IconButton icon="trash" title="Remove" disabled={saving} onClick={onRemove} />
      </div>
      <div className={styles.row}>
        <CardField id={`${base}-name`} label={<T>Display name</T>}>
          <Input
            id={`${base}-name`}
            value={profile.name}
            disabled={saving}
            placeholder="Optional"
            onChange={(e) => onChange("name", e.target.value)}
          />
        </CardField>
        <CardField id={`${base}-id`} label={<T>ID</T>} problems={at("id")}>
          <Input
            id={`${base}-id`}
            mono
            value={profile.id}
            disabled={saving}
            invalid={at("id").length > 0}
            onChange={(e) => onChange("id", e.target.value)}
          />
        </CardField>
      </div>
      <div className={styles.row}>
        <CardField id={`${base}-vendor`} label={<T>Vendor</T>}>
          <Input
            id={`${base}-vendor`}
            value={profile.vendor}
            disabled={saving}
            placeholder="Optional"
            onChange={(e) => onChange("vendor", e.target.value)}
          />
        </CardField>
        <CardField id={`${base}-model`} label={<T>Model</T>} problems={at("model")}>
          <Input
            id={`${base}-model`}
            mono
            value={profile.model}
            disabled={saving}
            invalid={at("model").length > 0}
            placeholder="Defaults to the ID"
            onChange={(e) => onChange("model", e.target.value)}
          />
        </CardField>
      </div>
      <div className={styles.row}>
        <CardField id={`${base}-provider`} label={<T>Provider</T>} problems={at("provider")}>
          <Select
            id={`${base}-provider`}
            value={providerOf(profile)}
            options={options}
            disabled={saving}
            onChange={(v) => onChange("provider", v)}
            aria-label={tx("Provider")}
          />
        </CardField>
        <CardField id={`${base}-url`} label={<T>Base URL</T>}>
          <Input
            id={`${base}-url`}
            mono
            value={profile.url}
            disabled={saving}
            placeholder="Optional override"
            onChange={(e) => onChange("url", e.target.value)}
          />
        </CardField>
      </div>
      <CardField id={`${base}-api-key`} label={<T>API key</T>}>
        <Input
          id={`${base}-api-key`}
          type="password"
          mono
          value={profile.apiKey}
          disabled={saving}
          autoComplete="new-password"
          placeholder="sk-…"
          onChange={(e) => onChange("apiKey", e.target.value)}
        />
      </CardField>
      <div className={styles.row}>
        <CardField id={`${base}-role`} label={<T>Role</T>}>
          <Toggle
            checked={isAuxiliary(profile)}
            label={<T>Auxiliary (helper only)</T>}
            aria-label={tx("Auxiliary")}
            disabled={saving}
            onChange={(on) => onAuxiliary(on)}
          />
        </CardField>
        {!isAuxiliary(profile) && (
          <CardField
            id={`${base}-aux-model`}
            label={<T>Lightweight helper model</T>}
            problems={at("advanced").filter((p) => /auxModel/i.test(p.message))}
          >
            <Select
              id={`${base}-aux-model`}
              value={auxModelOf(profile)}
              options={[{ value: "", label: "None" }, ...candidates]}
              disabled={saving || candidates.length === 0}
              onChange={(v) => onAuxModel(v)}
              aria-label={tx("Lightweight helper model")}
            />
          </CardField>
        )}
      </div>
      <CardField id={`${base}-max-input-tokens`} label={<T>Context window (tokens)</T>} problems={at("maxInputTokens")}>
        <Input
          id={`${base}-max-input-tokens`}
          mono
          inputMode="numeric"
          value={maxInputTokensOf(profile)}
          disabled={saving}
          invalid={at("maxInputTokens").length > 0}
          placeholder="Adapter default"
          onChange={(e) => onMaxInputTokens(e.target.value)}
        />
      </CardField>
      <CardField id={`${base}-capabilities`} label={<T>Capabilities</T>} problems={at("capabilities")}>
        <div className={styles.toggles}>
          {TOGGLES.map(({ key, label }) => (
            <Toggle
              key={key}
              checked={profile[key] !== false}
              label={<T>{label}</T>}
              aria-label={tx(label)}
              disabled={saving}
              onChange={(on) => onToggle(key, on)}
            />
          ))}
        </div>
      </CardField>
      <div className={styles.levels}>
        <div className={styles.levelsHead}>
          <span className={styles.levelsTitle}>
            <T>Thinking levels</T>
          </span>
          <Button size="small" icon="plus" disabled={saving} onClick={onAddEffort}>
            Add level
          </Button>
        </div>
        {reasoning && (
          <div className={styles.row}>
            <CardField
              id={`${base}-default-effort`}
              label={<T>Default effort</T>}
              problems={problems.filter((problem) => problem.input === "defaultEffort")}
            >
              <Select
                id={`${base}-default-effort`}
                value={reasoning.defaultEffort.trim()}
                options={[
                  { value: "", label: "First" },
                  ...levels.map((level) => ({ value: level.effort.trim(), label: level.label.trim() || level.effort })),
                ]}
                disabled={saving}
                onChange={(v) => onReasoning({ defaultEffort: v })}
                aria-label={tx("Default effort")}
              />
            </CardField>
            <CardField id={`${base}-effort-param`} label={<T>Effort param</T>}>
              <Input
                id={`${base}-effort-param`}
                mono
                value={reasoning.effortParam}
                disabled={saving}
                onChange={(e) => onReasoning({ effortParam: e.target.value })}
              />
            </CardField>
          </div>
        )}
        {levels.map((level, row) => (
          <div className={styles.level} key={row}>
            <Input
              mono
              value={level.effort}
              disabled={saving}
              placeholder="Effort"
              aria-label={tx("Effort")}
              invalid={rowProblems(row).some((problem) => problem.input !== "params")}
              onChange={(e) => onEffort(row, { effort: e.target.value })}
            />
            <Input
              value={level.label}
              disabled={saving}
              placeholder="Label"
              aria-label={tx("Label")}
              onChange={(e) => onEffort(row, { label: e.target.value })}
            />
            <Input
              mono
              value={paramsText(row)}
              disabled={saving}
              placeholder="Params (JSON)"
              aria-label={tx("Params")}
              invalid={rowProblems(row).some((problem) => problem.input === "params")}
              onChange={(e) => onParams(row, e.target.value)}
            />
            <IconButton icon="close" title="Remove" disabled={saving} onClick={() => onRemoveEffort(row)} />
            {rowProblems(row).length > 0 && (
              <div className={styles.fieldError}>
                {rowProblems(row).map((problem) => (
                  <p key={problem.message}>{problem.message}</p>
                ))}
              </div>
            )}
          </div>
        ))}
        {problems
          .filter((problem) => problem.field === "reasoning" && problem.input !== "defaultEffort")
          .map((problem) => (
            <p key={problem.message} className={styles.fieldError}>
              {problem.message}
            </p>
          ))}
      </div>
      <button
        type="button"
        className={styles.toggle}
        aria-expanded={advancedOpen}
        aria-controls={advancedOpen ? `${base}-advanced` : undefined}
        onClick={onToggleAdvanced}
      >
        <Icon name={advancedOpen ? "chevron-down" : "chevron-right"} size={14} />
        <T>Advanced configuration</T>
        {!advancedOpen && advancedProblems.length > 0 && (
          <span className={styles.errorCount}>{advancedProblems.length}</span>
        )}
      </button>
      {advancedOpen && (
        <>
          <textarea
            id={`${base}-advanced`}
            className={clsx(styles.textarea, advancedProblems.length > 0 && styles.textareaInvalid)}
            spellCheck={false}
            value={advanced}
            disabled={saving}
            aria-label={tx("Advanced configuration")}
            aria-invalid={advancedProblems.length > 0 || undefined}
            aria-describedby={advancedProblems.length > 0 ? `${base}-advanced-problems` : undefined}
            onChange={(e) => onAdvancedChange(e.target.value)}
          />
          <p className={styles.hint}>
            <T>Keys:</T> <code>apiKeyEnv</code>, <code>extraBody</code>, <code>onlyReasoning</code>,{" "}
            <code>canDisableThinking</code>, <code>maxOutputTokens</code>, <code>temperature</code>,{" "}
            <code>auxModel</code>, <code>auxiliary</code>
          </p>
          {advancedProblems.length > 0 && (
            <div id={`${base}-advanced-problems`} className={styles.fieldError}>
              {advancedProblems.map((problem) => (
                <p key={problem.message}>{problem.message}</p>
              ))}
            </div>
          )}
        </>
      )}
    </div>
  );
}

/** A labelled control of a profile card, with what is wrong with it shown underneath. */
function CardField({
  id,
  label,
  problems = [],
  children,
}: {
  id: string;
  label: ReactNode;
  problems?: ProfileProblem[];
  children: ReactNode;
}) {
  return (
    <div className={styles.cell}>
      <label className={styles.label} htmlFor={id}>
        {label}
      </label>
      {children}
      {problems.map((problem) => (
        <p key={problem.message} className={styles.fieldError}>
          {problem.message}
        </p>
      ))}
    </div>
  );
}
