<!-- Co-op building dialog: host a live co-op code for co-developers or join a friend's build. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import {
    api,
    errorText,
    type CoopEvent,
    type CoopGuestStatus,
    type CoopHostView,
    type Instance,
    type PackImport,
    type Snapshot,
  } from "../lib/api";
  import { relative } from "../lib/format";
  import { trapFocus } from "../lib/focus";
  import Row from "./Row.svelte";

  let { inst }: { inst: Instance | null } = $props();

  const canHost = $derived(!!inst && inst.loader !== "horizon" && !inst.coop_guest && inst.pack?.source !== "sync");
  const isGuest = $derived(!!inst && inst.coop_guest);

  let mode = $state<"host" | "join">("host");

  // Host state
  let hostView = $state<CoopHostView | null>(null);
  let allowMods = $state(true);
  let allowConfigs = $state(true);
  let customAddr = $state("");
  let busy = $state(false);
  let hostError = $state<string | null>(null);
  let pendingSnap = $state<Snapshot | null>(null);

  // Guest state
  let guestStatus = $state<CoopGuestStatus | null>(null);
  let guestActor = $state("");
  let savingActor = $state(false);

  // Join form state
  let joinCode = $state("");
  let joinActor = $state(app.activeAccount?.username ?? "");
  let joining = $state(false);

  $effect(() => {
    mode = canHost ? "host" : "join";
  });

  async function loadHost(id: string) {
    hostError = null;
    try {
      const [view, snap] = await Promise.all([api.coopHostStatus(id), api.snapshotPending(id)]);
      hostView = view;
      allowMods = view.permissions.allow_mods;
      allowConfigs = view.permissions.allow_configs;
      customAddr = view.custom_addr ?? "";
      pendingSnap = snap;
    } catch (e) {
      hostError = errorText(e);
    }
  }

  async function loadGuest(id: string) {
    try {
      const st = await api.coopGuestStatus(id);
      guestStatus = st;
      guestActor = st.actor;
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  // Keyed on the id, so refreshing the library doesn't reset what's being typed here.
  const instId = $derived(inst?.id ?? null);
  $effect(() => {
    if (!instId) return;
    if (isGuest) void loadGuest(instId);
    else if (canHost) void loadHost(instId);
  });

  // Live refresh activity log while dialog is open.
  $effect(() => {
    void app.coopEpoch;
    const cur = inst;
    if (!cur || !hostView?.active) return;
    void Promise.all([api.coopHostEvents(cur.id), api.snapshotPending(cur.id)]).then(([events, snap]) => {
      if (hostView) hostView = { ...hostView, events };
      pendingSnap = snap;
    });
  });

  async function startOrUpdateHost() {
    if (!inst) return;
    busy = true;
    try {
      hostView = await api.coopStart(
        inst.id,
        { allow_mods: allowMods, allow_configs: allowConfigs },
        customAddr.trim() || null,
        true,
      );
      hostError = null;
      await app.refreshInstances();
      app.toast("Co-op building is live");
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      busy = false;
    }
  }

  async function togglePermission(nextMods: boolean, nextConfigs: boolean) {
    const before: [boolean, boolean] = [allowMods, allowConfigs];
    allowMods = nextMods;
    allowConfigs = nextConfigs;
    if (!inst || !hostView?.active) return;
    try {
      hostView = await api.coopStart(
        inst.id,
        { allow_mods: nextMods, allow_configs: nextConfigs },
        hostView.custom_addr,
      );
    } catch (e) {
      [allowMods, allowConfigs] = before;
      app.toast(errorText(e));
    }
  }

  async function regenerateCode() {
    if (!inst) return;
    busy = true;
    try {
      hostView = await api.coopRegenerate(inst.id);
      app.toast("Generated a new co-op code. The old code no longer works.");
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      busy = false;
    }
  }

  async function stopHosting() {
    if (!inst) return;
    busy = true;
    try {
      await api.coopStop(inst.id);
      hostView = {
        active: false,
        code: null,
        opened: false,
        port: hostView?.port ?? 47630,
        permissions: { allow_mods: allowMods, allow_configs: allowConfigs },
        custom_addr: customAddr.trim() || null,
        events: hostView?.events ?? [],
      };
      await app.refreshInstances();
      app.toast("Stopped Co-op building");
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      busy = false;
    }
  }

  async function undoHostChanges() {
    if (!inst || !pendingSnap) return;
    try {
      await api.snapshotRestore(inst.id, pendingSnap.id);
      pendingSnap = null;
      app.overviewEpoch++;
      app.coopEpoch++;
      app.toast("Restored mods and configs to before the co-op edits");
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function saveActor() {
    if (!inst || !guestActor.trim()) return;
    savingActor = true;
    try {
      const clean = await api.coopSetActor(inst.id, guestActor.trim());
      guestActor = clean;
      if (guestStatus) guestStatus = { ...guestStatus, actor: clean };
      app.toast(`Updated your builder name to ${clean}`);
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      savingActor = false;
    }
  }

  async function syncGuestNow() {
    if (!inst) return;
    try {
      const job = await api.syncNow(inst.id);
      app.watchJob(job, (j) => {
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") app.jobFailed(j.state.message);
        else if (j.state.kind === "done") {
          const r = j.state.result as { updated: number; removed: number };
          void app.refreshInstances();
          void loadGuest(inst.id);
          app.overviewEpoch++;
          app.coopEpoch++;
          app.toast(
            r.updated + r.removed === 0
              ? "Already up to date with host"
              : `Pulled ${r.updated + r.removed} change${r.updated + r.removed === 1 ? "" : "s"}`,
          );
        }
      });
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function join() {
    const raw = joinCode.trim();
    if (!raw) return;
    joining = true;
    try {
      const job = await api.coopJoin(raw, joinActor.trim() || null);
      app.dialog = null;
      app.watchJob(job, (j) => {
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") {
          app.jobFailed(j.state.message);
        } else if (j.state.kind === "done") {
          const res = j.state.result as PackImport;
          void app.refreshInstances().then(() => {
            app.selectedId = res.instance_id;
            app.route = { name: "content", id: res.instance_id };
            app.toast("Joined Co-op workspace. Changes to mods and configs sync live.");
          });
        }
      });
    } catch (e) {
      app.toast(errorText(e));
      joining = false;
    }
  }

  function copyCode() {
    const c = hostView?.code;
    if (!c) return;
    void navigator.clipboard
      .writeText(c)
      .then(() => app.toast("Copied Co-op builder code"))
      .catch(() => app.toast("Couldn't copy to clipboard"));
  }

  function verb(a: CoopEvent["action"]): string {
    switch (a) {
      case "added": return "added";
      case "updated": return "edited";
      case "removed": return "removed";
      case "enabled": return "enabled";
      case "disabled": return "disabled";
    }
  }

  const events = $derived(
    [...(isGuest ? (guestStatus?.status?.events ?? []) : (hostView?.events ?? []))].reverse().slice(0, 25),
  );
</script>

<div class="scrim" role="presentation" onclick={() => !busy && !joining && (app.dialog = null)}></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="coop-title" use:trapFocus>
  <header>
    <div>
      <h2 class="title-l" id="coop-title">Co-op building</h2>
      <p class="body-s muted">
        {isGuest
          ? `Connected workspace for ${inst?.name}`
          : mode === "host" && canHost
            ? `Friends change the mods and configs of ${inst?.name} with you, live.`
            : "Work on a friend's modpack with them, live."}
      </p>
    </div>
    <button class="icon-btn state" aria-label="Close" onclick={() => (app.dialog = null)}>
      <span class="icon">close</span>
    </button>
  </header>

  {#if !isGuest && canHost}
    <div class="segmented modes" role="group" aria-label="Co-op mode">
      <button class="state" aria-pressed={mode === "host"} onclick={() => (mode = "host")}>Host</button>
      <button class="state" aria-pressed={mode === "join"} onclick={() => (mode = "join")}>Join with a code</button>
    </div>
  {/if}

  {#if isGuest && inst}
    <div class="group section">
      <Row
        title={guestStatus?.online ? `Connected to ${guestStatus.host_name}` : "Host offline"}
        description={guestStatus?.online
          ? guestStatus.behind
            ? "New changes are ready on the host."
            : "Up to date. Mods and config edits you make push live to the host."
          : guestStatus?.error ?? "Make sure the host has Elysium open."}
      >
        <button class="btn tonal state" onclick={syncGuestNow}>Sync now</button>
      </Row>
      {#if guestStatus?.status}
        <Row
          title="Permissions"
          description="{guestStatus.status.permissions.allow_mods ? 'Mods allowed' : 'Mods locked'} · {guestStatus.status.permissions.allow_configs ? 'Configs allowed' : 'Configs locked'}"
        />
      {/if}
      <Row title="Your builder name" description="Shown in the host's live activity feed">
        <form class="inline-form" onsubmit={(e) => { e.preventDefault(); void saveActor(); }}>
          <input class="mini-input" bind:value={guestActor} maxlength="32" placeholder="Name" />
          <button class="btn tonal state" type="submit" disabled={savingActor || !guestActor.trim()}>Save</button>
        </form>
      </Row>
    </div>

    {#if events.length > 0}
      <div class="activity">
        <h3 class="label-l">Recent activity</h3>
        <ul class="group feed">
          {#each events as ev (ev.seq)}
            <li>
              <span class="body-s"><strong>{ev.actor}</strong> {verb(ev.action)} <code>{ev.detail ?? ev.path}</code></span>
              <span class="body-s muted">{relative(ev.at)}</span>
            </li>
          {/each}
        </ul>
      </div>
    {/if}
  {:else if mode === "host" && canHost && inst}
    <div class="group section">
      <Row title="Allow mod changes" description="Friends can install, upload .jar files, toggle and delete mods & packs">
        <input
          class="switch"
          type="checkbox"
          checked={allowMods}
          onchange={(e) => void togglePermission(e.currentTarget.checked, allowConfigs)}
        />
      </Row>
      <Row title="Allow config edits" description="Friends can edit, create and delete files under config/, defaultconfigs/ and kubejs/">
        <input
          class="switch"
          type="checkbox"
          checked={allowConfigs}
          onchange={(e) => void togglePermission(allowMods, e.currentTarget.checked)}
        />
      </Row>
      <Row
        title="Custom address (optional)"
        description="For Tailscale, ZeroTier or tunnels (e.g. 100.64.0.1 or host:port). Leave blank to auto-detect."
      >
        <input
          class="mini-input addr"
          bind:value={customAddr}
          placeholder="Auto"
          spellcheck="false"
          autocomplete="off"
        />
      </Row>
    </div>

    {#if !hostView && !hostError}
      <p class="body-s muted" role="status">{inst.coop_host ? "Getting your code…" : "Checking co-op…"}</p>
    {:else if !hostView?.active}
      {#if hostError}<p class="body-s" role="alert">{hostError}</p>{/if}
      <div class="start-bar">
        <p class="body-s muted">Elysium saves a restore point automatically before a teammate modifies files.</p>
        <button class="btn filled state" disabled={busy} onclick={startOrUpdateHost}>
          <span class="icon">groups</span>{busy ? "Starting…" : "Start Co-op & get code"}
        </button>
      </div>
    {:else}
      <div class="group code-box">
        <div class="code-top">
          <span class="live-pill"><span class="dot"></span>Co-op live</span>
          <div class="code-btns">
            <button class="btn text state" disabled={busy} onclick={startOrUpdateHost} title="Update code with current address">Refresh</button>
            <button class="btn text state" disabled={busy} onclick={regenerateCode} title="Invalidate old code and make a new one">New code</button>
            <button class="btn filled state" disabled={!hostView.code} onclick={copyCode}>
              <span class="icon">content_copy</span>Copy code
            </button>
          </div>
        </div>
        {#if hostView.code}
          <code class="code-val">{hostView.code}</code>
        {/if}
        {#if !hostView.opened && !hostView.custom_addr}
          <p class="body-s muted">
            Your router didn't open TCP port {hostView.port} automatically. Friends on your LAN can join already; for remote teammates, forward TCP port {hostView.port} or enter your Tailscale/tunnel address above and click Refresh.
          </p>
        {/if}
      </div>

      <div class="host-footer">
        {#if pendingSnap}
          <button class="btn tonal state" onclick={undoHostChanges}>
            <span class="icon">undo</span>Undo remote edits
          </button>
        {/if}
        <button class="btn text danger state" disabled={busy} onclick={stopHosting}>Stop Co-op</button>
      </div>

      {#if events.length > 0}
        <div class="activity">
          <h3 class="label-l">Live activity</h3>
          <ul class="group feed">
            {#each events as ev (ev.seq)}
              <li>
                <span class="body-s"><strong>{ev.actor}</strong> {verb(ev.action)} <code>{ev.detail ?? ev.path}</code></span>
                <span class="body-s muted">{relative(ev.at)}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}
    {/if}
  {:else}
    <form class="group join-box" onsubmit={(e) => { e.preventDefault(); void join(); }}>
      <label class="field-col">
        <span class="label-l">Co-op builder code</span>
        <input
          class="text-input"
          bind:value={joinCode}
          placeholder="elysium-…"
          spellcheck="false"
          autocomplete="off"
        />
      </label>
      <label class="field-col">
        <span class="label-l">Your name (shown in activity log)</span>
        <input
          class="text-input"
          bind:value={joinActor}
          maxlength="32"
          placeholder="Your name or username"
        />
      </label>
      <div class="join-actions">
        <button class="btn text state" type="button" onclick={() => (app.dialog = null)}>Cancel</button>
        <button class="btn filled state" type="submit" disabled={joining || !joinCode.trim().startsWith("elysium-")}>
          <span class="icon">groups</span>{joining ? "Joining…" : "Join Co-op"}
        </button>
      </div>
    </form>
  {/if}
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.34); z-index: 40; animation: fade 200ms linear; }
  @keyframes fade { from { opacity: 0; } }
  @keyframes rise { from { opacity: 0; transform: translate(-50%, calc(-50% + 20px)) scale(0.98); } }
  .dialog {
    position: fixed;
    z-index: 41;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    width: min(600px, calc(100vw - 48px));
    max-height: calc(100vh - 48px);
    overflow-y: auto;
    padding: 24px 28px 28px;
    border-radius: 28px;
    background: var(--card);
    box-shadow: var(--shadow-float);
    display: flex;
    flex-direction: column;
    gap: 16px;
    animation: rise 420ms var(--spring);
  }
  header { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; }
  header p { margin-top: 4px; }
  .modes { display: flex; }
  .modes button { flex: 1; justify-content: center; }
  .section { background: var(--bg); }
  .inline-form { display: flex; gap: 6px; align-items: center; }
  .mini-input {
    height: 36px;
    width: 148px;
    padding: 0 10px;
    border-radius: 10px;
    border: 1px solid var(--separator);
    background: var(--card);
    color: var(--label);
    font: inherit;
    font-size: 14px;
    user-select: text;
  }
  .mini-input.addr { width: 175px; font-family: var(--mono); font-size: 13px; }
  .mini-input:focus { outline: 2px solid var(--accent); outline-offset: -1px; }
  .start-bar { display: flex; align-items: center; justify-content: space-between; gap: 14px; flex-wrap: wrap; }
  .start-bar p { flex: 1; min-width: 180px; }
  .code-box {
    background: var(--bg);
    padding: 14px 16px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .code-top { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; }
  .code-btns { display: flex; align-items: center; gap: 6px; }
  .code-btns .btn { height: 34px; padding: 0 14px; font-size: 14px; }
  .live-pill {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-size: 13px;
    font-weight: 700;
    color: #30d158;
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: #30d158;
    box-shadow: 0 0 0 3px rgb(48 209 88 / 0.22);
  }
  .code-val {
    display: block;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--card);
    border: 1px solid var(--separator);
    font-family: var(--mono);
    font-size: 12px;
    color: var(--label-2);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    user-select: all;
  }
  .host-footer { display: flex; justify-content: flex-end; gap: 8px; align-items: center; }
  .activity { display: flex; flex-direction: column; gap: 8px; }
  .feed {
    list-style: none;
    margin: 0;
    padding: 4px 14px;
    background: var(--bg);
    max-height: 190px;
    overflow-y: auto;
  }
  .feed li {
    display: flex;
    justify-content: space-between;
    align-items: baseline;
    gap: 12px;
    padding: 8px 0;
    border-top: 1px solid var(--separator);
  }
  .feed li:first-child { border-top: 0; }
  .feed code {
    font-family: var(--mono);
    font-size: 12px;
    padding: 1px 5px;
    border-radius: 6px;
    background: var(--fill);
  }
  .join-box {
    background: var(--bg);
    padding: 16px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .field-col { display: flex; flex-direction: column; gap: 6px; }
  .text-input {
    height: 42px;
    padding: 0 14px;
    border-radius: 12px;
    border: 1px solid var(--separator);
    background: var(--card);
    color: var(--label);
    font: inherit;
    user-select: text;
  }
  .text-input:focus { outline: 2px solid var(--accent); outline-offset: -1px; }
  .join-actions { display: flex; justify-content: flex-end; gap: 8px; }
</style>
