<!-- Full-screen screenshot gallery lightbox with keyboard navigation and actions. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText, fileSrc, type Screenshot } from "../lib/api";
  import { relative } from "../lib/format";
  import { trapFocus } from "../lib/focus";

  let {
    instanceId,
    initialPath,
    onclose,
    onchanged,
  }: { instanceId: string; initialPath?: string; onclose: () => void; onchanged?: () => void } = $props();

  let shots = $state<Screenshot[]>([]);
  let index = $state(0);
  let loading = $state(true);
  let confirmingDelete = $state(false);

  function shotName(path: string): string {
    return path.split(/[\\/]/).pop() ?? path;
  }

  $effect(() => {
    const id = instanceId;
    let live = true;
    loading = true;
    api.listScreenshots(id)
      .then((list) => {
        if (!live) return;
        shots = list;
        if (initialPath) {
          const found = list.findIndex((s) => s.path === initialPath);
          if (found >= 0) index = found;
        }
        loading = false;
      })
      .catch((e) => {
        if (!live) return;
        app.toast(errorText(e));
        loading = false;
      });
    return () => {
      live = false;
    };
  });

  const current = $derived(shots[index] ?? null);

  function step(d: number) {
    if (!shots.length) return;
    confirmingDelete = false;
    index = (index + d + shots.length) % shots.length;
  }

  async function removeCurrent() {
    const s = current;
    if (!s) return;
    const name = shotName(s.path);
    try {
      await api.deleteScreenshot(instanceId, name);
      confirmingDelete = false;
      shots = shots.filter((x) => x.path !== s.path);
      if (index >= shots.length) index = Math.max(0, shots.length - 1);
      onchanged?.();
      app.toast(`Deleted ${name}`);
      if (shots.length === 0) onclose();
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  async function useAsIcon() {
    const s = current;
    if (!s) return;
    try {
      const updated = await api.useScreenshotAsIcon(instanceId, shotName(s.path));
      app.replaceInstance(updated);
      app.toast("Updated instance picture");
    } catch (e) {
      app.toast(errorText(e));
    }
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    } else if (e.key === "ArrowLeft") {
      e.preventDefault();
      step(-1);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      step(1);
    }
  }
</script>

<div class="scrim" role="presentation" onclick={onclose}></div>
<div class="lightbox" role="dialog" aria-modal="true" aria-label="Screenshots" tabindex="-1" use:trapFocus {onkeydown}>
  <header>
    <div class="meta">
      {#if current}
        <span class="title-m">{shotName(current.path)}</span>
        <span class="body-s muted">
          {relative(new Date(current.taken).toISOString()).replace(/^./, (c) => c.toUpperCase())} · {index + 1} of {shots.length}
        </span>
      {:else}
        <span class="title-m">Screenshots</span>
      {/if}
    </div>
    {#if current}
      <div class="actions">
        <button class="btn tonal state" onclick={useAsIcon}><span class="icon">image</span>Use as picture</button>
        <button class="btn tonal state" onclick={() => api.openScreenshot(instanceId, shotName(current.path)).catch((e) => app.toast(errorText(e)))}>
          <span class="icon">open_in_new</span>Open
        </button>
        {#if confirmingDelete}
          <button class="btn text state" onclick={() => (confirmingDelete = false)}>Cancel</button>
          <button class="btn filled danger state" onclick={removeCurrent}>Delete</button>
        {:else}
          <button class="icon-btn tonal state" title="Delete screenshot" aria-label="Delete screenshot" onclick={() => (confirmingDelete = true)}>
            <span class="icon">delete</span>
          </button>
        {/if}
      </div>
    {/if}
    <button class="icon-btn tonal state" aria-label="Close" onclick={onclose}><span class="icon">close</span></button>
  </header>

  <div class="stage">
    {#if loading}
      <p class="body-m muted">Loading screenshots…</p>
    {:else if current}
      {#if shots.length > 1}
        <button class="nav prev icon-btn state" aria-label="Previous" onclick={() => step(-1)}><span class="icon">chevron_left</span></button>
      {/if}
      <img src={fileSrc(current.path)} alt={shotName(current.path)} />
      {#if shots.length > 1}
        <button class="nav next icon-btn state" aria-label="Next" onclick={() => step(1)}><span class="icon">chevron_right</span></button>
      {/if}
    {:else}
      <p class="body-m muted">No screenshots found.</p>
    {/if}
  </div>

  {#if shots.length > 1}
    <div class="strip" role="listbox" aria-label="All screenshots">
      {#each shots as s, i (s.path)}
        <button
          class="thumb"
          class:selected={i === index}
          role="option"
          aria-selected={i === index}
          onclick={() => { confirmingDelete = false; index = i; }}
        >
          <img src={fileSrc(s.path)} alt="" loading="lazy" decoding="async" />
        </button>
      {/each}
    </div>
  {/if}
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.72); z-index: 65; }
  .lightbox {
    position: fixed;
    inset: 24px;
    z-index: 66;
    border-radius: 24px;
    background: var(--bg);
    box-shadow: var(--shadow-float), 0 0 0 1px var(--separator);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  header {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 18px 14px 24px;
    border-bottom: 1px solid var(--separator);
  }
  .meta { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .meta .title-m { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .actions { display: flex; align-items: center; gap: 8px; }
  .stage {
    position: relative;
    flex: 1;
    min-height: 0;
    display: grid;
    place-items: center;
    padding: 20px 64px;
    background: #0a0a0c;
  }
  .stage img { max-width: 100%; max-height: 100%; object-fit: contain; border-radius: 10px; box-shadow: 0 12px 40px rgb(0 0 0 / 0.5); }
  .nav {
    position: absolute;
    top: 50%;
    translate: 0 -50%;
    background: rgb(255 255 255 / 0.14);
    color: #fff;
  }
  .nav:hover { background: rgb(255 255 255 / 0.24); }
  .prev { left: 16px; }
  .next { right: 16px; }
  .strip {
    display: flex;
    gap: 8px;
    padding: 12px 18px;
    overflow-x: auto;
    border-top: 1px solid var(--separator);
    background: var(--card);
  }
  .thumb {
    appearance: none;
    border: 0;
    padding: 0;
    width: 88px;
    height: 50px;
    border-radius: 8px;
    overflow: hidden;
    flex: none;
    cursor: pointer;
    opacity: 0.6;
    transition: opacity 150ms var(--ease), box-shadow 150ms var(--ease);
  }
  .thumb:hover { opacity: 0.9; }
  .thumb.selected { opacity: 1; box-shadow: 0 0 0 2.5px var(--accent); }
  .thumb img { width: 100%; height: 100%; object-fit: cover; display: block; }
</style>
