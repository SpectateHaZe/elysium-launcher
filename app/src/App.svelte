<script lang="ts">
  import { app } from "./lib/store.svelte";
  import { applyAppearance } from "./lib/theme";
  import { theme } from "./lib/dark.svelte";
  import { api, errorText, iconSrc } from "./lib/api";
  import { ambientGlow } from "./lib/blur";
  import { importPackFile, installedVersion, removeNow } from "./lib/install.svelte";
  import { convertFileSrc } from "@tauri-apps/api/core";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import Rail from "./components/Rail.svelte";
  import Home from "./components/Home.svelte";
  import Logs from "./components/Logs.svelte";
  import Accounts from "./components/Accounts.svelte";
  import Settings from "./components/Settings.svelte";
  import GameSettings from "./components/GameSettings.svelte";
  import InstanceSheet from "./components/InstanceSheet.svelte";
  import NewInstanceDialog from "./components/NewInstanceDialog.svelte";
  import ConfirmDialog from "./components/ConfirmDialog.svelte";
  import DuplicateDialog from "./components/DuplicateDialog.svelte";
  import CommandPalette from "./components/CommandPalette.svelte";
  import Snackbar from "./components/Snackbar.svelte";
  import Discover from "./components/Discover.svelte";
  import Content from "./components/Content.svelte";
  import JobsTray from "./components/JobsTray.svelte";
  import ManualDownloads from "./components/ManualDownloads.svelte";
  import MsaDialog from "./components/MsaDialog.svelte";
  import UpdateBanner from "./components/UpdateBanner.svelte";
  import Onboarding from "./components/Onboarding.svelte";
  import ImportDialog from "./components/ImportDialog.svelte";
  import ServerDialog from "./components/ServerDialog.svelte";
  import CoopDialog from "./components/CoopDialog.svelte";
  import { updater } from "./lib/updater.svelte";
  import ContextMenu from "./components/ContextMenu.svelte";
  import ThemeEditor from "./components/ThemeEditor.svelte";
  import { fade } from "svelte/transition";
  import { quintOut } from "svelte/easing";

  // Pages rise into place while the previous one fades away underneath.
  function enter(_node: Element, { delay = 60 } = {}) {
    return {
      delay,
      duration: 420,
      easing: quintOut,
      css: (t: number, u: number) => `opacity: ${t}; transform: translateY(${u * 12}px) scale(${0.992 + t * 0.008});`,
    };
  }

  const routeKey = $derived("id" in app.route ? `${app.route.name}:${app.route.id}` : app.route.name);
  import type { MenuItem } from "./lib/store.svelte";

  type Editable = HTMLInputElement | HTMLTextAreaElement;

  function editable(t: EventTarget | null): Editable | null {
    if (t instanceof HTMLTextAreaElement) return t;
    if (t instanceof HTMLInputElement && ["text", "search", "url", "email", "number", "password", ""].includes(t.type)) return t;
    return null;
  }

  // Mouse back and forward buttons (and Alt+Left/Right) move through pages.
  function onmouseup(e: MouseEvent) {
    // Keybind buttons take side buttons as bindings.
    if ((e.button === 3 || e.button === 4) && !(e.target as Element | null)?.closest?.("[data-keep-mouse]")) {
      e.preventDefault();
      if (e.button === 3) app.back();
      else app.forward();
    }
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      app.paletteOpen = !app.paletteOpen;
      return;
    }
    if (e.key === "Escape" && !e.defaultPrevented) {
      if (app.menu) {
        e.preventDefault();
        app.menu = null;
        return;
      }
      if (app.paletteOpen) {
        e.preventDefault();
        app.paletteOpen = false;
        return;
      }
      if (app.themePreview) {
        e.preventDefault();
        app.themePreview = null;
        return;
      }
      if (app.dialog) {
        e.preventDefault();
        if (app.dialog === "msa") void api.msaCancel();
        dontAsk = false;
        app.dialog = null;
        return;
      }
      if (app.manual) {
        e.preventDefault();
        app.manual = null;
        return;
      }
      if (app.sheetOpen) {
        e.preventDefault();
        app.sheetOpen = false;
        return;
      }
    }
    if (!e.altKey || (e.key !== "ArrowLeft" && e.key !== "ArrowRight")) return;
    e.preventDefault();
    if (e.key === "ArrowLeft") app.back();
    else app.forward();
  }

  function oncontextmenu(e: MouseEvent) {
    if (e.defaultPrevented) return;
    e.preventDefault();
    const field = editable(e.target);
    const items: MenuItem[] = [];
    if (field) {
      const isNum = field instanceof HTMLInputElement && field.type === "number";
      const [start, end] = isNum ? [0, field.value.length] : [field.selectionStart ?? 0, field.selectionEnd ?? 0];
      const selected = isNum ? field.value : field.value.slice(start, end);
      const writable = !field.readOnly && !field.disabled;
      const put = (text: string) => {
        field.focus();
        if (isNum) {
          field.value = text;
        } else {
          field.setRangeText(text, field.selectionStart ?? start, field.selectionEnd ?? end, "end");
        }
        field.dispatchEvent(new Event("input", { bubbles: true }));
      };
      items.push(
        { label: "Cut", icon: "content_cut", disabled: !selected || !writable || field.type === "password", run: () => void navigator.clipboard.writeText(selected).then(() => put("")).catch(() => {}) },
        { label: "Copy", icon: "content_copy", disabled: !selected || field.type === "password", run: () => void navigator.clipboard.writeText(selected).catch(() => {}) },
        {
          label: "Paste",
          icon: "content_paste",
          disabled: !writable,
          run: () => void navigator.clipboard.readText().then(put).catch(() => app.toast("Couldn't read the clipboard. Press Ctrl+V instead.")),
        },
        "separator",
        { label: "Select all", icon: "select_all", run: () => { field.focus(); field.select(); } },
      );
    } else {
      const text = window.getSelection()?.toString() ?? "";
      if (text) items.push({ label: "Copy", icon: "content_copy", run: () => void navigator.clipboard.writeText(text).catch(() => {}) });
    }
    if (items.length) app.menu = { x: e.clientX, y: e.clientY, items };
  }

  void app.init();
  // Look for a new release shortly after start, without slowing the first paint.
  setTimeout(() => void updater.check(), 4000);

  if (navigator.userAgent.includes("Mac")) document.documentElement.dataset.platform = "macos";

  // Drag-and-drop: drop .mrpack/.zip to import modpacks, or drop .jar files into open Content view.
  let draggingFiles = $state(false);
  $effect(() => {
    let unlisten: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent(async (ev) => {
        if (ev.payload.type === "enter" || ev.payload.type === "over") {
          draggingFiles = true;
        } else if (ev.payload.type === "leave") {
          draggingFiles = false;
        } else if (ev.payload.type === "drop") {
          draggingFiles = false;
          const paths = ev.payload.paths;
          if (!paths.length) return;
          const mrpack = paths.find((p) => /\.(elysium|mrpack)$/i.test(p));
          if (mrpack) {
            void importPackFile(mrpack).catch((e) => app.toast(errorText(e)));
            return;
          }
          const jars = paths.filter((p) => p.toLowerCase().endsWith(".jar"));
          if (jars.length) {
            const targetId = app.route.name === "content" ? app.route.id : app.route.name === "discover" && app.targetId ? app.targetId : app.selected?.loader !== "horizon" ? app.selected?.id : null;
            if (!targetId) {
              app.toast("Select an instance before dropping mod files");
              return;
            }
            try {
              const added = await api.installLocalContent(targetId, "mod", jars);
              installedVersion.bump();
              app.overviewEpoch++;
              app.toast(`Added ${added.length} mod${added.length === 1 ? "" : "s"}`);
            } catch (e) {
              app.toast(errorText(e));
            }
            return;
          }
          const zip = paths.find((p) => p.toLowerCase().endsWith(".zip"));
          if (zip) {
            void importPackFile(zip).catch((e) => app.toast(errorText(e)));
          }
        }
      })
      .then((fn) => (unlisten = fn))
      .catch(() => {});
    return () => unlisten?.();
  });

  $effect(() => {
    document.documentElement.dataset.themePreview = String(!!app.themePreview);
  });

  $effect(() => {
    if (!app.settings) return;
    applyAppearance(app.themePreview?.appearance ?? app.settings.appearance, theme.dark);
    const root = document.documentElement;
    if (!root.classList.contains("theme-ready")) requestAnimationFrame(() => root.classList.add("theme-ready"));
  });

  // Discord: what you're doing in Elysium while no game runs.
  const presence = $derived.by((): [string | null, string | null] => {
    if (!app.settings?.discord_presence) return [null, null];
    const r = app.route;
    const name = (id: string) => app.instances.find((i) => i.id === id)?.name ?? null;
    switch (r.name) {
      case "home": return ["Browsing the library", `${app.instances.length} instance${app.instances.length === 1 ? "" : "s"}`];
      case "content": return ["Managing mods", name(r.id)];
      case "logs": return ["Reading a game log", name(r.id)];
      case "discover": return ["Discovering mods and modpacks", null];
      case "accounts": return ["Checking accounts", null];
      case "game": return ["Setting up keybinds", null];
      case "settings": return ["Changing settings", null];
    }
  });
  $effect(() => {
    const [details, line] = presence;
    void api.setPresence(details, line).catch(() => {});
  });

  // The custom theme's own background picture, if it has one.
  const look = $derived(app.themePreview?.appearance ?? app.settings?.appearance);
  const wallpaper = $derived(look?.palette === "custom" && look.background_image ? convertFileSrc(look.background_image) : null);
  // Otherwise the selected pack's own picture, pre-blurred once on a tiny 48×48 canvas (no GPU blur pass).
  const ambientSrc = $derived(!wallpaper && app.selected && !look?.reduce_transparency ? iconSrc(app.selected) : null);
  let ambient = $state<string | null>(null);
  $effect(() => {
    const src = ambientSrc;
    if (!src) {
      ambient = null;
      return;
    }
    let live = true;
    void ambientGlow(src).then((url) => {
      if (live) ambient = url;
    });
    return () => {
      live = false;
    };
  });

  let dontAsk = $state(false);
  const deleting = $derived(
    app.dialog && typeof app.dialog === "object" && "delete" in app.dialog
      ? app.instances.find((i) => i.id === (app.dialog as { delete: string }).delete)
      : undefined,
  );
  const duplicating = $derived(
    app.dialog && typeof app.dialog === "object" && "duplicate" in app.dialog
      ? app.instances.find((i) => i.id === (app.dialog as { duplicate: string }).duplicate)
      : undefined,
  );
  const removing = $derived(app.dialog && typeof app.dialog === "object" && "removeContent" in app.dialog ? app.dialog.removeContent : null);
  const coopInst = $derived(
    app.dialog === "coop"
      ? (app.selected ?? null)
      : app.dialog && typeof app.dialog === "object" && "coop" in app.dialog
        ? (app.instances.find((i) => i.id === (app.dialog as { coop: string }).coop) ?? null)
        : undefined,
  );
</script>

<svelte:window {oncontextmenu} {onmouseup} {onkeydown} />

{#if app.fatal}
  <main class="fatal">
    <h1 class="headline">Elysium couldn't start</h1>
    <p class="body-l muted">{app.fatal}</p>
  </main>
{:else if app.ready}
  {#if wallpaper}
    <div class="wallpaper" aria-hidden="true" transition:fade={{ duration: 400 }}>
      <img src={wallpaper} alt="" style:filter="blur({look?.background_blur ?? 0}px)" onerror={(e) => ((e.currentTarget as HTMLElement).hidden = true)} />
    </div>
  {/if}
  <div class="ambient" aria-hidden="true">
    {#key ambient}
      {#if ambient}<img src={ambient} alt="" transition:fade={{ duration: 500 }} onerror={(e) => ((e.currentTarget as HTMLElement).hidden = true)} />{/if}
    {/key}
  </div>
  <div class="shell">
    <Rail />
    <main>
      {#key routeKey}
      <div class="page" in:enter out:fade={{ duration: 150 }}>
      {#if app.route.name === "home"}
        <Home />
      {:else if app.route.name === "logs"}
        <Logs id={app.route.id} />
      {:else if app.route.name === "content"}
        <Content id={app.route.id} />
      {:else if app.route.name === "discover"}
        <Discover />
      {:else if app.route.name === "accounts"}
        <Accounts />
      {:else if app.route.name === "game"}
        <GameSettings />
      {:else if app.route.name === "settings"}
        <Settings />
      {/if}
      </div>
      {/key}
    </main>
  </div>

  {#if draggingFiles}
    <div class="drop-overlay" aria-hidden="true">
      <div class="drop-card">
        <span class="icon">upload_file</span>
        <p class="title-l">Drop to install</p>
        <p class="body-m muted">Modpacks (.elysium, .mrpack, .zip) import as new instances; .jar files add to the active instance.</p>
      </div>
    </div>
  {/if}

  {#if app.sheetOpen && app.selected}
    <InstanceSheet inst={app.selected} />
  {/if}
  {#if app.settings && !app.settings.onboarded && app.accounts.accounts.length === 0}
    <Onboarding />
  {/if}
  {#if app.dialog === "new-instance"}
    <NewInstanceDialog />
  {:else if app.dialog === "import"}
    <ImportDialog />
  {:else if app.dialog && typeof app.dialog === "object" && "server" in app.dialog}
    <ServerDialog initial={app.dialog.server} />
  {:else if coopInst !== undefined}
    <CoopDialog inst={coopInst} />
  {:else if app.dialog === "msa"}
    <MsaDialog />
  {:else if app.dialog === "quit"}
    <ConfirmDialog
      title={app.jobs.some((j) => j.state.kind === "running") ? "Quit while something is installing?" : "Quit while Minecraft is running?"}
      body={app.jobs.some((j) => j.state.kind === "running") ? "The install stops and you'll have to start it again. Files that finished downloading are kept." : "The game keeps running, but this session's playtime won't be counted and any download in progress stops."}
      confirm="Quit launcher"
      onconfirm={() => api.quit()}
      oncancel={() => (app.dialog = null)}
    />
  {:else if removing}
    <ConfirmDialog
      title={removing.items.length === 1 ? `Remove ${removing.items[0]!.title}?` : `Remove ${removing.items.length} mods?`}
      body="{removing.dependents.slice(0, 5).join(", ")}{removing.dependents.length > 5 ? ` and ${removing.dependents.length - 5} more` : ""} can't run without {removing.items.length === 1 ? "it" : "them"}, so the game won't start until you remove {removing.dependents.length === 1 ? "that" : "those"} too."
      confirm="Remove anyway"
      danger
      onconfirm={() => { const r = removing!; app.dialog = null; void removeNow(r.instanceId, r.items); }}
      oncancel={() => (app.dialog = null)}
    />
  {:else if duplicating}
    <DuplicateDialog inst={duplicating} onclose={() => (app.dialog = null)} />
  {:else if deleting}
    <ConfirmDialog
      title="Delete {deleting.name}?"
      body={deleting.linked_launcher
        ? `This also deletes it from ${deleting.linked_launcher}, including its worlds, mods and settings. You can't undo this.`
        : deleting.linked_dir
          ? "This removes the instance from Elysium. Its worlds, mods and settings stay in the other launcher's folder."
          : "This deletes the instance folder, including its worlds, screenshots and settings. You can't undo this."}
      confirm={deleting.linked_launcher ? "Delete everywhere" : "Delete"}
      danger
      checkbox="Don't ask again"
      bind:checked={dontAsk}
      onconfirm={() => {
        const id = deleting.id;
        app.dialog = null;
        if (dontAsk && app.settings) void app.saveSettings({ ...app.settings, confirm_delete: false });
        dontAsk = false;
        void app.deleteInstance(id);
      }}
      oncancel={() => {
        dontAsk = false;
        app.dialog = null;
      }}
    />
  {/if}
  {#if app.manual}
    <ManualDownloads />
  {/if}
  {#if app.paletteOpen}
    <CommandPalette />
  {/if}
  <JobsTray />
  <UpdateBanner />
  <Snackbar />
  <ContextMenu />
  {#if app.themePreview}
    <ThemeEditor />
  {/if}
{/if}

<style>
  .shell { position: relative; z-index: 1; display: flex; height: 100%; }
  .wallpaper { position: fixed; inset: 0; overflow: hidden; pointer-events: none; }
  /* Scaled up so a blurred edge never shows the window behind it. */
  .wallpaper img { position: absolute; inset: -6%; width: 112%; height: 112%; object-fit: cover; }
  /* The theme's gradient washes over the picture so text stays readable. */
  .wallpaper::before { content: ""; position: absolute; inset: 0; background-image: var(--backdrop); opacity: 0.35; }
  .wallpaper::after { content: ""; position: absolute; inset: 0; background: color-mix(in srgb, var(--bg) 40%, transparent); }
  .ambient { position: fixed; inset: 0; overflow: hidden; pointer-events: none; }
  .ambient img {
    position: absolute;
    inset: -10%;
    width: 120%;
    height: 120%;
    object-fit: cover;
    opacity: 0.17;
    /* Pre-blurred on a 48×48 canvas so the GPU never runs a 96px fullscreen blur. */
  }
  :global([data-theme="light"]) .ambient img { opacity: 0.1; }
  main { position: relative; flex: 1; min-width: 0; height: 100%; }
  .page { position: absolute; inset: 0; }
  .fatal { padding: 64px; max-width: 640px; }
  .drop-overlay {
    position: fixed;
    inset: 0;
    z-index: 80;
    background: rgb(0 0 0 / 0.48);
    display: grid;
    place-items: center;
    pointer-events: none;
  }
  .drop-card {
    padding: 32px 40px;
    border-radius: 28px;
    background: var(--card);
    border: 2px dashed var(--accent);
    box-shadow: var(--shadow-float);
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    max-width: 420px;
  }
  .drop-card .icon { font-size: 40px; color: var(--accent); }
</style>
