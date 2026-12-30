<script lang="ts">
  import ServerConsole from "./ServerConsole.svelte";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import { onMount, tick } from "svelte";
  import { app } from "../lib/store.svelte";
  import { api, errorText, LOADER_NAMES, type ServerSettings, type ServerPlan, type ServerStatus } from "../lib/api";
  import { trapFocus } from "../lib/focus";
  import { updater } from "../lib/updater.svelte";

  let { initial }: { initial: string } = $props();
  let id = $state("");
  let status = $state.raw<ServerStatus | null>(null);
  let settings = $state<ServerSettings | null>(null);
  let plan = $state<ServerPlan | null>(null);
  let world = $state(false);
  const sections = ["Settings", "Gameplay", "Server mods"] as const;
  let tab = $state<"Settings" | "Gameplay" | "Server mods" | "Console">("Settings");
  let error = $state("");
  let query = $state("");
  let confirmRun = $state("");
  let expanded = $state(true);
  let forcing = $state(false);
  let setup = $state<HTMLFormElement>();
  const inConsole = $derived(tab === "Console");
  const phase = $derived(status?.phase);
  const phaseText = $derived(
    phase === "preparing" ? status?.stage || "Preparing server…" :
    phase === "ready" ? "Online" :
    phase === "stopping" ? (status?.error ? "Crashed" : "Stopping…") :
    phase === "starting" ? "Starting Minecraft…" : "Stopped"
  );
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
      const current = await api.serverStatus(status);
      if (disposed || currentPoll !== pollSeq) return;
      if (current.run !== confirmRun || !current.can_force) confirmRun = "";
      status = current;
      if (live) {
        id = current.id;
        tab = "Console";
        timer = setTimeout(poll, 900);
      } else if (first) {
        if (current.id === initial && current.error) { id = initial; tab = "Console"; }
        else void load(initial);
      }
    } catch (e) {
      fail(e);
      if (!disposed && currentPoll === pollSeq) timer = setTimeout(() => poll(first), 2000);
    }
  }

  onMount(() => {
    void poll(true);
    function escape(e: KeyboardEvent) {
      if (e.key === "Escape" && confirmRun) {
        e.preventDefault();
        confirmRun = "";
      }
    }
    document.addEventListener("keydown", escape, true);
    return () => {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener("keydown", escape, true);
    };
  });

  async function launch() {
    if (!plan || !settings || !settings.eula || starting || updater.installing) return;
    const invalid = setup?.querySelector<HTMLInputElement>("input:invalid");
    if (invalid) {
      tab = invalid.closest("[data-gameplay]") ? "Gameplay" : "Settings";
      await tick();
      invalid.reportValidity();
      return;
    }
    starting = true;
    error = "";
    try {
      await api.serverStart(token, settings);
      status = null;
      tab = "Console";
      await poll();
    } catch (e) {
      fail(e);
    } finally {
      starting = false;
    }
  }

  async function send(line: string) {
    if (!status) return false;
    try {
      error = "";
      await api.serverInput(status.run, line);
      if (line.trim().replace(/^\/+/, "") === "stop") await poll();
      return true;
    } catch (e) {
      fail(e);
      return false;
    }
  }

  async function forceQuit() {
    const run = confirmRun;
    confirmRun = "";
    if (!run || run !== status?.run || !status.can_force || forcing) return;
    forcing = true;
    error = "";
    try {
      await api.serverForceQuit(run);
    } catch (e) { fail(e); }
    finally {
      await poll();
      forcing = false;
    }
  }

  function toggle(m: ServerPlan["mods"][number], checked: boolean) {
    if (!settings) return;
    if (checked === !m.reason) delete settings.overrides[m.name];
    else settings.overrides[m.name] = checked;
    error = "";
  }
</script>

<div class="scrim" role="presentation" onclick={close}></div>
<div class="dialog" class:console={inConsole} class:expanded={inConsole && expanded} role="dialog" aria-modal="true" aria-labelledby="server-title" use:trapFocus inert={!!confirmRun}>
  <header>
    <div class="identity">
      <h2 class="title-l" id="server-title">{inConsole ? instance?.name || "Server console" : "Launch server"}</h2>
      <p class="body-s muted">{#if instance}{LOADER_NAMES[instance.loader]} {instance.loader_version ?? ""} · Minecraft {instance.game_version}{/if}</p>
    </div>
    {#if inConsole && status}
      <span class="phase" class:online={phase === "ready"} class:busy={live && phase !== "ready"} role="status">{phaseText}</span>
      {#if phase === "ready"}
        <button class="btn tonal state address" title={"Copy address · Join on this PC at 127.0.0.1:" + status.port} onclick={() => navigator.clipboard.writeText(address).then(() => app.toast("Server address copied")).catch(fail)}>
          <span class="icon">content_copy</span>{status.lan ? "LAN" : "Local"} · {address}
        </button>
      {/if}
      <button class="icon-btn state" title={expanded ? "Compact view" : "Expand console"}
        aria-label={expanded ? "Compact view" : "Expand console"} onclick={() => expanded = !expanded}>
        <span class="icon">{expanded ? "close_fullscreen" : "open_in_full"}</span>
      </button>
    {:else if !inConsole}
      <select aria-label="Modpack" class="select pack" disabled={live || starting || !status} value={id} onchange={e => load(e.currentTarget.value)}>
        {#each app.instances.filter(i => i.loader !== "horizon") as i (i.id)}
          <option value={i.id}>{i.name}</option>
        {/each}
      </select>
    {/if}
    <button class="icon-btn state" aria-label="Close" onclick={close}><span class="icon">close</span></button>
  </header>
  {#if inConsole}
    {#if status}
      {#key status.run}
        <ServerConsole {status} {send} {fail} />
      {/key}
      {#if status.error}<p class="error" role="alert">{status.error}</p>{/if}
    {/if}
  {:else if settings}
    <div class="segmented" role="group" aria-label="Server setup">
      {#each sections as section}
        <button class="state" aria-pressed={tab === section} onclick={() => tab = section}>
          {section}{section === "Server mods" && plan ? " · " + count : ""}
        </button>
      {/each}
    </div>
    <form id="configure-server" bind:this={setup} novalidate onsubmit={e => {e.preventDefault(); void launch();}}>
      <div class="grid" hidden={tab !== "Settings"}>
        <label class="wide">Server message<input bind:value={settings.motd} maxlength="128" /></label>
        <label>Max players<input type="number" bind:value={settings.players} required min="1" max="250" /></label>
        <label class="wide">Connections<select class="select" bind:value={settings.network}>
          <option value={false}>This PC only</option><option value={true}>Allow network connections</option>
        </select></label>
        <label>Port<input type="number" bind:value={settings.port} required min="1" max="65535" /></label>
        <div class="checks">
          <label><input type="checkbox" bind:checked={settings.whitelist} />Only allow whitelisted players</label>
        </div>
        <h3 class="title-m">Performance</h3>
        <label>Memory (MB)<input type="number" bind:value={settings.memory} required min="1024" max="65536" /></label>
        <label>View distance<input type="number" bind:value={settings.distance} required min="2" max="32" /></label>
        <label>Simulation distance<input type="number" bind:value={settings.rules.simulation_distance} required min="3" max="32" /></label>
        <p class="body-s muted">Distances are in chunks. Lower simulation distance to keep fewer mobs and machines active.</p>
      </div>
      <div class="grid" data-gameplay hidden={tab !== "Gameplay"}>
        <label>Game mode<select class="select" bind:value={settings.mode}>
          <option value="survival">Survival</option><option value="creative">Creative</option>
          <option value="adventure">Adventure</option><option value="spectator">Spectator</option>
        </select></label>
        <label>Difficulty<select class="select" bind:value={settings.difficulty}>
          <option value="peaceful">Peaceful</option><option value="easy">Easy</option>
          <option value="normal">Normal</option><option value="hard">Hard</option>
        </select></label>
        <label>World seed<input bind:value={settings.seed} placeholder={world ? "Existing world" : "Random"} disabled={world} maxlength="128" /></label>
        <label>Spawn protection (blocks)<input type="number" bind:value={settings.rules.spawn_protection} required min="0" max="2147483647" /></label>
        <label>Idle timeout (minutes)<input type="number" bind:value={settings.rules.idle_timeout} required min="0" max="2147483647" /></label>
        <p class="body-s muted">Set either value to 0 to turn it off.</p>
        <h3 class="title-m">Server rules</h3>
        <div class="checks">
          <label><input type="checkbox" bind:checked={settings.pvp} />Player combat (PvP)</label>
          <label><input type="checkbox" bind:checked={settings.rules.allow_flight} />Allow flight</label>
          <label><input type="checkbox" bind:checked={settings.rules.command_blocks} />Enable command blocks</label>
          <label><input type="checkbox" bind:checked={settings.rules.force_gamemode} />Force game mode on join</label>
        </div>
        <p class="body-s muted">Allow flight stops Minecraft from kicking players who fly with mods or vehicles. It doesn’t grant flight.</p>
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
      {#if status?.can_force}
        <button class="btn danger text state" disabled={forcing} onclick={() => confirmRun = status?.run ?? ""}>Force quit</button>
      {/if}
      <button class="btn tonal state" disabled={forcing || phase === "stopping"} onclick={() => send("stop")}>
        <span class="icon filled">stop</span>{phase === "preparing" ? "Cancel setup" : phase === "stopping" ? "Stopping…" : "Stop server"}
      </button>
    {:else if inConsole && status}
      <button class="btn tonal state" onclick={() => load(id)}>Back to setup</button>
    {:else if !inConsole}
      {#if error}<button class="btn text state" onclick={() => load(id)}>Rescan</button>{/if}
      <button class="btn filled state" type="submit" form="configure-server" disabled={!plan || !settings?.eula || starting || updater.installing}>
        <span class="icon filled">play_arrow</span>Launch server
      </button>
    {/if}
  </footer>
</div>

{#if confirmRun}
  <div class="confirmation">
    <ConfirmDialog
      title="Force quit server?"
      body="Everyone will disconnect immediately. Minecraft may lose unsaved progress or corrupt the world. Use Stop server if it still responds."
      confirm="Force quit"
      danger
      onconfirm={forceQuit}
      oncancel={() => confirmRun = ""}
    />
  </div>
{/if}

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.36); z-index: 40; }
  .dialog {
    position: fixed; inset: 50% auto auto 50%; transform: translate(-50%, -50%);
    width: min(724px, 96%); max-height: 96%;
    overflow-y: auto; z-index: 41; padding: 22px 26px; color: var(--label);
    background: var(--card); box-shadow: var(--shadow-float); border-radius: 26px;
    display: flex; flex-direction: column; gap: 14px;
  }
  .confirmation { position: fixed; inset: 0; z-index: 42; }
  .dialog.console { width: min(1080px, 96%); height: min(820px, 94%); padding: 20px 24px; }
  .dialog.console.expanded {
    inset: 0; transform: none; width: 100%; height: 100%; max-height: none;
    border-radius: 0; box-shadow: none;
  }
  .dialog.console { container-type: inline-size; }
  .console footer { padding-top: 0; border: 0; }
  .dialog > :is(header, footer, .agreement, .summary, .segmented) { flex-shrink: 0; }
  .identity { flex: 1; min-width: 0; }
  .identity h2, .identity p { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .address { height: 34px; font-size: 13px; padding: 0 14px; font-variant-numeric: tabular-nums; }
  .phase { display: flex; gap: 8px; align-items: center; font-size: 13px; font-weight: 600; max-width: 45%; overflow-wrap: anywhere; margin-right: 8px; }
  .phase::before { content: ""; width: 8px; height: 8px; flex: none; border-radius: 50%; background: var(--label-2); }
  .phase.online::before { background: var(--success); }
  .phase.busy::before { background: #e89728; }
  #configure-server { min-height: 0; overflow-y: auto; margin: -4px; padding: 4px; }
  .grid h3, .grid p, .checks { grid-column: 1 / -1; }
  .grid h3 { padding-top: 14px; border-top: 1px solid var(--separator); }
  .grid p { font-weight: 400; }
  .dialog .muted { color: color-mix(in srgb, var(--label-2) 85%, var(--label)); }
  .dialog .danger, .error { color: light-dark(#ae251e, #ff8f88); }
  header, footer, .line, .checks, .agreement, .files label, .checks label, .agreement label {
    display: flex; align-items: center; gap: 9px;
  }
  header, .line { justify-content: space-between; }
  header p { margin-top: 3px; }
  footer { border-top: 1px solid var(--separator); padding-top: 12px; }
  footer button:first-child { margin-right: auto; }
  .segmented button { flex: 1; justify-content: center; }
  .select { max-width: none; width: 100%; font-weight: 500; }
  .pack { width: 44%; height: 40px; font-weight: 600; }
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
  .checks { display: grid; grid-template-columns: repeat(2, minmax(0,1fr)); gap: 12px; }
  .checks label { cursor: pointer; }
  .agreement { gap: 4px; }
  .link { padding: 0; font: inherit; color: inherit; border: 0; background: none; text-decoration: underline; cursor: pointer; }
  .files { overflow-y: auto; height: min(312px, 36vh); margin-top: 8px; }
  .files label { padding: 9px 6px; border-bottom: 1px solid var(--separator); cursor: pointer; }
  .files label:hover { background: var(--fill); }
  .files span { flex: 1; overflow-wrap: anywhere; }
  small { font-size: 12px; }
  .summary p + p { margin-top: 3px; }
  .error { margin: 0; flex: none; max-height: 12vh; overflow: auto; font-size: 14px; font-weight: 550; overflow-wrap: anywhere; user-select: text; }
  @media (max-width: 760px) {
    .grid:not([hidden]) { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    footer, header { flex-wrap: wrap; }
    .identity { min-width: 160px; }
  }
  @media (max-height: 700px) {
    .dialog { padding: 16px 22px; gap: 9px; }
    .grid:not([hidden]) { row-gap: 7px; }
  }
</style>
