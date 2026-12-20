<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { Phone, PhoneOff, Volume2, X } from "@lucide/svelte";
  import type { UserProfile, Contact, RoomState, Message, DirectCallRingPayload, NodeNetworkStatus } from "$lib/types";
  import { initTheme, type ThemeConfig } from "$lib/theme";
  import { api } from "$lib/api";
  import { t, initLocale } from "$lib/i18n";
  import Sidebar from "$lib/components/Sidebar.svelte";
  import CallView from "$lib/components/CallView.svelte";
  import ChatView from "$lib/components/ChatView.svelte";
  import SettingsModal from "$lib/components/SettingsModal.svelte";
  import Avatar from "$lib/components/Avatar.svelte";

  let currentTheme = $state<ThemeConfig>(initTheme());
  let profile = $state<UserProfile | null>(null);
  let contacts = $state<Contact[]>([]);
  let dmRequests = $state<string[]>([]);
  let roomState = $state<RoomState | null>(null);
  let networkStatus = $state<NodeNetworkStatus | null>(null);
  let unreadCounts = $state<Record<string, number>>({});
  let activeChatId = $state<string>("lobby");
  let messages = $state<Message[]>([]);
  const historyPageSize = 50;
  let historyCursor: Pick<Message, "id" | "timestamp"> | null = null;
  let historyGeneration = 0;
  let historyHasMore = $state(false);
  let historyLoading = $state(false);
  let audioLevels = $state<Record<string, number>>({});
  let isMuted = $state<boolean>(false);
  let isDeafened = $state<boolean>(false);
  let showSettingsModal = $state<boolean>(false);
  let incomingCall = $state<DirectCallRingPayload | null>(null);
  type OutgoingCall = {
    peerId: string;
    localId: string | null;
    roomId: string | null;
    ring: DirectCallRingPayload | null;
    resolving: boolean;
  };
  let outgoingCall: OutgoingCall | null = null;
  let isMobile = $state<boolean>(false);
  let isDrawerOpen = $state<boolean>(false);
  let permissionWarning = $state<string | null>(null);
  type ActionErrorKey =
    | "notifications.addContactFailed"
    | "notifications.joinRoomFailed"
    | "notifications.startCallFailed"
    | "notifications.acceptCallFailed"
    | "notifications.leaveCallFailed";
  let actionError = $state<{ key: ActionErrorKey; detail: string } | null>(null);
  let mobileTab = $state<"chats" | "call" | "contacts" | "settings">("chats");
  let settingsInitialTab = $state<"account" | "audio" | "network" | "theme" | "sync" | "language" | "guide">("audio");

  async function checkMicPermissionOrAlert(): Promise<boolean> {
    const granted = await api.requestMicPermission();
    if (!granted) {
      permissionWarning = t("notifications.micPermissionDesc");
      return false;
    }
    return true;
  }

  $effect(() => {
    if (activeChatId && isMobile) {
      isDrawerOpen = false;
    }
  });

  function reportActionError(key: ActionErrorKey, error: unknown) {
    console.error(key, error);
    const detail = error instanceof Error ? error.message : typeof error === "string" ? error : "";
    actionError = { key, detail: detail.trim() };
  }

  let swipeStart: Touch | null = null;

  function handleTouchStart(e: TouchEvent) {
    swipeStart = isMobile && e.touches.length === 1 && (window.visualViewport?.scale ?? 1) <= 1
      ? e.touches[0]
      : null;
  }

  function handleTouchEnd(e: TouchEvent) {
    const start = swipeStart;
    swipeStart = null;
    if (!start || !isMobile || e.touches.length || e.changedTouches.length !== 1) return;
    if ((window.visualViewport?.scale ?? 1) > 1) return;
    const end = e.changedTouches[0];
    if (end.identifier !== start.identifier) return;
    const deltaX = end.clientX - start.clientX;
    const deltaY = end.clientY - start.clientY;

    if (Math.abs(deltaX) > 60 && Math.abs(deltaY) < 60) {
      const tabs = ["chats", "call", "contacts", "settings"] as const;
      const nextTab = tabs[tabs.indexOf(mobileTab) + (deltaX < 0 ? 1 : -1)];
      if (nextTab) mobileTab = nextTab;
    }
  }

  function openSettings(tab: "account" | "audio" | "network" | "theme" | "sync" | "language" | "guide" = "audio") {
    settingsInitialTab = tab;
    showSettingsModal = true;
  }

  onMount(() => {
    // 0. Initialize Language (i18n)
    initLocale().catch(console.error);

    // Disable default WebView right-click context menu
    const handleContextMenu = (e: MouseEvent) => {
      e.preventDefault();
    };
    window.addEventListener("contextmenu", handleContextMenu);

    // Responsive viewport check
    const checkViewport = () => {
      isMobile = window.innerWidth < 768;
    };
    checkViewport();
    window.addEventListener("resize", checkViewport);

    // 1. Initialize Theme
    currentTheme = initTheme();

    // 2. Fetch Initial User Profile
    api.getMyProfile().then((p) => {
      profile = p;
    }).catch(console.error);

    // 3. Fetch Contacts
    loadContacts();

    // 4. Fetch Room State & Network Status
    api.getRoomState().then((r) => {
      roomState = r;
      if (r) {
        activeChatId = r.room_id;
      }
    }).catch(console.error);

    api.getNetworkStatus().then((s) => {
      networkStatus = s;
    }).catch(console.error);

    // 5. Register Event Listeners
    let unlistenLevels: (() => void) | undefined;
    let unlistenHost: (() => void) | undefined;
    let unlistenPeers: (() => void) | undefined;
    let unlistenChat: (() => void) | undefined;
    let unlistenChatDelivered: (() => void) | undefined;
    let unlistenIncomingCall: (() => void) | undefined;
    let unlistenSyncImport: (() => void) | undefined;
    let unlistenProfileUpdated: (() => void) | undefined;
    let unlistenContactsUpdated: (() => void) | undefined;
    let unlistenDmRequests: (() => void) | undefined;
    let unlistenChatEdited: (() => void) | undefined;
    let unlistenChatDeleted: (() => void) | undefined;
    let unlistenMuteToggled: (() => void) | undefined;
    let unlistenDeafenToggled: (() => void) | undefined;
    let unlistenRoomLeft: (() => void) | undefined;
    let unlistenNodeStatus: (() => void) | undefined;

    api.onAudioLevels((levels) => {
      audioLevels = levels;
    }).then((u) => (unlistenLevels = u));

    api.onHostChanged((payload) => {
      if (roomState && roomState.room_id === payload.room_id) {
        roomState.host_node_id = payload.new_host_id;
        for (const peer of roomState.peers) {
          peer.is_host = peer.node_id === payload.new_host_id;
        }
      }
    }).then((u) => (unlistenHost = u));

    api.onPeersUpdated((newState) => {
      roomState = newState;
    }).then((u) => (unlistenPeers = u));

    api.onChatMessage((msg) => {
      handleIncomingMessage(msg);
    }).then((u) => (unlistenChat = u));

    api.onNodeStatusChanged((s) => {
      networkStatus = s;
    }).then((u) => (unlistenNodeStatus = u));

    api.onChatMessageDelivered((payload) => {
      handleMessageDelivered(payload.message_id);
    }).then((u) => (unlistenChatDelivered = u));

    api.onIncomingCall(receiveCallRing).then((u) => (unlistenIncomingCall = u));

    api.onSyncImportCompleted((payload) => {
      api.getMyProfile().then((p) => {
        profile = p;
      }).catch(console.error);
      loadContacts();
      if (activeChatId) {
        void reloadHistory(activeChatId);
      }
    }).then((u) => (unlistenSyncImport = u));

    api.onProfileUpdated((p) => {
      profile = p;
    }).then((u) => (unlistenProfileUpdated = u));

    api.onContactsUpdated(() => {
      loadContacts();
    }).then((u) => (unlistenContactsUpdated = u));
    const refreshDmRequests = () => api.getDmContactRequests()
      .then((requests) => { dmRequests = requests; })
      .catch(console.error);
    api.onDmContactRequestsUpdated(refreshDmRequests).then((unlisten) => {
      unlistenDmRequests = unlisten;
      refreshDmRequests();
    }).catch(console.error);

    api.onChatMessageEdited((payload) => {
      const idx = messages.findIndex((m) => m.id === payload.message_id);
      if (idx !== -1) {
        messages[idx] = { ...messages[idx], content: payload.new_content, is_edited: 1 };
        messages = [...messages];
      }
    }).then((u) => (unlistenChatEdited = u));

    api.onChatMessageDeleted((payload) => {
      messages = messages.filter((m) => m.id !== payload.message_id);
    }).then((u) => (unlistenChatDeleted = u));

    api.onMuteToggled((muted) => {
      isMuted = muted;
    }).then((u) => (unlistenMuteToggled = u));

    api.onDeafenToggled((deafened) => {
      isDeafened = deafened;
    }).then((u) => (unlistenDeafenToggled = u));

    api.onRoomLeft(() => {
      outgoingCall = null;
      roomState = null;
      if (activeChatId.startsWith("room_") || activeChatId.startsWith("call_")) {
        activeChatId = "lobby";
      }
    }).then((u) => (unlistenRoomLeft = u));

    return () => {
      window.removeEventListener("contextmenu", handleContextMenu);
      window.removeEventListener("resize", checkViewport);
      unlistenLevels?.();
      unlistenHost?.();
      unlistenPeers?.();
      unlistenChat?.();
      unlistenNodeStatus?.();
      unlistenChatDelivered?.();
      unlistenIncomingCall?.();
      unlistenSyncImport?.();
      unlistenProfileUpdated?.();
      unlistenContactsUpdated?.();
      unlistenDmRequests?.();
      unlistenChatEdited?.();
      unlistenChatDeleted?.();
      unlistenMuteToggled?.();
      unlistenDeafenToggled?.();
      unlistenRoomLeft?.();
    };
  });

  $effect(() => {
    const chatId = activeChatId;
    if (!chatId) return;
    untrack(() => {
      if (unreadCounts[chatId]) {
        const next = { ...unreadCounts };
        delete next[chatId];
        unreadCounts = next;
      }
      void reloadHistory(chatId);
    });
  });

  function prependHistory(page: Message[]) {
    const visible = page.slice(-historyPageSize);
    historyHasMore = page.length > historyPageSize;
    historyCursor = visible[0] ?? null;
    const knownIds = new Set(messages.map((message) => message.id));
    messages = [...visible.filter((message) => !knownIds.has(message.id)), ...messages];
  }

  async function reloadHistory(chatId: string) {
    const generation = ++historyGeneration;
    messages = [];
    historyCursor = null;
    historyHasMore = false;
    historyLoading = false;
    try {
      const page = await api.getMessages(chatId, historyPageSize + 1);
      if (generation === historyGeneration && chatId === activeChatId) {
        prependHistory(page);
      }
    } catch (error) {
      console.error("Failed to load chat history:", error);
    }
  }

  async function loadOlderMessages() {
    const cursor = historyCursor;
    if (!historyHasMore || historyLoading || !cursor) return;
    const chatId = activeChatId;
    const generation = historyGeneration;
    historyLoading = true;
    try {
      const page = await api.getMessages(chatId, historyPageSize + 1, cursor.timestamp, cursor.id);
      if (generation === historyGeneration && chatId === activeChatId) {
        prependHistory(page);
      }
    } finally {
      if (generation === historyGeneration) historyLoading = false;
    }
  }

  async function loadContacts() {
    try {
      contacts = await api.getContacts();
    } catch (err) {
      console.error("Failed to load contacts:", err);
    }
  }

  function handleIncomingMessage(msg: Message) {
    if (msg.chat_id !== activeChatId) {
      if (msg.sender_id !== profile?.node_id) {
        unreadCounts = {
          ...unreadCounts,
          [msg.chat_id]: (unreadCounts[msg.chat_id] ?? 0) + 1,
        };
      }
      return;
    }
    const idx = messages.findIndex((m) => m.id === msg.id);
    if (idx !== -1) {
      messages[idx] = msg;
    } else {
      messages = [...messages, msg];
    }
  }

  function handleMessageDelivered(messageId: string) {
    const idx = messages.findIndex((m) => m.id === messageId);
    if (idx !== -1) {
      messages[idx].delivered = 1;
      messages = [...messages];
    }
  }

  function getContactName(nodeId: string): string {
    const found = contacts.find((c) => c.node_id === nodeId);
    if (found && found.nickname) return found.nickname;
    return nodeId.length > 12 ? `${nodeId.slice(0, 8)}...` : nodeId;
  }

  function showRoom(state: RoomState, chatId = state.room_id) {
    if (roomState?.room_id !== state.room_id) roomState = state;
    activeChatId = chatId;
    if (isMobile) {
      mobileTab = "call";
      isDrawerOpen = false;
    }
  }

  function receiveCallRing(ring: DirectCallRingPayload) {
    if (roomState?.room_id.startsWith("call_") && roomState.peers.some((peer) => peer.node_id === ring.caller_id)) {
      return;
    }
    const call = outgoingCall;
    if (call?.peerId === ring.caller_id) {
      if (!call.resolving) {
        call.ring = ring;
        if (call.roomId !== null) void resolveCrossedCall(call);
      }
      return;
    }
    incomingCall = ring;
  }

  async function resolveCrossedCall(call: OutgoingCall) {
    const ring = call.ring;
    if (outgoingCall !== call || !ring || !call.localId || call.resolving) return;
    // Canonical node IDs are ASCII. Both endpoints retain the lower caller's room.
    call.ring = null;
    if (call.localId < ring.caller_id) return;
    call.resolving = true;
    try {
      const state = await api.joinRoom(ring.room_ticket, ring.caller_id);
      if (outgoingCall === call) {
        if (actionError?.key === "notifications.acceptCallFailed") actionError = null;
        outgoingCall = null;
        showRoom(state, ring.caller_id);
      }
    } catch (err) {
      if (outgoingCall === call) {
        incomingCall = ring;
        reportActionError("notifications.acceptCallFailed", err);
      }
    } finally {
      call.resolving = false;
    }
  }

  async function handleAcceptCall() {
    const ring = incomingCall;
    if (!ring) return;
    incomingCall = null;
    try {
      if (!await checkMicPermissionOrAlert()) {
        incomingCall ??= ring;
        return;
      }
      outgoingCall = null;
      const state = await api.joinRoom(ring.room_ticket, ring.caller_id);
      if (actionError?.key === "notifications.acceptCallFailed") actionError = null;
      showRoom(state, ring.caller_id);
    } catch (err) {
      incomingCall ??= ring;
      reportActionError("notifications.acceptCallFailed", err);
    }
  }

  function handleDeclineCall() {
    incomingCall = null;
  }

  async function handleJoinRoom(roomId: string): Promise<boolean> {
    try {
      if (!await checkMicPermissionOrAlert()) return false;
      const state = await api.joinRoom(roomId);
      if (actionError?.key === "notifications.joinRoomFailed") actionError = null;
      outgoingCall = null;
      showRoom(state);
      return true;
    } catch (err) {
      reportActionError("notifications.joinRoomFailed", err);
      return false;
    }
  }

  async function handleLeaveRoom() {
    outgoingCall = null;
    try {
      await api.leaveRoom();
      if (actionError?.key === "notifications.leaveCallFailed") actionError = null;
      roomState = null;
      if (isMobile && mobileTab === "call") {
        mobileTab = "chats";
      }
    } catch (err) {
      reportActionError("notifications.leaveCallFailed", err);
    }
  }

  async function handleDirectCall(contactNodeId: string) {
    if (outgoingCall?.roomId === null || outgoingCall?.resolving) return;
    if (roomState?.room_id.startsWith("call_") && roomState.peers.some((peer) => peer.node_id === contactNodeId)) return;
    const call: OutgoingCall = {
      peerId: contactNodeId,
      localId: null,
      roomId: null,
      ring: incomingCall?.caller_id === contactNodeId ? incomingCall : null,
      resolving: false,
    };
    if (call.ring) incomingCall = null;
    outgoingCall = call;
    try {
      if (!await checkMicPermissionOrAlert() || outgoingCall !== call) return;
      call.localId = profile?.node_id ?? (await api.getMyProfile()).node_id;
      if (outgoingCall !== call) return;
      if (call.ring && call.localId > call.peerId) {
        await resolveCrossedCall(call);
        return;
      }

      const state = await api.startDirectCall(contactNodeId);
      if (outgoingCall !== call) return;
      if (actionError?.key === "notifications.startCallFailed") actionError = null;
      call.roomId = state.room_id;
      showRoom(state, contactNodeId);
      await resolveCrossedCall(call);
    } catch (err) {
      if (outgoingCall === call) reportActionError("notifications.startCallFailed", err);
    } finally {
      if (outgoingCall === call && call.roomId === null) {
        outgoingCall = null;
        incomingCall ??= call.ring;
      }
    }
  }

  async function handleAddContact(nodeId: string): Promise<boolean> {
    try {
      await api.addContact(nodeId);
      if (actionError?.key === "notifications.addContactFailed") actionError = null;
      await loadContacts();
      return true;
    } catch (err) {
      reportActionError("notifications.addContactFailed", err);
      return false;
    }
  }

  async function handleSendMessage(content: string) {
    try {
      const sent = await api.sendMessage(activeChatId, content);
      if (sent.chat_id === activeChatId && !messages.some((m) => m.id === sent.id)) {
        messages = [...messages, sent];
      }
    } catch (err) {
      console.error("Failed to send message:", err);
      throw err;
    }
  }

  function handleThemeApplied(theme: ThemeConfig) {
    currentTheme = theme;
  }
</script>

<svelte:window
  ontouchstart={handleTouchStart}
  ontouchend={handleTouchEnd}
  ontouchcancel={() => (swipeStart = null)}
/>

<main class="app-layout" class:mobile-mode={isMobile}>
  {#if dmRequests.length > 0 && !showSettingsModal}
    <button class="dm-request-notice" onclick={() => openSettings("network")}>
      {t("settings.dmRequestsNotice", { count: dmRequests.length })}
    </button>
  {/if}
  {#if !isMobile}
    <!-- DESKTOP 2-COLUMN VIEW -->
    <div class="sidebar-wrapper">
      <Sidebar
        {profile}
        {contacts}
        {roomState}
        {networkStatus}
        {unreadCounts}
        bind:activeChatId
        bind:isMuted
        bind:isDeafened
        onOpenSettings={() => openSettings("audio")}
        onJoinRoom={handleJoinRoom}
        onLeaveRoom={handleLeaveRoom}
        onAddContact={handleAddContact}
        onDirectCall={handleDirectCall}
      />
    </div>

    <!-- Right: Voice Call Top Panel + Chat Bottom Panel -->
    <section class="main-content-panel">
      <!-- Active Call Compact Banner (when navigating to direct contact DMs during a call) -->
      {#if roomState && activeChatId !== roomState.room_id}
        <div class="active-call-compact-banner">
          <div
            class="banner-left"
            onclick={() => (activeChatId = roomState!.room_id)}
            role="button"
            tabindex="0"
            onkeydown={(e) => e.key === "Enter" && (activeChatId = roomState!.room_id)}
          >
            <span class="live-dot pulse"></span>
            <span class="banner-title">
              <Volume2 size={16} aria-hidden="true" />
              {roomState.room_id.startsWith("call_") ? t("call.directCallTitle") : t("call.inRoom")}: <strong>{roomState.room_name || roomState.room_id}</strong>
            </span>
            <span class="banner-peer-count">
              ({t("call.activePeers", { count: roomState.peers.length, peerText: roomState.peers.length === 1 ? t("call.peerSingular") : t("call.peerPlural") })})
            </span>
          </div>
          <div class="banner-right">
            <button
              class="banner-btn return-btn"
              onclick={() => (activeChatId = roomState!.room_id)}
            >
              {t("call.returnToCall")}
            </button>
            <button class="banner-btn leave-btn" onclick={handleLeaveRoom}>
              <PhoneOff size={15} aria-hidden="true" />
              {t("call.leaveCall")}
            </button>
          </div>
        </div>
      {:else if !roomState && activeChatId !== "lobby" && !activeChatId.startsWith("room_") && !activeChatId.startsWith("call_")}
        <!-- Direct DM without active call: let ChatView take full height -->
      {:else}
        <CallView {roomState} {profile} {audioLevels} />
      {/if}

      <ChatView
        {activeChatId}
        roomName={roomState?.room_id === activeChatId ? roomState.room_name : undefined}
        {profile}
        {contacts}
        {messages}
        {historyHasMore}
        {historyLoading}
        onLoadOlder={loadOlderMessages}
        onSendMessage={handleSendMessage}
        onThemeApplied={handleThemeApplied}
        onJoinRoom={handleJoinRoom}
        onDirectCall={handleDirectCall}
      />
    </section>

  {:else}
    <!-- MOBILE VIEWPORT WITH BOTTOM NAVIGATION TABS -->
    <div class="mobile-main-container">
      {#if mobileTab === "chats"}
        <div class="mobile-tab-content">
          <div class="mobile-header-bar">
            <div class="mobile-header-left">
              <button
                class="mobile-touch-btn hamburger-btn"
                onclick={() => (isDrawerOpen = !isDrawerOpen)}
                title="Toggle Menu"
                aria-label="Toggle Menu"
              >
                ☰
              </button>
              {#if activeChatId !== "lobby" && !activeChatId.startsWith("room_") && !activeChatId.startsWith("call_")}
                {@const currentContact = contacts.find((c) => c.node_id === activeChatId)}
                <Avatar hash={currentContact?.avatar_path} nickname={currentContact?.nickname || activeChatId} size={32} />
              {/if}
              <div class="mobile-header-title-box">
                <span class="mobile-chat-title">{getContactName(activeChatId)}</span>
                {#if activeChatId !== "lobby"}
                  <span class="mobile-chat-sub">
                    {activeChatId.startsWith("room_") || activeChatId.startsWith("call_") ? t("mobile.meshRoom") : t("mobile.directMessage")}
                  </span>
                {/if}
              </div>
            </div>
            <div class="mobile-header-actions">
              {#if activeChatId !== "lobby" && !activeChatId.startsWith("room_") && !activeChatId.startsWith("call_")}
                <button
                  class="mobile-touch-btn"
                  title={t("mobile.callContact")}
                  onclick={() => handleDirectCall(activeChatId)}
                  aria-label={t("mobile.callContact")}
                >
                  📞
                </button>
              {/if}
              <button
                class="mobile-touch-btn"
                title={t("mobile.scanQr")}
                onclick={() => openSettings("sync")}
                aria-label={t("mobile.scanQr")}
              >
                📷
              </button>
            </div>
          </div>

          {#if roomState}
            <div
              class="active-call-compact-banner mobile-clickable"
              onclick={() => (mobileTab = "call")}
              role="button"
              tabindex="0"
              onkeydown={(e) => e.key === "Enter" && (mobileTab = "call")}
            >
              <div class="banner-left">
                <span class="live-dot pulse"></span>
                <span class="banner-title">
                  {t("mobile.activeVoiceCall")}: <strong>{roomState.room_name || roomState.room_id}</strong>
                </span>
              </div>
              <button class="banner-btn return-btn" onclick={() => (mobileTab = "call")}>
                {t("call.viewCall")}
              </button>
            </div>
          {/if}

          <div class="mobile-screen-scrollable">
            <ChatView
              {activeChatId}
              roomName={roomState?.room_id === activeChatId ? roomState.room_name : undefined}
              {profile}
              {contacts}
              {messages}
              {historyHasMore}
              {historyLoading}
              onLoadOlder={loadOlderMessages}
              onSendMessage={handleSendMessage}
              onThemeApplied={handleThemeApplied}
              onJoinRoom={handleJoinRoom}
              onDirectCall={handleDirectCall}
            />
          </div>
        </div>

      {:else if mobileTab === "call"}
        <div class="mobile-tab-content">
          <div class="mobile-header-bar">
            <span class="mobile-chat-title">{t("mobile.activeVoiceCall")}</span>
            {#if roomState}
              <button class="banner-btn leave-btn" onclick={handleLeaveRoom}>
                {t("call.leaveCall")}
              </button>
            {/if}
          </div>

          <div class="mobile-screen-scrollable">
            {#if roomState}
              <CallView {roomState} {profile} {audioLevels} />
            {:else}
              <div class="mobile-idle-screen">
                <div class="idle-card-box">
                  <div class="idle-big-icon">🎙️</div>
                  <h3>{t("mobile.noActiveCallTitle")}</h3>
                  <p>{t("mobile.noActiveCallDesc")}</p>
                  <div class="idle-actions-col">
                    <button class="btn-primary hero-btn" onclick={() => handleJoinRoom("lobby")}>
                      {t("mobile.joinPublicLobby")}
                    </button>
                    <button class="btn-secondary hero-btn" onclick={() => (mobileTab = "contacts")}>
                      {t("mobile.chooseContact")}
                    </button>
                  </div>
                </div>
              </div>
            {/if}
          </div>
        </div>

      {:else if mobileTab === "contacts"}
        <div class="mobile-tab-content">
          <div class="mobile-screen-scrollable full-height">
            <Sidebar
              {profile}
              {contacts}
              {roomState}
              bind:activeChatId
              bind:isMuted
              bind:isDeafened
              onOpenSettings={() => openSettings("audio")}
              onJoinRoom={handleJoinRoom}
              onLeaveRoom={handleLeaveRoom}
              onAddContact={handleAddContact}
              onDirectCall={handleDirectCall}
            />
          </div>
        </div>

      {:else if mobileTab === "settings"}
        <div class="mobile-tab-content">
          <div class="mobile-header-bar">
            <span class="mobile-chat-title">{t("mobile.tabSettings")} & {t("settings.syncTitle")}</span>
          </div>

          <div class="mobile-screen-scrollable mobile-settings-padding">
            <!-- QR Sync Hero Card -->
            <div class="mobile-hero-qr-card">
              <div class="hero-qr-badge">{t("mobile.qrSyncHeroBadge")}</div>
              <h4>{t("mobile.qrSyncHeroTitle")}</h4>
              <p>{t("mobile.qrSyncHeroDesc")}</p>
              <button class="btn-primary hero-qr-action-btn" onclick={() => openSettings("sync")}>
                {t("mobile.qrSyncHeroBtn")}
              </button>
            </div>

            <div class="mobile-settings-nav-group">
              <button class="mobile-settings-row-btn" onclick={() => openSettings("language")}>
                <span class="settings-row-icon">🌐</span>
                <div class="settings-row-text">
                  <span class="settings-row-title">{t("mobile.navLanguage")}</span>
                  <span class="settings-row-desc">{t("mobile.navLanguageDesc")}</span>
                </div>
                <span class="settings-row-chevron">›</span>
              </button>

              <button class="mobile-settings-row-btn" onclick={() => openSettings("guide")}>
                <span class="settings-row-icon">📖</span>
                <div class="settings-row-text">
                  <span class="settings-row-title">{t("mobile.navManual")}</span>
                  <span class="settings-row-desc">{t("mobile.navManualDesc")}</span>
                </div>
                <span class="settings-row-chevron">›</span>
              </button>

              <button class="mobile-settings-row-btn" onclick={() => openSettings("audio")}>
                <span class="settings-row-icon">🎙️</span>
                <div class="settings-row-text">
                  <span class="settings-row-title">{t("mobile.navVoiceAudio")}</span>
                  <span class="settings-row-desc">{t("mobile.navVoiceAudioDesc")}</span>
                </div>
                <span class="settings-row-chevron">›</span>
              </button>

              <button class="mobile-settings-row-btn" onclick={() => openSettings("theme")}>
                <span class="settings-row-icon">🎨</span>
                <div class="settings-row-text">
                  <span class="settings-row-title">{t("mobile.navThemeStudio")}</span>
                  <span class="settings-row-desc">{t("mobile.navThemeStudioDesc")}</span>
                </div>
                <span class="settings-row-chevron">›</span>
              </button>

              <button class="mobile-settings-row-btn" onclick={() => openSettings("network")}>
                <span class="settings-row-icon">🌐</span>
                <div class="settings-row-text">
                  <span class="settings-row-title">{t("mobile.navNetwork")}</span>
                  <span class="settings-row-desc">{t("mobile.navNetworkDesc")}</span>
                </div>
                <span class="settings-row-chevron">›</span>
              </button>
            </div>

            <!-- Profile Overview Card -->
            <div class="mobile-account-summary">
              <div class="account-summary-top">
                <span class="account-badge">{t("mobile.myAccount")}</span>
                {#if !networkStatus || networkStatus.status === "Starting" || (networkStatus.status === "Running" && !networkStatus.relay_connected && !networkStatus.is_online && !networkStatus.last_error)}
                  <span class="online-tag connecting">● {t("common.connecting")}</span>
                {:else if networkStatus.status === "Error" || (networkStatus.last_error && !networkStatus.relay_connected && !networkStatus.is_online)}
                  <span class="online-tag error" title={networkStatus.last_error || ""}>● {t("common.error")}</span>
                {:else if networkStatus.relay_connected}
                  <span class="online-tag">● {t("common.connected")} (Relay)</span>
                {:else if networkStatus.is_online}
                  <span class="online-tag">● {t("common.online")}</span>
                {:else}
                  <span class="online-tag error">● {t("common.offline")}</span>
                {/if}
              </div>
              <div class="account-summary-profile">
                <Avatar hash={profile?.avatar_hash} nickname={profile?.nickname} size={48} />
                <div class="account-summary-info">
                  <div class="account-nickname">{profile?.nickname || "VoxP2P Peer"}</div>
                  <div class="account-node-id">{profile?.node_id || ""}</div>
                </div>
              </div>
            </div>
          </div>
        </div>
      {/if}

      <!-- Bottom Navigation Bar (4 tabs) -->
      <nav class="mobile-bottom-nav" aria-label="Mobile Navigation">
        <button
          class="nav-tab-btn"
          class:active={mobileTab === "chats"}
          onclick={() => (mobileTab = "chats")}
          aria-label={t("mobile.tabChats")}
        >
          <span class="nav-tab-icon">💬</span>
          <span class="nav-tab-label">{t("mobile.tabChats")}</span>
        </button>

        <button
          class="nav-tab-btn"
          class:active={mobileTab === "call"}
          onclick={() => (mobileTab = "call")}
          aria-label={t("mobile.tabCall")}
        >
          <div class="nav-icon-container">
            <span class="nav-tab-icon">🔊</span>
            {#if roomState}
              <span class="live-call-dot pulse"></span>
            {/if}
          </div>
          <span class="nav-tab-label">{t("mobile.tabCall")}</span>
        </button>

        <button
          class="nav-tab-btn"
          class:active={mobileTab === "contacts"}
          onclick={() => (mobileTab = "contacts")}
          aria-label={t("mobile.tabContacts")}
        >
          <div class="nav-icon-container">
            <span class="nav-tab-icon">👥</span>
            {#if contacts.length > 0}
              <span class="contacts-count-bubble">{contacts.length}</span>
            {/if}
          </div>
          <span class="nav-tab-label">{t("mobile.tabContacts")}</span>
        </button>

        <button
          class="nav-tab-btn"
          class:active={mobileTab === "settings"}
          onclick={() => (mobileTab = "settings")}
          aria-label={t("mobile.tabSettings")}
        >
          <span class="nav-tab-icon">⚙️</span>
          <span class="nav-tab-label">{t("mobile.tabSettings")}</span>
        </button>
      </nav>

      <!-- Mobile Drawer Sheet (Hamburger Menu) -->
      {#if isDrawerOpen}
        <div
          class="mobile-drawer-backdrop"
          onclick={() => (isDrawerOpen = false)}
          onkeydown={(e) => e.key === "Escape" && (isDrawerOpen = false)}
          role="presentation"
        >
          <div
            class="mobile-drawer-sheet"
            onclick={(e) => e.stopPropagation()}
            onkeydown={(e) => e.stopPropagation()}
            role="dialog"
            aria-modal="true"
            tabindex="-1"
          >
            <div class="mobile-drawer-header">
              <div class="drawer-brand">
                <img src="/app-icon.png" alt="VoxP2P" class="drawer-brand-logo" />
                <span class="drawer-brand-title">VoxP2P Mesh</span>
              </div>
              <button class="drawer-close-btn" onclick={() => (isDrawerOpen = false)} aria-label={t("common.close")}>
                &times;
              </button>
            </div>
            <div class="mobile-drawer-content">
              <Sidebar
                {profile}
                {contacts}
                {roomState}
                {networkStatus}
                {unreadCounts}
                bind:activeChatId
                bind:isMuted
                bind:isDeafened
                onOpenSettings={() => {
                  isDrawerOpen = false;
                  openSettings("audio");
                }}
                onJoinRoom={handleJoinRoom}
                onLeaveRoom={handleLeaveRoom}
                onAddContact={handleAddContact}
                onDirectCall={handleDirectCall}
              />
            </div>
          </div>
        </div>
      {/if}
    </div>
  {/if}

  <!-- Microphone Runtime Permission Warning Modal -->
  {#if permissionWarning}
    <div
      class="permission-overlay"
      role="alertdialog"
      aria-modal="true"
      tabindex="-1"
      onkeydown={(e) => e.key === "Escape" && (permissionWarning = null)}
    >
      <div class="permission-card">
        <div class="permission-icon">🎙️⚠️</div>
        <h3>{t("notifications.micPermissionTitle")}</h3>
        <p>{permissionWarning}</p>
        <button class="permission-dismiss-btn" onclick={() => (permissionWarning = null)}>
          {t("common.dismiss")}
        </button>
      </div>
    </div>
  {/if}

  <!-- Settings Modal (Voice, Network, Theme Studio, Device Linking) -->
  {#if showSettingsModal}
    <SettingsModal
      bind:currentTheme
      {dmRequests}
      initialTab={settingsInitialTab}
      onClose={() => (showSettingsModal = false)}
      onSyncCompleted={() => {
        api.getMyProfile().then((p) => {
          profile = p;
        }).catch(console.error);
        loadContacts();
        if (activeChatId) {
          void reloadHistory(activeChatId);
        }
      }}
    />
  {/if}
  <!-- Incoming 1-on-1 Call Overlay Modal -->
  {#if incomingCall}
    {@const callerContact = contacts.find((c) => c.node_id === incomingCall?.caller_id)}
    <div class="incoming-call-overlay" role="dialog" aria-modal="true" aria-labelledby="incoming-call-title" tabindex="-1">
      <div class="incoming-call-card">
        <div class="call-pulse-animation">
          <Avatar
            hash={callerContact?.avatar_path}
            nickname={callerContact?.nickname || incomingCall.caller_id}
            size={68}
          />
        </div>
        <h3 id="incoming-call-title" class="incoming-title">{t("notifications.incomingCallTitle")}</h3>
        <p class="caller-name">{t("notifications.fromCaller", { name: getContactName(incomingCall.caller_id) })}</p>
        <span class="call-badge">{t("notifications.directCallBadge")}</span>
        <div class="incoming-call-actions">
          <button class="call-action-btn decline-btn" onclick={handleDeclineCall}>
            <PhoneOff size={18} aria-hidden="true" />
            {t("notifications.decline")}
          </button>
          <button class="call-action-btn accept-btn" onclick={handleAcceptCall}>
            <Phone size={18} aria-hidden="true" />
            {t("notifications.accept")}
          </button>
        </div>
      </div>
    </div>
  {/if}
  <div class="action-toast" class:visible={actionError !== null}>
    <div role="alert">
      {#if actionError}
        <strong>{t(actionError.key)}</strong>
        {#if actionError.detail}
          <div class="action-toast-detail">{actionError.detail}</div>
        {/if}
      {/if}
    </div>
    {#if actionError}
      <button onclick={() => (actionError = null)} aria-label={t("common.dismiss")}><X size={16} aria-hidden="true" /></button>
    {/if}
  </div>
</main>

<style>
  @media (forced-colors: none) {
    :global(html) {
      scrollbar-color: var(--text-muted, #8b94a5) var(--bg-secondary, #161920);
    }

    :global(*) {
      scrollbar-width: thin;
    }

    @supports not (scrollbar-color: auto) {
      :global(*::-webkit-scrollbar) {
        width: 12px;
        height: 12px;
      }

      :global(*::-webkit-scrollbar-track),
      :global(*::-webkit-scrollbar-corner) {
        background: var(--bg-secondary, #161920);
      }

      :global(*::-webkit-scrollbar-thumb) {
        border: 3px solid var(--bg-secondary, #161920);
        border-radius: 999px;
        background: var(--text-muted, #8b94a5);
      }

      :global(*::-webkit-scrollbar-thumb:hover) {
        background: var(--text-primary, #f1f3f7);
      }
    }
  }

  .action-toast {
    position: fixed;
    z-index: 10001;
    inset-inline-end: max(1rem, env(safe-area-inset-right));
    inset-block-end: 1rem;
    max-inline-size: min(24rem, calc(100% - 2rem));
    display: flex;
    align-items: flex-start;
    gap: 0.75rem;
    overflow-wrap: anywhere;
  }

  .action-toast.visible {
    padding: 0.75rem;
    background: var(--bg-secondary);
    color: var(--text-primary);
    border: 1px solid var(--border-color);
    border-inline-start: 3px solid var(--danger-color);
    border-radius: 0.5rem;
    box-shadow: 0 0.25rem 1rem #0005;
  }

  .mobile-mode .action-toast {
    inset-block-end: calc(60px + env(safe-area-inset-bottom) + 1rem);
  }

  .action-toast-detail {
    margin-block-start: 0.25rem;
    max-block-size: 30dvh;
    overflow: auto;
  }

  .action-toast button {
    flex-shrink: 0;
    min-width: 2rem;
    min-height: 2rem;
    border: 0;
    border-radius: 0.25rem;
    background: var(--bg-tertiary);
    color: inherit;
    font-size: 1.125rem;
    cursor: pointer;
  }

  .dm-request-notice {
    position: fixed;
    inset-inline-end: 1rem;
    top: max(1rem, env(safe-area-inset-top));
    z-index: 20;
    padding: 0.5rem 0.75rem;
    border: 1px solid var(--accent-primary);
    border-radius: 0.5rem;
    background: var(--bg-secondary);
    color: var(--text-primary);
    cursor: pointer;
  }

  :global(:root) {
    --bg-primary: #0f1115;
    --bg-secondary: #161920;
    --bg-tertiary: #1f232d;
    --surface-card: #252a36;
    --border-color: #2d3443;
    --border-width: 1px;
    --border-radius: 8px;
    --text-primary: #f1f3f7;
    --text-muted: #8b94a5;
    --accent-primary: #4f46e5;
    --accent-hover: #6366f1;
    --voice-speaking-ring: #10b981;
    --danger-color: #ef4444;
    --online-status-color: #10b981;
  }

  :global(body), :global(html) {
    margin: 0;
    padding: 0;
    width: 100vw;
    height: 100vh;
    height: 100dvh;
    overflow: hidden;
    background-color: var(--bg-primary);
    color: var(--text-primary);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Oxygen, Ubuntu, Cantarell, "Open Sans", "Helvetica Neue", sans-serif;
    -webkit-font-smoothing: antialiased;
    user-select: none;
    -webkit-user-select: none;
    touch-action: pan-y pinch-zoom;
    -webkit-tap-highlight-color: transparent;
    word-break: break-word;
  }

  /* CJK and Japanese typography rules */
  :global(html.locale-cjk),
  :global(.locale-cjk) {
    font-family: -apple-system, BlinkMacSystemFont, "Hiragino Sans", "Hiragino Kaku Gothic ProN", "Yu Gothic", "Meiryo", "Segoe UI", Roboto, sans-serif;
    word-break: keep-all;
    overflow-wrap: anywhere;
    line-break: strict;
  }

  :global(.locale-cjk *) {
    word-break: keep-all;
    overflow-wrap: anywhere;
  }

  :global(input),
  :global(textarea),
  :global(.selectable-text),
  :global(.message-bubble),
  :global(.message-text) {
    user-select: text;
    -webkit-user-select: text;
  }

  :global(*), :global(*::before), :global(*::after) {
    box-sizing: border-box;
  }

  .app-layout {
    display: flex;
    width: 100vw;
    height: 100vh;
    overflow: hidden;
    position: relative;
  }

  .sidebar-wrapper {
    display: contents;
  }

  .main-content-panel {
    flex: 1;
    display: flex;
    flex-direction: column;
    height: 100vh;
    overflow: hidden;
  }

  .active-call-compact-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 10px 18px;
    background: var(--bg-secondary);
    border-bottom: var(--border-width) solid var(--accent-primary);
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.25);
    z-index: 15;
  }

  .banner-left {
    display: flex;
    align-items: center;
    gap: 10px;
    cursor: pointer;
    flex: 1;
  }

  .banner-title {
    font-size: 0.9rem;
    color: var(--text-primary);
  }

  .banner-title :global(svg) {
    margin-inline-end: 4px;
    vertical-align: text-bottom;
  }

  .banner-title strong {
    color: var(--accent-hover);
  }

  .banner-peer-count {
    font-size: 0.8rem;
    color: var(--text-muted);
  }

  .banner-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .banner-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    border-radius: var(--border-radius);
    padding: 5px 12px;
    font-size: 0.78rem;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.15s ease;
  }

  .return-btn {
    background: var(--accent-primary);
    border: none;
    color: #ffffff;
  }

  .return-btn:hover {
    background: var(--accent-hover);
  }

  .leave-btn {
    background: transparent;
    border: var(--border-width) solid var(--danger-color);
    color: var(--danger-color);
  }

  .leave-btn:hover {
    background: var(--danger-color);
    color: #ffffff;
  }

  .live-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--voice-speaking-ring);
    box-shadow: 0 0 8px var(--voice-speaking-ring);
    flex-shrink: 0;
  }

  .live-dot.pulse {
    animation: pulse-glow 2s infinite;
  }

  @keyframes pulse-glow {
    0% {
      transform: scale(0.95);
      box-shadow: 0 0 0 0 rgba(16, 185, 129, 0.7);
    }
    70% {
      transform: scale(1.1);
      box-shadow: 0 0 0 6px rgba(16, 185, 129, 0);
    }
    100% {
      transform: scale(0.95);
      box-shadow: 0 0 0 0 rgba(16, 185, 129, 0);
    }
  }

  /* Mobile Navigation & Screen Styles */
  .mobile-main-container {
    display: flex;
    flex-direction: column;
    width: 100vw;
    height: 100vh;
    height: 100dvh;
    overflow: hidden;
    position: relative;
    background: var(--bg-primary);
    padding-top: env(safe-area-inset-top, 0px);
    box-sizing: border-box;
  }

  .mobile-tab-content {
    display: flex;
    flex-direction: column;
    width: 100%;
    height: 100%;
    overflow: hidden;
    padding-bottom: calc(60px + env(safe-area-inset-bottom, 0px));
    box-sizing: border-box;
  }

  .mobile-screen-scrollable {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow-y: auto;
    overflow-x: hidden;
    -webkit-overflow-scrolling: touch;
  }

  .mobile-screen-scrollable.full-height {
    height: 100%;
  }

  .mobile-header-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 8px 16px;
    background: var(--bg-secondary);
    border-bottom: var(--border-width) solid var(--border-color);
    flex-shrink: 0;
    min-height: 54px;
    box-sizing: border-box;
  }

  .mobile-header-left {
    display: flex;
    align-items: center;
    gap: 10px;
    overflow: hidden;
  }

  .mobile-header-title-box {
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .mobile-chat-title {
    font-weight: 700;
    font-size: 0.95rem;
    color: var(--text-primary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .mobile-chat-sub {
    font-size: 0.72rem;
    color: var(--text-muted);
  }

  .mobile-header-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .mobile-touch-btn {
    background: var(--bg-tertiary);
    border: var(--border-width) solid var(--border-color);
    color: var(--text-primary);
    font-size: 1.15rem;
    min-width: 44px;
    min-height: 44px;
    width: 44px;
    height: 44px;
    border-radius: var(--border-radius);
    display: flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    transition: background 0.15s ease;
  }

  .mobile-touch-btn:active {
    background: var(--accent-primary);
    color: #ffffff;
  }

  .mobile-clickable {
    cursor: pointer;
  }

  /* Bottom Navigation Bar (4 tabs) */
  .mobile-bottom-nav {
    position: fixed;
    bottom: 0;
    left: 0;
    right: 0;
    height: calc(60px + env(safe-area-inset-bottom, 0px));
    padding-bottom: env(safe-area-inset-bottom, 0px);
    background: var(--bg-secondary);
    border-top: var(--border-width) solid var(--border-color);
    display: flex;
    justify-content: space-around;
    align-items: center;
    z-index: 100;
    box-shadow: 0 -2px 14px rgba(0, 0, 0, 0.45);
    box-sizing: border-box;
  }

  .nav-tab-btn {
    flex: 1;
    height: 100%;
    min-height: 44px;
    min-width: 44px;
    background: transparent;
    border: none;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 3px;
    color: var(--text-muted);
    cursor: pointer;
    transition: all 0.15s ease;
    user-select: none;
    -webkit-tap-highlight-color: transparent;
  }

  .nav-tab-btn.active {
    color: var(--accent-primary);
  }

  .nav-tab-btn.active .nav-tab-icon {
    transform: scale(1.1);
  }

  .nav-tab-icon {
    font-size: 1.25rem;
    line-height: 1;
    transition: transform 0.15s ease;
  }

  .nav-tab-label {
    font-size: 0.72rem;
    font-weight: 600;
    line-height: 1;
  }

  .nav-icon-container {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .live-call-dot {
    position: absolute;
    top: -2px;
    right: -6px;
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--voice-speaking-ring);
    box-shadow: 0 0 6px var(--voice-speaking-ring);
  }

  .contacts-count-bubble {
    position: absolute;
    top: -4px;
    right: -10px;
    background: var(--accent-primary);
    color: #ffffff;
    font-size: 0.65rem;
    font-weight: 700;
    padding: 1px 5px;
    border-radius: 8px;
    line-height: 1.2;
  }

  /* Mobile Idle Call Screen */
  .mobile-idle-screen {
    display: flex;
    align-items: center;
    justify-content: center;
    flex: 1;
    padding: 24px;
  }

  .idle-card-box {
    background: var(--surface-card);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 28px 20px;
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    gap: 12px;
    max-width: 340px;
    width: 100%;
  }

  .idle-big-icon {
    font-size: 3rem;
  }

  .idle-card-box h3 {
    margin: 0;
    font-size: 1.15rem;
    color: var(--text-primary);
  }

  .idle-card-box p {
    margin: 0;
    font-size: 0.85rem;
    color: var(--text-muted);
    line-height: 1.4;
  }

  .idle-actions-col {
    display: flex;
    flex-direction: column;
    gap: 10px;
    width: 100%;
    margin-top: 8px;
  }

  .hero-btn {
    min-height: 46px;
    width: 100%;
    font-size: 0.9rem;
    font-weight: 600;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--border-radius);
    cursor: pointer;
  }

  /* Mobile Settings Hub */
  .mobile-settings-padding {
    padding: 16px;
    gap: 16px;
    display: flex;
    flex-direction: column;
  }

  .mobile-hero-qr-card {
    background: var(--surface-card);
    border: var(--border-width) solid var(--accent-primary);
    border-radius: var(--border-radius);
    padding: 18px;
    display: flex;
    flex-direction: column;
    gap: 10px;
    box-shadow: 0 4px 16px rgba(0, 0, 0, 0.35);
  }

  .hero-qr-badge {
    font-size: 0.72rem;
    font-weight: 700;
    color: var(--accent-primary);
    letter-spacing: 0.05em;
  }

  .mobile-hero-qr-card h4 {
    margin: 0;
    font-size: 1.05rem;
    color: var(--text-primary);
  }

  .mobile-hero-qr-card p {
    margin: 0;
    font-size: 0.82rem;
    color: var(--text-muted);
    line-height: 1.4;
  }

  .hero-qr-action-btn {
    min-height: 46px;
    width: 100%;
    font-size: 0.92rem;
    font-weight: 700;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--border-radius);
    cursor: pointer;
    border: none;
    background: var(--accent-primary);
    color: #ffffff;
  }

  .hero-qr-action-btn:hover {
    background: var(--accent-hover);
  }

  .mobile-settings-nav-group {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .mobile-settings-row-btn {
    background: var(--surface-card);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 12px 14px;
    min-height: 52px;
    display: flex;
    align-items: center;
    gap: 12px;
    cursor: pointer;
    text-align: left;
    transition: background 0.15s;
    color: var(--text-primary);
  }

  .mobile-settings-row-btn:active {
    background: var(--bg-tertiary);
  }

  .settings-row-icon {
    font-size: 1.35rem;
    flex-shrink: 0;
  }

  .settings-row-text {
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .settings-row-title {
    font-weight: 600;
    font-size: 0.88rem;
    color: var(--text-primary);
  }

  .settings-row-desc {
    font-size: 0.74rem;
    color: var(--text-muted);
  }

  .settings-row-chevron {
    font-size: 1.25rem;
    color: var(--text-muted);
  }

  .mobile-account-summary {
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--border-color);
    border-radius: var(--border-radius);
    padding: 14px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .account-summary-profile {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-top: 2px;
  }

  .account-summary-info {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    overflow: hidden;
  }

  .account-summary-top {
    display: flex;
    justify-content: space-between;
    align-items: center;
    font-size: 0.75rem;
  }

  .account-badge {
    font-weight: 700;
    color: var(--text-muted);
    text-transform: uppercase;
  }

  .online-tag {
    color: var(--online-status-color);
    font-weight: 600;
  }

  .online-tag.connecting {
    color: #f59e0b;
  }

  .online-tag.error {
    color: var(--danger-color);
  }

  .account-nickname {
    font-weight: 700;
    font-size: 1rem;
    color: var(--text-primary);
  }

  .account-node-id {
    font-size: 0.72rem;
    color: var(--text-muted);
    font-family: monospace;
    word-break: break-all;
  }

  .incoming-call-overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.75);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 500;
    backdrop-filter: blur(4px);
  }

  .incoming-call-card {
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--accent-primary);
    border-radius: calc(var(--border-radius) * 1.5);
    padding: 32px 36px;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
    box-shadow: 0 16px 40px rgba(0, 0, 0, 0.6);
    max-width: 90vw;
    width: 360px;
    text-align: center;
    animation: scale-up 0.25s cubic-bezier(0.16, 1, 0.3, 1);
  }

  @keyframes scale-up {
    0% {
      opacity: 0;
      transform: scale(0.9);
    }
    100% {
      opacity: 1;
      transform: scale(1);
    }
  }

  .call-pulse-animation {
    width: 76px;
    height: 76px;
    border-radius: 50%;
    background: rgba(79, 70, 229, 0.2);
    display: flex;
    align-items: center;
    justify-content: center;
    animation: ring-pulse 1.8s infinite;
  }

  @keyframes ring-pulse {
    0% {
      box-shadow: 0 0 0 0 rgba(79, 70, 229, 0.6);
    }
    70% {
      box-shadow: 0 0 0 18px rgba(79, 70, 229, 0);
    }
    100% {
      box-shadow: 0 0 0 0 rgba(79, 70, 229, 0);
    }
  }

  .incoming-title {
    margin: 4px 0 0 0;
    font-size: 1.25rem;
    font-weight: 700;
    color: var(--text-primary);
  }

  .caller-name {
    margin: 0;
    font-size: 0.95rem;
    color: var(--text-primary);
  }

  .call-badge {
    background: var(--bg-tertiary);
    color: var(--online-status-color);
    font-size: 0.75rem;
    padding: 3px 10px;
    border-radius: var(--border-radius);
    border: var(--border-width) solid var(--border-color);
  }

  .incoming-call-actions {
    display: flex;
    gap: 16px;
    margin-top: 14px;
    width: 100%;
  }

  .call-action-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    flex: 1;
    min-height: 48px;
    min-width: 48px;
    padding: 12px 18px;
    border-radius: var(--border-radius);
    font-size: 1rem;
    font-weight: 600;
    cursor: pointer;
    border: none;
    transition: all 0.15s ease;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .decline-btn {
    background: var(--bg-tertiary);
    color: var(--danger-color);
    border: var(--border-width) solid var(--danger-color);
  }

  .decline-btn:hover {
    background: var(--danger-color);
    color: #ffffff;
  }

  .accept-btn {
    background: var(--voice-speaking-ring);
    color: #ffffff;
  }

  .accept-btn:hover {
    filter: brightness(1.1);
  }

  /* Mobile Drawer Sheet */
  .mobile-drawer-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.65);
    z-index: 200;
    display: flex;
    backdrop-filter: blur(4px);
    animation: fade-in 0.2s ease;
  }

  .mobile-drawer-sheet {
    width: 84vw;
    max-width: 320px;
    height: 100%;
    background: var(--bg-secondary);
    display: flex;
    flex-direction: column;
    box-shadow: 4px 0 24px rgba(0, 0, 0, 0.6);
    padding-top: env(safe-area-inset-top, 0px);
    padding-bottom: env(safe-area-inset-bottom, 0px);
    box-sizing: border-box;
    animation: slide-in-left 0.25s cubic-bezier(0.16, 1, 0.3, 1);
  }

  @keyframes slide-in-left {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(0);
    }
  }

  @keyframes fade-in {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }

  .mobile-drawer-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 12px 16px;
    border-bottom: var(--border-width) solid var(--border-color);
    min-height: 54px;
    box-sizing: border-box;
  }

  .drawer-brand {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .drawer-brand-logo {
    width: 28px;
    height: 28px;
    object-fit: cover;
  }

  .drawer-brand-title {
    font-weight: 700;
    font-size: 1rem;
    color: var(--text-primary);
  }

  .drawer-close-btn {
    background: transparent;
    border: none;
    color: var(--text-muted);
    font-size: 1.5rem;
    cursor: pointer;
    min-width: 44px;
    min-height: 44px;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .drawer-close-btn:hover {
    color: var(--text-primary);
  }

  .mobile-drawer-content {
    flex: 1;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }

  /* Permission Warning Dialog */
  .permission-overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.72);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 600;
    backdrop-filter: blur(4px);
    padding: 16px;
    box-sizing: border-box;
  }

  .permission-card {
    background: var(--bg-secondary);
    border: var(--border-width) solid var(--accent-primary);
    border-radius: calc(var(--border-radius) * 1.5);
    padding: 24px;
    max-width: 360px;
    width: 100%;
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
    box-shadow: 0 16px 36px rgba(0, 0, 0, 0.55);
    box-sizing: border-box;
  }

  .permission-icon {
    font-size: 2.5rem;
  }

  .permission-card h3 {
    margin: 0;
    font-size: 1.15rem;
    color: var(--text-primary);
  }

  .permission-card p {
    margin: 0;
    font-size: 0.88rem;
    color: var(--text-muted);
    line-height: 1.45;
  }

  .permission-dismiss-btn {
    min-height: 44px;
    width: 100%;
    margin-top: 8px;
    font-weight: 600;
    font-size: 0.95rem;
    border-radius: var(--border-radius);
    background: var(--accent-primary);
    color: #ffffff;
    border: none;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .permission-dismiss-btn:active {
    background: var(--accent-hover);
  }
</style>
