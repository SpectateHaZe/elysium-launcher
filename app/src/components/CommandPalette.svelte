<!-- Instant keyboard command palette (Ctrl+K): launch instances, jump to pages, run actions. -->
<script lang="ts">
  import { app, isActive } from "../lib/store.svelte";
  import { api, errorText, LOADER_NAMES } from "../lib/api";
  import { trapFocus } from "../lib/focus";
  import { theme } from "../lib/dark.svelte";

  interface Command {
    id: string;
    label: string;
    detail?: string;
    icon: string;
    keywords?: string;
    run: () => void;
  }

  let query = $state("");
  let active = $state(0);

  const commands = $derived.by((): Command[] => {
    const out: Command[] = [];
    for (const inst of app.instances) {
      const running = isActive(app.sessions[inst.id]);
      const ver = inst.loader === "horizon" ? "Horizon" : `${inst.game_version}${inst.loader !== "vanilla" ? ` · ${LOADER_NAMES[inst.loader]}` : ""}`;
      out.push({
        id: `play:${inst.id}`,
        label: running ? `Stop ${inst.name}` : `Play ${inst.name}`,
        detail: ver,
        icon: running ? "stop" : "play_arrow",
        keywords: `${inst.name} ${inst.game_version} ${LOADER_NAMES[inst.loader]} launch run`,
        run: () => {
          app.select(inst.id);
          void (running ? app.stop(inst.id) : app.play(inst.id));
        },
      });
      if (inst.loader !== "horizon") {
        if (!app.serverId || app.serverId === inst.id) {
          out.push({
            id: `server:${inst.id}`,
            label: app.serverId ? "Server console" : "Launch server",
            detail: inst.name,
            icon: "dns",
            keywords: `host multiplayer dedicated ${inst.name}`,
            run: () => (app.dialog = { server: inst.id }),
          });
        }
        out.push({
          id: `mods:${inst.id}`,
          label: `Mods: ${inst.name}`,
          detail: ver,
          icon: "extension",
          keywords: `content resourcepacks shaders ${inst.name}`,
          run: () => {
            app.select(inst.id);
            app.route = { name: "content", id: inst.id };
          },
        });
      }
      out.push({
        id: `logs:${inst.id}`,
        label: `Game log: ${inst.name}`,
        detail: ver,
        icon: "terminal",
        keywords: `console output crash ${inst.name}`,
        run: () => {
          app.select(inst.id);
          app.route = { name: "logs", id: inst.id };
        },
      });
    }
    out.push(
      { id: "act:new", label: "New instance", detail: "Create a Minecraft instance", icon: "add", keywords: "create version fabric forge neoforge", run: () => (app.dialog = "new-instance") },
      { id: "act:coop", label: "Co-op building", detail: "Host or join a live modpack build", icon: "groups", keywords: "coop share code collaborate mods config", run: () => (app.dialog = "coop") },
      { id: "act:import", label: "Import instance or modpack", detail: "Prism, MultiMC, CurseForge, .elysium, .mrpack, share code", icon: "move_to_inbox", keywords: "join share code zip", run: () => (app.dialog = "import") },
      { id: "nav:home", label: "Go to Home", icon: "home", run: () => (app.route = { name: "home" }) },
      { id: "nav:discover", label: "Go to Discover", detail: "Browse Modrinth & CurseForge", icon: "explore", keywords: "mods modpacks shaders resourcepacks", run: () => (app.route = { name: "discover" }) },
      { id: "nav:accounts", label: "Go to Accounts", icon: "account_circle", keywords: "microsoft skin offline", run: () => (app.route = { name: "accounts" }) },
      { id: "nav:game", label: "Go to Game options", detail: "Global keybinds & video settings", icon: "sports_esports", keywords: "keybinds fov controls", run: () => (app.route = { name: "game" }) },
      { id: "nav:settings", label: "Go to Settings", icon: "settings", keywords: "memory java theme appearance", run: () => (app.route = { name: "settings" }) },
      {
        id: "act:theme",
        label: theme.dark ? "Switch to Light mode" : "Switch to Dark mode",
        icon: theme.dark ? "light_mode" : "dark_mode",
        keywords: "appearance color",
        run: () => {
          if (app.settings) void app.saveSettings({ ...app.settings, theme: theme.dark ? "light" : "dark" });
        },
      },
      {
        id: "act:log",
        label: "Show error log",
        icon: "description",
        run: () => app.showErrorLog(),
      },
      {
        id: "act:data",
        label: "Open Elysium data folder",
        icon: "folder_open",
        run: () => void api.openFolder("data").catch((e) => app.toast(errorText(e))),
      },
    );
    return out;
  });

  const filtered = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (!q) return commands.slice(0, 12);
    const terms = q.split(/\s+/);
    return commands
      .filter((c) => {
        const hay = `${c.label} ${c.detail ?? ""} ${c.keywords ?? ""}`.toLowerCase();
        return terms.every((t) => hay.includes(t));
      })
      .slice(0, 14);
  });

  $effect(() => {
    void query;
    active = 0;
  });

  function close() {
    app.paletteOpen = false;
  }

  function run(cmd: Command) {
    close();
    cmd.run();
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (filtered.length) active = (active + 1) % filtered.length;
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (filtered.length) active = (active - 1 + filtered.length) % filtered.length;
    } else if (e.key === "Enter") {
      const cmd = filtered[active];
      if (cmd) {
        e.preventDefault();
        run(cmd);
      }
    }
  }
</script>

<div class="scrim" role="presentation" onclick={close}></div>
<div class="palette" role="dialog" aria-modal="true" aria-label="Command palette" tabindex="-1" use:trapFocus {onkeydown}>
  <div class="input-row">
    <span class="icon">search</span>
    <!-- svelte-ignore a11y_autofocus -->
    <input bind:value={query} placeholder="Jump to an instance, mods, or action…" autofocus spellcheck="false" />
    <kbd>Esc</kbd>
  </div>
  <ul class="list" role="listbox">
    {#if filtered.length === 0}
      <li class="empty body-m muted">No commands match “{query.trim()}”.</li>
    {:else}
      {#each filtered as cmd, i (cmd.id)}
        <li>
          <button
            type="button"
            class="item"
            class:active={i === active}
            role="option"
            aria-selected={i === active}
            onmouseenter={() => (active = i)}
            onclick={() => run(cmd)}
          >
            <span class="icon">{cmd.icon}</span>
            <span class="label">{cmd.label}</span>
            {#if cmd.detail}<span class="detail body-s muted">{cmd.detail}</span>{/if}
          </button>
        </li>
      {/each}
    {/if}
  </ul>
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 75; }
  .palette {
    position: fixed;
    z-index: 76;
    left: 50%;
    top: 16vh;
    transform: translateX(-50%);
    width: min(580px, calc(100vw - 48px));
    border-radius: 20px;
    background: var(--card);
    box-shadow: var(--shadow-float), 0 0 0 1px var(--separator);
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .input-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 14px 18px;
    border-bottom: 1px solid var(--separator);
    color: var(--label-2);
  }
  .input-row input {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    color: var(--label);
    font: inherit;
    font-size: 16px;
    outline: none;
    user-select: text;
  }
  .input-row input::placeholder { color: var(--label-3); }
  kbd {
    font-family: var(--mono);
    font-size: 11px;
    font-weight: 600;
    padding: 3px 7px;
    border-radius: 6px;
    background: var(--fill);
    color: var(--label-2);
  }
  .list {
    list-style: none;
    margin: 0;
    padding: 6px;
    max-height: min(420px, 56vh);
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .item {
    appearance: none;
    border: 0;
    width: 100%;
    height: 42px;
    padding: 0 12px;
    border-radius: 10px;
    background: none;
    color: var(--label);
    font: inherit;
    font-size: 14px;
    font-weight: 550;
    display: flex;
    align-items: center;
    gap: 10px;
    text-align: left;
    cursor: pointer;
  }
  .item .icon { font-size: 20px; color: var(--label-2); }
  .item .label { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .item .detail { flex: none; max-width: 42%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .item.active { background: var(--accent); color: var(--on-accent); }
  .item.active .icon, .item.active .detail { color: inherit; opacity: 0.9; }
  .empty { padding: 18px 14px; }
</style>
