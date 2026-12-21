<!-- Built-in config editor for an instance (also pushes edits live in Co-op sessions). -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText, type ConfigContent, type ConfigFileInfo } from "../lib/api";

  let {
    id,
    readOnly = false,
    syncVersion = 0,
    onchanged,
  }: {
    id: string;
    readOnly?: boolean;
    syncVersion?: number;
    onchanged?: () => void;
  } = $props();

  let files = $state<ConfigFileInfo[]>([]);
  let loaded = $state(false);
  let filter = $state("");
  let selectedPath = $state<string | null>(null);
  let current = $state<ConfigContent | null>(null);
  let draft = $state("");
  let loadingFile = $state(false);
  let saving = $state(false);
  let conflict = $state<{ sha1: string; content: string | null } | null>(null);
  let externalUpdate = $state(false);
  let confirmingDelete = $state(false);

  // Creating a new config file.
  let creating = $state(false);
  let newPath = $state("config/");
  let newInput = $state<HTMLInputElement>();

  const dirty = $derived(current !== null && draft !== current.content);
  const lineCount = $derived(draft.length === 0 ? 0 : draft.split("\n").length);

  const visibleFiles = $derived.by(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return files;
    return files.filter((f) => f.path.toLowerCase().includes(q));
  });

  let listSeq = 0;
  async function loadList(keepSelection = true) {
    const mine = ++listSeq;
    try {
      const list = await api.configList(id);
      if (mine !== listSeq) return;
      files = list;
      loaded = true;
      if (keepSelection && selectedPath) {
        const exists = list.some((f) => f.path === selectedPath);
        if (!exists) {
          selectedPath = null;
          current = null;
          draft = "";
          conflict = null;
        } else if (!dirty) {
          void openFile(selectedPath, true);
        } else {
          // Only warn if this file changed, not on every edit elsewhere in the pack.
          const path = selectedPath;
          const now = await api.configRead(id, path).catch(() => null);
          if (mine === listSeq && path === selectedPath && dirty && now) {
            externalUpdate = now.sha1 !== current?.sha1;
          }
        }
      } else if (!selectedPath && list.length > 0) {
        const first = list.find((f) => f.editable) ?? list[0];
        if (first?.editable) void openFile(first.path);
      }
    } catch (e) {
      if (mine === listSeq) {
        loaded = true;
        app.toast(errorText(e));
      }
    }
  }

  let readSeq = 0;
  async function openFile(path: string, quiet = false) {
    const mine = ++readSeq;
    selectedPath = path;
    confirmingDelete = false;
    conflict = null;
    externalUpdate = false;
    if (!quiet) loadingFile = true;
    try {
      const res = await api.configRead(id, path);
      if (mine !== readSeq) return;
      current = res;
      draft = res.content;
    } catch (e) {
      if (mine === readSeq) {
        current = null;
        draft = "";
        if (!quiet) app.toast(errorText(e));
      }
    } finally {
      if (mine === readSeq) loadingFile = false;
    }
  }

  $effect(() => {
    void id;
    selectedPath = null;
    current = null;
    draft = "";
    conflict = null;
    externalUpdate = false;
    creating = false;
    loaded = false;
    void loadList(false);
  });

  $effect(() => {
    void app.coopEpoch;
    void syncVersion;
    if (!loaded) return;
    void loadList(true);
  });

  async function save(force = false) {
    if (!selectedPath || saving || readOnly) return;
    saving = true;
    try {
      const base = current?.sha1 ?? "none";
      const outcome = await api.configWrite(id, selectedPath, draft, base, force);
      if (outcome.status === "conflict") {
        conflict = { sha1: outcome.current_sha1, content: outcome.current_content };
        app.toast("This config changed while you were editing it");
        return;
      }
      current = outcome.file;
      draft = outcome.file.content;
      conflict = null;
      externalUpdate = false;
      app.toast(`Saved ${selectedPath}`);
      onchanged?.();
      void loadList(true);
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      saving = false;
    }
  }

  function loadHostVersion() {
    if (!conflict || !selectedPath) return;
    if (conflict.content !== null) {
      current = {
        path: selectedPath,
        content: conflict.content,
        sha1: conflict.sha1,
        size: conflict.content.length,
      };
      draft = conflict.content;
      conflict = null;
      externalUpdate = false;
      app.toast("Loaded the latest version");
    } else {
      void openFile(selectedPath);
    }
  }

  async function createFile() {
    const path = newPath.trim().replaceAll("\\", "/");
    if (!path || path.endsWith("/")) {
      app.toast("Enter a file path like config/my-mod.toml");
      return;
    }
    saving = true;
    try {
      const outcome = await api.configWrite(id, path, "", "none", false);
      if (outcome.status === "conflict") {
        app.toast(`${path} already exists on the host`);
        creating = false;
        await loadList(true);
        void openFile(path);
        return;
      }
      creating = false;
      newPath = "config/";
      selectedPath = outcome.file.path;
      current = outcome.file;
      draft = outcome.file.content;
      conflict = null;
      app.toast(`Created ${outcome.file.path}`);
      onchanged?.();
      await loadList(true);
    } catch (e) {
      app.toast(errorText(e));
    } finally {
      saving = false;
    }
  }

  async function deleteFile() {
    if (!selectedPath || readOnly) return;
    const target = selectedPath;
    confirmingDelete = false;
    try {
      await api.configDelete(id, target);
      selectedPath = null;
      current = null;
      draft = "";
      conflict = null;
      app.toast(`Deleted ${target}`);
      onchanged?.();
      await loadList(false);
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  function onEditorKeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      if (dirty && !readOnly) void save(false);
      return;
    }
    if (e.key === "Tab" && !readOnly) {
      e.preventDefault();
      const el = e.currentTarget as HTMLTextAreaElement;
      const start = el.selectionStart;
      const end = el.selectionEnd;
      draft = `${draft.slice(0, start)}  ${draft.slice(end)}`;
      requestAnimationFrame(() => {
        el.selectionStart = el.selectionEnd = start + 2;
      });
    }
  }

  function splitPath(p: string): { dir: string; name: string } {
    const idx = p.lastIndexOf("/");
    return idx === -1 ? { dir: "", name: p } : { dir: p.slice(0, idx + 1), name: p.slice(idx + 1) };
  }

  function formatSize(bytes: number) {
    return bytes >= 1024 ? `${(bytes / 1024).toFixed(1)} KB` : `${bytes} B`;
  }
</script>

<div class="cfg-wrap">
  <aside class="cfg-list group" aria-label="Config files">
    <div class="cfg-list-head">
      <label class="search">
        <span class="icon">search</span>
        <span class="sr-only">Filter configs</span>
        <input bind:value={filter} placeholder="Filter configs" />
      </label>
      {#if !readOnly}
        <button
          class="icon-btn tonal state"
          title="New config file"
          aria-label="New config file"
          onclick={() => {
            creating = !creating;
            if (creating) requestAnimationFrame(() => newInput?.focus());
          }}
        >
          <span class="icon">{creating ? "close" : "note_add"}</span>
        </button>
      {/if}
    </div>

    {#if creating}
      <form class="new-form" onsubmit={(e) => { e.preventDefault(); void createFile(); }}>
        <input
          bind:this={newInput}
          bind:value={newPath}
          placeholder="config/example.toml"
          spellcheck="false"
          autocomplete="off"
        />
        <button class="btn filled state" type="submit" disabled={saving}>Create</button>
      </form>
    {/if}

    {#if !loaded}
      <p class="body-s muted pad">Loading config files…</p>
    {:else if visibleFiles.length === 0}
      <div class="pad">
        <p class="body-m muted">{files.length === 0 ? "No config files yet." : "No matching configs."}</p>
        {#if files.length === 0 && !readOnly}
          <p class="body-s muted" style:margin-top="4px">Launch once to generate mod configs, or create one with the + button.</p>
        {/if}
      </div>
    {:else}
      <ul>
        {#each visibleFiles as f (f.path)}
          {@const parts = splitPath(f.path)}
          <li>
            <button
              class="file-btn"
              class:active={selectedPath === f.path}
              class:dim={!f.editable}
              disabled={!f.editable}
              title={f.editable ? f.path : `${f.path} (binary or over 2 MB)`}
              onclick={() => void openFile(f.path)}
            >
              <span class="fname">{parts.name}</span>
              <span class="fmeta">
                <span class="fdir">{parts.dir}</span>
                <span>{f.editable ? formatSize(f.size) : "Binary"}</span>
              </span>
            </button>
          </li>
        {/each}
      </ul>
    {/if}
  </aside>

  <section class="cfg-pane group" aria-label="Config editor">
    {#if !selectedPath}
      <div class="empty-pane">
        <span class="icon">tune</span>
        <p class="title-m">Select a config file to edit</p>
        <p class="body-s muted">Supports .toml, .json, .json5, .cfg, .properties, .yaml, KubeJS scripts and more under config/, defaultconfigs/, kubejs/ and serverconfig/.</p>
      </div>
    {:else}
      <header class="pane-head">
        <div class="pane-title">
          <span class="mono-path" title={selectedPath}>{selectedPath}</span>
          {#if dirty}
            <span class="pill unsaved">Unsaved</span>
          {/if}
          {#if readOnly}
            <span class="pill ro">Read-only</span>
          {/if}
        </div>
        <div class="pane-actions">
          {#if confirmingDelete}
            <button class="btn text state" onclick={() => (confirmingDelete = false)}>Cancel</button>
            <button class="btn filled danger state" onclick={deleteFile}>Delete file</button>
          {:else}
            {#if dirty}
              <button
                class="btn text state"
                disabled={saving}
                onclick={() => {
                  if (current) draft = current.content;
                  conflict = null;
                }}
              >
                Revert
              </button>
            {/if}
            {#if !readOnly}
              <button
                class="icon-btn state"
                title="Delete config file"
                aria-label="Delete config file"
                disabled={saving}
                onclick={() => (confirmingDelete = true)}
              >
                <span class="icon">delete</span>
              </button>
              <button class="btn filled state" disabled={!dirty || saving} onclick={() => void save(false)}>
                {saving ? "Saving…" : "Save"}
              </button>
            {/if}
          {/if}
        </div>
      </header>

      {#if conflict}
        <div class="banner warn" role="alert">
          <span class="body-s">This file changed somewhere else while you were editing.</span>
          <div class="banner-actions">
            <button class="btn tonal state" onclick={loadHostVersion}>Load latest version</button>
            <button class="btn filled danger state" disabled={saving} onclick={() => void save(true)}>Overwrite it</button>
          </div>
        </div>
      {:else if externalUpdate}
        <div class="banner info" role="status">
          <span class="body-s">Updated externally while you have unsaved edits.</span>
          <button class="btn tonal state" onclick={() => selectedPath && void openFile(selectedPath)}>Reload file</button>
        </div>
      {/if}

      {#if loadingFile}
        <p class="body-m muted pad">Reading {selectedPath}…</p>
      {:else}
        <textarea
          class="editor"
          bind:value={draft}
          readonly={readOnly}
          spellcheck="false"
          autocomplete="off"
          aria-label="Contents of {selectedPath}"
          onkeydown={onEditorKeydown}
        ></textarea>
        <footer class="pane-foot">
          <span class="body-s muted">{lineCount} line{lineCount === 1 ? "" : "s"} · {formatSize(draft.length)}</span>
          {#if !readOnly}
            <span class="body-s muted">Ctrl+S to save · Tab inserts 2 spaces</span>
          {/if}
        </footer>
      {/if}
    {/if}
  </section>
</div>

<style>
  .cfg-wrap {
    margin-top: 18px;
    display: grid;
    grid-template-columns: minmax(230px, 290px) 1fr;
    gap: 14px;
    min-height: 480px;
    height: calc(100vh - 230px);
  }
  @media (max-width: 860px) {
    .cfg-wrap { grid-template-columns: 1fr; height: auto; }
    .cfg-list { max-height: 260px; }
    .cfg-pane { min-height: 420px; }
  }
  .cfg-list {
    display: flex;
    flex-direction: column;
    overflow: hidden;
    padding: 12px;
    gap: 10px;
  }
  .cfg-list-head { display: flex; align-items: center; gap: 8px; }
  .cfg-list-head .search { flex: 1; min-width: 0; height: 36px; }
  .cfg-list-head .icon-btn { width: 36px; height: 36px; }
  .new-form { display: flex; gap: 6px; }
  .new-form input {
    flex: 1;
    min-width: 0;
    height: 36px;
    padding: 0 10px;
    border-radius: 10px;
    border: 1px solid var(--separator);
    background: var(--bg);
    color: var(--label);
    font-family: var(--mono);
    font-size: 13px;
    user-select: text;
  }
  .new-form input:focus { outline: 2px solid var(--accent); outline-offset: -1px; }
  .new-form .btn { height: 36px; padding: 0 14px; font-size: 13px; }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .file-btn {
    appearance: none;
    border: 0;
    width: 100%;
    text-align: left;
    padding: 8px 10px;
    border-radius: 10px;
    background: transparent;
    color: var(--label);
    font: inherit;
    cursor: pointer;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .file-btn:hover:not(:disabled) { background: var(--fill); }
  .file-btn.active { background: var(--accent-soft); color: var(--accent); }
  .file-btn.dim { opacity: 0.45; cursor: default; }
  .fname {
    font-size: 14px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fmeta {
    display: flex;
    justify-content: space-between;
    gap: 8px;
    font-size: 12px;
    color: var(--label-2);
    font-variant-numeric: tabular-nums;
  }
  .fdir { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .pad { padding: 12px 6px; }

  .cfg-pane {
    display: flex;
    flex-direction: column;
    overflow: hidden;
    padding: 0;
  }
  .empty-pane {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    gap: 8px;
    padding: 32px;
    max-width: 44ch;
    margin: 0 auto;
  }
  .empty-pane .icon { font-size: 36px; color: var(--label-3); }
  .pane-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--separator);
    flex-wrap: wrap;
  }
  .pane-title { display: flex; align-items: center; gap: 8px; min-width: 0; flex: 1; }
  .mono-path {
    font-family: var(--mono);
    font-size: 13px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    user-select: text;
  }
  .pill {
    font-size: 11px;
    font-weight: 700;
    padding: 2px 8px;
    border-radius: 999px;
    flex: none;
  }
  .pill.unsaved { background: color-mix(in srgb, #ff9500 18%, transparent); color: #ff9500; }
  .pill.ro { background: var(--fill); color: var(--label-2); }
  .pane-actions { display: flex; align-items: center; gap: 6px; }
  .pane-actions .btn { height: 34px; padding: 0 14px; font-size: 14px; }
  .banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 16px;
    border-bottom: 1px solid var(--separator);
    flex-wrap: wrap;
  }
  .banner.warn { background: color-mix(in srgb, #ff9500 14%, var(--card)); }
  .banner.info { background: color-mix(in srgb, var(--accent) 12%, var(--card)); }
  .banner-actions { display: flex; gap: 8px; }
  .banner .btn { height: 32px; padding: 0 12px; font-size: 13px; }
  .editor {
    flex: 1;
    width: 100%;
    border: 0;
    resize: none;
    padding: 16px;
    background: transparent;
    color: var(--label);
    font-family: var(--mono);
    font-size: 13.5px;
    line-height: 1.55;
    tab-size: 2;
    outline: none;
    user-select: text;
    white-space: pre;
    overflow: auto;
  }
  .pane-foot {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    border-top: 1px solid var(--separator);
    background: color-mix(in srgb, var(--fill) 35%, transparent);
  }
</style>
