<!-- Browse and install mods, modpacks, resource packs, shaders and data packs. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText, LOADER_NAMES, type ContentKind, type InstalledProject, type ProjectHit, type SearchQuery } from "../lib/api";
  import { discover, findInstalled, installMany, installProject, removeContent, pending, key, installedVersion, KIND_LABELS, compactNumber } from "../lib/install.svelte";
  import { trapFocus } from "../lib/focus";
  import ProjectSheet from "./ProjectSheet.svelte";

  const PAGE_SIZE = 24;
  const kinds: ContentKind[] = ["mod", "modpack", "resourcepack", "shader", "datapack"];
  /** Modrinth's category names; the core translates them for CurseForge. */
  const CATEGORIES: [string, string][] = [
    ["adventure", "Adventure"], ["decoration", "Decoration"], ["equipment", "Equipment"], ["food", "Food"],
    ["library", "Libraries"], ["magic", "Magic"], ["mobs", "Mobs"], ["optimization", "Performance"],
    ["storage", "Storage"], ["technology", "Technology"], ["transportation", "Transportation"],
    ["utility", "Utility"], ["worldgen", "World generation"],
  ];
  const LINK = /(modrinth\.com|curseforge\.com)\//i;
  const kind = $derived(discover.kind);
  let hits = $state<ProjectHit[]>([]);
  let pageIndex = $state(0);
  let total = $state(0);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let open = $state<ProjectHit | null>(null);
  let installed = $state.raw<InstalledProject[]>([]);
  let worldPick = $state<{ hit: ProjectHit; versionId: string | null; worlds: string[] } | null>(null);
  let searchEl = $state<HTMLInputElement>();

  // Java instances only; Horizon has its own mod system.
  const javaInstances = $derived(app.instances.filter((i) => i.loader !== "horizon"));
  const target = $derived(javaInstances.find((i) => i.id === app.targetId) ?? null);

  $effect(() => {
    if (!app.targetId || !javaInstances.some((i) => i.id === app.targetId)) {
      const sel = app.selected && app.selected.loader !== "horizon" ? app.selected.id : javaInstances[0]?.id;
      app.targetId = sel ?? null;
    }
  });

  // Which projects the target already has, from either site.
  let shownFor: string | null = null;
  $effect(() => {
    void installedVersion.n;
    const id = app.targetId;
    if (shownFor !== id) {
      // Never show another instance's mods while the new list loads.
      shownFor = id;
      installed = [];
    }
    if (!id) return;
    let live = true;
    api.installedProjects(id)
      .then((list) => live && (installed = list))
      .catch((e) => live && app.toast(`Couldn't check what's installed: ${errorText(e)}`));
    return () => { live = false; };
  });

  const isLinks = $derived(LINK.test(discover.query));
  const from = $derived(app.route.name === "discover" ? (app.instances.find((i) => i.id === (app.route as { from?: string }).from) ?? null) : null);
  // A co-op host can lock mod changes.
  let modsLocked = $state(false);
  $effect(() => {
    const id = target?.coop_guest ? target.id : null;
    modsLocked = false;
    if (!id) return;
    let live = true;
    api.coopGuestStatus(id).then((st) => live && (modsLocked = st.status?.permissions.allow_mods === false)).catch(() => {});
    return () => { live = false; };
  });
  let notFound = $state<string[]>([]);
  let adding = $state(false);
  const shown = $derived(discover.hideInstalled && !isLinks && kind !== "modpack" ? hits.filter((h) => !findInstalled(installed, h) || pending.has(key(h))) : hits);
  /** From pasted links: what "Add all" would add. */
  const addable = $derived(isLinks && target ? hits.filter((h) => h.kind !== "modpack" && h.kind !== "datapack" && !findInstalled(installed, h)) : []);

  async function addAll() {
    adding = true;
    try {
      await installMany(addable);
    } finally {
      adding = false;
    }
  }

  let seq = 0;
  async function run(append = false) {
    const mine = ++seq;
    const nextPage = append ? pageIndex + 1 : 0;
    loading = true;
    error = null;
    if (!append) hits = [];
    notFound = [];
    if (isLinks) {
      try {
        const r = await api.resolveLinks(discover.query);
        if (mine !== seq) return;
        hits = r.hits;
        total = r.hits.length;
        notFound = r.not_found;
      } catch (e) {
        if (mine === seq) error = errorText(e);
      } finally {
        if (mine === seq) loading = false;
      }
      return;
    }
    const q: SearchQuery = {
      query: discover.query.trim(),
      kind,
      game_version: kind === "modpack" ? null : target?.game_version ?? null,
      loader: kind === "modpack" || !target ? null : target.loader,
      sort: discover.sort,
      category: kind === "mod" && discover.category ? discover.category : null,
      offset: nextPage * PAGE_SIZE,
      limit: PAGE_SIZE,
    };
    try {
      const page = await api.search(discover.source, q);
      if (mine !== seq) return;
      if (append) {
        const seen = new Set(hits.map(key));
        hits = [...hits, ...page.hits.filter((h) => !seen.has(key(h)))];
      } else {
        hits = page.hits;
      }
      pageIndex = nextPage;
      total = page.total;
    } catch (e) {
      if (mine === seq) error = errorText(e);
    } finally {
      if (mine === seq) loading = false;
    }
  }

  // Search as you type (debounced), and whenever the filters change.
  $effect(() => {
    void [kind, discover.source, discover.sort, discover.category, app.targetId];
    const _q = discover.query;
    const t = setTimeout(() => void run(), _q ? 300 : 0);
    return () => clearTimeout(t);
  });

  async function get(hit: ProjectHit, versionId: string | null = null, replaceFile: string | null = null) {
    if (hit.kind === "datapack") {
      if (!app.targetId) return;
      try {
        const worlds = await api.worlds(app.targetId);
        if (worlds.length === 0) {
          app.toast("Data packs go into a world. Play this instance once and create a world first.");
          return;
        }
        worldPick = { hit, versionId, worlds };
      } catch (e) {
        app.toast(errorText(e));
      }
      return;
    }
    void installProject(hit, versionId, null, replaceFile);
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      searchEl?.focus();
      searchEl?.select();
    } else if (e.key === "Escape" && worldPick) {
      e.preventDefault();
      e.stopPropagation();
      worldPick = null;
    }
  }
</script>

<svelte:window {onkeydown} />

<div class="scroll">
  <div class="page">
    {#if from}
      <button class="btn text state back" onclick={() => (app.route = { name: "content", id: from.id })}>
        <span class="icon">arrow_back</span>Back to {from.name}
      </button>
    {/if}
    <h1 class="page-title">Discover</h1>

    <div class="toolbar">
      <label class="search wide">
        <span class="icon">search</span>
        <span class="sr-only">Search {KIND_LABELS[kind].toLowerCase()}</span>
        <input bind:this={searchEl} bind:value={discover.query} placeholder="Search {KIND_LABELS[kind].toLowerCase()}, or paste mod links" />
      </label>
      {#if kind !== "modpack"}
        <label class="target">
          <span class="float">Install into</span>
          <select bind:value={app.targetId} aria-label="Install into" disabled={javaInstances.length === 0}>
            {#if javaInstances.length === 0}
              <option value={null}>No Java instances</option>
            {:else}
              {#each javaInstances as i (i.id)}
                <option value={i.id}>{i.name}</option>
              {/each}
            {/if}
          </select>
        </label>
      {/if}
    </div>

    <div class="filters">
      <div class="segmented" role="group" aria-label="Content type">
        {#each kinds as k (k)}
          <button class="state" aria-pressed={kind === k} onclick={() => (discover.kind = k)}>{KIND_LABELS[k]}</button>
        {/each}
      </div>
      <div class="right">
        {#if kind !== "modpack" && kind !== "datapack" && target}
          <label class="hide"><input type="checkbox" bind:checked={discover.hideInstalled} />Hide installed</label>
        {/if}
        {#if kind === "mod"}
          <select bind:value={discover.category} aria-label="Category" class="select">
            <option value="">All categories</option>
            {#each CATEGORIES as [value, label] (value)}<option {value}>{label}</option>{/each}
          </select>
        {/if}
        <select bind:value={discover.source} aria-label="Source" class="select">
          <option value="all">All sources</option>
          <option value="curseforge">CurseForge</option>
          <option value="modrinth">Modrinth</option>
        </select>
        <select bind:value={discover.sort} aria-label="Sort" class="select">
          <option value="relevance">Relevance</option>
          <option value="downloads">Downloads</option>
          <option value="updated">Recently updated</option>
          <option value="newest">Newest</option>
        </select>
      </div>
    </div>

    {#if kind !== "modpack" && target}
      <p class="body-m muted context">
        Showing {KIND_LABELS[kind].toLowerCase()} for Minecraft {target.game_version}{kind === "mod" && target.loader !== "vanilla" ? ` with ${LOADER_NAMES[target.loader]}` : ""}.
        {#if kind === "mod" && target.loader === "vanilla"}This instance has no mod loader, so mods won't load in it.{/if}
        {#if target.coop_guest}Co-op build: anything you install here is pushed live to the host.{/if}
      </p>
    {:else if kind !== "modpack" && !target}
      <p class="body-m muted context">Create an instance to install {KIND_LABELS[kind].toLowerCase()} into.</p>
    {/if}
    {#if discover.source !== "modrinth" && !app.curseforgeConfigured}
      <p class="body-m muted context">
        CurseForge results need an API key.
        <button class="link" onclick={() => { app.settingsTab = "services"; app.route = { name: "settings" }; }}>Add one in Settings</button>
      </p>
    {/if}

    {#if error}
      <p class="body-l error">{error}</p>
    {:else if loading && hits.length === 0}
      <ul class="results" aria-busy="true" aria-label="Loading results">
        {#each [0, 1, 2, 3, 4, 5] as n (n)}
          <li class="skel">
            <span class="skel-icon"></span>
            <span class="skel-lines">
              <span class="skel-bar title"></span>
              <span class="skel-bar sub"></span>
            </span>
          </li>
        {/each}
      </ul>
    {:else if !loading && hits.length === 0}
      <p class="body-l muted empty">{isLinks ? "None of those links lead to a project." : discover.query.trim() ? `Nothing matches “${discover.query.trim()}”.` : "Nothing to show yet."}</p>
    {/if}

    {#if isLinks && hits.length > 0}
      <div class="links group">
        <span class="body-m">
          {hits.length} project{hits.length === 1 ? "" : "s"} from your links{notFound.length ? `. Not found: ${notFound.join(", ")}` : ""}
        </span>
        <button class="btn filled state" disabled={adding || addable.length === 0 || modsLocked} onclick={addAll}>
          {adding ? "Adding…" : addable.length ? `Add ${addable.length === 1 ? "it" : `all ${addable.length}`}` : "All added"}
        </button>
      </div>
    {:else if !loading && hits.length > 0 && shown.length === 0}
      <p class="body-l muted empty">You already have everything here. Show more, or turn off Hide installed.</p>
    {/if}

    <ul class="results">
      {#each shown as hit, n (key(hit))}
        {@const busy = pending.has(key(hit))}
        {@const have = hit.kind !== "modpack" && !!findInstalled(installed, hit)}
        <li class="hit" style:--n={Math.min(n, 14)}>
          <button class="row" onclick={() => (open = hit)}>
            {#if hit.icon_url}
              <img class="icon-img" src={hit.icon_url} alt="" loading="lazy" referrerpolicy="no-referrer" />
            {:else}
              <span class="icon-img placeholder" aria-hidden="true">{hit.title.slice(0, 1)}</span>
            {/if}
            <span class="text">
              <span class="title-m name">{hit.title}</span>
              <span class="body-s muted meta">{hit.author ? `${hit.author}, ` : ""}{compactNumber(hit.downloads)} downloads</span>
              <span class="body-m summary">{hit.summary}</span>
            </span>
          </button>
          <div class="side">
            <span class="badge {hit.source}">{hit.source === "modrinth" ? "Modrinth" : "CurseForge"}</span>
            {#if busy}
              <span class="get busy" aria-label="Installing"><span class="spinner"></span></span>
            {:else if have}
              <span class="get done">Installed</span>
            {:else}
              <button class="get state" disabled={hit.kind !== "modpack" && (!target || modsLocked)} onclick={() => get(hit)}>Get</button>
            {/if}
          </div>
        </li>
      {/each}
    </ul>

    {#if !isLinks && hits.length < total && hits.length > 0}
      <div class="more">
        <button class="btn tonal state" disabled={loading} onclick={() => run(true)}>{loading ? "Loading" : "Show more"}</button>
      </div>
    {/if}
  </div>
</div>

{#if open}
  {@const sheet = open}
  <ProjectSheet
    hit={sheet}
    installed={sheet.kind === "modpack" ? null : findInstalled(installed, sheet)}
    locked={sheet.kind !== "modpack" && modsLocked}
    onclose={() => (open = null)}
    onget={get}
    onremove={(file) => target && void removeContent(target.id, [{ file, title: sheet.title }])}
  />
{/if}

{#if worldPick}
  {@const wp = worldPick}
  <div class="scrim" role="presentation" onclick={() => (worldPick = null)}></div>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="world-title" use:trapFocus>
    <h2 class="title-l" id="world-title">Add {wp.hit.title} to which world?</h2>
    <ul class="worlds">
      {#each wp.worlds as w (w)}
        <li>
          <button class="btn tonal state" onclick={() => { worldPick = null; void installProject(wp.hit, wp.versionId, w); }}>{w}</button>
        </li>
      {/each}
    </ul>
    <div class="buttons"><button class="btn text state" onclick={() => (worldPick = null)}>Cancel</button></div>
  </div>
{/if}

<style>
  .scroll { height: 100%; overflow-y: auto; }
  .page { padding: 32px 36px 64px 24px; }
  .page-title { margin-bottom: 16px; }
  .toolbar { display: flex; gap: 12px; align-items: center; }
  .search.wide { flex: 1; height: 48px; border-radius: 14px; }
  .search.wide input { font-size: 17px; }
  .target { position: relative; flex: 0 1 320px; min-width: 200px; }
  .target .float { position: absolute; left: 14px; top: 6px; font-size: 12px; line-height: 15px; color: var(--label-2); pointer-events: none; }
  .target select {
    appearance: none;
    width: 100%;
    height: 48px;
    padding: 16px 34px 0 14px;
    border: 0;
    border-radius: 14px;
    text-overflow: ellipsis;
    background: var(--fill) url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 12 12'%3E%3Cpath d='M3 4.5l3 3 3-3' stroke='%2386868b' stroke-width='1.6' fill='none' stroke-linecap='round'/%3E%3C/svg%3E") no-repeat right 12px center;
    color: var(--label);
    font: inherit;
    font-weight: 600;
    cursor: pointer;
  }
  .filters { display: flex; justify-content: space-between; align-items: center; gap: 12px; margin: 14px 0 8px; flex-wrap: wrap; }
  .right { flex: 1 1 auto; display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  .btn.back { flex-direction: row; gap: 8px; margin: -12px 0 4px -12px; }
  .hide { display: flex; align-items: center; gap: 8px; order: 1; margin-left: auto; font-size: 14px; font-weight: 600; cursor: pointer; }
  .hide input { width: 17px; height: 17px; margin: 0; accent-color: var(--accent); }
  .links { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-top: 18px; padding: 12px 14px 12px 20px; }
  .context { margin: 6px 0 0; }
  .link { appearance: none; border: 0; background: none; padding: 0; color: var(--accent); font: inherit; font-weight: 600; cursor: pointer; }
  .error { color: #ff3b30; margin-top: 24px; }
  .empty { margin-top: 32px; }

  .results { list-style: none; margin: 20px 0 0; padding: 0; }
  li { display: flex; align-items: center; gap: 16px; padding: 14px 0; border-top: 1px solid var(--separator); }
  li:first-child { border-top: 0; }
  li.hit { animation: arrive 520ms var(--spring) both; animation-delay: calc(var(--n, 0) * 22ms); }
  @keyframes arrive { from { opacity: 0; translate: 0 10px; } }
  .row {
    appearance: none;
    border: 0;
    padding: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    flex: 1;
    min-width: 0;
    display: flex;
    gap: 16px;
    align-items: center;
    cursor: pointer;
  }
  .icon-img {
    width: 64px;
    height: 64px;
    flex: none;
    border-radius: 15px;
    object-fit: cover;
    background: var(--fill);
    box-shadow: inset 0 0 0 1px var(--separator);
  }
  .placeholder { display: grid; place-items: center; font-size: 26px; font-weight: 700; color: var(--label-2); }
  .text { display: flex; flex-direction: column; min-width: 0; gap: 2px; }
  .name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .summary { color: var(--label-2); display: -webkit-box; -webkit-line-clamp: 2; line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; }
  .row:hover .name { color: var(--accent); }
  .side { display: flex; flex-direction: column; align-items: flex-end; gap: 8px; flex: none; }
  .badge { font-size: 11px; font-weight: 700; letter-spacing: 0.01em; color: var(--label-3); }
  .badge.modrinth { color: var(--success, #118a43); }
  .badge.curseforge { color: #f16436; }
  .skel { pointer-events: none; }
  .skel-icon { width: 64px; height: 64px; border-radius: 15px; background: var(--fill); flex: none; animation: shimmer 1.2s ease-in-out infinite; }
  .skel-lines { flex: 1; display: flex; flex-direction: column; gap: 10px; }
  .skel-bar { height: 14px; border-radius: 7px; background: var(--fill); animation: shimmer 1.2s ease-in-out infinite; }
  .skel-bar.title { width: 34%; height: 18px; }
  .skel-bar.sub { width: 68%; }
  @keyframes shimmer { 50% { opacity: 0.45; } }
  /* The App Store's "Get" button. */
  .get {
    appearance: none;
    border: 0;
    min-width: 76px;
    height: 30px;
    padding: 0 16px;
    border-radius: 999px;
    background: var(--accent);
    color: var(--on-accent);
    font: inherit;
    font-size: 15px;
    font-weight: 700;
    display: grid;
    place-items: center;
    cursor: pointer;
  }
  .get:disabled { opacity: 0.4; cursor: default; }
  .get.done { background: none; color: var(--label-3); cursor: default; font-weight: 600; }
  .spinner {
    width: 18px;
    height: 18px;
    border-radius: 50%;
    border: 2.5px solid var(--fill-strong);
    border-top-color: var(--accent);
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin { to { transform: rotate(360deg); } }
  .more { display: flex; justify-content: center; margin-top: 24px; }

  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 40; }
  .dialog {
    position: fixed; z-index: 41; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: min(420px, calc(100vw - 48px)); padding: 24px; border-radius: 28px;
    background: var(--card); box-shadow: var(--shadow-float);
  }
  .worlds { list-style: none; padding: 0; margin: 16px 0; display: flex; flex-direction: column; gap: 8px; }
  .worlds li { border: 0; padding: 0; }
  .worlds .btn { width: 100%; justify-content: flex-start; }
  .buttons { display: flex; justify-content: flex-end; }
</style>
