<!-- Bring instances over from Prism, MultiMC, CurseForge and the official launcher. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText, LOADER_NAMES, type Foreign } from "../lib/api";
  import { open as openDialog } from "@tauri-apps/plugin-dialog";
  import { finishPackImport, importPackFile } from "../lib/install.svelte";
  import { trapFocus } from "../lib/focus";
  import type { PackImport } from "../lib/api";

  const SOURCE_NAMES = { prism: "Prism Launcher", multimc: "MultiMC", curseforge: "CurseForge", official: "Minecraft Launcher" } as const;

  let found = $state<Foreign[] | null>(null);
  let picked = $state<Set<string>>(new Set());
  let busy = $state(false);
  let linked = $state(false);
  let code = $state("");

  async function join() {
    try {
      const job = await api.syncJoin(code.trim());
      app.dialog = null;
      app.watchJob(job, (j) => {
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") app.jobFailed(j.state.message);
        else if (j.state.kind === "done") void finishPackImport(j.state.result as PackImport, "The pack");
      });
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  /** Already here: listed, but not ticked, so importing doesn't quietly make a second copy. */
  const have = (f: Foreign) =>
    app.instances.some(
      (i) => i.game_version === f.game_version && i.loader === f.loader && (i.linked_dir === f.game_dir || i.name === f.name || i.pack?.name === f.name),
    );

  const key = (f: Foreign) => `${f.source}:${f.game_dir}:${f.name}`;

  $effect(() => {
    api.importScan().then((f) => {
      found = f;
      picked = new Set(f.filter((x) => x.source !== "official" && !have(x)).map(key));
    }).catch((e) => app.toast(errorText(e)));
  });

  async function chooseFolder() {
    const path = await openDialog({ title: "Choose a launcher's instances folder", directory: true, multiple: false });
    if (typeof path !== "string") return;
    const more = await api.importScanFolder(path);
    if (more.length === 0) {
      app.toast("No instances found in that folder");
      return;
    }
    const known = new Set((found ?? []).map(key));
    found = [...(found ?? []), ...more.filter((m) => !known.has(key(m)))];
    picked = new Set([...picked, ...more.map(key)]);
  }

  function toggle(f: Foreign) {
    const k = key(f);
    const next = new Set(picked);
    if (next.has(k)) next.delete(k);
    else next.add(k);
    picked = next;
  }

  async function run() {
    const items = (found ?? []).filter((f) => picked.has(key(f)));
    busy = true;
    try {
      const job = await api.importRun(items, linked);
      app.dialog = null;
      app.watchJob(job, (j) => {
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") {
          app.jobFailed(j.state.message);
          return;
        }
        if (j.state.kind !== "done") return;
        const r = j.state.result as { imported: string[]; failed: string[] };
        void app.refreshInstances();
        app.toast(r.failed.length ? `Imported ${r.imported.length}. Couldn't import: ${r.failed.join("; ")}` : `Imported ${r.imported.length} instance${r.imported.length === 1 ? "" : "s"}`);
      });
    } catch (e) {
      app.toast(errorText(e));
      busy = false;
    }
  }
</script>

<div class="scrim" role="presentation" onclick={() => !busy && (app.dialog = null)}></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="import-title" use:trapFocus>
  <header>
    <h2 class="title-l" id="import-title">Import</h2>
    <button class="icon-btn state" aria-label="Close" disabled={busy} onclick={() => (app.dialog = null)}><span class="icon">close</span></button>
  </header>

  <div class="sources">
    <button class="source state" onclick={() => importPackFile().catch((e) => app.toast(errorText(e)))}>
      <span class="icon">folder_zip</span>
      <span class="info">
        <span class="title-m">Modpack file</span>
        <span class="body-s muted">CurseForge .zip, .mrpack or .elysium</span>
      </span>
    </button>
    <button class="source state" onclick={() => chooseFolder().catch((e) => app.toast(errorText(e)))}>
      <span class="icon">folder_open</span>
      <span class="info">
        <span class="title-m">Launcher folder</span>
        <span class="body-s muted">Where Prism, MultiMC or CurseForge keeps instances</span>
      </span>
    </button>
  </div>

  <form class="join" onsubmit={(e) => { e.preventDefault(); void join(); }}>
    <input class="code" bind:value={code} aria-label="Share or Co-op code" placeholder="Paste a friend's share or Co-op code" spellcheck="false" autocomplete="off" />
    <button class="btn tonal state" type="submit" disabled={!code.trim().startsWith("elysium-")}>Join</button>
  </form>

  <h3 class="title-m">On this PC</h3>
  {#if found === null}
    <p class="body-m muted">Looking for other launchers…</p>
  {:else if found.length === 0}
    <p class="body-m muted">No other launchers found in the usual places. If you keep instances elsewhere, choose the launcher folder.</p>
  {:else}
    <ul class="group list">
      {#each found as f (key(f))}
        <li>
          <label>
            <input class="switch" type="checkbox" checked={picked.has(key(f))} onchange={() => toggle(f)} />
            <span class="info">
              <span class="title-m">{f.name}</span>
              <span class="body-s muted">{SOURCE_NAMES[f.source]}, Minecraft {f.game_version}{f.loader !== "vanilla" ? ` with ${LOADER_NAMES[f.loader]}` : ""}{have(f) ? ". Already in Elysium" : ""}</span>
            </span>
          </label>
        </li>
      {/each}
    </ul>
    <label class="group share">
      <span class="info">
        <span class="title-m">Share files instead of copying</span>
        <span class="body-s muted">
          {linked
            ? "Both launchers use the same folder, so changes show up in both. Don't play it in both at once."
            : "Off: worlds, mods and settings are copied, and the originals stay where they are."}
        </span>
      </span>
      <input class="switch" type="checkbox" bind:checked={linked} />
    </label>
  {/if}

  {#if found?.length}
    <div class="buttons">
      <button class="btn text state" disabled={busy} onclick={() => (app.dialog = null)}>Cancel</button>
      <button class="btn filled state" disabled={busy || picked.size === 0} onclick={run}>Import{picked.size ? ` ${picked.size}` : ""}</button>
    </div>
  {/if}
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 40; animation: fade 200ms linear; }
  @keyframes fade { from { opacity: 0; } }
  @keyframes rise { from { opacity: 0; transform: translate(-50%, calc(-50% + 24px)) scale(0.98); } }
  .dialog {
    position: fixed; z-index: 41; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: min(600px, calc(100vw - 48px)); max-height: calc(100vh - 48px); overflow-y: auto;
    padding: 28px; border-radius: 28px; background: var(--card); box-shadow: var(--shadow-float);
    display: flex; flex-direction: column; gap: 14px;
    animation: rise 560ms var(--spring);
  }
  header { display: flex; align-items: center; justify-content: space-between; }
  header .icon-btn { margin: -4px -8px -4px 0; }
  h3 { margin-top: 6px; }
  .sources { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
  .source {
    appearance: none; border: 0; padding: 16px; border-radius: 18px; background: var(--bg); color: inherit; font: inherit; text-align: left;
    display: flex; align-items: flex-start; gap: 12px; cursor: pointer;
  }
  .source:hover { background: var(--fill); }
  .source > .icon { color: var(--label-2); }
  .source .info { gap: 2px; }
  .list { list-style: none; margin: 0; padding: 4px 16px; background: var(--bg); max-height: 360px; overflow-y: auto; }
  li { border-top: 1px solid var(--separator); }
  li:first-child { border-top: 0; }
  label { display: flex; align-items: center; gap: 14px; padding: 12px 0; cursor: pointer; }
  .info { display: flex; flex-direction: column; min-width: 0; }
  .share { justify-content: space-between; padding: 12px 16px; background: var(--bg); }
  .join { display: flex; gap: 8px; }
  .code { flex: 1; min-width: 0; height: 40px; padding: 0 14px; border-radius: 12px; border: 0; background: var(--bg); color: var(--label); font: inherit; }
  .code:focus { outline: 2px solid var(--accent); outline-offset: -1px; }
  .buttons { display: flex; justify-content: flex-end; gap: 8px; }
</style>
