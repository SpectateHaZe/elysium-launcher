<script lang="ts">
  import { onMount, tick } from "svelte";
  import type { ServerEvent, ServerStatus } from "../lib/api";
  import { app } from "../lib/store.svelte";

  let { status, send }: {
    status: ServerStatus;
    send: (line: string) => Promise<boolean>;
  } = $props();

  const ready = $derived(status.phase === "ready");
  const players = $derived(Object.entries(status.players));
  let feed: HTMLDivElement;
  let input = $state<HTMLInputElement>();
  let draft = $state("");
  let sending = $state(false);
  let paused = $state.raw<ServerEvent[] | null>(null);
  const events = $derived(paused ?? status.chat);

  function elapsed(seconds: number | null) {
    if (seconds === null) return "Online";
    if (seconds < 60) return "<1 min";
    if (seconds < 3600) return Math.floor(seconds / 60) + " min";
    return Math.floor(seconds / 3600) + "h " + Math.floor(seconds / 60) % 60 + "m";
  }

  function follow() {
    if (feed && !paused) feed.scrollTop = feed.scrollHeight;
  }

  onMount(() => {
    const resize = new ResizeObserver(follow);
    resize.observe(feed);
    return () => resize.disconnect();
  });

  function onscroll() {
    if (feed.scrollHeight - feed.clientHeight - feed.scrollTop > 16) {
      paused ??= status.chat;
    } else {
      paused = null;
    }
  }

  $effect(() => {
    if (events && !paused) void tick().then(follow);
  });

  async function refresh() {
    if (await send("list")) app.toast("Requested player list");
  }

  async function post() {
    const message = draft.trim();
    if (!message || sending) return;
    sending = true;
    // Chat always uses /say, even when the text starts with a slash.
    if (await send("say " + message)) {
      if (draft.trim() === message) draft = "";
      paused = null;
      input?.focus();
    }
    sending = false;
  }
</script>

<aside aria-label="Players and chat">
  <section aria-labelledby="players-heading">
    <header>
      <h3 id="players-heading">Players <span>{players.length} / {status.max_players}</span></h3>
      {#if ready}
        <button class="icon-btn" title="Refresh player list" aria-label="Refresh player list" onclick={refresh}><span class="icon">refresh</span></button>
      {/if}
    </header>
    <ul aria-label="Online players">
      {#each players as [name, seconds] (name)}
        <li><strong>{name}</strong><span title="Time online">{elapsed(seconds)}</span></li>
      {:else}
        <li class="empty">{ready ? "No players online" : status.phase === "stopped" ? "Server offline" : "Waiting for server…"}</li>
      {/each}
    </ul>
  </section>

  <section class="chat" aria-labelledby="chat-heading">
    <header>
      <h3 id="chat-heading">Chat</h3>
      {#if paused}
        <button class="latest" onclick={() => paused = null}>
          <span class="icon">arrow_downward</span> Latest
        </button>
      {/if}
    </header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex (Chat has its own keyboard scroll region.) -->
    <div class="feed" role="log" aria-label="Server chat" aria-live="polite" tabindex="0" bind:this={feed} {onscroll}>
      {#each events as event (event.id)}
        {#if event.kind === "join" || event.kind === "leave"}
          <p class="notice">
            <span class="icon">{event.kind === "join" ? "login" : "logout"}</span>
            {event.name} {event.kind === "join" ? "joined" : "left"} <time>{event.time}</time>
          </p>
        {:else}
          <p class="message">
            <strong class:server={event.kind === "server"}>{event.name}</strong><time>{event.time}</time>
            <span>{event.text}</span>
          </p>
        {/if}
      {:else}
        <p class="empty">Messages, joins and departures will appear here.</p>
      {/each}
    </div>
    {#if ready}
      <form onsubmit={e => { e.preventDefault(); void post(); }}>
        <input bind:this={input} aria-label="Message all players" placeholder="Message all players" bind:value={draft} maxlength="256" autocomplete="off" />
        <button class="icon-btn" title="Send as Server" aria-label="Send as Server" disabled={!draft.trim() || sending}><span class="icon">send</span></button>
      </form>
    {/if}
  </section>
</aside>

<style>
  aside, section { display: flex; flex-direction: column; min-height: 0; min-width: 0; }
  aside { gap: 16px; color: var(--label); }
  section:first-child { max-height: 38%; flex: none; }
  header, h3, li, .notice, form, .latest { display: flex; align-items: center; gap: 8px; }
  header { flex: none; justify-content: space-between; min-height: 36px; padding-right: 4px; }
  h3 { font-size: 17px; font-weight: 600; letter-spacing: -.012em; margin: 0; }
  h3 span, li span, time, .notice, .empty { color: var(--subtle); font-variant-numeric: tabular-nums; }
  h3 span { font-size: 14px; font-weight: 500; }
  .icon-btn { height: 32px; width: 32px; color: var(--subtle); }
  .icon { font-size: 19px; }
  ul, .feed {
    margin: 0; padding: 0 4px 0 0; overflow: auto; overscroll-behavior: contain;
    font-size: 14px; line-height: 20px; user-select: text;
  }
  ul { list-style: none; }
  li { padding: 6px 8px 6px 2px; }
  li:not(.empty)::before { content: ""; background: var(--success); width: 7px; height: 7px; border-radius: 50%; flex: none; }
  li span { margin-left: auto; font-size: 12px; white-space: nowrap; }
  strong { font-weight: 600; overflow-wrap: anywhere; }
  .chat { border-top: 1px solid var(--separator); padding-top: 12px; flex: 1; }
  .feed { flex: 1; padding-block: 4px; }
  p { margin: 0; overflow-wrap: anywhere; }
  p + p { margin-top: 12px; }
  time { font-size: 12px; margin-left: 8px; }
  .notice, .empty { font-size: 13px; }
  .notice .icon { font-size: 16px; }
  .notice time { margin-left: 0; }
  .message span { display: block; white-space: pre-wrap; margin-top: 2px; }
  .server { color: color-mix(in srgb, var(--accent) 62%, var(--label)); }
  .latest { border: none; background: var(--fill); border-radius: var(--shape-s); color: var(--label); font: 600 13px var(--font); height: 32px; padding: 0 10px; cursor: pointer; }
  .latest:hover { background: var(--fill-strong); }
  form { margin-top: 12px; background: var(--fill); padding: 6px 8px 6px 14px; border-radius: var(--shape-m); }
  input { font: 14px var(--font); flex: 1; min-width: 0; background: none; color: var(--label); caret-color: var(--accent); padding: 0; border: 0; outline: none; }
  input::placeholder { color: var(--subtle); }
  form .icon-btn:not(:disabled) { color: var(--on-accent); background: var(--accent); }
  form .icon-btn:hover:not(:disabled) { filter: brightness(.92); }
  form:focus-within, .feed:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  @media (max-height: 700px) {
    aside { gap: 8px; }
    .chat { padding-top: 4px; }
    li { padding-block: 3px; }
    p + p { margin-top: 8px; }
  }
</style>
