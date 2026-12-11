/**
 * Settings › Tools › Agent Infrastructure: what the built-in agent draws on and what it
 * accumulates. Skills and MCP servers are capability sources; memory files and the shared
 * blackboard are accumulated state. The agent appends and reads; fixing and deleting is
 * reserved for the user here.
 */
import { useCallback, useEffect, useState } from "react";
import type {
  BlackboardEntry,
  InfraSource,
  McpServerEntry,
  MemoryFile,
  SkillEntry,
} from "@/bindings";
import { tx } from "@/platform/i18n";
import { Badge, Button, Spinner, T } from "@/ui";
import { confirm } from "@/workbench/messages";
import { tauriInfra, type InfraBackend } from "./backend";
import styles from "./InfraPage.module.css";

const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

const SOURCE_LABEL: Record<InfraSource, string> = { user: "User", project: "Project" };

const timeLabel = (ts: number) => new Date(ts).toLocaleString();
const sizeLabel = (bytes: number) =>
  bytes < 1024
    ? tx`${bytes} B`
    : bytes < 1024 * 1024
      ? tx`${(bytes / 1024).toFixed(1)} KB`
      : tx`${(bytes / 1024 / 1024).toFixed(1)} MB`;

/** Section data: loaded on mount, `reload` re-fetches after a mutation. */
function useSectionData<T>(fetcher: () => Promise<T>): {
  data: T | null;
  error: string | null;
  reload: () => void;
} {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [tick, setTick] = useState(0);
  useEffect(() => {
    let live = true;
    setError(null);
    fetcher().then(
      (d) => live && setData(d),
      (e: unknown) => live && setError(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [fetcher, tick]);
  return { data, error, reload: () => setTick((t) => t + 1) };
}

export function InfraPage({ backend = tauriInfra }: { backend?: InfraBackend }) {
  return (
    <div className={styles.body}>
      <section className={styles.group}>
        <h3 className={styles.groupTitle}>
          <T>Capability sources</T>
        </h3>
        <SkillsSection backend={backend} />
        <McpServersSection backend={backend} />
      </section>
      <section className={styles.group}>
        <h3 className={styles.groupTitle}>
          <T>Accumulated state</T>
        </h3>
        <MemorySection backend={backend} />
        <BlackboardSection backend={backend} />
      </section>
    </div>
  );
}

function SkillsSection({ backend }: { backend: InfraBackend }) {
  const fetcher = useCallback(() => backend.skills(), [backend]);
  const { data: skills, error, reload } = useSectionData(fetcher);
  const [busy, setBusy] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const remove = async (skill: SkillEntry) => {
    const place = SOURCE_LABEL[skill.source].toLowerCase();
    if (
      !(await confirm({
        title: tx`Delete skill ${skill.name}`,
        message: tx`Delete the skill "${skill.name}" from the ${place} skills directory? Its folder and SKILL.md are removed.`,
        ok: tx("Delete"),
        icon: "warning",
      }))
    )
      return;
    setBusy(skill.name);
    setActionError(null);
    try {
      await backend.deleteSkill(skill.source, skill.name);
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className={styles.section}>
      <div className={styles.sectionHead}>
        <h4 className={styles.sectionTitle}>
          <T>Skills</T>
          {skills && <span className={styles.count}>{skills.length}</span>}
        </h4>
      </div>
      <p className={styles.notice}>
        <T>
          Skills the agent can load by name. It sees the name and description up front; the full text is disclosed on
          demand.
        </T>
      </p>
      {error || actionError ? (
        <p className={styles.error} role="alert">
          {error ?? actionError}
        </p>
      ) : !skills ? (
        <div className={styles.loading}>
          <Spinner size={14} />
          <T>Loading skills…</T>
        </div>
      ) : skills.length === 0 ? (
        <p className={styles.empty}>
          <T>No skills installed.</T>
        </p>
      ) : (
        <ul className={styles.rows} aria-label="Skills">
          {skills.map((skill) => (
            <li key={`${skill.source}:${skill.name}`} className={styles.row}>
              <div className={styles.rowTop}>
                <div className={styles.main}>
                  <div className={styles.titleLine}>
                    <span className={styles.name}>{skill.name}</span>
                    <Badge>{SOURCE_LABEL[skill.source]}</Badge>
                    {!skill.modelInvocable && (
                      <Badge tone="warning">
                        <T>User-invoked only</T>
                      </Badge>
                    )}
                  </div>
                  {skill.description && <p className={styles.description}>{skill.description}</p>}
                </div>
                <div className={styles.actions}>
                  <Button size="small" disabled={busy !== null} onClick={() => void remove(skill)}>
                    {busy === skill.name ? tx("Deleting…") : tx("Delete")}
                  </Button>
                </div>
              </div>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function McpServersSection({ backend }: { backend: InfraBackend }) {
  const fetcher = useCallback(() => backend.mcpServers(), [backend]);
  const { data: servers, error } = useSectionData(fetcher);

  return (
    <div className={styles.section}>
      <div className={styles.sectionHead}>
        <h4 className={styles.sectionTitle}>
          <T>MCP servers</T>
          {servers && <span className={styles.count}>{servers.length}</span>}
        </h4>
      </div>
      <p className={styles.notice}>
        <T>
          External MCP servers extend what the agent can do. The engine that connects them is not wired yet; this lists
          the servers already present in ~/.oxidea/mcp.json and .oxidea/mcp.json — start/stop and add/remove arrive
          with it.
        </T>
      </p>
      {error ? (
        <p className={styles.error} role="alert">
          {error}
        </p>
      ) : !servers ? (
        <div className={styles.loading}>
          <Spinner size={14} />
          <T>Loading MCP servers…</T>
        </div>
      ) : servers.length === 0 ? (
        <p className={styles.empty}>
          <T>No MCP servers configured.</T>
        </p>
      ) : (
        <ul className={styles.rows} aria-label="MCP servers">
          {servers.map((server) => (
            <McpServerRow key={`${server.source}:${server.name}`} server={server} />
          ))}
        </ul>
      )}
    </div>
  );
}

function McpServerRow({ server }: { server: McpServerEntry }) {
  const line = server.command ? [server.command, ...server.args].join(" ") : server.url;
  return (
    <li className={styles.row}>
      <div className={styles.rowTop}>
        <div className={styles.main}>
          <div className={styles.titleLine}>
            <span className={styles.name}>{server.name}</span>
            <Badge>{SOURCE_LABEL[server.source]}</Badge>
            {server.enabled ? (
              <Badge tone="success">
                <T>Enabled</T>
              </Badge>
            ) : (
              <Badge>
                <T>Disabled</T>
              </Badge>
            )}
          </div>
          <p className={styles.meta}>
            {line && <code className={styles.command}>{line}</code>}
            {server.env.length > 0 && <span>{tx`env: ${server.env.join(", ")}`}</span>}
          </p>
        </div>
      </div>
    </li>
  );
}

function MemorySection({ backend }: { backend: InfraBackend }) {
  const fetcher = useCallback(() => backend.memoryList(), [backend]);
  const { data: files, error, reload } = useSectionData(fetcher);
  const [editing, setEditing] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  const startEdit = async (name: string) => {
    setBusy(true);
    setActionError(null);
    try {
      setDraft(await backend.memoryRead(name));
      setEditing(name);
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const save = async () => {
    if (editing == null) return;
    setBusy(true);
    setActionError(null);
    try {
      await backend.memoryWrite(editing, draft);
      setEditing(null);
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async (file: MemoryFile) => {
    if (
      !(await confirm({
        title: tx`Delete memory file`,
        message: tx`Delete ${file.name}? The agent loses these notes; there is no undo.`,
        ok: tx("Delete"),
        icon: "warning",
      }))
    )
      return;
    setBusy(true);
    setActionError(null);
    try {
      await backend.memoryDelete(file.name);
      if (editing === file.name) setEditing(null);
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={styles.section}>
      <div className={styles.sectionHead}>
        <h4 className={styles.sectionTitle}>
          <T>Memory</T>
          {files && <span className={styles.count}>{files.length}</span>}
        </h4>
      </div>
      <p className={styles.notice}>
        <T>
          The agent's durable notes. MEMORY.md is its long-term memory; dated files under memory/ are daily notes. Keep
          edits in markdown bullet form.
        </T>
      </p>
      {error || actionError ? (
        <p className={styles.error} role="alert">
          {error ?? actionError}
        </p>
      ) : !files ? (
        <div className={styles.loading}>
          <Spinner size={14} />
          <T>Loading memory…</T>
        </div>
      ) : files.length === 0 ? (
        <p className={styles.empty}>
          <T>No memory files yet.</T>
        </p>
      ) : (
        <ul className={styles.rows} aria-label="Memory files">
          {files.map((file) => (
            <li key={file.name} className={styles.row}>
              <div className={styles.rowTop}>
                <div className={styles.main}>
                  <div className={styles.titleLine}>
                    <span className={styles.name}>{file.name}</span>
                    <span className={styles.metaText}>{sizeLabel(file.bytes)}</span>
                    {file.modifiedMs != null && (
                      <span className={styles.metaText}>{timeLabel(file.modifiedMs)}</span>
                    )}
                  </div>
                </div>
                <div className={styles.actions}>
                  <Button
                    size="small"
                    disabled={busy}
                    onClick={() => (editing === file.name ? setEditing(null) : void startEdit(file.name))}
                  >
                    {editing === file.name ? tx("Cancel") : tx("Edit")}
                  </Button>
                  {file.name !== "MEMORY.md" && (
                    <Button size="small" disabled={busy} onClick={() => void remove(file)}>
                      {tx("Delete")}
                    </Button>
                  )}
                </div>
              </div>
              {editing === file.name && (
                <div className={styles.editor}>
                  <textarea
                    className={styles.textarea}
                    value={draft}
                    onChange={(e) => setDraft(e.target.value)}
                    rows={12}
                    aria-label={tx`Contents of ${file.name}`}
                  />
                  <div className={styles.editorActions}>
                    <Button size="small" variant="primary" disabled={busy} onClick={() => void save()}>
                      {tx("Save")}
                    </Button>
                  </div>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function BlackboardSection({ backend }: { backend: InfraBackend }) {
  const fetcher = useCallback(() => backend.blackboard(), [backend]);
  const { data: view, error, reload } = useSectionData(fetcher);
  const entries = view?.entries.slice().reverse() ?? null; // newest first
  const [editing, setEditing] = useState<number | null>(null);
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  const startEdit = (entry: BlackboardEntry) => {
    setDraft(entry.content);
    setEditing(entry.id);
  };

  const save = async () => {
    if (editing == null) return;
    setBusy(true);
    setActionError(null);
    try {
      await backend.blackboardUpdate(editing, draft);
      setEditing(null);
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async (entry: BlackboardEntry) => {
    if (
      !(await confirm({
        title: tx`Delete blackboard entry`,
        message: tx`Delete entry #${entry.id}? Agents can only append to the blackboard — deleting is the UI's reserved way to correct it.`,
        ok: tx("Delete"),
        icon: "warning",
      }))
    )
      return;
    setBusy(true);
    setActionError(null);
    try {
      await backend.blackboardDelete(entry.id);
      if (editing === entry.id) setEditing(null);
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={styles.section}>
      <div className={styles.sectionHead}>
        <h4 className={styles.sectionTitle}>
          <T>Blackboard</T>
          {entries && <span className={styles.count}>{entries.length}</span>}
        </h4>
      </div>
      <p className={styles.notice}>
        <T>
          The shared board agents post findings and decisions to, newest first. It is append-only for agents; fixing
          wording or removing an entry is yours to do here.
        </T>
      </p>
      {error || actionError ? (
        <p className={styles.error} role="alert">
          {error ?? actionError}
        </p>
      ) : !entries ? (
        <div className={styles.loading}>
          <Spinner size={14} />
          <T>Loading the blackboard…</T>
        </div>
      ) : entries.length === 0 ? (
        <p className={styles.empty}>
          <T>The blackboard is empty.</T>
        </p>
      ) : (
        <ul className={styles.rows} aria-label="Blackboard entries">
          {entries.map((entry) => (
            <li key={entry.id} className={styles.row}>
              <div className={styles.rowTop}>
                <div className={styles.main}>
                  <div className={styles.titleLine}>
                    <Badge>{entry.kind}</Badge>
                    <span className={styles.metaText}>{timeLabel(entry.ts)}</span>
                    {entry.author && <span className={styles.metaText}>{entry.author}</span>}
                  </div>
                  <p className={styles.description}>{entry.content}</p>
                </div>
                <div className={styles.actions}>
                  <Button
                    size="small"
                    disabled={busy}
                    onClick={() => (editing === entry.id ? setEditing(null) : startEdit(entry))}
                  >
                    {editing === entry.id ? tx("Cancel") : tx("Fix")}
                  </Button>
                  <Button size="small" disabled={busy} onClick={() => void remove(entry)}>
                    {tx("Delete")}
                  </Button>
                </div>
              </div>
              {editing === entry.id && (
                <div className={styles.editor}>
                  <textarea
                    className={styles.textarea}
                    value={draft}
                    onChange={(e) => setDraft(e.target.value)}
                    rows={4}
                    aria-label={tx`Contents of entry ${entry.id}`}
                  />
                  <div className={styles.editorActions}>
                    <Button size="small" variant="primary" disabled={busy} onClick={() => void save()}>
                      {tx("Save")}
                    </Button>
                  </div>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
