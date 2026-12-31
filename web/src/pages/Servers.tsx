// Server lifecycle: the ArmaServer CRUD magpiectl's `servers` commands
// and the TUI's server screen already cover.

import { useState } from "react";

import {
  DesiredState,
  ServerPhase,
} from "../../../generated/ts/controller/v1/controller_pb";
import { ModSourceKind } from "../../../generated/ts/registry/v1/registry_pb";
import { modSources, servers } from "../api/clients";
import {
  Banner,
  Button,
  Field,
  MetadataEditor,
  ModSourcePicker,
  toEntries,
  toRecord,
  Spinner,
  Table,
  confirmed,
} from "../components/ui";
import { LogViewer } from "../components/LogViewer";
import { ServerHealth } from "../components/ServerHealth";
import { usePresetDownload } from "../components/presetDownload";
import { useAction, useAsync } from "../components/useAsync";



function kindLabel(kind: ModSourceKind): string {
  switch (kind) {
    case ModSourceKind.MOD:
      return "mod";
    case ModSourceKind.COLLECTION:
      return "collection";
    case ModSourceKind.LOCAL:
      return "local";
    case ModSourceKind.PRESET:
      return "preset";
    default:
      return "unknown";
  }
}

function phaseLabel(phase: ServerPhase): string {
  switch (phase) {
    case ServerPhase.RUNNING:
      return "running";
    case ServerPhase.STOPPED:
      return "stopped";
    case ServerPhase.PENDING:
      return "pending";
    case ServerPhase.FAILED:
      return "failed";
    default:
      return "unknown";
  }
}

export function Servers() {
  const list = useAsync(() => servers.listServers({}), []);
  const sources = useAsync(() => modSources.listModSources({}), []);
  const action = useAction(list.reload);
  const check = useAction(() => {});
  const busy = action.busy || check.busy;
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [logsFor, setLogsFor] = useState<{ id: string; name: string } | null>(null);
  const preset = usePresetDownload();

  /// UpdateServer replaces a running server's pod, which disconnects
  /// everyone on it, so that case asks first. The state is fetched rather
  /// than read from the list, which may predate someone starting it.
  ///
  /// Runs under `check`, not `action`: `action` reloads the list when it
  /// finishes, and that unmounts the edit form -- declining would discard
  /// the edits.
  const resync = (req: Parameters<typeof servers.updateServer>[0] & { id: string }, done?: () => void) =>
    check.run(async () => {
      const current = await servers.getServer({ id: req.id });
      if (
        current.desiredState === DesiredState.RUNNING &&
        !window.confirm(
          `"${current.name}" is running. Resyncing restarts it and disconnects everyone playing on it. Continue?`,
        )
      ) {
        return;
      }
      await action.run(async () => {
        await servers.updateServer(req);
        done?.();
      });
    });

  if (list.loading) return <Spinner label="Loading servers…" />;
  if (list.error) return <Banner kind="error">{list.error}</Banner>;

  const rows = list.data?.servers ?? [];

  return (
    <section>
      <header className="page-header">
        <h2>Servers</h2>
        <Button variant="primary" onClick={() => setCreating((c) => !c)}>
          {creating ? "Cancel" : "New server"}
        </Button>
      </header>

      {action.error && <Banner kind="error">{action.error}</Banner>}
      {check.error && <Banner kind="error">{check.error}</Banner>}
      {preset.banner}

      {creating && (
        <CreateServer
          modSources={(sources.data?.sources ?? []).map((s) => ({
            id: s.id,
            label: s.displayName || s.reference || s.id,
            kind: kindLabel(s.kind),
          }))}
          busy={action.busy}
          onSubmit={(req) =>
            action.run(async () => {
              await servers.createServer(req);
              setCreating(false);
            })
          }
        />
      )}

      {editing && (
        <EditServer
          server={rows.find((s) => s.id === editing)!}
          modSources={(sources.data?.sources ?? []).map((s) => ({
            id: s.id,
            label: s.displayName || s.reference || s.id,
            kind: kindLabel(s.kind),
          }))}
          busy={busy}
          onSubmit={(req) => resync(req, () => setEditing(null))}
        />
      )}

      {logsFor && (
        <LogViewer
          serverId={logsFor.id}
          serverName={logsFor.name}
          onClose={() => setLogsFor(null)}
        />
      )}

      <Table
        rows={rows}
        rowKey={(s) => s.id}
        empty="No servers yet."
        columns={[
          { header: "Name", cell: (s) => s.name },
          { header: "Port", cell: (s) => s.port },
          {
            header: "Phase",
            cell: (s) => (
              <span className={`phase phase-${phaseLabel(s.phase)}`}>
                {phaseLabel(s.phase)}
              </span>
            ),
          },
          { header: "Mods", cell: (s) => s.modSourceIds.length },
          // Fetched per row on mount with its own re-check button, as
          // asked -- deliberately not polled: it reads a pod per call,
          // and a fleet page that polls every server would hammer the
          // API server for information that changes slowly.
          { header: "Health", cell: (s) => <ServerHealth serverId={s.id} /> },
          // Only meaningful when the controller has something to say (a
          // failure reason, usually). Takes the leftover width and
          // truncates rather than letting a long bind-conflict message
          // widen the whole table; full text stays in the tooltip.
          {
            header: "Message",
            className: "grow",
            cell: (s) => (
              <span className="muted" title={s.message}>
                {s.message}
              </span>
            ),
          },
          {
            header: "",
            className: "row-actions",
            cell: (s) => (
              <div className="actions">
                {s.desiredState === DesiredState.RUNNING ? (
                  <Button
                    size="compact"
                    disabled={action.busy}
                    onClick={() => action.run(() => servers.stopServer({ id: s.id }))}
                  >
                    Stop
                  </Button>
                ) : (
                  <Button
                    size="compact"
                    disabled={action.busy}
                    onClick={() => action.run(() => servers.startServer({ id: s.id }))}
                  >
                    Start
                  </Button>
                )}
                {/* UpdateServer *is* the force-resync RPC -- it takes
                    only an id and re-pulls every Steam-backed mod source
                    the server references (see its proto doc). Nothing
                    else about a server is editable through it. */}
                <Button
                  size="compact"
                  disabled={busy}
                  onClick={() => resync({ id: s.id })}
                >
                  Resync
                </Button>
                <Button size="compact" onClick={() => setLogsFor({ id: s.id, name: s.name })}>
                  Logs
                </Button>
                {/* Every source the server loads, combined into one
                    Launcher preset -- what a player needs to join. */}
                <Button
                  size="compact"
                  disabled={preset.busy || s.modSourceIds.length === 0}
                  onClick={() => void preset.download(s.modSourceIds, s.name)}
                >
                  Preset
                </Button>
                <Button size="compact" onClick={() => setEditing(editing === s.id ? null : s.id)}>
                  {editing === s.id ? "Cancel" : "Edit"}
                </Button>
                <Button
                  size="compact"
                  variant="danger"
                  disabled={action.busy}
                  onClick={() =>
                    confirmed(`Delete server "${s.name}"? This cannot be undone.`, () =>
                      action.run(() => servers.deleteServer({ id: s.id })),
                    )
                  }
                >
                  Delete
                </Button>
              </div>
            ),
          },
        ]}
      />
    </section>
  );
}

function CreateServer({
  modSources: sources,
  busy,
  onSubmit,
}: {
  modSources: { id: string; label: string; kind: string }[];
  busy: boolean;
  onSubmit: (req: {
    name: string;
    port: number;
    modSourceIds: string[];
    configMap?: string;
    metadata: Record<string, string>;
  }) => void;
}) {
  const [name, setName] = useState("");
  const [port, setPort] = useState(2302);
  const [selected, setSelected] = useState<string[]>([]);
  const [configMap, setConfigMap] = useState("");
  const [metadata, setMetadata] = useState<{ key: string; value: string }[]>([]);

  return (
    <form
      className="card"
      onSubmit={(e) => {
        e.preventDefault();
        onSubmit({
          name: name.trim(),
          port,
          modSourceIds: selected,
          // Empty means "use the baseline" -- sending "" would be a
          // ConfigMap named the empty string.
          configMap: configMap.trim() || undefined,
          metadata: toRecord(metadata),
        });
      }}
    >
      <Field label="Name">
        <input
          value={name}
          required
          onChange={(e) => setName(e.target.value)}
          // Mirrors the DNS-1123 label rule the server enforces
          // (validate_k8s_name in services/gateway) so a bad name is
          // caught here rather than as an RPC error.
          pattern="[a-z0-9]([-a-z0-9]*[a-z0-9])?"
          title="lowercase letters, digits and dashes; must start and end with a letter or digit"
        />
      </Field>
      <Field label="Port">
        <input
          type="number"
          value={port}
          min={1}
          max={65535}
          required
          onChange={(e) => setPort(Number(e.target.value))}
        />
      </Field>
      <Field label="Config override (optional ConfigMap name)">
        <input value={configMap} onChange={(e) => setConfigMap(e.target.value)} />
      </Field>
      <Field label="Mod sources">
        <ModSourcePicker sources={sources} selected={selected} onChange={setSelected} />
      </Field>
      <Field label="Metadata">
        <MetadataEditor entries={metadata} onChange={setMetadata} />
      </Field>
      <Button type="submit" variant="primary" disabled={busy || !name.trim()}>
        {busy ? "Creating…" : "Create"}
      </Button>
    </form>
  );
}

/// Editing an existing server: mod sources and metadata only.
///
/// Name and port aren't editable because UpdateServer cannot change them
/// -- a port move is a delete-and-recreate (the port range is checked for
/// Selected mod source ids with no corresponding registered source.
///
/// Exported for its own test: this is the whole of the repair, and it is
/// the kind of filter that is easy to get backwards.
export function danglingSelection(
  selected: string[],
  sources: { id: string }[],
): string[] {
  const known = new Set(sources.map((s) => s.id));
  return selected.filter((id) => !known.has(id));
}

/// conflicts at creation), and the name is the object's own identity.
function EditServer({
  server,
  modSources: sources,
  busy,
  onSubmit,
}: {
  server: { id: string; name: string; modSourceIds: string[]; metadata: Record<string, string> };
  modSources: { id: string; label: string; kind: string }[];
  busy: boolean;
  onSubmit: (req: {
    id: string;
    modSources: { modSourceIds: string[] };
    metadata: { metadata: Record<string, string> };
  }) => void;
}) {
  const [selected, setSelected] = useState<string[]>(server.modSourceIds);
  const [metadata, setMetadata] = useState(toEntries(server.metadata));

  // A server's spec can outlive the mod sources it names: deleting a
  // ModSource doesn't rewrite the ArmaServers referencing it. Those ids
  // seed `selected` above but have no checkbox to clear them with (the
  // picker only renders sources that exist), so before this they were
  // resubmitted verbatim and UpdateServer rejected the whole save with
  // "no such mod source" -- leaving the server permanently uneditable
  // through this form, including the edit that would have removed the
  // dead reference.
  const dangling = danglingSelection(selected, sources);
  const live = selected.filter((id) => !dangling.includes(id));

  return (
    <form
      className="card"
      onSubmit={(e) => {
        e.preventDefault();
        onSubmit({
          id: server.id,
          // Both always sent: this form owns both fields, so submitting
          // means "these are the values now". Presence is what tells the
          // server to replace rather than leave alone.
          //
          // `live`, not `selected`: saving drops dead references rather
          // than failing on them, so an ordinary edit repairs the spec.
          modSources: { modSourceIds: live },
          metadata: { metadata: toRecord(metadata) },
        });
      }}
    >
      <h3>Editing {server.name}</h3>
      <p className="muted">
        Saving also forces a resync of every Steam-backed source this server
        references, including any just attached. If the server is running, it
        restarts and everyone on it is disconnected.
      </p>
      {dangling.length > 0 && (
        <Banner kind="info">
          {dangling.length === 1
            ? "This server references a mod source that no longer exists"
            : `This server references ${dangling.length} mod sources that no longer exist`}
          {" "}({dangling.join(", ")}). Saving will drop{" "}
          {dangling.length === 1 ? "it" : "them"}.
        </Banner>
      )}
      <Field label="Mod sources">
        <ModSourcePicker sources={sources} selected={selected} onChange={setSelected} />
      </Field>
      <Field label="Metadata">
        <MetadataEditor entries={metadata} onChange={setMetadata} />
      </Field>
      <Button type="submit" variant="primary" disabled={busy}>
        {busy ? "Saving…" : "Save and resync"}
      </Button>
    </form>
  );
}
