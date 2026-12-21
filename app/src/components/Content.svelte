<!-- What's installed in an instance: search, filter, bulk toggle/remove, drag-drop, safe updates. -->
<script lang="ts">
  import { app, type MenuItem } from "../lib/store.svelte";
  import {
    api,
    errorText,
    fileSrc,
    LOADER_NAMES,
    type ContentKind,
    type ContentUpdate,
    type CoopGuestStatus,
    type InstalledContent,
    type Snapshot,
    type StartupReport,
  } from "../lib/api";
  import { span } from "../lib/format";
  import { installProject, installedVersion, KIND_LABELS } from "../lib/install.svelte";
  import { open as openDialog } from "@tauri-apps/plugin-dialog";
  import ConfigEditor from "./ConfigEditor.svelte";

  let { id }: { id: string } = $props();

  type WorkspaceTab = ContentKind | "config";
  const contentTabs: ContentKind[] = ["mod", "resourcepack", "shader"];
  let tab = $state<WorkspaceTab>("mod");
  let items = $state<InstalledContent[]>([]);
  let configCount = $state(0);
  let loaded = $state(false);
  let updates = $state<ContentUpdate[] | null>(null);
  let checking = $state(false);
  let updating = $state(false);
  let query = $state("");
  let statusFilter = $state<"all" | "enabled" | "disabled">("all");
  let sortBy = $state<"name" | "size">("name");
  let selected = $state<Set<string>>(new Set());
  let searchEl = $state<HTMLInputElement>();

  // Co-op live state for this workspace.
  let guestStatus = $state<CoopGuestStatus | null>(null);
  let guestSyncing = $state(false);
  let guestSyncVersion = $state(0);
  let copyingHostCode = $state(false);

  const inst = $derived(app.instances.find((i) => i.id === id));
  const modsLocked = $derived(!!inst?.coop_guest && guestStatus?.status?.permissions.allow_mods === false);
  const configsLocked = $derived(!!inst?.coop_guest && guestStatus?.status?.permissions.allow_configs === false);

  const tabCounts = $derived.by(() => {
    const counts: Record<ContentKind, number> = { mod: 0, modpack: 0, resourcepack: 0, shader: 0, datapack: 0 };
    for (const item of items) counts[item.entry.kind]++;
    return counts;
  });

  const shown = $derived.by(() => {
    const q = query.trim().toLowerCase();
    const list = items.filter((i) => {
      if (i.entry.kind !== tab) return false;
      if (statusFilter === "enabled" && !i.enabled) return false;
      if (statusFilter === "disabled" && i.enabled) return false;
      if (q && !i.entry.title.toLowerCase().includes(q) && !i.entry.file.toLowerCase().includes(q)) return false;
      return true;
    });
    if (sortBy === "size") return [...list].sort((a, b) => b.size - a.size);
    return list;
  });

  let pending = $state<Snapshot | null>(null);
  let startup = $state<StartupReport | null>(null);

  let loadSeq = 0;
  async function load() {
    const mine = ++loadSeq;
    try {
      const [list, snap, cfgs] = await Promise.all([
        api.contentList(id),
        api.snapshotPending(id),
        api.configList(id).catch(() => []),
      ]);
      if (mine !== loadSeq) return;
      items = list;
      pending = snap;
      configCount = cfgs.length;
      loaded = true;
      // Drop selections that no longer exist.
      const valid = new Set(list.map((i) => i.entry.file));
      if ([...selected].some((f) => !valid.has(f))) {
        selected = new Set([...selected].filter((f) => valid.has(f)));
      }
    } catch (e) {
      if (mine === loadSeq) {
        loaded = true;
        app.toast(errorText(e));
      }
    }
  }

  function pullCoopChanges(quiet = false) {
    if (guestSyncing) return;
    guestSyncing = true;
    void api
      .syncNow(id)
      .then((job) => {
        app.watchJob(job, (j) => {
          void app.dismissJob(j.id);
          guestSyncing = false;
          if (j.state.kind === "failed") {
            if (!quiet) app.toast(j.state.message);
            return;
          }
          if (j.state.kind === "done") {
            const r = j.state.result as { updated: number; removed: number };
            void app.refreshInstances();
            void load();
            guestSyncVersion++;
            app.overviewEpoch++;
            if (r.updated + r.removed > 0) {
              app.toast(`Synced ${r.updated + r.removed} co-op change${r.updated + r.removed === 1 ? "" : "s"}`);
            } else if (!quiet) {
              app.toast("Already up to date with co-op host");
            }
          }
        });
      })
      .catch((e) => {
        guestSyncing = false;
        if (!quiet) app.toast(errorText(e));
      });
  }

  async function copyHostCoopCode() {
    if (copyingHostCode) return;
    copyingHostCode = true;
    try {
      const view = await api.coopHostStatus(id);
      if (!view.code) {
        app.dialog = { coop: id };
        return;
      }
      await navigator.clipboard.writeText(view.code);
      app.toast("Copied Co-op builder code");
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      copyingHostCode = false;
    }
  }

  // Co-op guest live poller: checks host status every 4s and pulls new changes automatically.
  $effect(() => {
    const curId = id;
    const isGuest = !!inst?.coop_guest;
    if (!isGuest) {
      guestStatus = null;
      return;
    }
    let live = true;
    let timer: ReturnType<typeof setTimeout> | null = null;
    async function poll() {
      if (!live) return;
      try {
        const st = await api.coopGuestStatus(curId);
        if (!live) return;
        guestStatus = st;
        if (st.online && st.behind && !guestSyncing) {
          pullCoopChanges(true);
        }
      } catch {
        // Ignore transient poll errors.
      }
      if (live) timer = setTimeout(() => void poll(), 4000);
    }
    void poll();
    return () => {
      live = false;
      if (timer) clearTimeout(timer);
    };
  });

  $effect(() => {
    const cur = id;
    loaded = false;
    updates = null;
    selected = new Set();
    let live = true;
    api.startupReport(cur).then((r) => live && (startup = r)).catch(() => live && (startup = null));
    return () => { live = false; };
  });

  $effect(() => {
    void id;
    void installedVersion.n;
    void app.coopEpoch;
    void load();
  });

  $effect(() => {
    void tab;
    selected = new Set();
  });

  async function undo() {
    if (!pending) return;
    try {
      await api.snapshotRestore(id, pending.id);
      app.toast("Mods and settings are back to how they were before the update");
      updates = null;
      app.overviewEpoch++;
      await load();
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function toggle(item: InstalledContent) {
    try {
      await api.contentSetEnabled(id, item.entry.file, !item.enabled);
      app.overviewEpoch++;
      await load();
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function remove(item: InstalledContent) {
    try {
      await api.contentRemove(id, item.entry.file);
      app.toast(`Removed ${item.entry.title}`);
      app.overviewEpoch++;
      await load();
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  function togglePick(file: string) {
    const next = new Set(selected);
    if (next.has(file)) next.delete(file);
    else next.add(file);
    selected = next;
  }

  async function bulkSetEnabled(enabled: boolean) {
    const files = [...selected];
    for (const file of files) {
      try {
        await api.contentSetEnabled(id, file, enabled);
      } catch (e) {
        app.toast(errorText(e));
      }
    }
    selected = new Set();
    app.overviewEpoch++;
    await load();
    app.toast(`${enabled ? "Enabled" : "Disabled"} ${files.length} item${files.length === 1 ? "" : "s"}`);
  }

  async function bulkRemove() {
    const files = [...selected];
    for (const file of files) {
      try {
        await api.contentRemove(id, file);
      } catch (e) {
        app.toast(errorText(e));
      }
    }
    selected = new Set();
    app.overviewEpoch++;
    await load();
    app.toast(`Removed ${files.length} item${files.length === 1 ? "" : "s"}`);
  }

  async function addLocalFiles() {
    if (tab === "config" || modsLocked) return;
    const ext = tab === "mod" ? ["jar"] : ["zip"];
    const picked = await openDialog({
      title: `Add ${KIND_LABELS[tab].toLowerCase()}`,
      multiple: true,
      filters: [{ name: KIND_LABELS[tab], extensions: ext }],
    });
    if (!picked) return;
    const paths = Array.isArray(picked) ? picked : [picked];
    if (!paths.length) return;
    try {
      const added = await api.installLocalContent(id, tab, paths);
      app.overviewEpoch++;
      await load();
      app.toast(`Added ${added.length} file${added.length === 1 ? "" : "s"}`);
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  function pageUrl(e: InstalledContent["entry"]): string | null {
    if (!e.project_id) return null;
    if (e.source === "modrinth") return `https://modrinth.com/project/${encodeURIComponent(e.project_id)}`;
    if (e.source === "curseforge") return `https://www.curseforge.com/projects/${encodeURIComponent(e.project_id)}`;
    return null;
  }

  function menuFor(item: InstalledContent): MenuItem[] {
    const url = pageUrl(item.entry);
    return [
      { label: item.enabled ? "Disable" : "Enable", icon: item.enabled ? "toggle_off" : "toggle_on", disabled: modsLocked, run: () => void toggle(item) },
      ...(url ? [{ label: "Open page", icon: "open_in_new", run: () => void api.openUrl(url).catch((e) => app.toast(errorText(e))) }] : []),
      "separator",
      { label: "Remove", icon: "delete", danger: true, disabled: modsLocked, run: () => void remove(item) },
    ];
  }

  async function checkUpdates() {
    checking = true;
    try {
      updates = await api.contentUpdates(id);
      if (updates.length === 0) app.toast("Everything is up to date");
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      checking = false;
    }
  }

  async function update(u: ContentUpdate) {
    if (updating) return;
    const item = items.find((i) => i.entry.file === u.file);
    if (!(await restorePoint(`Updating ${item?.entry.title ?? u.latest.name}`))) return;
    updating = true;
    try {
      await applyUpdate(u);
    } finally {
      updating = false;
    }
  }

  /** Updates everything listed sequentially under one restore point so content.json never races. */
  async function updateAll() {
    if (updating) return;
    const all = [...(updates ?? [])];
    if (!all.length || !(await restorePoint(`Updating ${all.length} item${all.length === 1 ? "" : "s"}`))) return;
    updating = true;
    try {
      for (const u of all) {
        await applyUpdate(u);
      }
    } finally {
      updating = false;
    }
  }

  async function restorePoint(label: string) {
    try {
      pending = await api.snapshotTake(id, label);
      return true;
    } catch (e) {
      app.toast(`Couldn't save a restore point, so nothing was updated. ${errorText(e)}`);
      return false;
    }
  }

  async function applyUpdate(u: ContentUpdate) {
    const item = items.find((i) => i.entry.file === u.file);
    app.targetId = id;
    const ok = await installProject(
      {
        source: u.latest.source,
        id: u.latest.project_id,
        slug: u.latest.project_id,
        title: item?.entry.title ?? u.latest.name,
        summary: "",
        author: "",
        icon_url: item?.entry.icon_url ?? null,
        downloads: 0,
        updated: null,
        kind: item?.entry.kind ?? "mod",
        categories: [],
      },
      u.latest.id,
      null,
      u.file,
    );
    if (ok) {
      updates = (updates ?? []).filter((x) => x.file !== u.file);
      app.overviewEpoch++;
    }
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      searchEl?.focus();
      searchEl?.select();
    }
  }

  function size(bytes: number) {
    return bytes > 1048576 ? `${(bytes / 1048576).toFixed(1)} MB` : `${Math.max(1, Math.round(bytes / 1024))} KB`;
  }
</script>

<svelte:window {onkeydown} />

<div class="page">
  <header>
    <button class="icon-btn state" aria-label="Back" onclick={() => (app.route = { name: "home" })}><span class="icon">arrow_back</span></button>
    <div class="title">
      <h1 class="headline">{inst?.name ?? "Instance"}</h1>
      {#if inst}
        <p class="body-m muted">Minecraft {inst.game_version}{inst.loader !== "vanilla" ? ` with ${LOADER_NAMES[inst.loader]} ${inst.loader_version ?? ""}` : ""}</p>
      {/if}
    </div>
    <div class="head-actions">
      {#if pending}
        <button class="btn text state" title="Go back to the mods and settings from before “{pending.label}”" onclick={undo}>
          <span class="icon">undo</span>Undo update
        </button>
      {/if}
      {#if inst && inst.loader !== "horizon"}
        <button
          class="btn tonal state"
          class:coop-on={inst.coop_host || inst.coop_guest}
          onclick={() => (app.dialog = { coop: id })}
        >
          {#if inst.coop_host || inst.coop_guest}<span class="live-dot" aria-hidden="true"></span>{/if}
          <span class="icon">groups</span>Co-op
        </button>
      {/if}
      {#if tab !== "config"}
        <button
          class="icon-btn tonal state"
          title={modsLocked ? "Host disabled mod changes" : "Add local file"}
          aria-label="Add local file"
          disabled={modsLocked}
          onclick={addLocalFiles}
        >
          <span class="icon">upload_file</span>
        </button>
      {/if}
      <button class="icon-btn tonal state" title="Open game folder" aria-label="Open game folder" onclick={() => api.openFolder("instance", id).catch((e) => app.toast(errorText(e)))}>
        <span class="icon">folder_open</span>
      </button>
      {#if tab !== "config"}
        <button class="btn tonal state" disabled={checking || updating || modsLocked} onclick={checkUpdates}>
          <span class="icon">update</span>{checking ? "Checking" : "Check for updates"}
        </button>
        <button class="btn filled state" disabled={modsLocked} onclick={() => { app.targetId = id; app.route = { name: "discover" }; }}>
          <span class="icon">add</span>Add content
        </button>
      {/if}
    </div>
  </header>

  {#if inst?.coop_host}
    <div class="coop-bar group">
      <span class="coop-info">
        <span class="live-dot" aria-hidden="true"></span>
        <span class="label-l">Co-op building live</span>
        <span class="body-s muted">Teammates with your code can modify mods and configs in real time.</span>
      </span>
      <div class="coop-actions">
        <button class="btn tonal state" disabled={copyingHostCode} onclick={copyHostCoopCode}>
          <span class="icon">content_copy</span>Copy code
        </button>
        <button class="btn text state" onclick={() => (app.dialog = { coop: id })}>Manage</button>
      </div>
    </div>
  {:else if inst?.coop_guest}
    <div class="coop-bar group" class:offline={guestStatus && !guestStatus.online}>
      <span class="coop-info">
        <span class="live-dot" class:amber={guestStatus && !guestStatus.online} aria-hidden="true"></span>
        <span class="label-l">{guestStatus?.online ? `Co-op connected to ${guestStatus.host_name}` : "Co-op host offline"}</span>
        <span class="body-s muted">
          {guestStatus?.online
            ? "Changes to mods and configs sync live with the host."
            : guestStatus?.error ?? "Reconnect once the host opens Elysium."}
        </span>
      </span>
      <div class="coop-actions">
        <button class="btn tonal state" disabled={guestSyncing} onclick={() => pullCoopChanges(false)}>
          <span class="icon">sync</span>{guestSyncing ? "Syncing…" : "Sync now"}
        </button>
        <button class="btn text state" onclick={() => (app.dialog = { coop: id })}>Details</button>
      </div>
    </div>
  {/if}

  {#if inst && inst.pending_manual > 0}
    <div class="coop-bar offline group">
      <span class="coop-info">
        <span class="live-dot amber" aria-hidden="true"></span>
        <span class="label-l">{inst.pending_manual} CurseForge {inst.pending_manual === 1 ? "file" : "files"} still missing</span>
        <span class="body-s muted">Blocked from direct download by their authors. Open them in your browser and Elysium installs them automatically.</span>
      </span>
      <div class="coop-actions">
        <button class="btn tonal state" onclick={() => app.openPendingManual(id)}>
          <span class="icon">download</span>Download missing
        </button>
      </div>
    </div>
  {/if}

  <div class="controls">
    <div class="segmented" role="group" aria-label="Content type">
      {#each contentTabs as t (t)}
        <button class="state" aria-pressed={tab === t} onclick={() => (tab = t)}>
          {KIND_LABELS[t]}<span class="count">{tabCounts[t]}</span>
        </button>
      {/each}
      <button class="state" aria-pressed={tab === "config"} onclick={() => (tab = "config")}>
        Configs<span class="count">{configCount}</span>
      </button>
    </div>
    {#if tab !== "config"}
      <label class="search">
        <span class="icon">search</span>
        <span class="sr-only">Filter {KIND_LABELS[tab].toLowerCase()}</span>
        <input bind:this={searchEl} bind:value={query} placeholder="Filter {KIND_LABELS[tab].toLowerCase()} (Ctrl+F)" />
      </label>
      <select bind:value={statusFilter} aria-label="Filter by status" class="pill-select">
        <option value="all">All</option>
        <option value="enabled">Enabled</option>
        <option value="disabled">Disabled</option>
      </select>
      <select bind:value={sortBy} aria-label="Sort by" class="pill-select">
        <option value="name">Sort: Name</option>
        <option value="size">Sort: Size</option>
      </select>
    {/if}
  </div>

  {#if tab === "config"}
    <ConfigEditor {id} readOnly={configsLocked} syncVersion={guestSyncVersion} onchanged={() => void load()} />
  {:else}
    {#if selected.size > 0}
      <div class="bulk group">
        <span class="label-l">{selected.size} selected</span>
        <div class="bulk-actions">
          <button class="btn text state" onclick={() => (selected = new Set(shown.map((i) => i.entry.file)))}>Select all</button>
          <button class="btn tonal state" disabled={modsLocked} onclick={() => bulkSetEnabled(true)}>Enable</button>
          <button class="btn tonal state" disabled={modsLocked} onclick={() => bulkSetEnabled(false)}>Disable</button>
          <button class="btn tonal danger state" disabled={modsLocked} onclick={bulkRemove}>Remove</button>
          <button class="icon-btn state" aria-label="Clear selection" onclick={() => (selected = new Set())}><span class="icon">close</span></button>
        </div>
      </div>
    {/if}

    {#if tab === "mod" && startup}
      <div class="startup group">
        <p class="title-m">Reached the main menu in {span(startup.total_ms)}</p>
        {#if startup.mods.length}
          <p class="body-s muted">Mods that took the longest to load, estimated from the game log</p>
          <ol>
            {#each startup.mods as m (m.name)}
              <li><span class="body-m">{m.name}</span><span class="bar" style:--w="{Math.round((m.ms / (startup.mods[0]?.ms ?? m.ms)) * 100)}%"></span><span class="body-s muted num">{span(m.ms)}</span></li>
            {/each}
          </ol>
        {:else}
          <p class="body-s muted">No single mod stood out.</p>
        {/if}
      </div>
    {/if}

    {#if updates && updates.length}
      <div class="updates group">
        <div class="updates-head">
          <p class="title-m">{updates.length} update{updates.length === 1 ? "" : "s"} available</p>
          <button class="btn filled state" disabled={updating || modsLocked} onclick={updateAll}>{updating ? "Updating…" : "Update all"}</button>
        </div>
        {#each updates as u (u.file)}
          {@const item = items.find((i) => i.entry.file === u.file)}
          <div class="update-row">
            <span class="body-m">{item?.entry.title ?? u.file}</span>
            <span class="body-s muted">{u.current ? `${u.current} → ${u.latest.version_number}` : `New version ${u.latest.version_number}`}</span>
            <button class="btn text state" disabled={updating || modsLocked} onclick={() => update(u)}>Update</button>
          </div>
        {/each}
      </div>
    {/if}

    {#if !loaded}
      <p class="body-m muted empty">Loading {KIND_LABELS[tab].toLowerCase()}…</p>
    {:else if shown.length === 0}
      <div class="empty">
        <p class="title-m">{query.trim() || statusFilter !== "all" ? `No matching ${KIND_LABELS[tab].toLowerCase()}` : `No ${KIND_LABELS[tab].toLowerCase()} yet`}</p>
        <p class="body-m muted">
          {query.trim() || statusFilter !== "all"
            ? "Try clearing your search or status filter."
            : tab === "mod" && inst?.loader === "vanilla"
              ? "This instance has no mod loader. Change its loader in Settings or create a Fabric, Quilt, Forge or NeoForge instance."
              : `Find ${KIND_LABELS[tab].toLowerCase()} in Discover, drop files onto this window, or use the upload button above.`}
        </p>
      </div>
    {:else}
      <ul class="list group">
        {#each shown as item (item.entry.file)}
          <li class:off={!item.enabled} class:picked={selected.has(item.entry.file)} oncontextmenu={(e) => app.openMenu(e, menuFor(item))}>
            <input
              class="pick"
              type="checkbox"
              checked={selected.has(item.entry.file)}
              aria-label="Select {item.entry.title}"
              onchange={() => togglePick(item.entry.file)}
            />
            {#if item.entry.icon_url || item.local_icon}
              <img src={item.entry.icon_url ?? fileSrc(item.local_icon ?? "")} alt="" referrerpolicy="no-referrer" loading="lazy" class:pixel={!item.entry.icon_url} />
            {:else}
              <span class="ph" aria-hidden="true"><span class="icon">{tab === "mod" ? "extension" : tab === "shader" ? "wb_sunny" : "palette"}</span></span>
            {/if}
            <div class="info">
              <span class="title-m">{item.entry.title}</span>
              <span class="body-s muted">
                {item.entry.version_number ? `${item.entry.version_number} · ` : ""}{size(item.size)}{item.entry.source ? ` · ${item.entry.source === "modrinth" ? "Modrinth" : "CurseForge"}` : ""}
              </span>
            </div>
            <input class="switch" type="checkbox" checked={item.enabled} disabled={modsLocked} aria-label="Enable {item.entry.title}" onchange={() => toggle(item)} />
            <button class="icon-btn state" title={modsLocked ? "Host disabled mod changes" : "Remove"} aria-label="Remove {item.entry.title}" disabled={modsLocked} onclick={() => remove(item)}><span class="icon">delete</span></button>
          </li>
        {/each}
      </ul>
    {/if}
  {/if}
</div>

<style>
  .page { height: 100%; overflow-y: auto; padding: 32px 36px 64px 24px; }
  header { display: flex; align-items: center; gap: 12px; margin-bottom: 20px; flex-wrap: wrap; }
  .title { flex: 1; min-width: 200px; margin-left: 4px; }
  .title h1 { font-size: 38px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .head-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .coop-on { color: #30d158; }
  .live-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: #30d158;
    box-shadow: 0 0 0 3px rgb(48 209 88 / 0.22);
    flex: none;
  }
  .live-dot.amber {
    background: #ff9500;
    box-shadow: 0 0 0 3px rgb(255 149 0 / 0.22);
  }
  .coop-bar {
    margin-bottom: 14px;
    padding: 10px 14px 10px 18px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .coop-bar.offline { background: color-mix(in srgb, #ff9500 10%, var(--card)); }
  .coop-info { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; flex: 1; min-width: 220px; }
  .coop-actions { display: flex; align-items: center; gap: 6px; }
  .coop-actions .btn { height: 34px; padding: 0 14px; font-size: 14px; }
  .controls { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .controls .search { flex: 1; min-width: 180px; }
  .pill-select {
    appearance: none;
    height: 36px;
    padding: 0 32px 0 14px;
    border: 0;
    border-radius: 10px;
    background: var(--fill) url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 12 12'%3E%3Cpath d='M3 4.5l3 3 3-3' stroke='%2386868b' stroke-width='1.6' fill='none' stroke-linecap='round'/%3E%3C/svg%3E") no-repeat right 10px center;
    color: var(--label);
    font: inherit;
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
  }
  .count { margin-left: 6px; color: var(--label-3); font-variant-numeric: tabular-nums; }
  .bulk { margin-top: 14px; padding: 10px 14px 10px 20px; display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
  .bulk-actions { display: flex; align-items: center; gap: 8px; }
  .updates { margin-top: 18px; padding: 14px 20px; }
  .startup { margin-top: 18px; padding: 14px 20px; display: flex; flex-direction: column; gap: 4px; }
  .startup ol { list-style: none; margin: 8px 0 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
  .startup ol li { display: grid; grid-template-columns: minmax(120px, 220px) 1fr 76px; align-items: center; gap: 12px; padding: 0; border: 0; }
  .startup .bar { height: 6px; border-radius: 3px; background: linear-gradient(var(--accent), var(--accent)) 0 0 / var(--w) 100% no-repeat, var(--fill); }
  .startup .num { text-align: right; font-variant-numeric: tabular-nums; }
  .updates-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding-bottom: 8px; }
  .update-row { display: flex; align-items: center; gap: 12px; padding: 8px 0; border-top: 1px solid var(--separator); }
  .update-row .body-m { flex: 1; }
  .list { list-style: none; margin: 18px 0 0; padding: 4px 16px; }
  li { display: flex; align-items: center; gap: 12px; padding: 10px 0; border-top: 1px solid var(--separator); }
  li:first-child { border-top: 0; }
  li.off .info { opacity: 0.5; }
  .pick { width: 17px; height: 17px; accent-color: var(--accent); margin: 0; cursor: pointer; flex: none; }
  li img, .ph { width: 40px; height: 40px; border-radius: 10px; flex: none; object-fit: cover; background: var(--fill); display: grid; place-items: center; color: var(--label-2); }
  .ph .icon { font-size: 22px; }
  /* Mod logos inside jars are often tiny pixel art. */
  li img.pixel { image-rendering: pixelated; }
  .info { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .info .title-m { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .empty { margin-top: 36px; max-width: 52ch; display: flex; flex-direction: column; gap: 6px; }
</style>
