/**
 * Settings › Tools › Agent Infrastructure: what the built-in agent draws on and what it
 * accumulates. Skills and MCP servers are capability sources; memory files and the shared
 * blackboard are accumulated state. The agent appends and reads; fixing and deleting is
 * reserved for the user here.
 */
import { useCallback, useEffect, useState } from "react";
import type { BlackboardEntry, InfraSource, McpServerEntry, McpToolInfo, MemoryFile, SkillEntry } from "@/bindings";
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
  const { data: servers, error, reload } = useSectionData(fetcher);
  const [busy, setBusy] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [newName, setNewName] = useState("");
  const [newSource, setNewSource] = useState<InfraSource>("user");
  const [newConfig, setNewConfig] = useState("");

  const run = async (key: string, action: () => Promise<void>) => {
    setBusy(key);
    setActionError(null);
    try {
      await action();
      reload();
    } catch (e) {
      setActionError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  const toggle = (server: McpServerEntry) =>
    run(`${server.source}:${server.name}`, () => backend.mcpToggle(server.source, server.name, !server.enabled));

  const remove = async (server: McpServerEntry) => {
    const place = SOURCE_LABEL[server.source].toLowerCase();
    if (
      !(await confirm({
        title: tx`Delete MCP server ${server.name}`,
        message: tx`Remove "${server.name}" from the ${place} mcp.json? The agent loses these tools; add it back to restore them.`,
        ok: tx("Delete"),
        icon: "warning",
      }))
    )
      return;
    await run(`${server.source}:${server.name}`, () => backend.mcpRemove(server.source, server.name));
  };

  /** Accepts a single server object (needs a name) or a whole Claude Desktop / Cursor `mcpServers` block. */
  const add = async () => {
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(newConfig) as Record<string, unknown>;
    } catch {
      setActionError("Config is not valid JSON.");
      return;
    }
    const block =
      parsed && typeof parsed === "object" && parsed.mcpServers && typeof parsed.mcpServers === "object"
        ? (parsed.mcpServers as Record<string, unknown>)
        : null;
    const items: { name: string; config: unknown }[] = block
      ? Object.entries(block).map(([name, config]) => ({ name, config }))
      : [{ name: newName.trim(), config: parsed }];
    if (items.some((item) => item.name === "")) {
      setActionError("Give the server a name, or paste a whole mcpServers block.");
      return;
    }
    setBusy("__add__");
    setActionError(null);
    try {
      for (const item of items) {
        await backend.mcpAdd(newSource, item.name, JSON.stringify(item.config));
      }
      setNewName("");
      setNewConfig("");
      setAdding(false);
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
          <T>MCP servers</T>
          {servers && <span className={styles.count}>{servers.length}</span>}
        </h4>
        <div className={styles.actions}>
          <Button size="small" onClick={() => setAdding((v) => !v)}>
            {adding ? tx("Cancel") : tx("Add server")}
          </Button>
        </div>
      </div>
      <p className={styles.notice}>
        <T>
          External MCP servers extend what the agent can do. Enabled servers are connected when a session starts (or on
          a model switch) and their tools register as mcp__server__tool; running sessions keep their current tools.
          Trusted servers that declare a tool read-only run it without confirmation. Edits go to ~/.oxidea/mcp.json
          (User) or .oxidea/mcp.json (Project).
        </T>
      </p>
      {error || actionError ? (
        <p className={styles.error} role="alert">
          {error ?? actionError}
        </p>
      ) : null}
      {adding && (
        <div className={styles.editor}>
          <div className={styles.addLine}>
            <select
              className={styles.select}
              value={newSource}
              onChange={(e) => setNewSource(e.target.value as InfraSource)}
              aria-label="Config source"
            >
              <option value="user">User (~/.oxidea/mcp.json)</option>
              <option value="project">Project (.oxidea/mcp.json)</option>
            </select>
            <input
              className={styles.input}
              value={newName}
              onChange={(e) => setNewName(e.target.value)}
              placeholder="Server name (ignored for a pasted mcpServers block)"
              aria-label="Server name"
            />
          </div>
          <textarea
            className={styles.textarea}
            value={newConfig}
            onChange={(e) => setNewConfig(e.target.value)}
            rows={6}
            placeholder='{"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem"]}'
            aria-label="Server config (JSON)"
          />
          <div className={styles.editorActions}>
            <Button
              size="small"
              variant="primary"
              disabled={busy !== null || newConfig.trim() === ""}
              onClick={() => void add()}
            >
              {busy === "__add__" ? tx("Adding…") : tx("Add")}
            </Button>
          </div>
        </div>
      )}
      {!servers ? (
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
            <McpServerRow
              key={`${server.source}:${server.name}`}
              server={server}
              backend={backend}
              busy={busy !== null}
              onToggle={() => toggle(server)}
              onRemove={() => void remove(server)}
            />
          ))}
        </ul>
      )}
    </div>
  );
}

function McpServerRow({
  server,
  backend,
  busy,
  onToggle,
  onRemove,
}: {
  server: McpServerEntry;
  backend: InfraBackend;
  busy: boolean;
  onToggle: () => void;
  onRemove: () => void;
}) {
  const line = server.command ? [server.command, ...server.args].join(" ") : server.url;
  const [tools, setTools] = useState<McpToolInfo[] | null>(null);
  const [probing, setProbing] = useState(false);
  const [toolError, setToolError] = useState<string | null>(null);

  const toggleTools = async () => {
    if (tools !== null) {
      setTools(null);
      return;
    }
    setProbing(true);
    setToolError(null);
    try {
      setTools(await backend.mcpTools(server.source, server.name));
    } catch (e) {
      setToolError(errorText(e));
    } finally {
      setProbing(false);
    }
  };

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
            {server.trusted ? (
              <Badge tone="success">
                <T>Trusted</T>
              </Badge>
            ) : (
              <Badge>
                <T>Confirm per call</T>
              </Badge>
            )}
          </div>
          <p className={styles.meta}>
            {line && <code className={styles.command}>{line}</code>}
            {server.env.length > 0 && <span>{tx`env: ${server.env.join(", ")}`}</span>}
          </p>
        </div>
        <div className={styles.actions}>
          <Button size="small" disabled={busy} onClick={onToggle}>
            {server.enabled ? tx("Disable") : tx("Enable")}
          </Button>
          <Button size="small" disabled={busy || probing} onClick={() => void toggleTools()}>
            {probing ? tx("Probing…") : tools !== null ? tx("Hide tools") : tx("Tools")}
          </Button>
          <Button size="small" disabled={busy} onClick={onRemove}>
            {tx("Delete")}
          </Button>
        </div>
      </div>
      {toolError && (
        <p className={styles.error} role="alert">
          {toolError}
        </p>
      )}
      {tools !== null &&
        (tools.length === 0 ? (
          <p className={styles.empty}>
            <T>No tools exposed by this server.</T>
          </p>
        ) : (
          <ul className={styles.rows} aria-label={`Tools of ${server.name}`}>
            {tools.map((tool) => (
              <li key={tool.name} className={styles.row}>
                <div className={styles.titleLine}>
                  <code className={styles.command}>{tool.name}</code>
                  {tool.readOnly && (
                    <Badge tone="success">
                      <T>read-only</T>
                    </Badge>
                  )}
                </div>
                {tool.description && <p className={styles.description}>{tool.description}</p>}
              </li>
            ))}
          </ul>
        ))}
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
                    {file.modifiedMs != null && <span className={styles.metaText}>{timeLabel(file.modifiedMs)}</span>}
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
