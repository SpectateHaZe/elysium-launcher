<!-- Duplicate an instance with optional world copying. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { errorText, type Instance } from "../lib/api";
  import { trapFocus } from "../lib/focus";

  let { inst, onclose }: { inst: Instance; onclose: () => void } = $props();

  let name = $state("");
  let includeWorlds = $state(false);
  let busy = $state(false);
  let error = $state<string | null>(null);

  $effect(() => {
    name = `${inst.name} copy`;
  });

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    const trimmed = name.trim();
    if (!trimmed) return;
    busy = true;
    error = null;
    try {
      await app.duplicateInstance(inst.id, trimmed, includeWorlds);
      onclose();
    } catch (err) {
      error = errorText(err);
      busy = false;
    }
  }
</script>

<div class="scrim" role="presentation" onclick={() => !busy && onclose()}></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="dup-title" use:trapFocus>
  <form onsubmit={submit}>
    <h2 class="title-l" id="dup-title">Duplicate {inst.name}</h2>
    <p class="body-m muted">Copies its version, mod loader, mods, configs and settings into a new instance.</p>
    <label class="field" class:invalid={!!error}>
      <!-- svelte-ignore a11y_autofocus -->
      <input bind:value={name} placeholder=" " maxlength="64" autofocus disabled={busy} />
      <span class="float">New name</span>
      {#if error}<span class="support">{error}</span>{/if}
    </label>
    <label class="opt">
      <span>
        <span class="title-m">Include worlds</span>
        <span class="body-s muted">Copy saves too. Leave off for a fresh start with the same mods.</span>
      </span>
      <input class="switch" type="checkbox" bind:checked={includeWorlds} disabled={busy} />
    </label>
    <div class="buttons">
      <button type="button" class="btn text state" disabled={busy} onclick={onclose}>Cancel</button>
      <button type="submit" class="btn filled state" disabled={busy || !name.trim()}>{busy ? "Duplicating…" : "Duplicate"}</button>
    </div>
  </form>
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 40; animation: fade 200ms linear; }
  .dialog {
    position: fixed;
    z-index: 41;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    width: min(460px, calc(100vw - 48px));
    padding: 28px;
    border-radius: var(--shape-xl);
    background: var(--card);
    box-shadow: var(--shadow-float);
    animation: rise 400ms var(--spring);
  }
  form { display: flex; flex-direction: column; gap: 16px; }
  .opt { display: flex; align-items: center; justify-content: space-between; gap: 16px; cursor: pointer; }
  .opt > span { display: flex; flex-direction: column; gap: 2px; }
  .buttons { display: flex; justify-content: flex-end; gap: 8px; margin-top: 4px; }
  @keyframes fade { from { opacity: 0; } }
  @keyframes rise { from { opacity: 0; transform: translate(-50%, calc(-50% + 16px)) scale(0.97); } }
</style>
