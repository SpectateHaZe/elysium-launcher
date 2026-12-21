<!-- Live game log with search, level filters, word wrap, mclo.gs upload, and virtualised rows. -->
<script lang="ts">
  import { app, isActive } from "../lib/store.svelte";
  import { api, errorText, type LogEntry } from "../lib/api";

  let { id }: { id: string } = $props();

  const ROW = 20;
  let lines = $state<LogEntry[]>([]);
  let follow = $state(true);
  let wrap = $state(false);
  let query = $state("");
  let filter = $state<"all" | "error" | "warn" | "launcher">("all");
  let uploading = $state(false);
  let scroller = $state<HTMLDivElement>();
  let searchEl = $state<HTMLInputElement>();
  let scrollTop = $state(0);
  let viewport = $state(600);
  let next = 0;
  let pulling = false;
  let pendingPull = false;

  const inst = $derived(app.instances.find((i) => i.id === id));
  const session = $derived(app.sessions[id]);
  const seq = $derived(session?.log_seq ?? 0);
  const active = $derived(isActive(session));

  async function pull() {
    if (pulling) {
      pendingPull = true;
      return;
    }
    if (seq < next) {
      lines = [];
      next = 0;
    }
    if (seq === next) return;
    pulling = true;
    try {
      const from = next;
      const chunk = await api.logs(id, from);
      if (chunk.length > 0) {
        const lastSeq = lines.length ? lines[lines.length - 1]!.seq : -1;
        const fresh = chunk.filter((l) => l.seq > lastSeq);
        if (fresh.length) {
          lines = lines.concat(fresh).slice(-20000);
        }
        next = Math.max(next, chunk[chunk.length - 1]!.seq + 1);
        if (follow) queueMicrotask(() => scroller && (scroller.scrollTop = scroller.scrollHeight));
      } else {
        next = Math.max(next, seq);
      }
    } catch {
      // Transient IPC hiccup; next poll will retry.
    } finally {
      pulling = false;
      if (pendingPull) {
        pendingPull = false;
        void pull();
      }
    }
  }

  $effect(() => {
    void id;
    lines = [];
    next = 0;
    void pull();
  });
  $effect(() => {
    void seq;
    void pull();
  });
  $effect(() => {
    if (!active) return;
    const t = setInterval(() => void pull(), 1000);
    return () => clearInterval(t);
  });

  const filtered = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (filter === "all" && !q) return lines;
    return lines.filter((l) => {
      if (filter === "error" && l.level !== "error") return false;
      if (filter === "warn" && l.level !== "warn" && l.level !== "error") return false;
      if (filter === "launcher" && l.source !== "launcher") return false;
      if (q && !l.text.toLowerCase().includes(q)) return false;
      return true;
    });
  });

  const counts = $derived.by(() => {
    let errors = 0;
    let warns = 0;
    for (const l of lines) {
      if (l.level === "error") errors++;
      else if (l.level === "warn") warns++;
    }
    return { errors, warns };
  });

  const first = $derived(Math.max(0, Math.floor(scrollTop / ROW) - 20));
  const last = $derived(Math.min(filtered.length, Math.ceil((scrollTop + viewport) / ROW) + 20));

  function onscroll() {
    if (!scroller) return;
    scrollTop = scroller.scrollTop;
    const atBottom = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < ROW * 2;
    follow = atBottom;
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      searchEl?.focus();
      searchEl?.select();
    }
  }

  async function clear() {
    try {
      await api.clearLogs(id);
      lines = [];
      next = seq;
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(filtered.map((l) => l.text).join("\n"));
      app.toast(`Copied ${filtered.length.toLocaleString()} log line${filtered.length === 1 ? "" : "s"}`);
    } catch {
      app.toast("Couldn't copy to clipboard");
    }
  }

  async function upload() {
    uploading = true;
    try {
      const url = await api.uploadLog(id);
      await navigator.clipboard.writeText(url).catch(() => {});
      app.toast(`Uploaded log (link copied)`, { label: "Open", run: () => void api.openUrl(url).catch(() => {}) });
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      uploading = false;
    }
  }
</script>

<svelte:window {onkeydown} />

<div class="logs">
  <header>
    <button class="icon-btn state" aria-label="Back" onclick={() => (app.route = { name: "home" })}>
      <span class="icon">arrow_back</span>
    </button>
    <div class="title">
      <h1 class="headline log-title">{inst?.name ?? "Game"} log</h1>
      <p class="body-s muted">
        {filtered.length === lines.length
          ? `${lines.length.toLocaleString()} lines`
          : `${filtered.length.toLocaleString()} of ${lines.length.toLocaleString()} lines`}
        {#if counts.errors} · <span class="err-count">{counts.errors} error{counts.errors === 1 ? "" : "s"}</span>{/if}
      </p>
    </div>
    <button class="btn tonal state" disabled={!lines.length || uploading} onclick={upload} title="Upload sanitized log to mclo.gs">
      <span class="icon">cloud_upload</span>{uploading ? "Uploading…" : "Share log"}
    </button>
    <button class="icon-btn state" title="Copy log" aria-label="Copy log" disabled={!filtered.length} onclick={copy}><span class="icon">content_copy</span></button>
    <button class="icon-btn state" title="Clear" aria-label="Clear log" disabled={!lines.length} onclick={clear}><span class="icon">delete_sweep</span></button>
    <button class="icon-btn state" title="Open logs folder" aria-label="Open logs folder" onclick={() => api.openFolder("logs", id).catch((e) => app.toast(String(e)))}><span class="icon">folder_open</span></button>
  </header>

  <div class="bar">
    <label class="search">
      <span class="icon">search</span>
      <span class="sr-only">Filter log</span>
      <input bind:this={searchEl} bind:value={query} placeholder="Filter log (Ctrl+F)" spellcheck="false" />
      {#if query}
        <button class="clear-q" aria-label="Clear filter" onclick={() => (query = "")}><span class="icon">close</span></button>
      {/if}
    </label>
    <div class="segmented" role="group" aria-label="Log level">
      <button class="state" aria-pressed={filter === "all"} onclick={() => (filter = "all")}>All</button>
      <button class="state" aria-pressed={filter === "error"} onclick={() => (filter = "error")}>Errors{#if counts.errors} ({counts.errors}){/if}</button>
      <button class="state" aria-pressed={filter === "warn"} onclick={() => (filter = "warn")}>Warnings{#if counts.warns} ({counts.warns}){/if}</button>
      <button class="state" aria-pressed={filter === "launcher"} onclick={() => (filter = "launcher")}>Launcher</button>
    </div>
    <label class="toggle">
      <span class="body-s muted">Wrap</span>
      <input class="switch sm" type="checkbox" bind:checked={wrap} aria-label="Word wrap" />
    </label>
    <label class="toggle">
      <span class="body-s muted">Follow</span>
      <input
        class="switch sm"
        type="checkbox"
        bind:checked={follow}
        aria-label="Follow log output"
        onchange={() => follow && scroller && (scroller.scrollTop = scroller.scrollHeight)}
      />
    </label>
  </div>

  <div class="console" class:wrap bind:this={scroller} bind:clientHeight={viewport} {onscroll}>
    {#if lines.length === 0}
      <p class="empty">Nothing here yet. Press Play and the game's output shows up as it happens.</p>
    {:else if filtered.length === 0}
      <p class="empty">No log lines match your filter.</p>
    {:else if wrap}
      <div class="wrapped">
        {#each filtered.slice(-3000) as l (l.seq)}
          <div class="line wrapped-line {l.level} {l.source}">{l.text}</div>
        {/each}
      </div>
    {:else}
      <div class="spacer" style:height="{filtered.length * ROW}px">
        <div class="rows" style:transform="translateY({first * ROW}px)">
          {#each filtered.slice(first, last) as l (l.seq)}
            <div class="line {l.level} {l.source}">{l.text}</div>
          {/each}
        </div>
      </div>
    {/if}
  </div>
</div>

<style>
  .logs { height: 100%; display: flex; flex-direction: column; padding: 20px 36px 28px 24px; gap: 12px; }
  header { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .title { flex: 1; min-width: 180px; margin-left: 4px; }
  .log-title { font-size: 28px; line-height: 34px; }
  .err-count { color: var(--danger, #ff3b30); font-weight: 600; }
  .bar { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .bar .search { flex: 1; min-width: 200px; }
  .clear-q { appearance: none; border: 0; background: none; color: var(--label-2); padding: 2px; cursor: pointer; display: grid; place-items: center; }
  .clear-q .icon { font-size: 18px; }
  .toggle { display: flex; align-items: center; gap: 8px; cursor: pointer; }
  .console {
    flex: 1;
    overflow: auto;
    border-radius: 18px;
    background: #161618;
    color: #e5e5ea;
    padding: 18px 20px;
    font-family: var(--mono);
    font-size: 12.5px;
    user-select: text;
    cursor: text;
  }
  .spacer { position: relative; min-width: max-content; }
  .rows { position: absolute; left: 0; top: 0; right: 0; }
  .line { height: 20px; line-height: 20px; white-space: pre; }
  .wrapped { display: flex; flex-direction: column; }
  .line.wrapped-line { height: auto; min-height: 20px; white-space: pre-wrap; overflow-wrap: anywhere; }
  .line.launcher { color: #64d2ff; }
  .line.warn { color: #ffd60a; }
  .line.error { color: #ff6961; }
  .line.debug { opacity: 0.6; }
  .empty { font-family: var(--font); font-size: 15px; opacity: 0.7; margin: 0; }
</style>
