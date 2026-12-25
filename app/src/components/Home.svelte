<script lang="ts">
  import { app, isActive } from "../lib/store.svelte";
  import { glowColor, materialFor, tileColor } from "../lib/theme";
  import { theme } from "../lib/dark.svelte";
  import { duration, relative, date, bytes, span } from "../lib/format";
  import { api, errorText, fileSrc, iconSrc, LOADER_NAMES, type Fix, type Overview } from "../lib/api";
  import { installProject, installedVersion } from "../lib/install.svelte";
  import { ambientGlow } from "../lib/blur";
  import Block from "./Block.svelte";
  import InstanceArt from "./InstanceArt.svelte";
  import WavyProgress from "./WavyProgress.svelte";
  import ScreenshotLightbox from "./ScreenshotLightbox.svelte";
  import { fade, fly } from "svelte/transition";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";

  let query = $state("");
  let now = $state(Date.now());
  let searchEl = $state<HTMLInputElement>();
  let lightboxPath = $state<string | null>(null);
  let heroWorlds = $state<string[]>([]);

  const SORT_KEY = "elysium.librarySort";
  type LibrarySort = "recent" | "name" | "playtime" | "version";
  let sortBy = $state<LibrarySort>(readSort());
  function readSort(): LibrarySort {
    try {
      const v = localStorage.getItem(SORT_KEY);
      return v === "name" || v === "playtime" || v === "version" ? v : "recent";
    } catch {
      return "recent";
    }
  }
  function setSort(s: LibrarySort) {
    sortBy = s;
    try {
      localStorage.setItem(SORT_KEY, s);
    } catch {}
  }

  // Grid or list; remembered on this computer only.
  const VIEW_KEY = "elysium.libraryView";
  let view = $state<"grid" | "list">(readView());
  function readView(): "grid" | "list" {
    try {
      return localStorage.getItem(VIEW_KEY) === "list" ? "list" : "grid";
    } catch {
      return "grid";
    }
  }
  function setView(v: "grid" | "list") {
    view = v;
    try {
      localStorage.setItem(VIEW_KEY, v);
    } catch {
      // Storage unavailable: the choice lasts until restart.
    }
  }

  function loaderText(i: (typeof app.instances)[number]): string {
    return i.loader === "horizon" ? "Horizon" : i.loader === "vanilla" ? `Minecraft ${i.game_version}` : `${i.game_version}, ${LOADER_NAMES[i.loader]}`;
  }

  // Shift+F10 and the menu key open the right-click menu from the keyboard.
  function menuKey(e: KeyboardEvent, i: (typeof app.instances)[number]) {
    if (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) app.openMenu(e, app.instanceMenu(i));
  }

  const inst = $derived(app.selected);
  const material = $derived(materialFor(inst?.material, inst?.name));
  const session = $derived(inst ? app.sessions[inst.id] : undefined);
  const phase = $derived(session?.phase.kind);
  const fraction = $derived(session && session.total > 0 ? session.done / session.total : null);

  const visible = $derived.by(() => {
    const q = query.trim().toLowerCase();
    const list = q
      ? app.instances.filter(
          (i) =>
            i.name.toLowerCase().includes(q) ||
            i.game_version.toLowerCase().includes(q) ||
            LOADER_NAMES[i.loader].toLowerCase().includes(q),
        )
      : [...app.instances];
    list.sort((a, b) => {
      if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
      switch (sortBy) {
        case "name":
          return a.name.localeCompare(b.name);
        case "playtime":
          return b.playtime_secs - a.playtime_secs || a.name.localeCompare(b.name);
        case "version":
          return b.game_version.localeCompare(a.game_version, undefined, { numeric: true }) || a.name.localeCompare(b.name);
        default: {
          const al = a.last_played ?? "";
          const bl = b.last_played ?? "";
          return bl.localeCompare(al) || a.name.localeCompare(b.name);
        }
      }
    });
    return list;
  });

  // Reset search if the last instance is removed.
  $effect(() => {
    if (app.instances.length === 0 && query) query = "";
  });

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f" && app.instances.length > 0) {
      e.preventDefault();
      searchEl?.focus();
      searchEl?.select();
    }
  }

  // Live "playing for" counter while the game runs.
  $effect(() => {
    if (phase !== "running") return;
    const t = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(t);
  });

  const status = $derived.by(() => {
    if (!inst || !session) return null;
    const p = session.phase;
    switch (p.kind) {
      case "running":
        return `Playing now, ${duration(Math.max(0, Math.floor((now - Date.parse(p.since)) / 1000)))} so far.`;
      case "crashed":
        return p.diagnosis ? null : "The game crashed last time. The log shows what went wrong.";
      case "handed_off":
        return `Opened in the Minecraft Launcher. Choose “${inst.name}” there and press Play.`;
      case "failed":
        return p.message;
      default:
        return null;
    }
  });

  const diagnosis = $derived(session?.diagnosis ?? null);

  function fixLabel(f: Fix): string | null {
    switch (f.kind) {
      case "more_memory": return "Give it more memory";
      case "install_mod": return `Install ${f.name}`;
      case "check_mod": return `Review ${f.name}`;
      case "automatic_java": return "Use automatic Java";
      case "remove_duplicate": return "Open mods";
      case "disable_mod": return `Turn off ${f.name}`;
      case "undo_update": return "Undo the update";
      default: return null;
    }
  }

  async function applyFix(f: Fix) {
    const i = inst;
    if (!i) return;
    switch (f.kind) {
      case "more_memory":
        app.sheetOpen = true;
        app.toast("Turn on Memory under Overrides and raise the maximum");
        break;
      case "install_mod":
        app.targetId = i.id;
        await installProject({ source: "modrinth", id: f.id, slug: f.id, title: f.name, summary: "", author: "", icon_url: null, downloads: 0, updated: null, kind: "mod", categories: [] });
        break;
      case "undo_update":
        try {
          await api.snapshotRestore(i.id, f.snapshot);
          app.toast("Mods and settings are back to how they were. Press Play to try again.");
        } catch (e) {
          app.toast(String(e));
        }
        break;
      case "disable_mod":
        try {
          await api.contentSetEnabled(i.id, f.file, false);
          app.toast(`Turned off ${f.name}. Press Play to try again.`);
        } catch (e) {
          app.toast(String(e));
        }
        break;
      case "check_mod":
      case "remove_duplicate":
        app.route = { name: "content", id: i.id };
        break;
      case "automatic_java":
        await app.updateInstance(i, { overrides: { ...i.overrides, java_path: null } });
        if (app.settings?.java_path !== null && app.settings) await app.saveSettings({ ...app.settings, java_path: null });
        app.toast("Automatic Java is on. Press Play to try again.");
        break;
    }
  }

  // Stats and screenshots: cached per instance so switching is instant, invalidated when
  // a session finishes or content changes (never re-walked during preparing/running).
  const overviewCache = new Map<string, { epoch: number; data: Overview }>();
  let overview = $state<Overview | null>(null);
  /** The current instance has been looked at, so "no screenshots" is known rather than assumed. */
  let looked = $state(false);
  let washGlow = $state<string | null>(null);
  const reduceTransparency = $derived(!!(app.themePreview?.appearance ?? app.settings?.appearance)?.reduce_transparency);

  $effect(() => {
    const src = !reduceTransparency && inst ? iconSrc(inst) : null;
    if (!src) {
      washGlow = null;
      return;
    }
    let live = true;
    void ambientGlow(src).then((url) => live && (washGlow = url));
    return () => { live = false; };
  });

  function refreshOverview(id: string) {
    overviewCache.delete(id);
    api.instanceOverview(id)
      .then((o) => {
        overviewCache.set(id, { epoch: app.overviewEpoch + installedVersion.n, data: o });
        if (inst?.id === id) overview = o;
      })
      .catch(() => {});
  }

  $effect(() => {
    const id = inst?.id;
    const epoch = app.overviewEpoch + installedVersion.n;
    looked = false;
    if (!id) {
      overview = null;
      heroWorlds = [];
      return;
    }
    const cached = overviewCache.get(id);
    if (cached && cached.epoch === epoch) {
      overview = cached.data;
      looked = true;
    } else {
      overview = null;
      let live = true;
      api.instanceOverview(id)
        .then((o) => {
          overviewCache.set(id, { epoch, data: o });
          if (live) {
            overview = o;
            looked = true;
          }
        })
        .catch(() => {
          if (!live) return;
          overview = null;
          looked = true;
        });
      return () => { live = false; };
    }
  });

  $effect(() => {
    const cur = inst;
    if (!cur || cur.loader === "horizon") {
      heroWorlds = [];
      return;
    }
    let live = true;
    api.worlds(cur.id).then((w) => live && (heroWorlds = w)).catch(() => live && (heroWorlds = []));
    return () => { live = false; };
  });

  function openWorldMenu(e: MouseEvent) {
    const cur = inst;
    if (!cur || !heroWorlds.length) return;
    app.openMenu(
      e,
      heroWorlds.slice(0, 12).map((w) => ({
        label: `Play “${w}”`,
        icon: "public",
        run: () => void app.play(cur.id, false, w),
      })),
    );
  }

  const stats = $derived.by(() => {
    if (!inst) return [];
    const played = inst.playtime_secs
      ? { value: duration(inst.playtime_secs) }
      : inst.last_played
        ? { value: "Not timed", hint: "Time isn't counted when the game runs through the Minecraft Launcher" }
        : { value: "Not yet" };
    const last = inst.last_played ? relative(inst.last_played) : "Never";
    const out: { label: string; value: string; hint?: string }[] = [
      { label: "Played", ...played },
      { label: "Last played", value: last.charAt(0).toUpperCase() + last.slice(1) },
    ];
    if (overview) {
      if (inst.loader !== "vanilla" && inst.loader !== "horizon") out.push({ label: "Mods", value: String(overview.mods) });
      out.push({ label: "Worlds", value: String(overview.worlds) }, { label: "On disk", value: bytes(overview.size) });
      if (overview.startup_ms) out.push({ label: "Startup", value: span(overview.startup_ms), hint: "Time from pressing Play to the main menu, last time" });
    }
    return out;
  });

  // What fills the hero: a large picture the player chose, then their screenshots.
  // Pack icons are small, so they're shown at their own size instead.
  type Slide = { path: string; src: string; taken: number | null };
  let bigPicture = $state<string | null>(null);
  const picture = $derived(inst ? iconSrc(inst) : null);
  const slides = $derived.by((): Slide[] => {
    const out: Slide[] = (overview?.screenshots ?? []).map((s) => ({ path: s.path, src: fileSrc(s.path), taken: s.taken }));
    if (picture && bigPicture === picture) out.unshift({ path: "", src: picture, taken: null });
    return out;
  });
  $effect(() => {
    const src = picture;
    if (!src) return;
    const img = new Image();
    img.onload = () => {
      if (img.naturalWidth >= 900 && img.naturalWidth > img.naturalHeight * 1.2) bigPicture = src;
    };
    img.src = src;
    return () => (img.onload = null);
  });
  let shot = $state(0);
  const current = $derived(slides[shot % Math.max(1, slides.length)]);
  $effect(() => {
    void inst?.id;
    shot = 0;
  });
  function step(d: number) {
    shot = (shot + d + slides.length) % slides.length;
  }

  // Long pack names step down in size so they stay on two lines.
  const nameSize = $derived(!inst || inst.name.length <= 12 ? "l" : inst.name.length <= 24 ? "m" : "s");

  function shotName(path: string): string {
    return path.split(/[\\/]/).pop() ?? path;
  }

  function summary(i: NonNullable<typeof inst>): string {
    return i.last_played ? `Created ${date(i.created)}.` : `Not played yet. Created ${date(i.created)}.`;
  }
</script>

<svelte:window {onkeydown} />

<div class="home">
  {#if inst}
    <section class="hero" aria-label={inst.name} style:--glow={glowColor(material, theme.dark)} oncontextmenu={(e) => app.openMenu(e, app.instanceMenu(inst))}>
      {#key inst.id}
      <div class="stage">
      {#if current}
        {#key current.src}
          <div class="cover" in:fade={{ duration: 320 }}>
            {#if current.path}
              <button title="View screenshots ({shotName(current.path)})" aria-label="Open screenshot gallery" onclick={() => (lightboxPath = current.path)}>
                <img src={current.src} alt="" decoding="async" />
              </button>
            {:else}
              <img src={current.src} alt="" decoding="async" />
            {/if}
          </div>
        {/key}
      {:else if looked}
        {#if washGlow}
          <div class="wash" aria-hidden="true" in:fade={{ duration: 500 }}><img src={washGlow} alt="" /></div>
        {/if}
        <div class="art" aria-hidden="true" in:fly={{ y: 24, duration: 520, easing: cubicOut }}>
          <InstanceArt {inst} size={248} radius={44} />
        </div>
      {/if}
      <div class="copy" in:fly={{ y: 14, duration: 420, easing: cubicOut }}>
        <p class="version">
          {#if current}<span class="emblem" aria-hidden="true"><InstanceArt {inst} size={34} radius={9} /></span>{/if}
          {#if inst.loader === "horizon"}Horizon, Minecraft {inst.game_version} in Rust{:else}Minecraft {inst.game_version}{inst.loader !== "vanilla" ? ` with ${LOADER_NAMES[inst.loader]}` : ""}{/if}
        </p>
        <h1 class="display {nameSize}" title={inst.name}>{inst.name}</h1>

        <div class="status" aria-live="polite">
          {#if phase === "preparing" && session}
            <p class="subhead">{session.stage || "Getting ready"}{fraction !== null ? `, ${Math.round(fraction * 100)}%` : ""}</p>
            <WavyProgress value={fraction} label="Preparing {inst.name}" />
          {:else if diagnosis}
            <div class="diagnosis" role="alert">
              <p class="title-m">{diagnosis.title}</p>
              <p class="body-m">{diagnosis.detail}</p>
              {#if diagnosis.fixes.some((f) => fixLabel(f))}
                <div class="fixes">
                  {#each diagnosis.fixes as f, n (n)}
                    {@const label = fixLabel(f)}
                    {#if label}<button class="btn tonal state" onclick={() => applyFix(f)}>{label}</button>{/if}
                  {/each}
                </div>
              {/if}
            </div>
          {:else if status}
            <p class="subhead" class:error={phase === "failed" || phase === "crashed"}>{status}</p>
            {#if phase === "failed"}
              <button class="btn tonal state" onclick={() => app.showErrorLog()}>Show error log</button>
            {/if}
          {:else if inst.pending_manual > 0}
            <div class="diagnosis" role="status">
              <p class="title-m">{inst.pending_manual} CurseForge {inst.pending_manual === 1 ? "mod needs" : "mods need"} a browser download</p>
              <p class="body-m">These authors disabled third-party downloads. Open them in one click and Elysium will install them from your Downloads folder.</p>
              <div class="fixes">
                <button class="btn tonal state" onclick={() => app.openPendingManual(inst.id)}>
                  <span class="icon">download</span>Download missing {inst.pending_manual === 1 ? "mod" : "mods"}
                </button>
              </div>
            </div>
          {:else}
            <p class="subhead">{summary(inst)}</p>
          {/if}
        </div>

        <div class="actions">
          {#if phase === "preparing"}
            <button class="btn xl tonal state" onclick={() => app.stop(inst.id)}>
              <span class="icon">close</span>Cancel
            </button>
          {:else if phase === "running"}
            <button class="btn xl filled state" onclick={() => app.stop(inst.id)}>
              <span class="icon filled">stop</span>Stop
            </button>
          {:else}
            <button class="btn xl filled state" onclick={() => app.play(inst.id)}>
              <span class="icon filled">play_arrow</span>Play
            </button>
            {#if heroWorlds.length > 0 && inst.loader !== "horizon"}
              <button class="icon-btn tonal state" title="Quick-play a world" aria-label="Quick-play a world" onclick={openWorldMenu}>
                <span class="icon">public</span>
              </button>
            {/if}
          {/if}
          {#if inst.loader !== "horizon"}
            <button class="btn lg tonal state" onclick={() => (app.route = { name: "content", id: inst.id })}>
              <span class="icon">extension</span>Mods
            </button>
            <button
              class="btn lg tonal state"
              class:coop-live={inst.coop_host || inst.coop_guest}
              title={inst.coop_host ? "Co-op hosting is live" : inst.coop_guest ? "Connected to a Co-op build" : "Build this pack together with friends"}
              onclick={() => (app.dialog = { coop: inst.id })}
            >
              <span class="icon">groups</span>Co-op
            </button>
          {/if}
          <button class="btn lg tonal state" onclick={() => (app.sheetOpen = true)}>
            <span class="icon">tune</span>Settings
          </button>
        </div>
      </div>
      {#if current && (slides.length > 1 || current.taken)}
        <div class="shots" in:fade={{ duration: 300 }}>
          {#if current.taken}<span>{relative(new Date(current.taken).toISOString()).replace(/^./, (c) => c.toUpperCase())}</span>{/if}
          {#if slides.length > 1}
            <button class="state" title="Previous screenshot" aria-label="Previous screenshot" onclick={() => step(-1)}><span class="icon">chevron_left</span></button>
            <span class="num">{(shot % slides.length) + 1} of {slides.length}</span>
            <button class="state" title="Next screenshot" aria-label="Next screenshot" onclick={() => step(1)}><span class="icon">chevron_right</span></button>
          {/if}
        </div>
      {/if}
      </div>
      <div class="foot">
        <dl class="stats">
          {#each stats as s (s.label)}
            <div title={s.hint}>
              <dt>{s.label}</dt>
              <dd>{s.value}</dd>
            </div>
          {/each}
        </dl>
        <div class="tools">
          {#if inst.loader !== "horizon" || app.serverId}
            <button class="btn text state" onclick={() => (app.dialog = { server: app.serverId ?? inst.id })}>
              <span class="icon">dns</span>{app.serverId ? "Server console" : "Launch server"}
            </button>
          {/if}
          <button class="icon-btn state" title={inst.pinned ? "Unpin instance" : "Pin instance"} aria-label={inst.pinned ? "Unpin instance" : "Pin instance"} onclick={() => app.togglePin(inst)}>
            <span class="icon" class:filled={inst.pinned}>keep</span>
          </button>
          <button class="icon-btn state" title="Game log" aria-label="Game log" onclick={() => (app.route = { name: "logs", id: inst.id })}>
            <span class="icon">terminal</span>
          </button>
          <button class="icon-btn state" title="Open game folder" aria-label="Open game folder" onclick={() => api.openFolder("instance", inst.id).catch((e) => app.toast(errorText(e)))}>
            <span class="icon">folder_open</span>
          </button>
          <button class="icon-btn state" title="More" aria-label="More actions" onclick={(e) => app.openMenu(e, app.instanceMenu(inst))}>
            <span class="icon">more_horiz</span>
          </button>
        </div>
      </div>
      {/key}
    </section>
  {:else}
    <section class="hero empty" style:--glow={glowColor(materialFor("grass"), theme.dark)}>
      <div class="stage">
      <div class="copy">
        <h1 class="display m">Pick a version to play</h1>
        <p class="subhead lead">Create an instance, import a modpack or join a friend with a code.</p>
        <div class="actions">
          <button class="btn xl filled state" onclick={() => (app.dialog = "new-instance")}>
            <span class="icon">add</span>New instance
          </button>
          <button class="btn tonal state" onclick={() => (app.dialog = "import")}><span class="icon">move_to_inbox</span>Import</button>
          <button class="btn text state" onclick={() => (app.dialog = "coop")}><span class="icon">groups</span>Co-op</button>
        </div>
      </div>
      <div class="art" aria-hidden="true">
        <Block material={materialFor("grass")} key="welcome" size={248} />
      </div>
      </div>
    </section>
  {/if}

  {#if app.instances.length > 0}
    <section class="library" aria-labelledby="library-title">
      <header>
        <h2 class="headline" id="library-title">Instances <span class="count">{app.instances.length}</span></h2>
        <div class="lib-controls">
          {#if app.instances.length > 3 || query}
            <label class="search">
              <span class="icon">search</span>
              <span class="sr-only">Search instances</span>
              <input bind:this={searchEl} bind:value={query} placeholder="Search instances" />
            </label>
          {/if}
          <select class="select" value={sortBy} aria-label="Sort instances" onchange={(e) => setSort(e.currentTarget.value as LibrarySort)}>
            <option value="recent">Recent</option>
            <option value="name">Name</option>
            <option value="playtime">Playtime</option>
            <option value="version">Version</option>
          </select>
          <div class="segmented" role="group" aria-label="Show instances as">
            <button class="state" aria-pressed={view === "grid"} title="Grid" aria-label="Grid" onclick={() => setView("grid")}><span class="icon">grid_view</span></button>
            <button class="state" aria-pressed={view === "list"} title="List" aria-label="List" onclick={() => setView("list")}><span class="icon">view_list</span></button>
          </div>
          <button class="btn text state" onclick={() => (app.dialog = "coop")}>
            <span class="icon">groups</span>Co-op
          </button>
          <button class="btn text state" onclick={() => (app.dialog = "import")}>
            <span class="icon">move_to_inbox</span>Import
          </button>
          <button class="btn tonal state" onclick={() => (app.dialog = "new-instance")}>
            <span class="icon">add</span>New instance
          </button>
        </div>
      </header>

      {#if visible.length === 0}
        <p class="body-l muted">No instances match “{query.trim()}”.</p>
      {/if}
      {#if view === "grid"}
        <ul class="grid" in:fade={{ duration: 200 }}>
          {#each visible as i, n (i.id)}
            {@const m = materialFor(i.material, i.name)}
            {@const selected = inst?.id === i.id}
            {@const running = isActive(app.sessions[i.id])}
            <li class="cell" animate:flip={{ duration: 300, easing: cubicOut }} in:fly={{ y: 16, duration: 380, delay: Math.min(n, 12) * 28, easing: cubicOut }}>
              <button
                class="tile"
                class:selected
                aria-pressed={selected}
                title={i.name}
                onclick={() => app.open(i)}
                oncontextmenu={(e) => app.openMenu(e, app.instanceMenu(i))}
                onkeydown={(e) => menuKey(e, i)}
              >
                <span class="swatch state" style:background={tileColor(m, theme.dark)}>
                  <InstanceArt inst={i} size={96} fill radius={28} />
                  {#if running}<span class="live">Playing</span>{/if}
                  {#if i.pinned}
                    <span class="badge pin" title="Pinned"><span class="icon filled">keep</span></span>
                  {:else if i.coop_host}
                    <span class="badge coop" title="Hosting Co-op build"><span class="icon">groups</span></span>
                  {:else if i.coop_guest}
                    <span class="badge coop" title="Co-op build ({i.pack?.name ?? 'connected'})"><span class="icon">groups</span></span>
                  {:else if i.pack?.source === "sync"}
                    <span class="badge" title="Synced from {i.pack.name}"><span class="icon">sync</span></span>
                  {:else if i.shared}
                    <span class="badge" title="Shared with friends"><span class="icon">group</span></span>
                  {/if}
                </span>
                <span class="name title-m">{i.name}</span>
                <span class="meta body-m muted">{loaderText(i)}</span>
              </button>
              {#if !running}
                <!-- Over the picture, but its own button: buttons can't nest. -->
                <span class="over">
                  <button class="quick state" title="Play {i.name}" aria-label="Play {i.name}" onclick={() => app.play(i.id)}>
                    <span class="icon filled">play_arrow</span>
                  </button>
                </span>
              {/if}
            </li>
          {/each}
        </ul>
      {:else}
        <div class="table group" role="group" aria-label="Instances" in:fade={{ duration: 200 }}>
          <div class="row head" aria-hidden="true">
            <span class="c-name">Name</span>
            <span>Version</span>
            <span>Last played</span>
            <span class="c-num">Playtime</span>
          </div>
          {#each visible as i, n (i.id)}
            {@const selected = inst?.id === i.id}
            {@const running = isActive(app.sessions[i.id])}
            <div
              class="row-wrap"
              animate:flip={{ duration: 300, easing: cubicOut }}
              in:fly={{ y: 8, duration: 300, delay: Math.min(n, 16) * 18, easing: cubicOut }}
            >
              <button
                class="row"
                class:selected
                aria-current={selected ? "true" : undefined}
                onclick={() => app.open(i)}
                oncontextmenu={(e) => app.openMenu(e, app.instanceMenu(i))}
                onkeydown={(e) => menuKey(e, i)}
              >
                <span class="c-name">
                  <span class="thumb" style:background={tileColor(materialFor(i.material, i.name), theme.dark)}><InstanceArt inst={i} size={30} fill radius={10} /></span>
                  <span class="full">{i.name}</span>
                  {#if i.pinned}<span class="icon pin-inline filled" title="Pinned">keep</span>{/if}
                  {#if i.coop_host || i.coop_guest}<span class="icon badge-inline coop" title={i.coop_host ? "Hosting Co-op" : "Co-op build"}>groups</span>{:else if i.pack?.source === "sync"}<span class="icon badge-inline" title="Synced from {i.pack.name}">sync</span>{:else if i.shared}<span class="icon badge-inline" title="Shared">group</span>{/if}
                  {#if running}<span class="live inline">Playing</span>{/if}
                </span>
                <span class="muted">{loaderText(i)}</span>
                <span class="muted">{i.last_played ? relative(i.last_played).replace(/^./, (c) => c.toUpperCase()) : "Never"}</span>
                <span class="muted c-num">{i.playtime_secs ? duration(i.playtime_secs) : "None"}</span>
              </button>
              {#if !running}
                <button class="row-play icon-btn tonal state" title="Play {i.name}" aria-label="Play {i.name}" onclick={() => app.play(i.id)}>
                  <span class="icon filled">play_arrow</span>
                </button>
              {/if}
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {/if}
</div>

{#if lightboxPath && inst}
  <ScreenshotLightbox
    instanceId={inst.id}
    initialPath={lightboxPath}
    onclose={() => (lightboxPath = null)}
    onchanged={() => refreshOverview(inst.id)}
  />
{/if}

<style>
  .home {
    height: 100%;
    overflow-y: auto;
    padding: 16px 36px 56px 24px;
  }

  /* The hero: the player's own screenshot (or the block) beside the copy, with the
     facts in a bar below. Sized so the library is visible without scrolling. */
  .hero {
    border-radius: 28px;
    overflow: hidden;
    background: var(--card);
    box-shadow: var(--shadow-card);
  }
  .stage {
    position: relative;
    display: flex;
    align-items: flex-end;
    min-height: clamp(340px, 48vh, 560px);
    padding: 40px 44px 36px;
    background: radial-gradient(ellipse 44% 80% at 82% 50%, var(--glow), transparent 72%);
  }
  .copy { position: relative; z-index: 1; width: 100%; max-width: 600px; display: flex; flex-direction: column; pointer-events: none; }
  .copy > .status, .copy > .actions, .copy > h1 { pointer-events: auto; }
  .btn.xl { height: 52px; padding: 0 30px 0 24px; font-size: 18px; }
  .btn.lg { height: 44px; padding: 0 18px 0 15px; gap: 7px; }
  .btn.coop-live { color: #30d158; }
  .version {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 0 0 12px;
    font-size: 16px;
    line-height: 22px;
    font-weight: 650;
    letter-spacing: -0.01em;
    color: var(--label-2);
  }
  .emblem { flex: none; width: 34px; height: 34px; }
  .display {
    overflow-wrap: anywhere;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 3;
    line-clamp: 3;
    overflow: hidden;
    /* Room for descenders inside the clipped box. */
    padding-bottom: 0.12em;
  }
  .display.l { font-size: clamp(60px, 6.4vw, 92px); }
  .display.m { font-size: clamp(46px, 4.6vw, 66px); line-height: 1.02; }
  .display.s { font-size: clamp(36px, 3.4vw, 50px); line-height: 1.06; letter-spacing: -0.03em; }
  .status { margin: 10px 0 24px; display: flex; flex-direction: column; gap: 14px; max-width: 540px; color: var(--label-2); }
  .status .subhead { font-size: 17px; line-height: 24px; }
  .status .error { color: #ff3b30; }
  .diagnosis {
    padding: 14px 18px;
    border-radius: 16px;
    background: color-mix(in srgb, #ff9500 12%, var(--card));
    color: var(--label);
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .fixes { display: flex; gap: 8px; flex-wrap: wrap; margin-top: 8px; }
  .lead { margin: 12px 0 28px; max-width: 34ch; color: var(--label-2); }
  .actions { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .art {
    position: absolute;
    right: 8%;
    top: 50%;
    translate: 0 -50%;
    filter: drop-shadow(0 28px 26px rgb(0 0 0 / 0.25));
  }
  .wash { position: absolute; inset: 0; overflow: hidden; pointer-events: none; }
  .wash img {
    width: 100%;
    height: 100%;
    object-fit: cover;
    opacity: 0.3;
    transform: scale(1.1);
    mask-image: linear-gradient(to right, transparent 10%, #000 70%);
  }
  .cover {
    position: absolute;
    inset: 0 0 0 auto;
    width: 68%;
    overflow: hidden;
    mask-image: linear-gradient(to right, transparent, rgb(0 0 0 / 0.22) 26%, #000 66%);
  }
  .cover button { appearance: none; border: 0; padding: 0; width: 100%; height: 100%; background: none; cursor: zoom-in; display: block; }
  .cover button:focus-visible { outline-offset: -6px; }
  .cover img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .shots {
    position: absolute;
    z-index: 1;
    right: 16px;
    bottom: 16px;
    height: 34px;
    padding: 0 6px 0 14px;
    display: flex;
    align-items: center;
    gap: 4px;
    border-radius: 999px;
    background: rgb(0 0 0 / 0.62);
    color: #fff;
    font-size: 13px;
    font-weight: 600;
  }
  .shots > span:only-child { padding-right: 8px; }
  .shots .num { font-variant-numeric: tabular-nums; }
  .shots button { appearance: none; border: 0; width: 26px; height: 26px; border-radius: 50%; padding: 0; background: none; color: inherit; cursor: pointer; display: grid; place-items: center; }
  .shots button:hover { background: rgb(255 255 255 / 0.18); }
  .shots button .icon { font-size: 20px; }
  @media (max-width: 1100px) {
    .cover { width: 60%; }
    .art { right: 28px; transform: scale(0.8); transform-origin: right center; }
  }

  .foot { display: flex; align-items: center; justify-content: space-between; gap: 16px 24px; padding: 14px 24px 14px 44px; border-top: 1px solid var(--separator); }
  .tools { display: flex; gap: 2px; flex: none; }
  .stats { margin: 0; display: flex; flex-wrap: wrap; gap: 10px 36px; min-width: 0; }
  @media (max-width: 1100px) {
    .foot { padding-inline: 26px 16px; column-gap: 12px; }
    .stats { column-gap: 18px; }
  }
  .stats div { display: flex; flex-direction: column; }
  .stats dt { font-size: 13px; line-height: 18px; color: var(--label-2); }
  .stats dd { margin: 0; font-size: 17px; line-height: 22px; font-weight: 650; letter-spacing: -0.012em; font-variant-numeric: tabular-nums; }
  .stats div[title] { cursor: help; }

  .library { margin-top: 36px; }
  header { display: flex; align-items: center; gap: 16px; margin-bottom: 18px; flex-wrap: wrap; }
  header h2 { flex: 1; min-width: 160px; font-size: 30px; }
  .lib-controls { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .lib-controls .search { width: 220px; }
  .grid {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    /* Tiles stretch so each row reaches both edges. */
    grid-template-columns: repeat(auto-fill, minmax(156px, 1fr));
    gap: 28px 20px;
  }
  .tile {
    appearance: none;
    border: 0;
    padding: 0;
    width: 100%;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .swatch {
    position: relative;
    aspect-ratio: 1;
    display: grid;
    place-items: center;
    border-radius: 28px;
    margin-bottom: 14px;
    box-shadow: var(--shadow-card);
    transition: transform 560ms var(--spring), box-shadow 300ms var(--ease), filter 150ms linear;
  }
  .tile:hover .swatch { transform: translateY(-6px) scale(1.02); box-shadow: 0 14px 30px rgb(0 0 0 / 0.14); }
  .tile.selected .swatch { box-shadow: 0 0 0 3px var(--bg), 0 0 0 6px var(--accent); }
  .tile:focus-visible { outline: none; }
  .tile:focus-visible .swatch { outline: 3px solid var(--accent); outline-offset: 6px; }
  /* Two lines before cutting off; the full name is in the tooltip and the list view. */
  .name {
    font-weight: 700;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    overflow: hidden;
    overflow-wrap: anywhere;
    transition: color 200ms linear;
  }
  .tile.selected .name { color: var(--accent); }
  .live {
    position: absolute;
    top: 12px;
    right: 12px;
    padding: 2px 9px 2px 20px;
    border-radius: var(--shape-full);
    font-size: 12px;
    line-height: 18px;
    font-weight: 700;
    color: #fff;
    background: rgb(0 0 0 / 0.62);
  }
  .live::before {
    content: "";
    position: absolute;
    left: 8px;
    top: 6px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: #34c759;
    animation: pulse 1.6s ease-in-out infinite;
  }
  .badge {
    position: absolute;
    top: 10px;
    left: 10px;
    width: 30px;
    height: 30px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    color: #fff;
    background: rgb(0 0 0 / 0.6);
  }
  .badge .icon { font-size: 17px; }
  .cell { position: relative; }
  .over { position: absolute; inset: 0 0 auto 0; aspect-ratio: 1; pointer-events: none; }
  .quick {
    position: absolute;
    right: 12px;
    bottom: 12px;
    width: 48px;
    height: 48px;
    border: 0;
    border-radius: 50%;
    display: grid;
    place-items: center;
    color: var(--on-accent);
    background: var(--accent);
    box-shadow: 0 8px 20px rgb(0 0 0 / 0.35);
    cursor: pointer;
    pointer-events: auto;
    opacity: 0;
    translate: 0 8px;
    transition: opacity 180ms var(--ease), translate 420ms var(--spring), transform 420ms var(--spring);
  }
  .quick .icon { font-size: 28px; }
  .cell:hover .quick, .quick:focus-visible { opacity: 1; translate: 0 -6px; }
  .quick:hover { transform: scale(1.08); }
  @media (prefers-reduced-motion: reduce) { .quick { transition: opacity 180ms linear; translate: none; } .cell:hover .quick { translate: none; } }
  .live.inline { position: relative; top: auto; right: auto; margin-left: 4px; flex: none; }
  @keyframes pulse { 50% { opacity: 0.35; } }

  .count { color: var(--label-3); font-variant-numeric: tabular-nums; }
  header .segmented button { padding: 0 10px; }

  /* List view: full names in columns. */
  .table { padding: 6px 8px; display: flex; flex-direction: column; }
  .row-wrap { position: relative; display: flex; align-items: center; }
  .row-wrap .row { flex: 1; min-width: 0; padding-right: 52px; }
  .row-play {
    position: absolute;
    right: 8px;
    width: 34px;
    height: 34px;
    opacity: 0;
    transition: opacity 150ms var(--ease);
  }
  .row-play .icon { font-size: 20px; }
  .row-wrap:hover .row-play, .row-play:focus-visible { opacity: 1; }
  .pin-inline { font-size: 16px; color: var(--accent); flex: none; }
  .badge-inline { font-size: 16px; color: var(--label-2); flex: none; }
  .row {
    appearance: none;
    border: 0;
    margin: 0;
    font: inherit;
    color: inherit;
    text-align: left;
    background: none;
    display: grid;
    grid-template-columns: minmax(0, 2.4fr) minmax(0, 1.3fr) minmax(0, 1fr) 110px;
    align-items: center;
    gap: 16px;
    min-height: 52px;
    padding: 8px 12px;
    border-radius: 12px;
    cursor: pointer;
    transition: background-color 150ms linear;
  }
  .row:not(.head):hover { background: var(--fill); }
  .row.selected { background: var(--accent-soft); }
  .row.selected .full { color: var(--accent); }
  .row.head { min-height: 32px; padding-right: 52px; cursor: default; font-size: 13px; font-weight: 600; color: var(--label-3); }
  .c-name { display: flex; align-items: center; gap: 12px; min-width: 0; }
  .full { font-weight: 650; overflow-wrap: anywhere; }
  .c-num { text-align: right; font-variant-numeric: tabular-nums; }
  .thumb { position: relative; flex: none; width: 36px; height: 36px; border-radius: 10px; display: grid; place-items: center; overflow: hidden; }
</style>
