<script lang="ts">
  import { Headphones, Keyboard, Mic, Radio } from "@lucide/svelte";
  import { onMount } from "svelte";
  import { api } from "../api";
  import { t } from "../i18n";
  import type { AudioActivationMode, AudioShortcutAction, AudioShortcutStatus } from "../types";

  let { activationMode = $bindable<AudioActivationMode>("voice_activation") } = $props();
  const modeId = $props.id();

  const rows = [
    { action: "microphone", label: "settings.shortcutMicrophone", icon: Mic },
    { action: "headphones", label: "settings.shortcutHeadphones", icon: Headphones },
    { action: "push_to_talk", label: "settings.pushToTalk", icon: Radio },
  ] as const;
  const errorLabels = {
    invalid: "settings.shortcutInvalid",
    in_use: "settings.shortcutInUse",
    save_failed: "settings.shortcutSaveFailed",
    unavailable: "settings.shortcutUnavailable",
    load_failed: "settings.shortcutLoadFailed",
  } as const;
  const keyNames: Record<string, string> = {
    control: "Ctrl", shift: "Shift", alt: "Alt", super: "Win / ⌘",
    ArrowUp: "↑", ArrowDown: "↓", ArrowLeft: "←", ArrowRight: "→",
    Backquote: "`", Backslash: "\\", BracketLeft: "[", BracketRight: "]",
    Comma: ",", Equal: "=", Minus: "-", Period: ".", Quote: "'", Semicolon: ";", Slash: "/",
  };

  let shortcuts = $state<AudioShortcutStatus | null>(null);
  let recording = $state<AudioShortcutAction | null>(null);
  let candidate = $state<string | null>(null);
  let error = $state<keyof typeof errorLabels | null>(null);
  let saving = $state(false);
  let captureReady = false;
  let captureUpdate = Promise.resolve();

  function applyStatus(status: AudioShortcutStatus) {
    shortcuts = status;
    activationMode = status.mode;
  }

  function setCapture(active: boolean) {
    const update = captureUpdate.then(() => api.setAudioShortcutCapture(active));
    captureUpdate = update.catch(() => {});
    return update;
  }

  function cancelRecording() {
    if (!recording) return;
    recording = null;
    candidate = null;
    captureReady = false;
    void setCapture(false).catch(console.error);
  }

  async function record(action: AudioShortcutAction) {
    if (recording === action) {
      cancelRecording();
      return;
    }
    recording = action;
    candidate = null;
    error = null;
    captureReady = false;
    try {
      await setCapture(true);
      if (recording === action) captureReady = true;
    } catch {
      if (recording === action) {
        cancelRecording();
        error = "unavailable";
      }
    }
  }

  function receive(accelerator: string) {
    if (recording && captureReady && !saving) {
      candidate = accelerator;
      error = null;
    }
  }

  function captureKey(event: KeyboardEvent) {
    if (!recording) return;
    const modified = event.ctrlKey || event.altKey || event.metaKey;
    if (!modified && (event.key === "Tab" || event.key === "Enter")) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.key === "Escape" && !modified) {
      cancelRecording();
      return;
    }
    if (event.repeat || event.isComposing || /^(Control|Alt|Shift|Meta)(Left|Right)$/.test(event.code)) return;
    if ((recording !== "push_to_talk" && !modified && !/^F(?:[1-9]|1[0-2])$/.test(event.code))
      || !event.code || event.code === "Unidentified") {
      error = "invalid";
      candidate = null;
      return;
    }
    receive([
      ...(event.ctrlKey ? ["Control"] : []),
      ...(event.altKey ? ["Alt"] : []),
      ...(event.shiftKey ? ["Shift"] : []),
      ...(event.metaKey ? ["Super"] : []),
      event.code,
    ].join("+"));
  }

  async function save(action: AudioShortcutAction, accelerator: string | null) {
    saving = true;
    error = null;
    try {
      applyStatus(await api.setAudioShortcut(action, accelerator));
      cancelRecording();
    } catch (reason) {
      error = typeof reason === "string" && Object.hasOwn(errorLabels, reason)
        ? (reason as keyof typeof errorLabels)
        : "save_failed";
      // Refresh status in case the OS refused to restore a previously registered key.
      const current = await api.getAudioShortcuts().catch(() => null);
      if (current) applyStatus(current);
    } finally {
      saving = false;
    }
  }

  async function changeMode(event: Event & { currentTarget: HTMLSelectElement }) {
    const select = event.currentTarget;
    const mode = select.value as AudioActivationMode;
    select.value = activationMode;
    cancelRecording();
    saving = true;
    error = null;
    try {
      applyStatus(await api.setAudioActivationMode(mode));
    } catch (reason) {
      console.error("Could not save audio activation mode:", reason);
      error = "save_failed";
    } finally {
      select.value = activationMode;
      saving = false;
    }
  }

  function displayKeys(accelerator: string) {
    const parts = accelerator.split("+");
    const key = parts.pop() ?? "";
    return [
      ...parts.map((modifier) => keyNames[modifier.toLowerCase()] ?? modifier),
      keyNames[key] ?? key.replace(/^(Key|Digit)(?=[A-Z0-9]$)/, "").replace(/^Numpad/, "Num "),
    ];
  }

  onMount(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void api.onAudioShortcutCaptured(receive).then(async (unsubscribe) => {
      if (disposed) {
        unsubscribe();
        return;
      }
      unlisten = unsubscribe;
      const bindings = await api.getAudioShortcuts();
      if (!disposed) applyStatus(bindings);
    }).catch((reason) => {
      console.error("Could not load audio shortcuts:", reason);
      if (!disposed) error = "load_failed";
    });
    window.addEventListener("keydown", captureKey, true);
    window.addEventListener("blur", cancelRecording);
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener("keydown", captureKey, true);
      window.removeEventListener("blur", cancelRecording);
      cancelRecording();
    };
  });
</script>

<section class="shortcuts">
  <h4><Keyboard size={18} aria-hidden="true" /> {t("settings.audioShortcuts")}</h4>
  {#if shortcuts}
    <div class="activation-control">
      <label for={modeId}>{t("settings.audioActivationMode")}</label>
      <select id={modeId} value={activationMode} disabled={saving} onchange={changeMode}>
        <option value="voice_activation">{t("settings.voiceActivation")}</option>
        <option value="push_to_talk">{t("settings.pushToTalk")}</option>
      </select>
    </div>
    {#if shortcuts.available}
      <p class="shortcut-hint">{t("settings.shortcutBackground")}</p>
    {:else}
      <p class="shortcut-error" role="status">{t("settings.shortcutUnavailable")}</p>
    {/if}
    {#if activationMode === "push_to_talk" && !shortcuts.push_to_talk.active}
      <p class="shortcut-hint" role="status">{t("settings.pushToTalkNeedsKey")}</p>
    {/if}
    {#each rows as row (row.action)}
      {@const binding = shortcuts[row.action]}
      {@const isRecording = recording === row.action}
      {@const shown = isRecording ? candidate : binding.accelerator}
      <div class="shortcut-row">
        <div class="shortcut-description">
          <div class="shortcut-label"><row.icon size={16} aria-hidden="true" /> {t(row.label)}</div>
          <div class="shortcut-value" aria-live="polite">
            {#if shown}
              {#each displayKeys(shown) as key}
                <kbd>{key}</kbd>
              {/each}
              {#if !isRecording && !binding.active && (row.action !== "push_to_talk" || activationMode === "push_to_talk")}
                <span class="shortcut-inactive">{t("settings.shortcutInactive")}</span>
              {/if}
            {:else}
              {t(isRecording ? "settings.shortcutPressKeys" : "settings.shortcutUnassigned")}
            {/if}
          </div>
        </div>
        <div class="shortcut-actions">
          {#if isRecording && candidate}
            <button type="button" class="shortcut-save" disabled={saving} onclick={() => save(row.action, candidate)}>
              {t("settings.shortcutSave")}
            </button>
          {/if}
          <button
            type="button"
            disabled={saving || !shortcuts.available}
            aria-label={`${t(isRecording ? "common.cancel" : "settings.shortcutChange")} · ${t(row.label)}`}
            onclick={() => record(row.action)}
          >
            {t(isRecording ? "common.cancel" : "settings.shortcutChange")}
          </button>
          {#if binding.accelerator && !recording}
            <button
              type="button"
              disabled={saving}
              aria-label={`${t("settings.shortcutClear")} · ${t(row.label)}`}
              onclick={() => save(row.action, null)}
            >
              {t("settings.shortcutClear")}
            </button>
          {/if}
        </div>
        {#if row.action === "push_to_talk" && isRecording}
          <p class="shortcut-hint">{t("settings.pushToTalkKeyHint")}</p>
        {/if}
      </div>
    {/each}
  {:else if !error}
    <p class="shortcut-hint">{t("common.loading")}</p>
  {/if}
  {#if error}
    <p class="shortcut-error" role="alert">{t(errorLabels[error])}</p>
  {/if}
</section>

<style>
  .shortcuts {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px;
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
  }

  h4,
  .shortcut-label {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0;
    color: var(--text-primary);
    font-weight: 600;
  }

  h4 {
    font-size: 0.95rem;
  }

  .shortcut-hint,
  .shortcut-error {
    margin: 0;
    font-size: 0.82rem;
    color: var(--text-muted);
  }

  .activation-control {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
    font-size: 0.85rem;
  }

  select {
    padding: 6px 8px;
    border: 1px solid var(--border-color);
    border-radius: var(--border-radius);
    background: var(--bg-primary);
    color: var(--text-primary);
  }

  .shortcut-row > .shortcut-hint {
    flex-basis: 100%;
  }

  .shortcut-error,
  .shortcut-inactive {
    color: var(--danger-color);
  }

  .shortcut-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px 16px;
    padding-top: 12px;
    border-top: 1px solid var(--border-color);
    font-size: 0.85rem;
  }

  .shortcut-value,
  .shortcut-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 5px;
  }

  .shortcut-value {
    margin-top: 6px;
    min-height: 22px;
    color: var(--text-muted);
  }

  kbd {
    padding: 2px 6px;
    border: 1px solid var(--border-color);
    border-radius: 4px;
    background: var(--bg-tertiary);
    color: var(--text-primary);
    font-size: 0.78rem;
  }

  button {
    padding: 5px 9px;
    min-height: 32px;
    color: var(--text-primary);
    background: var(--bg-tertiary);
    border: 1px solid var(--border-color);
    border-radius: var(--border-radius);
    cursor: pointer;
  }

  button:hover:not(:disabled) {
    border-color: var(--accent-primary);
  }

  button:focus-visible {
    outline: 2px solid var(--accent-primary);
    outline-offset: 2px;
  }

  button:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .shortcut-save {
    border-color: var(--accent-primary);
  }
</style>
