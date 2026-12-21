<script lang="ts">
  import { memory } from "../lib/format";

  let {
    min,
    max,
    onchange,
  }: { min: number; max: number; onchange: (min: number, max: number) => void } = $props();

  const MAX_LIMIT = 32768;
  const pct = (v: number, lo: number, hi: number) => `${((v - lo) / (hi - lo)) * 100}%`;

  let draftMin = $state<number | null>(null);
  let draftMax = $state<number | null>(null);
  const shownMin = $derived(draftMin ?? min);
  const shownMax = $derived(draftMax ?? max);

  function inputMax(v: number) {
    draftMax = v;
    if (shownMin > v) draftMin = v;
  }
  function commitMax(v: number) {
    const nextMin = Math.min(shownMin, v);
    draftMin = null;
    draftMax = null;
    onchange(nextMin, v);
  }
  function inputMin(v: number) {
    draftMin = v;
    if (shownMax < v) draftMax = v;
  }
  function commitMin(v: number) {
    const nextMax = Math.max(shownMax, v);
    draftMin = null;
    draftMax = null;
    onchange(v, nextMax);
  }
</script>

<div class="memory">
  <label>
    <span class="head"><span class="label-l">Maximum</span><span class="value title-m">{memory(shownMax)}</span></span>
    <input
      class="slider"
      type="range"
      min="1024"
      max={MAX_LIMIT}
      step="512"
      value={shownMax}
      style:--pct={pct(shownMax, 1024, MAX_LIMIT)}
      oninput={(e) => inputMax(+e.currentTarget.value)}
      onchange={(e) => commitMax(+e.currentTarget.value)}
    />
  </label>
  <label>
    <span class="head"><span class="label-l">Minimum</span><span class="value title-m">{memory(shownMin)}</span></span>
    <input
      class="slider"
      type="range"
      min="256"
      max="8192"
      step="256"
      value={shownMin}
      style:--pct={pct(shownMin, 256, 8192)}
      oninput={(e) => inputMin(+e.currentTarget.value)}
      onchange={(e) => commitMin(+e.currentTarget.value)}
    />
  </label>
</div>

<style>
  .memory { display: grid; gap: 8px; }
  label { display: block; }
  .head { display: flex; justify-content: space-between; align-items: baseline; }
  .value { font-variant-numeric: tabular-nums; }
</style>
