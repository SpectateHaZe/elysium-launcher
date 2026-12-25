<!-- Side sheet with everything about one instance. Changes save as you make them. -->
<script lang="ts">
  import { app, isActive } from "../lib/store.svelte";
  import { materialFor } from "../lib/theme";
  import { api, errorText, LOADER_NAMES, type Backup, type Instance, type Loader, type LoaderVersion, type Overrides } from "../lib/api";
  import { save as saveDialog } from "@tauri-apps/plugin-dialog";
  import { date } from "../lib/format";
  import { trapFocus } from "../lib/focus";
  import MaterialPicker from "./MaterialPicker.svelte";
  import InstanceArt from "./InstanceArt.svelte";
  import MemoryFields from "./MemoryFields.svelte";
  import JavaField from "./JavaField.svelte";
  import Row from "./Row.svelte";

  let { inst }: { inst: Instance } = $props();

  let backups = $state<Backup[]>([]);
  let showAllBackups = $state(false);
  let backingUp = $state(false);
  let restoring = $state<Backup | null>(null);

  // Sharing: friends join with a code and get this instance's mods and configs.
  let share = $state<{ code: string; opened: boolean; port: number } | null>(null);
  let sharing = $state(false);
  let shareError = $state<string | null>(null);
  const synced = $derived(inst.pack?.source === "sync");

  // Version / loader editor state.
  let editingVersion = $state(false);
  let editMc = $state("");
  let editLoader = $state<Loader>("vanilla");
  let editLoaderVersions = $state<LoaderVersion[] | null>(null);
  let editLoaderVer = $state<string | null>(null);
  let editLoaderErr = $state<string | null>(null);
  let savingVersion = $state(false);
  const editLoaders: Loader[] = ["vanilla", "fabric", "quilt", "forge", "neoforge"];

  // Reset instance-specific local state whenever the shown instance changes.
  $effect(() => {
    const id = inst.id;
    backups = [];
    showAllBackups = false;
    restoring = null;
    share = null;
    shareError = null;
    editingVersion = false;
    let live = true;
    api.backups(id).then((b) => live && (backups = b)).catch(() => {});
    if (inst.shared) void startShare(id);
    return () => { live = false; };
  });

  $effect(() => {
    if (!editingVersion) return;
    const l = editLoader;
    const v = editMc;
    editLoaderVersions = null;
    editLoaderErr = null;
    if (l === "vanilla" || l === "horizon" || !v) {
      editLoaderVer = null;
      return;
    }
    let live = true;
    api.loaderVersions(l, v)
      .then((list) => {
        if (!live) return;
        editLoaderVersions = list;
        if (!editLoaderVer || !list.some((x) => x.version === editLoaderVer)) {
          editLoaderVer = (list.find((x) => x.stable) ?? list[0])?.version ?? null;
        }
      })
      .catch((e) => live && (editLoaderErr = errorText(e)));
    return () => { live = false; };
  });

  function beginEditVersion() {
    editMc = inst.game_version;
    editLoader = inst.loader;
    editLoaderVer = inst.loader_version;
    editingVersion = true;
  }

  async function saveVersion() {
    if (!editMc) return;
    if (editLoader !== "vanilla" && editLoader !== "horizon" && !editLoaderVer) return;
    savingVersion = true;
    try {
      await app.changeInstanceVersion(inst.id, editMc, editLoader, editLoader === "vanilla" ? null : editLoaderVer);
      editingVersion = false;
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      savingVersion = false;
    }
  }

  async function backupNow() {
    backingUp = true;
    try {
      const n = await api.backupNow(inst.id);
      backups = await api.backups(inst.id);
      app.toast(n === 0 ? "There are no worlds to back up yet" : `Backed up ${n} world${n === 1 ? "" : "s"}`);
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      backingUp = false;
    }
  }

  async function restore(b: Backup) {
    restoring = null;
    try {
      await api.backupRestore(inst.id, b.world, b.file);
      backups = await api.backups(inst.id);
      app.toast(`Restored ${b.world}. The version you replaced was backed up first.`);
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  let exporting = $state(false);

  async function exportPack(ext: "elysium" | "zip" | "mrpack") {
    const { id, name } = inst;
    const format = ext === "elysium" ? "Elysium pack" : ext === "zip" ? "CurseForge ZIP" : "Modrinth pack";
    exporting = true;
    try {
      const path = await saveDialog({ title: "Export as " + format, defaultPath: `${name}.${ext}`, filters: [{ name: format, extensions: [ext] }] });
      if (!path) return;
      if (!path.toLowerCase().endsWith("." + ext)) throw new Error("Save as ." + ext);
      const bytes = await api.exportPack(id, path);
      const size = bytes < 1048576 ? Math.ceil(bytes / 1024) + " KB" : (bytes / 1048576).toFixed(1) + " MB";
      app.toast(`Saved ${name} (${size})`);
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      exporting = false;
    }
  }

  async function startShare(targetId = inst.id) {
    sharing = true;
    shareError = null;
    try {
      const res = await api.shareStart(targetId);
      if (inst.id === targetId) share = res;
      if (!inst.shared) void app.refreshInstances();
    } catch (e) {
      if (inst.id === targetId) shareError = errorText(e);
      app.toast(errorText(e));
    } finally {
      sharing = false;
    }
  }

  async function stopShare() {
    try {
      await api.shareStop(inst.id);
      share = null;
      shareError = null;
      await app.refreshInstances();
      app.toast("Stopped sharing. The old code no longer works.");
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function syncNow() {
    try {
      const job = await api.syncNow(inst.id);
      app.watchJob(job, (j) => {
        void app.dismissJob(j.id);
        if (j.state.kind === "failed") app.jobFailed(j.state.message);
        else if (j.state.kind === "done") {
          const r = j.state.result as { updated: number; removed: number };
          void app.refreshInstances();
          app.toast(r.updated + r.removed === 0 ? "Already up to date" : `Synced ${r.updated + r.removed} change${r.updated + r.removed === 1 ? "" : "s"}`);
        }
      });
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  const running = $derived(isActive(app.sessions[inst.id]));
  const g = $derived(app.settings!);
  const o = $derived(inst.overrides);
  const shownBackups = $derived(showAllBackups ? backups : backups.slice(0, 8));
  const releaseVersions = $derived((app.manifest?.versions ?? []).filter((v) => v.type === "release" || v.id === inst.game_version));

  function set(patch: Partial<Overrides>) {
    void app.updateInstance(inst, { overrides: { ...o, ...patch } });
  }

  const clamp = (n: number, lo: number, hi: number, fallback: number) => (Number.isFinite(n) ? Math.min(hi, Math.max(lo, Math.round(n))) : fallback);

  function close() {
    app.sheetOpen = false;
  }
</script>

<div class="scrim" onclick={close} role="presentation"></div>
<div class="sheet" aria-labelledby="sheet-title" role="dialog" aria-modal="true" use:trapFocus>
  <header>
    <h2 class="title-l" id="sheet-title">{inst.name}</h2>
    <button class="icon-btn state" aria-label="Close" onclick={close}><span class="icon">close</span></button>
  </header>

  <div class="content">
    <label class="field">
      <input
        value={inst.name}
        placeholder=" "
        maxlength="64"
        onchange={(e) => {
          const name = e.currentTarget.value.trim();
          if (name) void app.updateInstance(inst, { name });
          else e.currentTarget.value = inst.name;
        }}
      />
      <span class="float">Name</span>
    </label>

    {#if inst.loader !== "horizon"}
      <section>
        <h3 class="title-m">Version &amp; loader</h3>
        <div class="group">
          {#if !editingVersion}
            <Row
              title="Minecraft {inst.game_version}"
              description={inst.loader === "vanilla" ? "Vanilla (no mod loader)" : `${LOADER_NAMES[inst.loader]} ${inst.loader_version ?? ""}`}
            >
              <button class="btn tonal state" disabled={running} onclick={beginEditVersion}>Change</button>
            </Row>
          {:else}
            <div class="ver-edit">
              <label class="ver-row">
                <span class="body-m">Minecraft</span>
                <select bind:value={editMc} aria-label="Minecraft version">
                  {#each releaseVersions as v (v.id)}
                    <option value={v.id}>{v.id}</option>
                  {/each}
                </select>
              </label>
              <div class="loaders" role="radiogroup" aria-label="Loader">
                {#each editLoaders as l (l)}
                  <button type="button" class="chip state" role="radio" aria-checked={editLoader === l} onclick={() => (editLoader = l)}>{LOADER_NAMES[l]}</button>
                {/each}
              </div>
              {#if editLoader !== "vanilla"}
                <label class="ver-row">
                  <span class="body-m">{LOADER_NAMES[editLoader]}</span>
                  {#if editLoaderErr}
                    <span class="body-s err">{editLoaderErr}</span>
                  {:else if editLoaderVersions === null}
                    <span class="body-s muted">Loading…</span>
                  {:else if editLoaderVersions.length === 0}
                    <span class="body-s muted">Unavailable for {editMc}</span>
                  {:else}
                    <select bind:value={editLoaderVer} aria-label="{LOADER_NAMES[editLoader]} version">
                      {#each editLoaderVersions.slice(0, 120) as lv (lv.version)}
                        <option value={lv.version}>{lv.version}{lv.stable ? "" : " (beta)"}</option>
                      {/each}
                    </select>
                  {/if}
                </label>
              {/if}
              <div class="ver-actions">
                <button class="btn text state" disabled={savingVersion} onclick={() => (editingVersion = false)}>Cancel</button>
                <button class="btn filled state" disabled={savingVersion || (editLoader !== "vanilla" && !editLoaderVer)} onclick={saveVersion}>
                  {savingVersion ? "Saving…" : "Save version"}
                </button>
              </div>
            </div>
          {/if}
        </div>
      </section>
    {/if}

    <section>
      <h3 class="title-m">Picture</h3>
      <div class="picture">
        <span class="frame"><InstanceArt {inst} size={72} radius={16} /></span>
        <p class="body-m muted">{inst.icon ? "Shown instead of the block." : "Use your own image instead of the block."}</p>
        <button class="btn tonal state" onclick={() => app.chooseIcon(inst.id)}>Choose image</button>
        {#if inst.icon}
          <button class="btn text state" onclick={() => app.clearIcon(inst.id)}>Use block</button>
        {/if}
      </div>
    </section>

    <section>
      <h3 class="title-m">Block</h3>
      <p class="body-m muted">{inst.icon ? "Its color still tints the stage behind the picture." : "The block shown for this instance."}</p>
      <MaterialPicker
        value={materialFor(inst.material, inst.name).id}
        onchange={(material) => void app.updateInstance(inst, { material })}
      />
    </section>

    <section>
      <h3 class="title-m">Overrides</h3>
      <p class="body-m muted">Anything left off uses your global settings.</p>
      <div class="group">

      <Row title="Memory" description="RAM for this instance only">
        <input
          class="switch"
          type="checkbox"
          aria-label="Custom memory"
          checked={o.max_memory_mb != null}
          onchange={(e) =>
            e.currentTarget.checked
              ? set({ max_memory_mb: g.max_memory_mb, min_memory_mb: g.min_memory_mb })
              : set({ max_memory_mb: null, min_memory_mb: null })}
        />
        {#snippet below()}
          {#if o.max_memory_mb != null}
            <MemoryFields
              min={o.min_memory_mb ?? g.min_memory_mb}
              max={o.max_memory_mb}
              onchange={(min, max) => set({ min_memory_mb: min, max_memory_mb: max })}
            />
          {/if}
        {/snippet}
      </Row>

      <Row title="Java" description="A specific Java installation">
        <input
          class="switch"
          type="checkbox"
          aria-label="Custom Java"
          checked={o.java_path != null}
          onchange={(e) => set({ java_path: e.currentTarget.checked ? (g.java_path ?? "") : null })}
        />
        {#snippet below()}
          {#if o.java_path != null}
            <JavaField path={o.java_path} onchange={(java_path) => set({ java_path })} />
          {/if}
        {/snippet}
      </Row>

      <Row title="Java arguments" description="Extra flags passed to the JVM">
        <input
          class="switch"
          type="checkbox"
          aria-label="Custom Java arguments"
          checked={o.jvm_args != null}
          onchange={(e) => set({ jvm_args: e.currentTarget.checked ? g.jvm_args : null })}
        />
        {#snippet below()}
          {#if o.jvm_args != null}
            <label class="field">
              <input value={o.jvm_args} placeholder=" " spellcheck="false" onchange={(e) => set({ jvm_args: e.currentTarget.value })} />
              <span class="float">Arguments</span>
            </label>
          {/if}
        {/snippet}
      </Row>

      <Row title="Window size" description="Size of the game window at start">
        <input
          class="switch"
          type="checkbox"
          aria-label="Custom window size"
          checked={o.resolution != null}
          onchange={(e) => set({ resolution: e.currentTarget.checked ? (g.resolution ?? { width: 1280, height: 720 }) : null })}
        />
        {#snippet below()}
          {#if o.resolution}
            {@const r = o.resolution}
            <div class="size">
              <label class="field">
                <input type="number" min="320" max="7680" value={r.width} placeholder=" " onchange={(e) => set({ resolution: { ...r, width: clamp(+e.currentTarget.value, 320, 7680, r.width) } })} />
                <span class="float">Width</span>
              </label>
              <label class="field">
                <input type="number" min="240" max="4320" value={r.height} placeholder=" " onchange={(e) => set({ resolution: { ...r, height: clamp(+e.currentTarget.value, 240, 4320, r.height) } })} />
                <span class="float">Height</span>
              </label>
            </div>
          {/if}
        {/snippet}
      </Row>
      </div>
    </section>

    {#if inst.loader !== "horizon"}
      <section>
        <h3 class="title-m">Play together &amp; Co-op</h3>
        <div class="group">
          <Row
            title={inst.coop_host ? "Co-op building (live)" : inst.coop_guest ? "Co-op workspace" : "Co-op building"}
            description={inst.coop_host
              ? "Teammates with your co-op code can add/remove mods and edit configs live."
              : inst.coop_guest
                ? "Changes you make to mods and configs sync live to the co-op host."
                : "Share a builder code with a friend so they can add/delete mods and edit configs with you."}
          >
            <button class="btn tonal state" onclick={() => { close(); app.dialog = { coop: inst.id }; }}>
              {inst.coop_host || inst.coop_guest ? "Manage" : "Set up"}
            </button>
          </Row>
          {#if synced}
            <Row title="Synced from {inst.pack?.name}" description="Gets the owner's mod and config changes each time you play. Mods you add yourself are kept.">
              <button class="btn tonal state" disabled={running} onclick={syncNow}>Check now</button>
            </Row>
          {:else if !inst.coop_guest && !inst.shared && !share}
            <Row title="Share with friends (read-only)" description="Friends join with a code. Every change you make to mods and configs reaches them the next time they play.">
              <button class="btn tonal state" disabled={sharing} onclick={() => startShare()}>{sharing ? "Starting" : "Share"}</button>
            </Row>
          {:else if !inst.coop_guest}
            <Row
              title="Read-only share code"
              description={share
                ? "Friends paste this under Import, Join a friend's pack. Keep Elysium open so they can sync."
                : shareError ?? "Getting your share code…"}
            >
              {#if shareError && !share}
                <button class="btn tonal state" disabled={sharing} onclick={() => startShare()}>Retry</button>
              {:else}
                <button class="btn tonal state" disabled={!share} onclick={() => share && navigator.clipboard.writeText(share.code).then(() => app.toast("Copied the share code")).catch(() => {})}>Copy code</button>
              {/if}
            </Row>
            {#if share && !share.opened}
              <Row title="Friends on other networks" description="Your router didn't open port {share.port} by itself. Forward TCP port {share.port} to this PC in your router's settings, or have everyone use Tailscale. Friends on your Wi-Fi can join already." />
            {/if}
            <Row title="Stop sharing" description="Friends keep what they have but stop getting changes">
              <button class="btn text danger state" onclick={stopShare}>Stop</button>
            </Row>
          {/if}
        </div>
      </section>
    {/if}

    <section>
      <h3 class="title-m">World backups</h3>
      <div class="group">
        <Row title="Back up now" description="Saves a copy of every world in this instance">
          <button class="btn tonal state" disabled={running || backingUp} onclick={backupNow}>{backingUp ? "Backing up" : "Back up"}</button>
        </Row>
        {#each shownBackups as b (b.world + b.file)}
          <Row title={b.world} description="{date(b.created)}, {new Date(b.created).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })}, {(b.size / 1048576).toFixed(1)} MB">
            {#if restoring === b}
              <button class="btn text state" onclick={() => (restoring = null)}>Cancel</button>
              <button class="btn filled danger state" onclick={() => restore(b)}>Replace world</button>
            {:else}
              <button class="btn text state" disabled={running} onclick={() => (restoring = b)}>Restore</button>
            {/if}
          </Row>
        {/each}
        {#if backups.length > 8}
          <Row title="{backups.length} backups total">
            <button class="btn text state" onclick={() => (showAllBackups = !showAllBackups)}>
              {showAllBackups ? "Show fewer" : `Show all ${backups.length}`}
            </button>
          </Row>
        {/if}
      </div>
    </section>

    <section>
      <h3 class="title-m">Maintenance</h3>
      <div class="group">
      <Row title="Duplicate instance" description="Clone mods, configs and settings into a new instance">
        <button class="btn tonal state" disabled={running} onclick={() => { close(); app.dialog = { duplicate: inst.id }; }}>Duplicate</button>
      </Row>
      {#if inst.loader !== "horizon"}
        <Row title="Export as an Elysium file" description="Share a .elysium pack with configs and local files. Elysium downloads matching Modrinth and CurseForge mods on import.">
          <button class="btn tonal state" disabled={exporting} onclick={() => exportPack("elysium")}>Export .elysium</button>
        </Row>
        <Row title="CurseForge ZIP" description="Friends download CurseForge files on import. Configs, local mods and other packs are bundled. Worlds stay private.">
          <button class="btn tonal state" disabled={exporting} onclick={() => exportPack("zip")}>{exporting ? "Exporting?" : "Send as ZIP"}</button>
        </Row>
        <Row title="Export as a Modrinth pack" description="Share this instance as a .mrpack others can import">
          <button class="btn tonal state" disabled={exporting} onclick={() => exportPack("mrpack")}>Export</button>
        </Row>
      {/if}
      <Row title="Repair files" description="Re-checks every game file, downloads anything damaged, then starts the game">
        <button class="btn outlined state" disabled={running} onclick={() => { close(); void app.play(inst.id, true); }}>Repair</button>
      </Row>
      <Row title="Delete instance" description={inst.linked_dir ? "Removes it from Elysium; its files stay in the other launcher" : "Removes its worlds, screenshots and settings for good"}>
        <button class="btn tonal danger state" disabled={running} onclick={() => app.askDelete(inst.id)}>Delete</button>
      </Row>
      </div>
    </section>
  </div>
</div>

<style>
  .picture { display: flex; align-items: center; gap: 14px; flex-wrap: wrap; margin-top: 10px; }
  .picture p { flex: 1; min-width: 140px; }
  .frame { width: 72px; height: 72px; display: grid; place-items: center; border-radius: 16px; background: var(--fill); }
  .ver-edit { padding: 14px 0; display: flex; flex-direction: column; gap: 12px; }
  .ver-row { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
  .ver-row select {
    appearance: none; height: 34px; padding: 0 30px 0 12px; border: 0; border-radius: 10px; min-width: 160px;
    background: var(--fill) url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 12 12'%3E%3Cpath d='M3 4.5l3 3 3-3' stroke='%2386868b' stroke-width='1.6' fill='none' stroke-linecap='round'/%3E%3C/svg%3E") no-repeat right 10px center;
    color: var(--label); font: inherit; font-weight: 600; cursor: pointer;
  }
  .loaders { display: flex; flex-wrap: wrap; gap: 6px; }
  .ver-actions { display: flex; justify-content: flex-end; gap: 8px; }
  .err { color: var(--danger, #ff3b30); }
  .scrim {
    position: fixed;
    inset: 0;
    background: rgb(0 0 0 / 0.28);
    animation: fade 250ms linear;
    z-index: 20;
  }
  .sheet {
    position: fixed;
    top: 8px;
    right: 8px;
    bottom: 8px;
    width: min(440px, calc(100vw - 120px));
    display: flex;
    flex-direction: column;
    border-radius: var(--shape-xl);
    background: var(--bg);
    box-shadow: var(--shadow-float);
    z-index: 21;
    animation: slide 480ms var(--spring);
  }
  header { display: flex; align-items: center; justify-content: space-between; padding: 20px 16px 8px 28px; }
  .content { overflow-y: auto; padding: 12px 28px 28px; display: flex; flex-direction: column; gap: 28px; }
  section > p { margin: 2px 0 12px; }
  section > h3 + .group { margin-top: 10px; }
  section > h3 { font-size: 20px; font-weight: 750; letter-spacing: -0.02em; }
  .field input { background: var(--card); }
  .size { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
  @keyframes slide { from { transform: translateX(calc(100% + 16px)); } }
  @keyframes fade { from { opacity: 0; } }
</style>
