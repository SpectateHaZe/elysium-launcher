<!-- Files a CurseForge author only allows from their website. The player downloads each
     in the browser; the launcher watches the Downloads folder (or a chosen folder) and moves them in place. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText } from "../lib/api";
  import { installedVersion } from "../lib/install.svelte";
  import { trapFocus } from "../lib/focus";
  import { open as openDialog } from "@tauri-apps/plugin-dialog";

  const m = $derived(app.manual!);
  let foundFiles = $state<Set<string>>(new Set());
  let folder = $state<string | null>(null);
  let customDir = $state<string | null>(null);
  let openingAll = $state(false);
  let openedCount = $state(0);
  let openedTotal = $state(0);

  const remainingItems = $derived(m.items.filter((i) => !foundFiles.has(i.entry.file)));
  const remaining = $derived(remainingItems.length);

  function applyResult(found: string[], dir: string | null) {
    folder = dir;
    const prevSize = foundFiles.size;
    const next = new Set(foundFiles);
    for (const f of found) next.add(f);
    if (next.size !== prevSize) {
      foundFiles = next;
      installedVersion.bump();
      app.overviewEpoch++;
      void app.refreshInstances();
    }
  }

  $effect(() => {
    const current = m;
    const extra = customDir;
    let live = true;
    let timer: ReturnType<typeof setInterval> | null = null;
    const tick = async () => {
      try {
        const r = await api.manualCheck(current.instanceId, current.items, extra);
        if (!live) return;
        applyResult(r.found_files, r.downloads_dir);
        if (current.items.every((i) => r.found_files.includes(i.entry.file)) && timer) {
          clearInterval(timer);
          timer = null;
        }
      } catch (e) {
        if (live) app.toast(errorText(e));
      }
    };
    void tick();
    timer = setInterval(tick, 1500);
    return () => {
      live = false;
      if (timer) clearInterval(timer);
    };
  });

  async function openAll() {
    if (openingAll || remainingItems.length === 0) return;
    const todo = [...remainingItems];
    openingAll = true;
    openedCount = 0;
    openedTotal = todo.length;
    try {
      for (let idx = 0; idx < todo.length; idx++) {
        const item = todo[idx];
        if (!item) continue;
        await api.openUrl(item.page_url);
        openedCount = idx + 1;
        if (idx + 1 < todo.length) {
          await new Promise((r) => setTimeout(r, 350));
        }
      }
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      openingAll = false;
    }
  }

  async function chooseFolder() {
    const picked = await openDialog({
      title: "Choose your browser's Downloads folder",
      directory: true,
      multiple: false,
    });
    if (typeof picked !== "string") return;
    customDir = picked;
  }

  async function pickFiles() {
    const picked = await openDialog({
      title: "Select downloaded mod files",
      multiple: true,
      filters: [{ name: "Minecraft content", extensions: ["jar", "zip"] }],
    });
    if (!picked) return;
    const paths = Array.isArray(picked) ? picked : [picked];
    if (!paths.length) return;
    try {
      const r = await api.manualImportFiles(m.instanceId, m.items, paths);
      const before = foundFiles.size;
      applyResult(r.found_files, r.downloads_dir);
      const added = Math.max(0, foundFiles.size - before);
      if (added === 0) {
        app.toast("None of the selected files matched the missing mods");
      } else {
        app.toast(`Matched ${added} file${added === 1 ? "" : "s"}`);
      }
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function dismissList() {
    try {
      await api.manualClear(m.instanceId);
      app.manual = null;
      await app.refreshInstances();
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  function closeDialog() {
    app.manual = null;
    void app.refreshInstances();
  }
</script>

<div class="scrim" role="presentation"></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="manual-title" use:trapFocus>
  <h2 class="title-l" id="manual-title">
    {remaining === 0 ? "All files are in place" : `Download ${remaining} file${remaining === 1 ? "" : "s"} from CurseForge`}
  </h2>
  <p class="body-m muted">
    {#if remaining === 0}
      Everything this instance needs is installed.
    {:else}
      These authors turned off third-party downloads on CurseForge, and no matching build was found on Modrinth or on this PC. Open them in your browser — Elysium picks them up from {folder ?? "your Downloads folder"} automatically.
    {/if}
  </p>

  {#if remaining > 0}
    <div class="toolbar">
      <button class="btn filled state" disabled={openingAll} onclick={openAll}>
        <span class="icon">open_in_new</span>
        {openingAll ? `Opening ${openedCount}/${openedTotal}…` : remaining === 1 ? "Open download page" : `Open all (${remaining})`}
      </button>
      <button class="btn tonal state" onclick={pickFiles}>
        <span class="icon">upload_file</span>Add files
      </button>
      <button class="btn text state" onclick={chooseFolder}>
        <span class="icon">folder_open</span>Watch folder
      </button>
    </div>
  {/if}

  <ul class="group">
    {#each m.items as item (item.entry.file)}
      {@const done = foundFiles.has(item.entry.file)}
      <li>
        <span class="icon status" class:done>{done ? "check_circle" : "download"}</span>
        <div class="info">
          <span class="title-m">{item.title}</span>
          <span class="body-s muted">{item.file_name}</span>
        </div>
        {#if !done}
          <button class="btn tonal state" onclick={() => api.openUrl(item.page_url).catch((e) => app.toast(errorText(e)))}>Open page</button>
        {/if}
      </li>
    {/each}
  </ul>

  <div class="buttons">
    {#if remaining > 0}
      <button class="btn text state dismiss" title="Stop reminding about these files" onclick={dismissList}>Dismiss list</button>
    {/if}
    <button class="btn {remaining === 0 ? 'filled' : 'tonal'} state" onclick={closeDialog}>
      {remaining === 0 ? "Done" : "Finish later"}
    </button>
  </div>
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 40; }
  .dialog {
    position: fixed; z-index: 41; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: min(600px, calc(100vw - 48px)); max-height: calc(100vh - 48px); overflow-y: auto;
    padding: 28px; border-radius: 28px; background: var(--card); box-shadow: var(--shadow-float);
    display: flex; flex-direction: column; gap: 14px;
  }
  .toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  ul { list-style: none; margin: 0; padding: 4px 16px; background: var(--bg); max-height: 360px; overflow-y: auto; }
  li { display: flex; align-items: center; gap: 12px; padding: 12px 0; border-top: 1px solid var(--separator); }
  li:first-child { border-top: 0; }
  .status { color: var(--label-3); flex-shrink: 0; }
  .status.done { color: #34c759; }
  .info { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .info span { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .buttons { display: flex; align-items: center; justify-content: flex-end; gap: 8px; }
  .dismiss { margin-right: auto; color: var(--label-3); }
</style>
