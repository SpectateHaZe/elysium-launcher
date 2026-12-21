<!-- Microsoft sign-in with a device code, like signing in to a TV app. -->
<script lang="ts">
  import { app } from "../lib/store.svelte";
  import { api, errorText } from "../lib/api";
  import { trapFocus } from "../lib/focus";
  import { listen } from "@tauri-apps/api/event";

  let code = $state<{ user_code: string; verification_uri: string } | null>(null);
  let error = $state<string | null>(null);
  let copied = $state(false);
  let closed = false;

  // Plain page on purpose: prefilling the code (?otc=) sends Microsoft down a route only
  // its own apps may use, and sign-in fails with "first party application".
  const link = $derived(code?.verification_uri ?? "");

  async function copy() {
    if (!code) return;
    copied = await navigator.clipboard.writeText(code.user_code).then(() => true, () => false);
  }

  async function start() {
    error = null;
    code = null;
    copied = false;
    try {
      const started = await api.msaStart();
      if (closed) {
        void api.msaCancel();
        return;
      }
      code = started;
      await copy();
      void api.openUrl(started.verification_uri).catch(() => {});
    } catch (e) {
      if (!closed) error = errorText(e);
    }
  }

  async function check() {
    if (closed) return;
    const s = await api.msaStatus().catch(() => null);
    if (closed) return;
    if (s?.kind === "done") {
      app.accounts = s.accounts;
      app.toast(`Signed in as ${s.username ?? app.activeAccount?.username ?? "your account"}`);
      closed = true;
      app.dialog = null;
    } else if (s?.kind === "failed") {
      error = s.message;
    }
  }

  $effect(() => {
    void start();
    const off = listen("msa-finished", () => void check());
    const t = setInterval(() => void check(), 3000);
    return () => {
      closed = true;
      clearInterval(t);
      void off.then((f) => f());
    };
  });

  function close() {
    closed = true;
    void api.msaCancel();
    app.dialog = null;
  }
</script>

<div class="scrim" role="presentation" onclick={close}></div>
<div class="dialog" role="dialog" aria-modal="true" aria-labelledby="msa-title" use:trapFocus>
  <h2 class="title-l" id="msa-title">Sign in with Microsoft</h2>
  {#if error}
    <p class="body-m error" role="alert">{error}</p>
    {#if error.includes("client ID")}
      <button class="btn tonal state" onclick={() => { close(); app.settingsTab = "services"; app.route = { name: "settings" }; }}>Open Settings</button>
    {/if}
  {:else if !code}
    <div class="waiting" role="status"><span class="spinner"></span><span class="body-m muted">Contacting Microsoft</span></div>
  {:else}
    <p class="body-m muted">A browser window opened. Paste this code there (it's already copied), then sign in:</p>
    <button class="code" onclick={copy} aria-label="Copy code {code.user_code}">{code.user_code}</button>
    <p class="body-s muted" aria-live="polite">{copied ? "Code copied." : "Click the code to copy it."} Browser didn't open? Go to {code.verification_uri}.</p>
    <div class="waiting" role="status"><span class="spinner"></span><span class="body-m muted">Waiting for you to finish signing in</span></div>
  {/if}
  <div class="buttons">
    {#if error}
      <button class="btn filled state" onclick={start}>Try again</button>
    {:else if code}
      <button class="btn text state" onclick={() => api.openUrl(link).catch((e) => app.toast(errorText(e)))}>Open browser again</button>
    {/if}
    <button class="btn tonal state" onclick={close}>Cancel</button>
  </div>
</div>

<style>
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.32); z-index: 40; }
  .dialog {
    position: fixed; z-index: 41; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: min(440px, calc(100vw - 48px)); padding: 28px; border-radius: 28px;
    background: var(--card); box-shadow: var(--shadow-float);
    display: flex; flex-direction: column; gap: 14px; align-items: stretch;
  }
  .code {
    appearance: none; border: 0; padding: 18px; border-radius: 16px; background: var(--fill);
    font: inherit; font-size: 34px; font-weight: 700; letter-spacing: 0.12em; color: var(--label);
    font-variant-numeric: tabular-nums; cursor: copy; user-select: all;
  }
  .waiting { display: flex; align-items: center; gap: 10px; }
  .spinner { width: 18px; height: 18px; border-radius: 50%; border: 2.5px solid var(--fill-strong); border-top-color: var(--accent); animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  .error { color: #ff3b30; }
  .buttons { display: flex; justify-content: flex-end; gap: 8px; margin-top: 4px; }
</style>
