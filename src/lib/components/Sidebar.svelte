<script lang="ts">
  import { Check, Clipboard, HeadphoneOff, Headphones, Mic, MicOff, Phone, PhoneOff, Settings, Trash2, UserPlus, Volume2, X } from "@lucide/svelte";
  import type { UserProfile, Contact, RoomState, ContextMenuItem, NodeNetworkStatus } from "../types";
  import { api } from "../api";
  import { t } from "../i18n";
  import Avatar from "./Avatar.svelte";
  import ContextMenu from "./ContextMenu.svelte";

  let {
    profile,
    contacts,
    roomState,
    networkStatus = null,
    unreadCounts = {},
    activeChatId = $bindable(),
    isMuted = $bindable(),
    isDeafened = $bindable(),
    onOpenSettings,
    onJoinRoom,
    onLeaveRoom,
    onAddContact,
    onDirectCall,
  }: {
    profile: UserProfile | null;
    contacts: Contact[];
    roomState: RoomState | null;
    networkStatus?: NodeNetworkStatus | null;
    unreadCounts?: Record<string, number>;
    activeChatId: string;
    isMuted: boolean;
    isDeafened: boolean;
    onOpenSettings: () => void;
    onJoinRoom: (roomId: string) => Promise<boolean>;
    onLeaveRoom: () => void;
    onAddContact: (nodeId: string) => Promise<boolean>;
    onDirectCall: (nodeId: string) => void;
  } = $props();

  let nodeStatusInfo = $derived.by(() => {
    const s = networkStatus;
    if (!s || s.status === "Starting") {
      return { label: t("common.connecting"), tone: "connecting", title: "" };
    }
    if (s.status === "Error" || (s.last_error && !s.relay_connected && !s.is_online)) {
      return { label: t("common.error"), tone: "error", title: s.last_error || "" };
    }
    if (s.relay_connected) {
      return {
        label: `${t("common.connected")} (Relay)`,
        tone: "online",
        title: s.home_relay_url || "",
      };
    }
    if (s.is_online) {
      return { label: t("common.online"), tone: "online", title: "" };
    }
    if (s.status === "Running") {
      return { label: t("common.connecting"), tone: "connecting", title: "" };
    }
    return { label: t("common.offline"), tone: "error", title: s.last_error || "" };
  });

  let targetRoomInput = $state("");
  let joiningRoom = $state(false);
  let showAddContactModal = $state(false);
  let newContactNodeId = $state("");
  let addingContact = $state(false);
  let copyFeedback = $state(false);
  let isEditingNickname = $state(false);
  let nicknameDraft = $state("");

  // Context Menu & Remove Contact State
  let contextMenuState = $state<{ x: number; y: number; items: ContextMenuItem[] } | null>(null);
  let contactToRemove = $state<Contact | null>(null);
  let isRemovingContact = $state(false);

  // Mobile touch long-press context menu
  let touchTimer: any = null;
  let touchStartPos = { x: 0, y: 0 };
  let touchMoved = false;

  function handleContactTouchStart(e: TouchEvent, contact: Contact) {
    handleContactTouchEnd();
    if (e.touches.length !== 1) return;
    touchMoved = false;
    const touch = e.touches[0];
    touchStartPos = { x: touch.clientX, y: touch.clientY };

    touchTimer = setTimeout(() => {
      touchTimer = null;
      if (!touchMoved) {
        const syntheticEvent = {
          clientX: touchStartPos.x,
          clientY: touchStartPos.y,
          preventDefault: () => {},
          stopPropagation: () => {},
        } as unknown as MouseEvent;
        handleContactContextMenu(syntheticEvent, contact);
        if (typeof navigator !== "undefined" && navigator.vibrate) {
          navigator.vibrate(40);
        }
      }
    }, 450);
  }

  function handleContactTouchMove(e: TouchEvent) {
    if (!touchTimer) return;
    const touch = e.touches[0];
    const dx = Math.abs(touch.clientX - touchStartPos.x);
    const dy = Math.abs(touch.clientY - touchStartPos.y);
    if (dx > 10 || dy > 10) {
      touchMoved = true;
      clearTimeout(touchTimer);
      touchTimer = null;
    }
  }

  function handleContactTouchEnd() {
    if (touchTimer) {
      clearTimeout(touchTimer);
      touchTimer = null;
    }
  }

  function handleContactContextMenu(e: MouseEvent, contact: Contact) {
    e.preventDefault();
    e.stopPropagation();

    const items: ContextMenuItem[] = [
      {
        label: t("sidebar.startCall"),
        icon: Phone,
        action: () => onDirectCall(contact.node_id),
      },
      {
        label: t("sidebar.copyUserId"),
        icon: Clipboard,
        action: async () => {
          try {
            await navigator.clipboard.writeText(contact.node_id);
          } catch (err) {
            console.error("Failed to copy user ID:", err);
          }
        },
      },
      {
        separator: true,
        label: "",
        action: () => {},
      },
      {
        label: t("sidebar.removeContact"),
        icon: Trash2,
        danger: true,
        action: () => {
          contactToRemove = contact;
        },
      },
    ];

    contextMenuState = {
      x: e.clientX,
      y: e.clientY,
      items,
    };
  }

  async function handleConfirmRemoveContact() {
    if (!contactToRemove) return;
    isRemovingContact = true;
    try {
      await api.deleteContact(contactToRemove.node_id);
      if (activeChatId === contactToRemove.node_id) {
        activeChatId = "lobby";
      }
      contactToRemove = null;
    } catch (err) {
      console.error("Failed to remove contact:", err);
    } finally {
      isRemovingContact = false;
    }
  }

  function formatShortId(id: string): string {
    if (!id) return "";
    return id.length > 20 ? `${id.slice(0, 10)}...${id.slice(-8)}` : id;
  }

  function copyNodeId() {
    if (!profile?.node_id) return;
    navigator.clipboard.writeText(profile.node_id);
    copyFeedback = true;
    setTimeout(() => {
      copyFeedback = false;
    }, 2000);
  }

  async function toggleMute() {
    const next = !isMuted;
    isMuted = next;
    await api.setMute(next);
  }

  async function toggleDeafen() {
    const next = !isDeafened;
    isDeafened = next;
    await api.setDeafen(next);
  }

  async function handleJoinRoom() {
    const roomId = targetRoomInput.trim();
    if (!roomId || joiningRoom) return;
    joiningRoom = true;
    try {
      if (await onJoinRoom(roomId)) targetRoomInput = "";
    } finally {
      joiningRoom = false;
    }
  }

  async function handleAddContactSubmit() {
    const nodeId = newContactNodeId.trim();
    if (!nodeId || addingContact) return;
    addingContact = true;
    try {
      if (await onAddContact(nodeId)) {
        newContactNodeId = "";
        showAddContactModal = false;
      }
    } finally {
      addingContact = false;
    }
  }

  function startEditNickname() {
    nicknameDraft = profile?.nickname || "";
    isEditingNickname = true;
  }

  async function saveNickname() {
    if (nicknameDraft.trim() && profile) {
      await api.updateProfile(nicknameDraft.trim(), profile.avatar_hash);
      profile.nickname = nicknameDraft.trim();
    }
    isEditingNickname = false;
  }
</script>

<aside class="sidebar">
  <!-- Top: App Branding & Status -->
  <div class="sidebar-header">
    <div class="brand">
      <img src="/app-icon.png" alt="VoxP2P" class="brand-logo" />
      <span class="brand-sub node-status-line" title={nodeStatusInfo.title}>
        <span class="status-dot {nodeStatusInfo.tone}"></span>
        <span>{nodeStatusInfo.label}</span>
      </span>
    </div>
    <button class="icon-btn" title={t("sidebar.settingsTooltip")} aria-label={t("sidebar.settingsTooltip")} onclick={onOpenSettings}>
      <Settings size={19} aria-hidden="true" />
    </button>
  </div>

  <!-- Room Management Section -->
  <div class="sidebar-section">
    <div class="section-title">{t("sidebar.voiceRoom")}</div>
    {#if roomState}
      <div
        class="active-room-card"
        class:active={activeChatId === roomState.room_id}
        role="button"
        tabindex="0"
        onclick={() => (activeChatId = roomState.room_id)}
        onkeydown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            activeChatId = roomState.room_id;
          }
        }}
      >
        <div class="room-info">
          <span class="room-icon"><Volume2 size={18} aria-hidden="true" /></span>
          <div class="room-details">
            <span class="room-name">{roomState.room_id.startsWith("call_") ? t("sidebar.directCall") : roomState.room_name || roomState.room_id}</span>
            <span class="room-meta">{roomState.room_id.startsWith("call_") ? t("sidebar.privateCallMeta") : t("sidebar.peersConnected", { count: roomState.peers.length })}</span>
          </div>
        </div>
        {#if (unreadCounts[roomState.room_id] ?? 0) > 0}
          <span class="unread-badge">{unreadCounts[roomState.room_id] > 99 ? "99+" : unreadCounts[roomState.room_id]}</span>
        {/if}
        <button
          class="leave-btn"
          title={t("sidebar.leaveRoomTooltip")}
          aria-label={t("sidebar.leaveRoomTooltip")}
          onclick={(e) => {
            e.stopPropagation();
            onLeaveRoom();
          }}
        >
          <PhoneOff size={16} aria-hidden="true" />
        </button>
      </div>
    {:else}
      <div class="join-room-row">
        <input
          type="text"
          class="sidebar-input"
          placeholder={t("sidebar.roomInputPlaceholder")}
          bind:value={targetRoomInput}
          disabled={joiningRoom}
          onkeydown={(e) => e.key === "Enter" && handleJoinRoom()}
        />
        <button class="sidebar-action-btn" onclick={handleJoinRoom} disabled={joiningRoom}>{t("sidebar.join")}</button>
      </div>
    {/if}
  </div>

  <!-- Contacts List -->
  <div class="sidebar-section contacts-section">
    <div class="section-header-row">
      <span class="section-title">{t("sidebar.directContacts", { count: contacts.length })}</span>
      <button class="add-contact-btn" title={t("sidebar.addContact")} onclick={() => (showAddContactModal = true)}>
        <UserPlus size={14} aria-hidden="true" />
        {t("sidebar.addContact")}
      </button>
    </div>

    <div class="contacts-list">
      {#if contacts.length === 0}
        <div class="empty-state">{t("sidebar.noContacts")}</div>
      {:else}
        {#each contacts as contact}
          <div
            class="contact-item"
            class:active={activeChatId === contact.node_id}
            role="button"
            tabindex="0"
            onclick={() => (activeChatId = contact.node_id)}
            oncontextmenu={(e) => handleContactContextMenu(e, contact)}
            ontouchstart={(e) => handleContactTouchStart(e, contact)}
            ontouchmove={handleContactTouchMove}
            ontouchend={handleContactTouchEnd}
            ontouchcancel={handleContactTouchEnd}
            onkeydown={(e) => {
              if (e.key === "Enter" || e.key === " ") {
                activeChatId = contact.node_id;
              }
            }}
          >
            <div class="contact-avatar">
              <Avatar
                hash={contact.avatar_path}
                nickname={contact.nickname}
                size={32}
              />
              <span class="online-indicator"></span>
            </div>
            <div class="contact-info">
              <span class="contact-name">{contact.nickname}</span>
              <span class="contact-id">{formatShortId(contact.node_id)}</span>
            </div>
            {#if (unreadCounts[contact.node_id] ?? 0) > 0}
              <span class="unread-badge">{unreadCounts[contact.node_id] > 99 ? "99+" : unreadCounts[contact.node_id]}</span>
            {/if}
            <button
              class="quick-call-btn"
              title={t("sidebar.startCall")}
              aria-label={t("sidebar.startCall")}
              onclick={(e) => {
                e.stopPropagation();
                onDirectCall(contact.node_id);
              }}
            >
              <Phone size={16} aria-hidden="true" />
            </button>
          </div>
        {/each}
      {/if}
    </div>
  </div>

  <!-- Bottom: User Profile Badge -->
  <div class="user-profile-badge">
    <div class="user-avatar-wrap">
      <div
        class="user-avatar"
        onclick={onOpenSettings}
        role="button"
        tabindex="0"
        onkeydown={(e) => e.key === "Enter" && onOpenSettings()}
        title={t("sidebar.profileSettingsTooltip")}
      >
        <Avatar
          hash={profile?.avatar_hash}
          nickname={profile?.nickname}
          size={38}
        />
      </div>
      <span class="online-indicator {nodeStatusInfo.tone}" title={nodeStatusInfo.label}></span>
    </div>

    <div class="user-info">
      {#if isEditingNickname}
        <input
          class="nickname-edit-input"
          bind:value={nicknameDraft}
          onblur={saveNickname}
          onkeydown={(e) => e.key === "Enter" && saveNickname()}
        />
      {:else}
        <button
          type="button"
          class="user-nickname-btn"
          title={t("sidebar.clickToEditNickname")}
          onclick={startEditNickname}
        >
          {profile?.nickname || t("common.connecting")}
        </button>
      {/if}
      <button
        type="button"
        class="user-id-btn"
        title={t("sidebar.clickToCopyId")}
        onclick={copyNodeId}
      >
        <span class="user-id">{formatShortId(profile?.node_id || "")}</span>
        <span class="copy-icon">{#if copyFeedback}<Check size={12} aria-hidden="true" />{:else}<Clipboard size={12} aria-hidden="true" />{/if}</span>
      </button>
    </div>

    <div class="audio-toggles">
      <button
        class="toggle-btn"
        class:active={isMuted}
        title={isMuted ? t("sidebar.unmuteMic") : t("sidebar.muteMic")}
        aria-label={t("sidebar.muteMic")}
        aria-pressed={isMuted}
        onclick={toggleMute}
      >
        {#if isMuted}<MicOff size={19} aria-hidden="true" />{:else}<Mic size={19} aria-hidden="true" />{/if}
      </button>
      <button
        class="toggle-btn"
        class:active={isDeafened}
        title={isDeafened ? t("sidebar.undeafenAudio") : t("sidebar.deafenAudio")}
        aria-label={t("sidebar.deafenAudio")}
        aria-pressed={isDeafened}
        onclick={toggleDeafen}
      >
        {#if isDeafened}<HeadphoneOff size={19} aria-hidden="true" />{:else}<Headphones size={19} aria-hidden="true" />{/if}
      </button>
    </div>
  </div>
</aside>

<!-- Add Contact Modal -->
{#if showAddContactModal}
  <div
    class="modal-backdrop"
    onclick={(e) => { if (e.target === e.currentTarget) showAddContactModal = false; }}
    onkeydown={(e) => e.key === "Escape" && (showAddContactModal = false)}
    role="dialog"
    aria-modal="true"
    tabindex="-1"
  >
    <div class="modal-card" role="document">
      <div class="modal-header">
        <h4>{t("sidebar.addContactModalTitle")}</h4>
        <button class="modal-close-btn" onclick={() => (showAddContactModal = false)} aria-label={t("common.close")}><X size={18} aria-hidden="true" /></button>
      </div>
      <div class="modal-body">
        <label for="contact-input-id">{t("sidebar.addContactInputLabel")}</label>
        <input
          id="contact-input-id"
          type="text"
          class="modal-input"
          placeholder={t("sidebar.addContactPlaceholder")}
          bind:value={newContactNodeId}
          disabled={addingContact}
          onkeydown={(e) => e.key === "Enter" && handleAddContactSubmit()}
        />
      </div>
      <div class="modal-footer">
        <button class="btn-cancel" onclick={() => (showAddContactModal = false)}>{t("common.cancel")}</button>
        <button class="btn-primary" onclick={handleAddContactSubmit} disabled={addingContact}>{t("sidebar.addContactSubmit")}</button>
      </div>
    </div>
  </div>
{/if}

{#if contextMenuState}
  <ContextMenu
    x={contextMenuState.x}
    y={contextMenuState.y}
    items={contextMenuState.items}
    onClose={() => (contextMenuState = null)}
  />
{/if}

{#if contactToRemove}
  <div
    class="confirm-modal-backdrop"
    onclick={() => (contactToRemove = null)}
    onkeydown={(e) => e.key === "Escape" && (contactToRemove = null)}
    role="presentation"
  >
    <div
      class="confirm-modal-card"
      onclick={(e) => e.stopPropagation()}
      onkeydown={(e) => e.stopPropagation()}
      role="dialog"
      aria-modal="true"
      tabindex="-1"
    >
      <h4>{t("sidebar.removeContactModalTitle")}</h4>
      <p>
        {t("sidebar.removeContactModalConfirm", { name: contactToRemove.nickname, id: formatShortId(contactToRemove.node_id) })}
      </p>
      <div class="confirm-modal-actions">
        <button class="btn-cancel-modal" onclick={() => (contactToRemove = null)} disabled={isRemovingContact}>
          {t("common.cancel")}
        </button>
        <button class="btn-danger-modal" onclick={handleConfirmRemoveContact} disabled={isRemovingContact}>
          {isRemovingContact ? t("sidebar.removeContactRemoving") : t("sidebar.removeContact")}
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  .sidebar {
    width: 320px;
    min-width: 320px;
    height: 100vh;
    background-color: var(--bg-secondary);
    border-right: var(--border-width) solid var(--border-color);
    display: flex;
    flex-direction: column;
    overflow: hidden;
    user-select: none;
  }

  @media (max-width: 768px) {
    .sidebar {
      width: 100%;
      min-width: 0;
      height: 100%;
      border-right: none;
    }
  }

  .sidebar-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 16px;
    border-bottom: var(--border-width) solid var(--border-color);
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .brand-logo {
    width: 32px;
    height: 32px;
    object-fit: cover;
  }

  .brand-sub {
    font-size: 0.72rem;
    color: var(--text-muted);
  }

  .icon-btn {
    background: transparent;
    border: none;
    color: var(--text-muted);
    font-size: 1.15rem;
    cursor: pointer;
    min-width: 44px;
    min-height: 44px;
    padding: 8px;
    border-radius: var(--border-radius);
    display: flex;
    align-items: center;
    justify-content: center;
    transition: background 0.15s;
  }

  .icon-btn:hover {
    background: var(--bg-tertiary);
    color: var(--text-primary);
  }

  .sidebar-section {
    padding: 14px 16px;
    border-bottom: var(--border-width) solid var(--border-color);
  }

  .section-title {
    font-size: 0.72rem;
    font-weight: 700;
    color: var(--text-muted);
    letter-spacing: 0.06em;
    margin-bottom: 8px;
    display: block;
  }

  .active-room-card {
    display: flex;
    align-items: center;
    justify-content: space-between;
    background: var(--bg-tertiary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 10px 12px;
    cursor: pointer;
    transition: all 0.15s ease;
  }

  .active-room-card:hover, .active-room-card.active {
    border-color: var(--accent-primary);
  }

  .room-info {
    display: flex;
    align-items: center;
    gap: 10px;
    flex: 1;
    overflow: hidden;
  }

  .room-icon {
    display: flex;
    color: var(--accent-primary);
    flex-shrink: 0;
  }

  .room-details {
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .room-name {
    font-weight: 600;
    font-size: 0.9rem;
    color: var(--text-primary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .room-meta {
    font-size: 0.75rem;
    color: var(--online-status-color);
  }

  .leave-btn {
    background: transparent;
    border: none;
    color: var(--danger-color);
    font-size: 1.1rem;
    cursor: pointer;
    min-width: 44px;
    min-height: 44px;
    padding: 8px;
    border-radius: 4px;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .leave-btn:hover {
    background: var(--bg-primary);
  }

  .join-room-row {
    display: flex;
    gap: 8px;
  }

  .sidebar-input {
    min-width: 0;
    flex: 1;
    background: var(--bg-primary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 7px 10px;
    color: var(--text-primary);
    font-size: 0.82rem;
  }

  .sidebar-input:focus {
    outline: none;
    border-color: var(--accent-primary);
  }

  .sidebar-action-btn {
    background: var(--accent-primary);
    color: #ffffff;
    border: none;
    border-radius: var(--border-radius);
    padding: 7px 14px;
    font-size: 0.82rem;
    font-weight: 600;
    cursor: pointer;
    white-space: nowrap;
    flex-shrink: 0;
    min-width: max-content;
  }

  .sidebar-action-btn:hover {
    background: var(--accent-hover);
  }

  .contacts-section {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    border-bottom: none;
  }

  .section-header-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 8px;
  }

  .add-contact-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    background: transparent;
    border: none;
    color: var(--accent-primary);
    font-size: 0.78rem;
    font-weight: 600;
    cursor: pointer;
  }

  .add-contact-btn:hover {
    color: var(--accent-hover);
  }

  .contacts-list {
    flex: 1;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .empty-state {
    font-size: 0.8rem;
    color: var(--text-muted);
    padding: 16px 0;
    text-align: center;
  }

  .contact-item {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px;
    min-height: 44px;
    box-sizing: border-box;
    border-radius: var(--border-radius);
    cursor: pointer;
    transition: background 0.15s;
    user-select: none;
    -webkit-user-select: none;
    -webkit-tap-highlight-color: transparent;
  }

  .contact-item:hover {
    background: var(--bg-tertiary);
  }

  .contact-item.active {
    background: var(--surface-card);
    border: var(--border-width) solid var(--border-color);
  }

  .contact-avatar {
    width: 32px;
    height: 32px;
    border-radius: 50%;
    background: var(--bg-tertiary);
    color: var(--text-primary);
    display: flex;
    align-items: center;
    justify-content: center;
    font-weight: 700;
    font-size: 0.85rem;
    position: relative;
    flex-shrink: 0;
  }

  .online-indicator {
    position: absolute;
    bottom: -1px;
    right: -1px;
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--online-status-color);
    border: 2px solid var(--bg-secondary);
  }

  .online-indicator.connecting {
    background: #f59e0b;
  }

  .online-indicator.error {
    background: var(--danger-color);
  }

  .node-status-line {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }

  .status-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex-shrink: 0;
    background: var(--online-status-color);
  }

  .status-dot.connecting {
    background: #f59e0b;
  }

  .status-dot.error {
    background: var(--danger-color);
  }

  .unread-badge {
    min-width: 18px;
    height: 18px;
    padding: 0 5px;
    border-radius: 999px;
    background: var(--accent-primary);
    color: #ffffff;
    font-size: 0.7rem;
    font-weight: 700;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .contact-info {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .contact-name {
    font-size: 0.88rem;
    font-weight: 500;
    color: var(--text-primary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .contact-id {
    display: block;
    font-size: 0.72rem;
    color: var(--text-muted);
    font-family: monospace;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .quick-call-btn {
    background: transparent;
    border: none;
    color: var(--text-muted);
    font-size: 1.1rem;
    opacity: 0.75;
    cursor: pointer;
    min-width: 44px;
    min-height: 44px;
    padding: 8px;
    border-radius: var(--border-radius);
    display: flex;
    align-items: center;
    justify-content: center;
    transition: all 0.15s ease;
  }

  .quick-call-btn:hover {
    opacity: 1;
    background: var(--bg-tertiary);
  }

  .user-profile-badge {
    background: var(--bg-primary);
    border-top: var(--border-width) solid var(--border-color);
    padding: 12px 14px;
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .user-avatar-wrap {
    position: relative;
    flex-shrink: 0;
  }

  .user-avatar {
    width: 38px;
    height: 38px;
    border-radius: 50%;
    background: var(--accent-primary);
    color: #ffffff;
    display: flex;
    align-items: center;
    justify-content: center;
    font-weight: 700;
    font-size: 0.95rem;
    overflow: hidden;
    cursor: pointer;
    transition: transform 0.15s ease;
  }

  .user-avatar:hover {
    transform: scale(1.05);
  }

  .user-info {
    flex: 1;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }

  .user-nickname-btn {
    background: transparent;
    border: none;
    padding: 0;
    text-align: left;
    font-weight: 600;
    font-size: 0.88rem;
    color: var(--text-primary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: pointer;
  }

  .user-id-btn {
    background: transparent;
    border: none;
    padding: 0;
    display: flex;
    align-items: center;
    gap: 4px;
    cursor: pointer;
    text-align: left;
  }

  .user-id {
    font-size: 0.7rem;
    color: var(--text-muted);
    font-family: monospace;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .copy-icon {
    font-size: 0.7rem;
    color: var(--text-muted);
  }

  .audio-toggles {
    display: flex;
    gap: 6px;
  }

  .toggle-btn {
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    min-width: 44px;
    min-height: 44px;
    padding: 8px;
    font-size: 1.15rem;
    cursor: pointer;
    color: var(--text-primary);
    display: flex;
    align-items: center;
    justify-content: center;
    transition: all 0.15s ease;
  }

  .toggle-btn:hover {
    background: var(--bg-tertiary);
  }

  .toggle-btn.active {
    background: var(--danger-color);
    border-color: var(--danger-color);
    color: #ffffff;
  }

  .modal-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.6);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 100;
  }

  .modal-card {
    background: var(--bg-primary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    width: 440px;
    max-width: 90vw;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .modal-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 14px 18px;
    border-bottom: var(--border-width) solid var(--border-color);
  }

  .modal-header h4 {
    margin: 0;
    font-size: 1rem;
    color: var(--text-primary);
  }

  .modal-close-btn {
    background: transparent;
    border: none;
    font-size: 1.3rem;
    color: var(--text-muted);
    cursor: pointer;
  }

  .modal-body {
    padding: 18px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .modal-body label {
    font-size: 0.8rem;
    color: var(--text-muted);
  }

  .modal-input {
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 9px 12px;
    color: var(--text-primary);
    font-size: 0.85rem;
    font-family: monospace;
  }

  .modal-input:focus {
    outline: none;
    border-color: var(--accent-primary);
  }

  .modal-footer {
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    padding: 12px 18px;
    border-top: var(--border-width) solid var(--border-color);
    background: var(--bg-secondary);
  }

  .btn-cancel {
    background: transparent;
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 6px 14px;
    color: var(--text-muted);
    cursor: pointer;
  }

  .btn-primary {
    background: var(--accent-primary);
    border: none;
    border-radius: var(--border-radius);
    padding: 6px 16px;
    color: #ffffff;
    font-weight: 600;
    cursor: pointer;
  }

  .confirm-modal-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.65);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 10000;
    backdrop-filter: blur(2px);
  }

  .confirm-modal-card {
    background: var(--surface-card);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 22px 24px;
    width: 90vw;
    max-width: 380px;
    display: flex;
    flex-direction: column;
    gap: 12px;
    box-shadow: 0 12px 36px rgba(0, 0, 0, 0.5);
  }

  .confirm-modal-card h4 {
    margin: 0;
    font-size: 1.1rem;
    color: var(--text-primary);
  }

  .confirm-modal-card p {
    margin: 0;
    font-size: 0.88rem;
    color: var(--text-muted);
    line-height: 1.45;
  }

  .confirm-modal-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 10px;
    margin-top: 8px;
  }

  .btn-cancel-modal {
    background: transparent;
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    color: var(--text-primary);
    padding: 7px 14px;
    font-size: 0.85rem;
    cursor: pointer;
  }

  .btn-cancel-modal:hover:not(:disabled) {
    background: var(--bg-hover);
  }

  .btn-danger-modal {
    background: var(--danger-color, #ef4444);
    border: none;
    border-radius: var(--border-radius);
    color: #ffffff;
    padding: 7px 16px;
    font-size: 0.85rem;
    font-weight: 600;
    cursor: pointer;
  }

  .btn-danger-modal:hover:not(:disabled) {
    opacity: 0.9;
  }

  .btn-danger-modal:disabled,
  .btn-cancel-modal:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
</style>
