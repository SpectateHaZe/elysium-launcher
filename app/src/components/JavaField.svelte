<script lang="ts">
  import { open } from "@tauri-apps/plugin-dialog";
  import { api, errorText, type DiscoveredJava } from "../lib/api";

  let { path, onchange }: { path: string; onchange: (path: string) => void } = $props();

  let checking = $state(false);
  let scanning = $state(false);
  let detected = $state<DiscoveredJava[] | null>(null);
  let result = $state<{ ok: boolean; text: string } | null>(null);

  async function browse() {
    const picked = await open({ title: "Choose a Java executable", multiple: false, directory: false });
    if (typeof picked === "string") {
      result = null;
      onchange(picked);
    }
  }

  async function detect() {
    scanning = true;
    try {
      detected = await api.discoverJavas();
    } catch {
      detected = [];
    } finally {
      scanning = false;
    }
  }

  async function check() {
    checking = true;
    result = null;
    try {
      const info = await api.probeJava(path);
      result = { ok: true, text: `Java ${info.version} (${info.arch}) works.` };
    } catch (e) {
      result = { ok: false, text: errorText(e) };
    } finally {
      checking = false;
    }
  }
</script>

<div class="java">
  <label class="field" class:invalid={result && !result.ok}>
    <input
      value={path}
      placeholder=" "
      spellcheck="false"
      onchange={(e) => {
        result = null;
        onchange(e.currentTarget.value);
      }}
    />
    <span class="float">Java executable</span>
    {#if result}<span class="support">{result.text}</span>{/if}
  </label>
  <div class="buttons">
    <button type="button" class="btn outlined state" onclick={browse}>Browse</button>
    <button type="button" class="btn tonal state" disabled={scanning} onclick={detect}>{scanning ? "Scanning…" : "Auto-detect"}</button>
    <button type="button" class="btn text state" disabled={!path || checking} onclick={check}>{checking ? "Checking" : "Check"}</button>
  </div>
  {#if detected !== null}
    {#if detected.length === 0}
      <p class="body-s muted">No system Java installations found. Leave Automatic Java on for Mojang's runtimes.</p>
    {:else}
      <div class="found">
        {#each detected as j (j.path)}
          <button
            type="button"
            class="chip state"
            aria-pressed={path === j.path}
            title={j.path}
            onclick={() => { result = { ok: true, text: `Java ${j.version} (${j.arch})` }; onchange(j.path); }}
          >
            Java {j.major} <span class="ver">({j.version})</span>
          </button>
        {/each}
      </div>
    {/if}
  {/if}
</div>

<style>
  .java { display: grid; gap: 8px; }
  .buttons { display: flex; gap: 8px; flex-wrap: wrap; }
  .found { display: flex; gap: 6px; flex-wrap: wrap; margin-top: 2px; }
  .ver { opacity: 0.7; font-weight: 500; }
</style>
