# MAGPIE

**M**anaged **A**rma **G**eneral **P**ile of **I**ntricate **E**ngineering.

Kubernetes-native orchestration for Arma 3 dedicated servers: mod/collection syncing with copy-on-write CSI snapshots, a CRD-driven reconciler, JWT-authenticated provisioning APIs, a web UI, and its own OAuth2/Steam OpenID identity broker. Built as a Cargo workspace of small, single-purpose services deployed together via one Helm chart.

## Why?

Some of what's in here is more than a self-hosted Arma fleet strictly needs -- a purpose-built CSI driver, a placeholder-and-secret-aware config templating layer, its own OAuth2/OpenID identity broker. Running a handful of community game servers doesn't *require* any of that. Some of it got built anyway because the underlying problem was genuinely interesting to solve properly rather than duct-taped around, not because the requirements demanded it. If it looks over-engineered for the stated purpose in places, that's why -- and also, at some point, the acronym.

I recommend you check out https://github.com/ilbinek/ideal, https://github.com/BrettMayson/Arma3Server, or https://github.com/LinkIsGrim/Arma3Server if you don't need/want/use Kubernetes. If you don't know you want it or need it, you generally don't and those other tools will serve you better.

## Architecture

```mermaid
flowchart LR
    browser["browser<br/>(web UI)"] --> gateway["gateway"]
    client["magpiectl / TUI"] --> gateway
    bot["Discord bot, etc."] --> gateway
    gateway -->|serves /ui| browser
    gateway -->|creates/updates| armaserver[("ArmaServer<br/>(CRD)")]

    client --> registry["registry"]
    browser --> registry
    registry --> syncdaemon["sync-daemon"]

    controller["controller<br/>(reconciler)"] -->|watches| armaserver
    controller -->|creates| launcher["launcher<br/>Deployment"]
    controller -->|creates/deletes to match spec.headless_clients| headlessclient[("HeadlessClient<br/>(CRD)")]
    headlessclient -->|own reconciler creates| hcdeployment["headless client<br/>Deployment"]
    controller -->|SyncContent, GetSyncStatus| syncdaemon

    syncdaemon -->|PVC| goldenpvc[("magpie-golden-content PVC<br/>(one shared tree)")]
    magpiecsi["magpie-csi<br/>(CSI driver)"] -->|loop-mount, btrfs| goldenpvc
    magpiecsi -->|fresh read-only snapshot, per Pod| launcher
    magpiecsi -->|fresh read-only snapshot, per Pod| hcdeployment

    armaconfig[("Arma config<br/>ConfigMaps")] -->|baseline + per-server| controller
    postgres[("Postgres<br/>acl_grants/linked_accounts")] -->|arma:admin / arma:filepatch| controller
    controller -->|renders main.cfg/basic.cfg| launcher

    identity["identity"] -->|issues JWTs| gateway
    identity -->|issues JWTs| registry
    client --> identity
    browser --> identity

    syncdaemon -->|authenticated CM session| steam(["Steam"])
```

- **`launcher`** — launches the game server (or, in headless-client mode, connects to one) from a fresh CSI-provisioned snapshot plus a controller-rendered server config. No Steam logic of its own.
- **`sync-daemon`** — owns all Steam depot/workshop mechanics: authenticated CM session, mod/collection resolution (including private/unlisted content), and keeping one shared golden content tree in sync (on demand via `SyncContent`, or on a background timer -- `syncDaemon.contentSyncIntervalSecs`). That tree lives on a `PersistentVolumeClaim` against the `magpie-golden-content` `StorageClass`. Every `ArmaServer`'s (and `HeadlessClient`'s) own content is a separate CSI inline ephemeral volume instead -- no PVC/PV of its own at all -- a fresh read-only btrfs snapshot of the golden tree, taken by `magpie-csi` the moment its own launcher Pod is actually scheduled; `controller` gates a server's `Pending` phase on `GetSyncStatus` first, so a Pod is never scheduled against a tree still mid-download.
- **`magpie-csi`** — a small CSI driver, the one component in the stack with real host block-device access (its Node plugin, one per node, `privileged: true`): loop-mounts a growable btrfs blob per node (the blob is a regular file -- any host filesystem works as its backing store, `mkfs.btrfs` formats the loop device itself, never the host disk underneath it) so both the golden-content `PersistentVolumeClaim` and every server/headless-client's own inline ephemeral snapshot work regardless of what filesystem the host actually has. Kubelet talks to it the same conformant way it talks to any CSI driver (Identity/Controller/Node gRPC services, the standard `external-provisioner`/`node-driver-registrar` sidecars) rather than through a bespoke API -- this replaced an earlier custom Connect-RPC design (`volume-manager`) that kept hitting new host-integration failure modes (AppArmor, cgroup device allowlists, udev rules) each of which needed its own bespoke fix; CSI's job is exactly this class of problem, so the privileged pieces now follow an established, widely-used pattern instead of being reasoned about from scratch.
- **`controller`** — a `kube-runtime` reconciler that turns `ArmaServer` custom resources into launcher `Deployment`s, rendering each one's `main.cfg`/`basic.cfg` along the way (see "Arma server config" below) and provisioning the technical Postgres role `launcher`'s own Arma-side extensions connect as. Also reconciles `HeadlessClient` objects (created/deleted to match `ArmaServer.spec.headless_clients` -- a fixed count set at creation, no separate scale-in/scale-out API, no CLI/TUI wiring yet, `kubectl edit armaserver` directly) into their own Deployments, hostNetwork like the server they belong to so `-connect=127.0.0.1` just works. No external listener, no auth surface.
- **`gateway`** — the cluster's public entrypoint, and JWT-authenticated `ArmaServer` CRUD plus deployment-like lifecycle (`Create`/`Start`/`Stop`/`Update`). Also serves the web UI's static assets under `/ui` (outside the auth middleware — the bundle has to load before anyone can sign in through it) and reads pod status/logs for `GetServerHealth`/`GetServerLogs`. Deliberately carries the least Kubernetes RBAC of anything here — `ArmaServer` read/write plus **read-only** `pods`/`pods/log`, still no `Deployment` access at all — because it's the one process a stolen bearer token can reach directly; logs sit behind their own `servers:logs` scope so listing servers doesn't imply reading everything they printed. Named `server-api` until it took the `/` catch-all on the single public host and stopped being only the `ArmaServer` API.
- **`registry`** — JWT-authenticated mod source registry (a Steam mod, a collection, a preset export, or a locally-uploaded zip mod) and mission (`.pbo`) storage, backed directly by the `ModSource` CRD. Also the one place that can export/import declarative cluster state (`admin export-state`/`import-state`, `admin:export`/`admin:import` scopes) — mod source registrations, ConfigMaps, and `ArmaServer` specs, deliberately excluding synced file content, Postgres data, ACL grants, and any live credential — which is why it's also the only service besides `controller`/`gateway` with any `ArmaServer`/`ConfigMap` RBAC at all.
- **`identity`** — OAuth2 login (Discord/GitHub/Google) and Steam login (OpenID 2.0 — Steam never adopted OIDC), account linking, and JWT issuance for every JWT-gated service above to verify. The first person to ever sign in is automatically granted every permission.

All inter-service and client-facing APIs are [ConnectRPC](https://connectrpc.com/) (`proto/`) -- the one exception is `magpie-csi`, which speaks plain CSI gRPC, since kubelet (its only client) doesn't speak Connect. Mod sources (`ModSource`), servers (`ArmaServer`), and headless clients (`HeadlessClient`) are Kubernetes CRDs, not database rows — `kubectl get modsources`/`kubectl get armaservers`/`kubectl get headlessclients` shows live state directly, and `sync-daemon`/`controller` reconcile them the same way any other operator would. Postgres holds what's left: missions, ACL grants, and identities.

## Deploying

Everything below is public: the repo, the release binaries, and the container images and Helm chart on GHCR. Nothing here needs a GitHub token, a login, or an image pull secret -- `imagePullSecrets` stays empty unless you're pulling from somewhere of your own.

First install, on a fresh host with no Kubernetes yet -- either from a checkout:

```bash
./deploy/k3s-bootstrap.sh   # installs k3s, walks through required secrets
```

or with no checkout at all, piped straight from GitHub like most install.sh-style tools do it:

```bash
curl -sSf https://raw.githubusercontent.com/skua-international/magpie/main/deploy/k3s-bootstrap.sh | bash
```

Both are the same script -- piping it in just skips needing a clone first, and it fetches `scripts/deploy.sh` (and, for `--ssh`, itself) fresh from GitHub the same way when it can't find a local copy. It ends by actually running `scripts/deploy.sh --install` for you, with every `--set` it resolved along the way.

`magpiectl install --bootstrap-k3s` (see "Installing the CLI" below) does the same first-install job as a single Go binary instead of a shell script -- installs k3s itself (data-dir and kubelet's own root-dir both pointed at `--data-dir`, not the OS disk), resolves/creates every bootstrap Secret, and runs the equivalent of `deploy --install`. `--ssh user@host` keeps the remote host's own footprint to just what genuinely has to run there: it detects the remote's architecture and downloads the matching Linux release binary directly onto it (never assumes the controlling machine's own platform matches the target's), runs *only* k3s install remotely, then fetches the resulting kubeconfig back and runs everything else -- secrets, `helm pull`/`upgrade` -- locally against it. helm/kubectl only need to be installed on whichever machine you're actually running `magpiectl` from, never the remote target.

`--bootstrap-k3s` requires passwordless sudo (locally, or for the `--ssh` user on the remote target) -- installing k3s is a genuinely root-only operation with no non-root alternative. There's no interactive password prompt (none of this works over a non-interactive `--ssh` session anyway), so a user that needs one will just fail outright rather than hang.

Upgrades (including the very first install, via `--install`) all go through one script, same pattern:

```bash
./scripts/deploy.sh                       # deploy this checkout's own chart version, same image tag
./scripts/deploy.sh 1.5.0                 # deploy a specific published version
./scripts/deploy.sh --image-tag c5130c2   # keep the chart version, swap just the images (e.g. testing an unreleased commit)
./scripts/deploy.sh --dry-run             # render + preflight without applying anything

# or, with no checkout:
curl -sSf https://raw.githubusercontent.com/skua-international/magpie/main/scripts/deploy.sh | bash -s -- 1.5.0
```

It pulls the chart from its OCI publish (`oci://ghcr.io/skua-international/magpie/charts/magpie`) rather than the local checkout, so it always deploys the exact artifact CI published for that version — never a locally-edited template that hasn't gone through CI. With no VERSION and no local checkout to default from, it resolves the latest GitHub release instead. See `scripts/deploy.sh --help` for the rest (namespace/release name overrides, preflighting that the target image tags actually exist in GHCR before touching anything, etc). See the chart's `values.yaml` for every knob — most have sane defaults.

### Steam authentication

There's no password-based bootstrap Secret at all -- a Steam password should never reach a deployed service, not even transiently. Run `magpiectl admin refresh-steam-auth` instead: it does a QR-code login against Steam directly from `magpiectl` itself (a native Go Steam client, `cli/magpie/internal/steamlogin` -- no separate helper binary), prints the QR code (and the equivalent `https://s.team/q/1/...` URL, for a device that already has the Steam app installed), and does the whole login client-side, on your own machine. Scan it with the Steam mobile app on whichever account you want the cluster to use. Only the resulting refresh token ever reaches the cluster (written to the `arma-steam-session` Secret via the `RefreshSteamAuth` RPC, which only ever accepts a refresh token, never a password), and that's what sync-daemon uses as the cluster's Steam identity for every workshop/depot operation from then on.

This isn't elevated access — visibility into private/unlisted mods and collections is scoped to whatever that specific Steam account can actually see (its own subscriptions, friends-only shares, etc.), same as browsing the Workshop as that account normally would. Use an account that's actually subscribed to / has visibility into whatever private content the servers need.

`syncDaemon.steamAuth.anonymous: true` exists (skips `refresh-steam-auth` entirely) but can only ever sync already-public workshop mods — Steam refuses the free-license grant that makes the Arma 3 Dedicated Server depot downloadable at all ("Not for anonymous users") for anonymous sessions, confirmed live. A real deployment always needs a real account via `refresh-steam-auth` regardless — that account doesn't need to own Arma 3 itself, just not be anonymous.

### OAuth2 login (Discord/GitHub/Google)

Steam is the only login method that works out of the box — Discord/GitHub/Google are fully implemented (`services/identity/src/oauth.rs`: generic Authorization Code flow + each provider's own userinfo REST endpoint, uniformly), but each needs its own app registered with that provider (a `client_id`/`client_secret` pair), which this chart deliberately doesn't create or default for you.

To enable one or more:

1. Register an OAuth2 app with the provider(s) you want (Discord Developer Portal / GitHub OAuth Apps / Google Cloud Console), with its redirect URI set to `<identity.baseUrl>/auth/<provider>/callback` (e.g. `https://api.example.com/auth/discord/callback`). `identity.baseUrl` defaults to the cluster's single public host — `http[s]://<ingress.host>.<ingress.baseDomain>` — so you normally don't set it yourself; it only needs an explicit value when something other than this chart fronts the cluster. Whatever it resolves to has to match what's registered here byte for byte, and has to be reachable from wherever the browser completing a login is.
   Where a login is allowed to *return* to is a separate control: identity accepts a `redirect_uri` only if it's loopback (that's `magpiectl`'s local callback listener, on an ephemeral port) or its origin matches `identity.baseUrl`'s. Since anything this chart serves publicly is same-origin with `baseUrl`, that covers the normal cases with no configuration. A UI hosted on some *other* origin needs it listed in `identity.allowedRedirectOrigins`, which is an open-redirect guard — only add origins you control.

2. Create a Secret holding whichever providers you're enabling, as `<PROVIDER>_CLIENT_ID`/`<PROVIDER>_CLIENT_SECRET` keys:
   ```bash
   kubectl create secret generic magpie-oauth -n <namespace> \
     --from-literal=DISCORD_CLIENT_ID=... --from-literal=DISCORD_CLIENT_SECRET=... \
     --from-literal=GITHUB_CLIENT_ID=...  --from-literal=GITHUB_CLIENT_SECRET=...
   ```
   Only set the pairs you actually want enabled — `identity` enables a provider only if both its keys are present (`config.rs`), and warns at startup if none are (Steam-only, same as leaving this unset entirely).
3. Set `identity.oauthSecret: magpie-oauth` (matching whatever name you used) and re-run `magpiectl upgrade`/`helm upgrade`.

### Your own login server (OpenID Connect)

Any OpenID Connect server (authentik, Keycloak, Zitadel, ...) can be one more login option:

1. Create an app for magpie there, with redirect URI `<identity.baseUrl>/auth/oidc/callback` and the scopes `openid` and `profile`.
2. Put its `OIDC_CLIENT_ID` and `OIDC_CLIENT_SECRET` in a Secret, and set `identity.oidc.issuer`, `identity.oidc.secret` and `identity.oidc.name` (the text on the login button).

People who already have an account here can link the new login from the Account page, like any other provider. To have that happen by itself, let the server report a person's other accounts in a userinfo claim, for example `{"discord": "<user id>"}`, and name that claim in `identity.oidc.linkClaim`. This trusts the server completely about who is who, so never use a claim people can edit themselves.

A site that shows the web UI in a frame, on the same address, can open `/ui/?login=oidc` to skip the login page for someone it has already signed in. Its address has to be in `identity.allowedRedirectOrigins`.

### Programs

A program in the same cluster, such as a chat bot, can use the API without a password. List its ServiceAccount and what it may do in `identity.serviceAccounts`:

```yaml
identity:
  serviceAccounts:
    - {namespace: bots, name: my-bot, scopes: ["missions:read", "missions:write"]}
```

Mount a token meant for magpie into its pod (the audience is `jwt.audience`):

```yaml
volumes:
  - name: magpie-token
    projected:
      sources: [{serviceAccountToken: {audience: magpie, path: token}}]
```

The program posts that token as `{"token": "..."}` to `/auth/service-account`, and gets an `access_token` that works for an hour, to send as `Authorization: Bearer <access_token>`. Kubernetes replaces the mounted token regularly, so read the file each time.

### Arma server config

`controller` renders every `ArmaServer`'s `main.cfg`/`basic.cfg` from a cluster-wide baseline ConfigMap (`charts/magpie/values.yaml`'s `armaConfig` block, one per install) merged with an optional per-server override ConfigMap (`ArmaServer.spec.configMap`, same key names, per-server wins key-by-key). The rendered files land as plain files under the server's own `SERVER_ROOT/configs/` on the host — not a mounted, read-only ConfigMap volume — so they stay hand-editable in place afterward if you need to.

Every ConfigMap this creates (the baseline, and any per-server override created via `servers create`'s prompt) carries a `magpie.skua.io/field-guide` annotation -- a per-key reference visible right in `kubectl edit`'s buffer. ConfigMap `data` itself has no native comment support (`kubectl edit` fetches the live object fresh from the API, which never had any to begin with), so this is the closest achievable equivalent.

Right after a successful `magpiectl install`/`deploy`/`upgrade`, you'll be prompted to open the baseline ConfigMap in `$EDITOR` (`kubectl edit`, under the hood). Edit it again any time with:

```bash
magpiectl admin armaconfig
```

**ConfigMap keys → `main.cfg`** (see `services/controller/src/arma_config.rs` for the exact rendering):

| Key | Type | Default | main.cfg field |
|---|---|---|---|
| `hostname` | string, placeholders | *(computed, see below)* | `hostname` |
| `prefix` / `suffix` | string | `""` / `" | Powered by MAGPIE"` | *(placeholders only)* |
| `max_players` | number | `64` | `maxPlayers` |
| `force_difficulty` / `forced_difficulty` | bool / string | `false` / `"veteran"` | `forcedDifficulty` (omitted unless forced) |
| `missions_whitelist` | comma-separated list | *(empty)* | `missionWhitelist[]` |
| `persist_without_players` | bool | `false` | `persistent` |
| `use_battleEye` | bool | `false` | `BattlEye` |
| `verify_signatures` | bool | `true` | `verifySignatures` (2/0) |
| `skip_lobby` | bool | `false` | `skipLobby` |
| `allowed_file_patching` | number (0/1/2) | `1` | `allowedFilePatching` |
| `disable_von` | bool | `true` | `disableVON` |
| `kick_timeout` | `"level:seconds,..."` | `0:1,1:1,2:1,3:1` | `kickTimeout[]` |
| `allow_zeus_composition_scripts` | bool | `true` | `zeusCompositionScriptLevel` (2/0) |
| `allow_custom_glasses` | bool | `false` | `allowProfileGlasses` |
| `max_ping` | number | `300` | `MaxPing` |
| `max_packet_loss` / `max_desync` | number | *unset* | `maxPacketLoss` / `maxDesync` |
| `password_admin` / `password` / `server_command_password` | string, placeholders + secrets | `""` | same-named fields |
| `motd` | comma-separated list, placeholders | *(empty)* | `motd[]` |
| `motd_interval` | number | *unset* | `motdInterval` |
| `other_properties` | raw text | `allowedLoadFileExtensions[]`/`allowedPreprocessFileExtensions[]`/`allowedHTMLLoadExtensions[]` (see `values.yaml`) | appended verbatim at the end |

**ConfigMap keys → launch flags** (not `main.cfg`/`basic.cfg` content -- these become the launcher's own argv, same merged ConfigMap regardless):

| Key | Type | Default | Launch flag |
|---|---|---|---|
| `limit_fps` | number | `300` | `-limitFPS=` |
| `additional_params` | raw text | *(empty)* | appended verbatim after the generated `-mod=`/CDLC args -- the one way to set extra launch flags now (replaces the old per-server `spec.params` field) |

`admins[]`/`filePatchingExceptions[]` are **never** ConfigMap keys — computed on every reconcile from identities holding the `arma:admin`/`arma:filepatch` scopes (`magpiectl` doesn't grant scopes today; use `registry_db::grant_scopes` directly, or the first-ever login, which gets `*`). This reads `linked_accounts`' Steam OpenID `provider_user_id`, already the exact SteamID64 string Arma wants.

**ConfigMap keys → `basic.cfg`**: `max_msg_send`, `max_size_guaranteed`, `max_size_nonguaranteed`, `min_bandwidth`, `max_bandwidth`, `min_error_to_send`, `min_error_to_send_near`, `basic_other_properties` — all default **unset** (omitted from the file entirely, not written as `0`).

**Placeholders**, usable in `hostname`, `password`/`password_admin`/`server_command_password`, and each `motd` entry:
- `{{server_name}}` — the `ArmaServer`'s own object name
- `{{prefix}}` / `{{suffix}}` — the merged config's own `prefix`/`suffix` keys
- Sane default: `hostname = "{{prefix}}{{server_name}}{{suffix}}"` (only applied when `hostname` is entirely absent from the merge, not when it's present-but-empty)

**Secret references**: `password`-family fields and any `env.<NAME>` key (see below) may be `{{secret:<name>/<key>}}` instead of a literal value, resolved via a live lookup — but *not* against the chart's own namespace. Secrets referenceable this way live in a dedicated `magpie-user-secrets` namespace (`userSecretsNamespace` in `values.yaml`, chart-created), kept separate on purpose: an operator-controlled ConfigMap value naming a Secret to read would otherwise be able to reach `magpie-postgres-creds`/`magpie-oauth`/etc. alongside it. Create your own Secrets there for anything you want referenceable this way.

**Extra env vars**: any merged-config key of the form `env.<NAME>` becomes an extra `<NAME>` env var on the launcher container (same placeholder/`{{secret:...}}` support), e.g. `env.SOME_API_KEY = "{{secret:my-secret/key}}"`.

## Observability

Every service emits structured JSON logs on stdout, publishes metrics in
Prometheus format on its own `/metrics`, and can export traces over OTLP.

**Metrics need no configuration.** Each Deployment already carries
`prometheus.io/scrape`, `prometheus.io/port` and `prometheus.io/path`
annotations, so any Prometheus doing annotation-based discovery picks
them up — deliberately plain annotations rather than PodMonitor CRDs, so
nothing has to install prometheus-operator to scrape magpie. Note that
this repo ships no Prometheus of its own; the addon stack is its own
piece of work.

**Traces are opt-in.** Set `observability.otlpEndpoint` (e.g.
`http://otel-collector.observability:4317`) and every service exports its
existing `tracing` spans over OTLP. Left empty — the default — no trace
pipeline is installed at all and the services behave exactly as they do
without it. Turning tracing on is a values change, not a code change.

`launcher` is the exception: traces and logs only, no `/metrics`. Arma
server Pods are `hostNetwork: true`, so a port it bound would land on the
node's real public interface. Its per-Pod CPU/memory/restarts come from
cAdvisor and kube-state-metrics via the `armaserver=<name>` label, and an
operator's own in-game exporter has a separate route in
(`ArmaServerSpec.metrics`).

### What's published

| Metric | Labels | Meaning |
| --- | --- | --- |
| `magpie_rpc_requests_total` | `path`, `status` | RPCs handled, by coarse outcome class (`2xx`/`401`/`403`/`404`/`5xx`) |
| `magpie_rpc_requests_in_flight` | `path` | RPCs currently being handled |
| `magpie_servers_total` | `phase` | ArmaServers by reconciliation phase; every phase always present, including zero |
| `magpie_identities_total` | — | Distinct people, not linked provider accounts |
| `magpie_mod_sources_total` | `kind` | Registered mod sources |
| `magpie_synced_mods_total` | — | Workshop mods tracked as verified-synced |
| `magpie_mod_size_bytes` | `mod_id` | On-disk size of one synced mod |
| `magpie_missions_total`, `magpie_missions_size_bytes_total` | — | Stored missions and their total size |
| `magpie_mission_size_bytes` | `mission_id` | One mission's size |
| `magpie_local_mods_total`, `magpie_local_mods_size_bytes_total` | — | Locally-uploaded zip mods |
| `magpie_local_mod_size_bytes` | `unique_id` | One local mod's size |
| `magpie_disk_usage_bytes` | `kind` | Cluster-wide usage (`mods`/`game_files`/`missions`), deduplicated across sources |
| `magpie_sync_content_bytes` | `kind` | sync-daemon's on-disk golden content |
| `magpie_sync_in_flight`, `magpie_sync_download_workers` | — | Running syncs, and the configured concurrency ceiling |
| `magpie_sync_duration_seconds` | — | Histogram of full-resync wall-clock duration |
| `magpie_sync_downloaded_bytes_total` | `depot_id` | Bytes pulled from Steam's CDN |
| `magpie_sync_chunks_total` | `outcome` | Chunks `verified` on disk vs `downloaded` |

### Queries worth having

Download throughput, the number that previously needed a shell loop
diffing blob sizes. It is a counter, so rate it — never graph it raw:

```promql
sum(rate(magpie_sync_downloaded_bytes_total[5m]))
```

Whether a slow resync is network-bound or disk-bound. Mostly `verified`
means revalidating what is already there; mostly `downloaded` means
actually fetching:

```promql
sum by (outcome) (rate(magpie_sync_chunks_total[5m]))
```

Whether sync-daemon is saturated — in-flight against its own ceiling,
which is published precisely so you don't have to know what
`DOWNLOAD_WORKERS` was set to:

```promql
magpie_sync_in_flight / magpie_sync_download_workers
```

RPC error rate by path, using the coarse status class:

```promql
sum by (path) (rate(magpie_rpc_requests_total{status!="2xx"}[5m]))
  / sum by (path) (rate(magpie_rpc_requests_total[5m]))
```

Content growth, for capacity planning against the CSI blob's ceiling:

```promql
sum by (kind) (magpie_sync_content_bytes)
```

Servers not in the phase they should be — anything failed, or stuck
pending long enough to be worth looking at:

```promql
magpie_servers_total{phase=~"failed|pending"} > 0
```

## Web UI

`gateway` serves a browser UI at `https://<ingress.host>.<ingress.baseDomain>/ui` — the same single public host everything else uses, so there's no extra hostname, DNS record or certificate to arrange. It ships inside the `gateway` image; nothing to install or enable.

It covers what `magpiectl` does — servers (create, start/stop, resync, edit mod sources, logs, health), mod sources (Steam URL, preset HTML, local zip upload), missions, the Steam session — plus three things the CLI has no equivalent for: **access control**, assigning scopes per person, **secrets** in the user-secrets namespace, and **Workshop collections**.

### Workshop collections

The Collections tab turns an Arma 3 Launcher preset export into a Steam Workshop collection published by the cluster's own Steam account (the one `refresh-steam-auth` signed in), so players get one link to subscribe to instead of a file to import. Import the preset, remove or add mods by Workshop link, pick a visibility (unlisted by default — shareable by link, not in public search), and publish. Collections the account has published are listed there to edit or delete later; a collection pasted in by link is flattened into its mods, so copying someone else's collection into a new one works the same way.

This goes the opposite direction from mod sources and touches nothing in the cluster: publishing a collection doesn't sync it, and a collection only becomes a mod source if you add its link as one. Every collection RPC needs `admin:steam-auth`, the same scope as the Steam login itself, since they act as that account.

Going the other way, any Steam-backed mod source — or a server, meaning every source it loads combined — downloads as a Launcher preset file (the **Preset** button on each row), so players can load exactly what a server runs with one import. It's built from what the cluster has already resolved, not a fresh Steam lookup; local (zip) mods are left out, since players can't get them from the Workshop, and the page says so when it happens.

The Steam calls behind collections can be checked against a real account without deploying anything — this publishes a private collection, edits it, and deletes it again:

```bash
STEAM_USER=... STEAM_REFRESH_TOKEN=... cargo run -p steam-sync --example collection_probe
```

Sign in with the same providers `magpiectl` uses. Only providers you've actually configured are offered (Steam always is — it needs no app registration), so the buttons match what will really work.

One thing to know if you host the UI anywhere other than gateway itself: `identity` only accepts an OAuth `redirect_uri` that is loopback (that's `magpiectl`'s local callback listener) or an origin you've explicitly allowed. gateway's own origin is allowed automatically, so the bundled UI needs no configuration; a UI served from somewhere else needs its origin added to `identity.allowedRedirectOrigins`. It's an open-redirect guard, so only add origins you control.

## Installing the CLI

`magpiectl` is both a direct CLI (`magpiectl servers list`, `magpiectl deploy`, ...) and, run with no subcommand, an interactive TUI — everything the TUI can do is also a direct invocation, and vice versa (see `cli/magpie/internal/actions`, the one implementation both surfaces call into). It can also drive the cluster's own lifecycle directly (`magpiectl deploy`/`upgrade`/`install`, shelling out to `helm`/`kubectl` the same way `scripts/deploy.sh` does) and establish the cluster's Steam session (`magpiectl admin refresh-steam-auth`, see "Steam authentication" above) without needing a repo checkout at all.

Download a prebuilt binary from [the latest release](https://github.com/skua-international/magpie/releases/latest):

```bash
# Linux/macOS -- picks the right archive for your OS/arch automatically
os="$(uname -s | tr '[:upper:]' '[:lower:]')"
arch="$(uname -m | sed -e 's/x86_64/amd64/' -e 's/aarch64/arm64/')"
curl -sSfL "https://github.com/skua-international/magpie/releases/latest/download/magpiectl_${os}_${arch}.tar.gz" \
  | tar xz -C /usr/local/bin magpiectl
```

Windows: download `magpiectl_windows_amd64.zip` from the releases page.

Then point it at your cluster and log in:

```bash
magpiectl --api-url http://api.magpie.local auth login
magpiectl completion install   # optional -- bash/zsh/fish/powershell autocompletion
```

The cluster exposes a **single public host**, `<ingress.host>.<ingress.baseDomain>` (default `api.magpie.local`), which routes to `gateway`, `registry` and `identity` by path prefix. Set it once with `magpiectl target` and later invocations pick it up automatically; `MAGPIE_API_URL` and `--api-url` override it in that order.

(That base URL is this chart's own `ingress.host`/`ingress.baseDomain` default — override to match whatever you actually set at install time. `http://` above matches that local default; a real public deployment sets `ingress.tls.enabled: true` plus `ingress.tls.clusterIssuer` to a cert-manager `ClusterIssuer` already installed in the cluster, and the Ingress picks up a real cert instead — needed for Steam OAuth login to work for anyone off the local network at all, since the callback URL has to actually be reachable from wherever the browser is.)

> **Upgrading from a pre-single-entrypoint install?** Each service used to get its own hostname (`identity.`/`registry.`/`server-api.<baseDomain>`) and `magpiectl` took three separate URL flags. Those hostnames are gone. Re-run `magpiectl target` to save the new one — a `target.json` still holding the old three is detected and warned about rather than silently dialing a dead host. Retiring the old DNS records is manual if you use external-dns with `policy: upsert-only`, and **each OAuth provider's registered redirect URI must be updated** to the new host (see below), or logins break at the callback.

Building from source instead (e.g. to run an unreleased commit): `cd cli/magpie && go install ./cmd/magpiectl` -- only works from within a clone of this monorepo, since `cli/magpie`'s `go.mod` points at `generated/go` via a relative `replace` directive rather than a published module.

## Repo layout

```
crates/                shared library crates (steam-sync, registry-db, authn, protocol, crd, ...)
services/              the service binaries described above (including magpie-csi)
cli/magpie/            the magpie CLI/TUI (Go)
web/                   the web UI (React + Vite + TypeScript), served by gateway at /ui
proto/                 ConnectRPC service definitions
generated/             ConnectRPC stubs generated from proto/ (Go + TypeScript, committed)
charts/magpie/         the Helm chart
deploy/                k3s-bootstrap.sh
scripts/               deploy.sh
Dockerfile.workspace   compiles the Rust service binaries and the web UI in one build (see Development below)
```

## Development

```bash
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
```

The 6 Rust service binaries are compiled once, together, by `Dockerfile.workspace` (`cargo-chef` for dependency-layer caching, built from the repo root — every service needs the full workspace's `Cargo.lock`/manifests to resolve), rather than each service having its own multi-stage Rust build. Each `services/*/Dockerfile` is just a thin packaging step on top of that -- `COPY` the already-built binary plus whatever runtime `apt` packages it needs, nothing else. `.github/workflows/build-images.yml` runs `Dockerfile.workspace` once (`build-workspace`) on push to `main`, hands the resulting binaries (plus the built web UI, which the same file builds in a Node stage) to the packaging builds as a job artifact, and pushes all 7 images to `ghcr.io/skua-international/magpie/*`. `magpie-csi` is the odd one out: it's Go, so it isn't part of that shared Rust build and has its own self-contained multi-stage Dockerfile. Release tags are a separate, manually-triggered promotion step (`.github/workflows/release.yml`) that retags/republishes what a passing commit already built, rather than rebuilding anything.

## Acknowledgements

- Brett for the original Arma 3 Docker setup @ https://github.com/BrettMayson/Arma3Server
- ilbinek for IDEAL and letting me steal the steam auth flow @ https://github.com/ilbinek/ideal
- jonpas for catching some bugs in https://github.com/LinkIsGrim/Arma3Server which persisted in the launcher service
- [Skua International](https://skua.international) for annoying me
