<script lang="ts">
  let {
    label,
    min,
    max,
    step,
    value,
    valueText,
    reference,
    onValueChange,
  }: {
    label: string;
    min: number;
    max: number;
    step: number;
    value: number;
    valueText: string;
    reference?: { value: number; label: string };
    onValueChange: (value: number) => void;
  } = $props();

  const id = $props.id();
  const percent = (position: number) =>
    Math.min(100, Math.max(0, ((position - min) / (max - min)) * 100));
</script>

<div class="range-control" style:--range-progress={`${percent(value)}%`}>
  <div class="range-label">
    <label for={id}>{label}</label>
    <span class="range-value" aria-hidden="true">{valueText}</span>
  </div>
  <div class="range-hit-area">
    <div class="range-track" aria-hidden="true">
      {#if reference}
        <span class="range-tick" style:left={`${percent(reference.value)}%`}></span>
      {/if}
    </div>
    <input
      {id}
      type="range"
      {min}
      {max}
      {step}
      {value}
      aria-valuetext={valueText}
      aria-describedby={reference ? `${id}-reference` : undefined}
      oninput={(event) => onValueChange(event.currentTarget.valueAsNumber)}
    />
  </div>
  {#if reference}
    <div class="range-scale">
      <span id={`${id}-reference`} style:left={`${percent(reference.value)}%`}>{reference.label}</span>
    </div>
  {/if}
</div>

<style>
  .range-control {
    --thumb-size: 16px;
    --thumb-offset: calc(var(--thumb-size) / 2);
    --track-size: 6px;
    min-width: 0;
  }

  .range-label {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
    color: var(--text-muted);
    font-size: 0.82rem;
  }

  .range-value {
    color: var(--text-primary);
    white-space: nowrap;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }

  .range-hit-area {
    position: relative;
    height: 28px;
  }

  .range-track {
    position: absolute;
    inset-inline: var(--thumb-offset);
    top: 50%;
    height: var(--track-size);
    transform: translateY(-50%);
    border-radius: 999px;
    background: linear-gradient(to right, var(--accent-primary) var(--range-progress), var(--border-color) var(--range-progress));
    pointer-events: none;
  }

  .range-tick {
    position: absolute;
    top: -2px;
    width: 2px;
    height: calc(var(--track-size) + 4px);
    transform: translateX(-50%);
    border-radius: 1px;
    background: var(--text-muted);
    box-shadow: 0 0 0 1px var(--bg-secondary);
  }

  .range-scale {
    position: relative;
    height: 1.15em;
    margin-inline: var(--thumb-offset);
    color: var(--text-muted);
    font-size: 0.72rem;
  }

  .range-scale span {
    position: absolute;
    transform: translateX(-50%);
    white-space: nowrap;
  }

  input {
    appearance: none;
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    margin: 0;
    background: transparent;
    border-radius: var(--border-radius, 6px);
    cursor: pointer;
  }

  input::-webkit-slider-runnable-track {
    border: 0;
    background: transparent;
  }

  input::-moz-range-track {
    border: 0;
    background: transparent;
  }

  input::-webkit-slider-thumb {
    appearance: none;
    width: var(--thumb-size);
    height: var(--thumb-size);
    border: 2px solid var(--accent-primary);
    border-radius: 50%;
    background: var(--text-primary);
    transition: box-shadow 140ms ease, transform 140ms ease;
  }

  input::-moz-range-thumb {
    box-sizing: border-box;
    width: var(--thumb-size);
    height: var(--thumb-size);
    border: 2px solid var(--accent-primary);
    border-radius: 50%;
    background: var(--text-primary);
    transition: box-shadow 140ms ease, transform 140ms ease;
  }

  input:hover::-webkit-slider-thumb {
    box-shadow: 0 0 0 4px color-mix(in srgb, var(--accent-primary) 24%, transparent);
  }

  input:hover::-moz-range-thumb {
    box-shadow: 0 0 0 4px color-mix(in srgb, var(--accent-primary) 24%, transparent);
  }

  input:active::-webkit-slider-thumb { transform: scale(1.14); }
  input:active::-moz-range-thumb { transform: scale(1.14); }

  input:focus-visible {
    outline: 2px solid var(--accent-primary);
    outline-offset: -2px;
  }

  @media (prefers-reduced-motion: reduce) {
    input::-webkit-slider-thumb { transition: none; }
    input::-moz-range-thumb { transition: none; }
  }

  @media (forced-colors: active) {
    .range-track { display: none; }
    input { appearance: auto; }
  }
</style>
