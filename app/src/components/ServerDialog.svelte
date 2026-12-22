<script lang="ts">
  import { onMount, tick } from "svelte";
  import { app } from "../lib/store.svelte";
  import { api, errorText, LOADER_NAMES, type ServerSettings, type ServerPlan, type ServerStatus } from "../lib/api";
  import { trapFocus } from "../lib/focus";
  import { updater } from "../lib/updater.svelte";

  let { initial }: { initial: string } = $props();
  let id = $state("");
  let status = $state<ServerStatus | null>(null);
  let settings = $state<ServerSettings | null>(null);
  let plan = $state<ServerPlan | null>(null);
  let world = $state(false);
  let tab = $state<"Settings" | "Server mods" | "Console">("Settings");
  let error = $state("");
  let query = $state("");
  let command = $state("");
  let log = $state<HTMLPreElement>();
  let starting = $state(false);
  let token = "";
  let sequence = 0;
  let pollSeq = 0;
  let timer: ReturnType<typeof setTimeout>;
  let disposed = false;
  const instance = $derived(app.instances.find(i => i.id === id));
  const live = $derived(!!status?.phase && status.phase !== "stopped");
  const included = (m: ServerPlan["mods"][number]) => settings?.overrides[m.name] ?? !m.reason;
  const count = $derived(plan?.mods.filter(included).length ?? 0);
  const visible = $derived(plan?.mods.filter(m => m.name.toLowerCase().includes(query.trim().toLowerCase())) ?? []);
  const address = $derived(status?.lan ?? "127.0.0.1:" + status?.port);
  const close = () => app.dialog = null;
  const fail = (e: unknown) => error = errorText(e);

  async function load(next: string) {
    id = next;
    const seq = ++sequence;
    settings = null;
    plan = null;
    token = query = error = "";
    tab = "Settings";
    try {
      const result = await api.serverSettings(id);
      if (disposed || seq !== sequence) return;
      [settings, world] = result;
      const preview = await api.serverPlan(id);
      if (disposed || seq !== sequence) return;
      [token, plan] = preview;
    } catch (e) {
      if (seq === sequence) fail(e);
    }
  }

  async function poll(first = false) {
    const currentPoll = ++pollSeq;
    clearTimeout(timer);
    try {
      const current = await api.serverStatus();
      if (disposed || currentPoll !== pollSeq) return;
      const tail = !log || log.scrollHeight - log.scrollTop - log.clientHeight < 40;
      status = current;
      if (live) {
        id = current.id;
        tab = "Console";
        timer = setTimeout(poll, 900);
      } else if (first) {
        if (current.id === initial && current.error) { id = initial; tab = "Console"; }
        else void load(initial);
      }
      await tick();
      if (log && tail) log.scrollTop = log.scrollHeight;
    } catch (e) {
      fail(e);
      if (!disposed && currentPoll === pollSeq) timer = setTimeout(() => poll(first), 2000);
    }
  }

  onMount(() => {
    void poll(true);
    return () => { disposed = true; clearTimeout(timer); };
  });

  async function launch() {
    if (!plan || !settings || !settings.eula || starting || updater.installing) return;
    starting = true;
    error = "";
    try {
      await api.serverStart(token, settings);
      tab = "Console";
      await poll();
    } catch (e) {
      fail(e);
    } finally {
      starting = false;
    }
  }

  async function send(line: string) {
    try {
      error = "";
      await api.serverInput(line);
      command = "";
      if (line.trim() === "stop") await poll();
    } catch (e) { fail(e); }
  }

  function toggle(m: ServerPlan["mods"][number], checked: boolean) {
    if (!settings) return;
    if (checked === !m.reason) delete settings.overrides[m.name];
    else settings.overrides[m.name] = checked;
    error = "";
  }
</script>

<div class="scrim" role="presentation" onclick={close}></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="server-title" use:trapFocus>
  <header>
    <div>
      <h2 class="title-l" id="server-title">{tab === "Console" ? "Server console" : "Launch server"}</h2>
      <p class="body-s muted">{#if instance}{LOADER_NAMES[instance.loader]} {instance.loader_version ?? ""} · Minecraft {instance.game_version}{/if}</p>
    </div>
    <button class="icon-btn state" aria-label="Close" onclick={close}><span class="icon">close</span></button>
  </header>
  <select aria-label="Modpack" class="select pack" disabled={live || starting} value={id} onchange={e => load(e.currentTarget.value)}>
    {#each app.instances.filter(i => i.loader !== "horizon") as i (i.id)}
      <option value={i.id}>{i.name}</option>
    {/each}
  </select>

  {#if tab === "Console"}
    {#if status}
      <div class="line">
        <strong role="status">{status.phase === "preparing" ? status.stage || "Preparing server..." : status.phase === "ready" ? "Online" : status.phase === "stopping" ? "Stopping..." : live ? "Starting Minecraft..." : "Server stopped"}</strong>
        {#if status.phase === "ready"}
          <button class="btn tonal state" title={status.lan ? "Copy network address" : "Copy local address"} onclick={() => navigator.clipboard.writeText(address).then(() => app.toast("Server address copied")).catch(fail)}>
            <span class="icon">content_copy</span>{address}
          </button>
        {/if}
      </div>
      {#if status.phase === "ready"}
        <p class="body-s muted">Join from Multiplayer at 127.0.0.1:{status.port}. {status.lan ? "Share the address above with friends on your network." : status.network ? "Network connections are enabled." : "Only this PC can connect."}</p>
      {/if}
      <pre bind:this={log} role="log" aria-label="Server log">{status.log.join("\n") || "First setup can take several minutes."}</pre>
      {#if status.phase === "ready"}
        <form class="line" onsubmit={e => { e.preventDefault(); void send(command); }}>
          <input aria-label="Server command" placeholder="Enter a command, e.g. whitelist add Player" bind:value={command} maxlength="2048" />
          <button class="btn tonal state" disabled={!command.trim()}>Send</button>
        </form>
      {/if}
      {#if status.error}<p class="error" role="alert">{status.error}</p>{/if}
    {/if}
  {:else if settings}
    <div class="segmented" role="group" aria-label="Server setup">
      <button class="state" aria-pressed={tab === "Settings"} onclick={() => tab = "Settings"}>Settings</button>
      <button class="state" aria-pressed={tab === "Server mods"} onclick={() => { if (document.querySelector<HTMLFormElement>("#configure-server")?.reportValidity()) tab = "Server mods"; }}>Server mods{plan ? " · " + count : ""}</button>
    </div>
    <form id="configure-server" onsubmit={e => {e.preventDefault(); void launch();}}>
      <div class="grid" hidden={tab !== "Settings"}>
        <label class="wide">Server message<input bind:value={settings.motd} maxlength="128" /></label>
        <label>Port<input type="number" bind:value={settings.port} required min="1" max="65535" /></label>
        <label>Memory (MB)<input type="number" bind:value={settings.memory} required min="1024" max="65536" /></label>
        <label>Players<input type="number" bind:value={settings.players} required min="1" max="250" /></label>
        <label>View distance<input type="number" bind:value={settings.distance} required min="2" max="32" /></label>
        <label>Game mode<select class="select" bind:value={settings.mode}>
          <option value="survival">Survival</option><option value="creative">Creative</option>
          <option value="adventure">Adventure</option><option value="spectator">Spectator</option>
        </select></label>
        <label>Difficulty<select class="select" bind:value={settings.difficulty}>
          <option value="peaceful">Peaceful</option><option value="easy">Easy</option>
          <option value="normal">Normal</option><option value="hard">Hard</option>
        </select></label>
        <label>World seed<input bind:value={settings.seed} placeholder={world ? "Existing world" : "Random"} disabled={world} maxlength="128" /></label>
        <label class="wide">Connections<select class="select" bind:value={settings.network}>
          <option value={false}>This PC only</option><option value={true}>Allow network connections</option>
        </select></label>
        <div class="checks">
          <label><input type="checkbox" bind:checked={settings.pvp} />PvP</label>
          <label><input type="checkbox" bind:checked={settings.whitelist} />Whitelist</label>
        </div>
      </div>
      {#if tab === "Server mods"}
        <div class="line">
          <input type="search" aria-label="Search server mods" placeholder="Search by filename" bind:value={query} />
          <button type="button" class="btn text state" onclick={() => {if (settings) settings.overrides = {};}}>Use automatic choices</button>
        </div>
        <div class="files">
          {#each visible as m (m.name)}
            <label>
              <input type="checkbox" checked={included(m)} onchange={e => toggle(m,e.currentTarget.checked)} />
              <span>{m.name}</span>
              <small class="muted">{settings.overrides[m.name] !== undefined ? "Manual" : m.reason}</small>
            </label>
          {:else}
            <p class="body-s muted">{plan ? "No matching mods" : "Checking mod metadata..."}</p>
          {/each}
        </div>
      {/if}
    </form>
    <div class="summary">
      <p class="body-s" role="status">{#if plan}{count} included · {plan.mods.length - count} excluded · {world ? "Resumes your server world" : "Creates a separate world"}{:else}Scanning mods and checking server compatibility...{/if}</p>
      <p class="body-s muted">{plan?.offline ? "Modrinth unavailable. Review the choices based on local data." : settings.network ? "Anyone who can reach this port can try to join. Use the whitelist to restrict access." : "Elysium copies mods and configs to a separate folder. Your pack stays intact."}</p>
    </div>
    <div class="agreement">
      <label><input type="checkbox" bind:checked={settings.eula} />I agree to the</label>
      <button class="link" onclick={() => api.openUrl("https://www.minecraft.net/en-us/eula").catch(fail)}>Minecraft EULA</button>
    </div>
  {:else if !error}
    <p class="body-s muted">Loading server settings...</p>
  {/if}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  <footer>
    <button class="btn text state" disabled={!id} onclick={() => api.serverFolder(id).catch(fail)}><span class="icon">folder_open</span>Server folder</button>
    {#if live}
      <button class="btn danger tonal state" disabled={status?.phase === "stopping"} onclick={() => send("stop")}>{status?.phase === "preparing" ? "Cancel setup" : "Stop server"}</button>
    {:else if tab === "Console"}
      <button class="btn tonal state" onclick={() => load(id)}>Back to setup</button>
    {:else}
      {#if error}<button class="btn text state" onclick={() => load(id)}>Rescan</button>{/if}
      <button class="btn filled state" type="submit" form="configure-server" disabled={!plan || !settings?.eula || starting || updater.installing}>
        <span class="icon filled">play_arrow</span>Launch server
      </button>
    {/if}
  </footer>
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.36); z-index: 40; }
  .dialog {
    position: fixed; inset: 50% auto auto 50%; transform: translate(-50%, -50%);
    width: min(640px, calc(100vw - 48px)); max-height: calc(100vh - 36px);
    overflow-y: auto; z-index: 41; padding: 22px 26px; color: var(--label);
    background: var(--card); box-shadow: var(--shadow-float); border-radius: 26px;
    display: flex; flex-direction: column; gap: 14px;
  }
  .dialog > * { flex-shrink: 0; }
  header, footer, .line, .checks, .agreement, .files label, .checks label, .agreement label {
    display: flex; align-items: center; gap: 9px;
  }
  header, .line { justify-content: space-between; }
  header p { margin-top: 3px; }
  footer { border-top: 1px solid var(--separator); padding-top: 12px; }
  footer button:first-child { margin-right: auto; }
  .segmented button { flex: 1; justify-content: center; }
  .select { max-width: none; width: 100%; font-weight: 500; }
  .pack { height: 40px; font-weight: 600; }
  .grid:not([hidden]) { display: grid; grid-template-columns: repeat(3,minmax(0,1fr)); gap: 12px; }
  .grid > label { display: flex; flex-direction: column; gap: 5px; min-width: 0; }
  .wide { grid-column: span 2; }
  label, .agreement { font-size: 13px; font-weight: 550; line-height: 18px; }
  input:not([type=checkbox]) {
    min-width: 0; flex: 1 1 auto; height: 36px; border: none; border-radius: 10px;
    font: inherit; font-size: 14px; color: var(--label); background: var(--fill); padding: 0 13px;
    font-variant-numeric: tabular-nums;
  }
  input[type=checkbox] { width: 17px; height: 17px; margin: 0; accent-color: var(--accent); cursor: pointer; flex: none; }
  input:disabled { opacity: .6; }
  .checks { gap: 12px; padding-top: 21px; justify-content: flex-end; }
  .agreement { gap: 4px; }
  .link { padding: 0; font: inherit; color: inherit; border: 0; background: none; text-decoration: underline; cursor: pointer; }
  .files { overflow-y: auto; height: 220px; margin-top: 8px; }
  .files label { padding: 9px 6px; border-bottom: 1px solid var(--separator); cursor: pointer; }
  .files label:hover { background: var(--fill); }
  .files span { flex: 1; overflow-wrap: anywhere; }
  small { font-size: 12px; }
  .summary p + p { margin-top: 3px; }
  pre {
    margin: 0; padding: 13px; background: var(--bg); border-radius: 12px;
    height: min(310px, 38vh); overflow: auto; white-space: pre-wrap; overflow-wrap: anywhere;
    font: 12px/1.55 Consolas, monospace; user-select: text;
  }
  .error { margin: 0; font-size: 14px; font-weight: 550; overflow-wrap: anywhere; user-select: text; }
  @media (max-height: 700px) {
    .dialog { padding: 16px 22px; gap: 9px; }
    .grid:not([hidden]) { row-gap: 7px; }
  }
</style>
