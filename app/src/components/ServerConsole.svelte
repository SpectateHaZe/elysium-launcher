<script lang="ts">
  import ServerActivity from "./ServerActivity.svelte";
  import { onMount, tick } from "svelte";
  import { app } from "../lib/store.svelte";
  import type { ServerStatus } from "../lib/api";

  let { status, send, fail }: {
    status: ServerStatus;
    send: (line: string) => Promise<boolean>;
    fail: (e: unknown) => void;
  } = $props();

  let viewport: HTMLDivElement;
  let search: HTMLInputElement;
  let commandInput = $state<HTMLInputElement>();
  let command = $state("");
  let query = $state("");
  let filter = $state("all");
  let raw = $state(false);
  let paused = $state.raw<ServerStatus | null>(null);
  let history: string[] = [];
  let cursor = 0;
  let draft = "";
  const ready = $derived(status.phase === "ready");
  const source = $derived(paused ?? status);
  const lines = $derived(source.log);
  const first = $derived(source.lines - lines.length);
  const needle = $derived(query.trim().toLowerCase());

  // Shorten standard Forge, NeoForge and vanilla prefixes. Keep unrecognised
  // output verbatim and always copy the original lines for troubleshooting.
  function parse(text: string, index: number) {
    const clean = text.replace(/\x1b\[[\d;]*m/g, "");
    const match = clean.match(/^\[(?:\d+\w+ \s*)?(\d\d:\d\d:\d\d)(?:\.\d+)?\] \[([^\]]+)\/(INFO|WARN|ERROR|FATAL|DEBUG|TRACE)\](?: \[([^\]]*)\])?:?\s?(.*)$/);
    const level = match?.[3] ?? (/^(?:Caused by:|Exception in thread|[\w.$]+(?:Exception|Error)(?::|$))/.test(clean) ? "ERROR" : "");
    return { id: first + index, text, clean, time: match?.[1], level, message: match?.[5] ?? clean,
      problem: level === "ERROR" || level === "FATAL" };
  }

  const entries = $derived.by(() => {
    const rows = lines.map(parse);
    // Java prints stack frames without timestamps or levels. Keep those
    // frames with the exception when filtering or copying the error.
    for (let i = 1; i < rows.length; i++) {
      const row = rows[i]!;
      if (!row.level && rows[i - 1]!.problem && /^\s+(?:at |Suppressed:|Caused by:|\.{3} )/.test(row.clean)) {
        row.problem = true;
      }
    }
    return rows;
  });
  const visible = $derived(entries.filter(row =>
    (filter === "all" || (filter === "errors" ? row.problem : row.level === "WARN")) &&
    (!needle || row.clean.toLowerCase().includes(needle))
  ));

  function duration(seconds: number) {
    return [Math.floor(seconds / 3600), Math.floor(seconds / 60) % 60, seconds % 60]
      .map(n => String(n).padStart(2, "0")).join(":");
  }

  function tail() {
    if (viewport && !paused) viewport.scrollTop = viewport.scrollHeight;
  }

  $effect(() => {
    // Only scroll when the output or its layout changes, never on an idle poll.
    if (visible && !paused) {
      void raw;
      void tick().then(tail);
    }
  });

  onMount(() => {
    const resize = new ResizeObserver(tail);
    resize.observe(viewport);
    return () => resize.disconnect();
  });

  function onscroll() {
    if (viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight > 24 && !paused) {
      paused = status;
    }
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(visible.map(row => row.text).join("\n"));
      app.toast("Visible log lines copied");
    } catch (e) { fail(e); }
  }

  function onkey(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f" && !document.querySelector('[role="alertdialog"]')) {
      e.preventDefault();
      search.focus();
      search.select();
    }
  }

  function recall(e: KeyboardEvent) {
    if (e.isComposing || !history.length || !["ArrowUp", "ArrowDown"].includes(e.key)) return;
    e.preventDefault();
    if (cursor === history.length) draft = command;
    cursor = Math.min(history.length, Math.max(0, cursor + (e.key === "ArrowUp" ? -1 : 1)));
    command = history[cursor] ?? draft;
  }

  async function submit() {
    const line = command.trim();
    if (!line || !(await send(line))) return;
    if (history.at(-1) !== line) history.push(line);
    if (history.length > 50) history.shift();
    cursor = history.length;
    if (command.trim() === line) command = "";
    commandInput?.focus();
  }

  async function save() {
    if (await send("save-all")) {
      query = "";
      filter = "all";
      paused = null;
      app.toast("Save requested");
    }
  }
</script>

<svelte:window onkeydown={onkey} />

<div class="workspace">
  <div class="stats" role="group" aria-label="Server statistics">
    <span><span class="icon">schedule</span>Uptime <b>{duration(status.uptime)}</b></span>
    <span title="Physical memory in use by the server process"><span class="icon">memory</span>RAM <b>{status.ram_mb === null ? "—" : (status.ram_mb / 1024).toFixed(2) + " GB"}</b></span>
    <span><span class="icon">extension</span>Mods <b>{status.mods ?? "—"}</b></span>
    <span title="Most players online at once this session"><span class="icon">groups</span>Peak online <b>{status.peak}</b></span>
    <span title="Number of times Minecraft reported falling behind this session"><span class="icon">speed</span>Lag warnings <b>{status.lag_warnings}</b></span>
  </div>
  <section aria-label="Server terminal">
    <div class="tools">
      <label class="search">
        <span class="icon">search</span>
        <input type="search" bind:this={search} aria-label="Search log" placeholder="Search log" bind:value={query} />
      </label>
      <select class="select" aria-label="Log level" bind:value={filter}>
        <option value="all">All levels</option>
        <option value="warnings">Warnings</option>
        <option value="errors">Errors</option>
      </select>
      <span class="count">{visible.length} {visible.length === 1 ? "line" : "lines"}{#if paused && status.lines > paused.lines} · {status.lines - paused.lines} new{/if}</span>
      <div class="tools-right">
        <button class="icon-btn" title="Show full log prefixes" aria-label="Show full log prefixes" aria-pressed={raw} onclick={() => raw = !raw}><span class="icon">data_object</span></button>
        <button class="icon-btn" title="Copy visible lines" aria-label="Copy visible lines" disabled={!visible.length} onclick={copy}><span class="icon">content_copy</span></button>
        <button class="follow" class:paused={!!paused} title={paused ? "Jump to latest" : "Pause scrolling"} onclick={() => paused = paused ? null : status}>
          <span class="icon">{paused ? "vertical_align_bottom" : "pause"}</span>{paused ? "Latest" : "Pause"}
        </button>
      </div>
    </div>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex (The scrollable log needs keyboard access for Page Up and Page Down.) -->
    <div bind:this={viewport} class="output" role="log" aria-label="Server log" aria-live="off" tabindex="0" {onscroll}>
      {#each visible as row (row.id)}
        <div class="row" class:warn={row.level === "WARN"} class:problem={row.problem} title={raw ? undefined : row.clean}>
          {#if raw}
            <span class="full">{row.clean}</span>
          {:else}
            <span class="time">{row.time ?? ""}</span>
            <span class="level">{row.level}</span>
            <span class="message">{row.message}</span>
          {/if}
        </div>
      {:else}
        <p class="empty">{query || filter !== "all" ? "No matching lines" : status.phase === "stopped" ? "No console output" : "Waiting for server output…"}</p>
      {/each}
    </div>
    {#if ready}
      <form onsubmit={e => { e.preventDefault(); void submit(); }}>
        <span class="icon prompt">chevron_right</span>
        <input bind:this={commandInput} aria-label="Server command" placeholder="Enter a command" bind:value={command} maxlength="2048" autocomplete="off" spellcheck="false" onkeydown={recall} />
        <button class="icon-btn" aria-label="Send command" title="Send command (Enter)" disabled={!command.trim()}><span class="icon">keyboard_return</span></button>
        <div class="actions">
          <button type="button" onclick={save}><span class="icon">save</span>Save world</button>
        </div>
      </form>
    {/if}
  </section>
  <ServerActivity {status} {send} />
</div>

<style>
  .workspace {
    flex: 1; min-height: 300px; display: grid; gap: 16px 20px;
    grid-template-columns: minmax(0, 1fr) clamp(272px, 29%, 440px);
    grid-template-rows: auto minmax(0, 1fr);
    --subtle: color-mix(in srgb, var(--label-2) 74%, var(--label));
    container-type: inline-size;
  }
  .stats {
    grid-column: 1 / -1; display: flex; align-items: center; justify-content: space-between;
    flex-wrap: wrap; gap: 8px 16px; padding: 12px 4px 0; border-top: 1px solid var(--separator);
    color: var(--subtle); font-size: 13px; font-variant-numeric: tabular-nums;
  }
  .stats > span { display: flex; align-items: center; gap: 8px; white-space: nowrap; }
  .stats b { color: var(--label); font-size: 14px; font-weight: 600; }
  .stats .icon { font-size: 18px; }
  section {
    display: flex; flex-direction: column; flex: 1; min-height: 160px;
    border: 1px solid var(--separator); border-radius: var(--shape-l); overflow: hidden;
    background: var(--bg); min-width: 0; container-type: inline-size;
  }
  .tools, .tools-right, .search, form, .actions, button { display: flex; align-items: center; }
  .tools, form { flex-wrap: wrap; gap: 8px; padding: 8px 12px; }
  .tools { border-bottom: 1px solid var(--separator); }
  .search, .select { height: 32px; background-color: var(--fill); border-radius: var(--shape-s); font-size: 13px; }
  .search { padding: 0 10px; gap: 8px; flex: 1 1 140px; max-width: 320px; }
  .select { padding-left: 12px; }
  input {
    flex: 1; min-width: 0; padding: 0; height: 32px; color: var(--label);
    font: inherit; background: transparent; border: 0; outline: none; caret-color: var(--accent);
  }
  input::placeholder, .search .icon, .count, .empty, .time, .level { color: var(--subtle); }
  .search:focus-within, form:has(input:focus-visible), .output:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  .count { font-size: 12px; font-variant-numeric: tabular-nums; padding-left: 4px; }
  .tools-right { margin-left: auto; gap: 4px; }
  .icon { font-size: 19px; }
  button {
    font: 600 13px var(--font); gap: 6px; padding: 0 10px; cursor: pointer;
    border: 0; border-radius: var(--shape-s); background: transparent; color: var(--label); height: 32px;
  }
  .icon-btn { width: 32px; padding: 0; justify-content: center; }
  button:hover:not(:disabled), button[aria-pressed="true"] { background: var(--fill-strong); }
  button:active:not(:disabled) { filter: brightness(.9); }
  .follow { background: var(--fill); min-width: 92px; justify-content: center; }
  .paused { color: var(--on-accent); background: var(--accent); }
  .paused:hover:not(:disabled) { background: var(--accent); filter: brightness(.93); }
  .output {
    flex: 1; overflow-y: auto; scrollbar-gutter: stable; padding: 12px 4px 12px 16px;
    user-select: text; font: 13px/1.6 var(--mono); font-variant-numeric: tabular-nums;
  }
  .row { display: grid; grid-template-columns: 8ch 5ch minmax(0, 1fr); gap: 2ch; min-height: 1.6em; }
  .message, .full { white-space: pre-wrap; overflow-wrap: anywhere; tab-size: 2; }
  .full { grid-column: 1 / -1; }
  .level { font-weight: 600; }
  .warn, .warn .level { color: light-dark(#874e05, #f6c16c); }
  .problem, .problem .level { color: light-dark(#ad2626, #ff9390); }
  .empty { margin: 8px 0; }
  form { border-top: 1px solid var(--separator); font: 14px var(--mono); gap: 4px; }
  .prompt { font-size: 23px; color: var(--accent); }
  .actions { border-left: 1px solid var(--separator); padding-left: 8px; margin-left: 8px; gap: 4px; }
  @container (max-width: 930px) {
    .workspace { gap: 12px; grid-template-columns: minmax(0, 1fr) 260px; }
    .stats { gap: 8px; padding: 8px 0 0; }
    .stats > span { gap: 5px; }
  }
  @container (max-width: 820px) {
    .stats .icon { display: none; }
  }
  @container (max-width: 690px) {
    .count { display: none; }
    .search { flex: 1 1 80px; min-width: 0; }
    .tools { gap: 6px; padding-inline: 8px; }
    .row { gap: 1ch; }
    .actions { padding: 0; margin: 0; border: none; }
  }
</style>
