import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  FileText,
  Image as ImageIcon,
  Link2,
  Pin,
  Search,
  Settings as SettingsIcon,
} from "lucide-solid";
import {
  For,
  Show,
  createEffect,
  createMemo,
  createSelector,
  createSignal,
  on,
  onCleanup,
  onMount,
} from "solid-js";
import { createHistory, hasFullPreview } from "./history";
import type {
  AppSettings,
  ClipDetail,
  ClipItem,
  ClipKind,
  FilterValue,
  RetentionMode,
  SyncReport,
  SyncStatusInfo,
  UpdateStatus,
} from "./types";

const isMac = navigator.platform.toLowerCase().includes("mac");
const MOD_KEY = isMac ? "⌘" : "Ctrl";

export function App() {
  const [search, setSearch] = createSignal("");
  const [filter, setFilter] = createSignal<FilterValue>("all");
  const history = createHistory(
    (query) => invoke<ClipItem[]>("query_items", { query }),
    flash,
  );
  const { items, hasMore, selectedIdx, setSelectedIdx, refreshItems, loadMore } =
    history;
  const isSelected = createSelector(selectedIdx);
  onCleanup(history.cancel);
  const [detail, setDetail] = createSignal<ClipDetail | null>(null);
  const [previewFailed, setPreviewFailed] = createSignal(false);
  const [fullImageUrl, setFullImageUrl] = createSignal<string | null>(null);
  const [imageExpanded, setImageExpanded] = createSignal(false);
  const [isComposing, setIsComposing] = createSignal(false);
  const [actionsOpen, setActionsOpen] = createSignal(false);
  const [settingsOpen, setSettingsOpen] = createSignal(false);
  const [settingsTab, setSettingsTab] = createSignal<"general" | "sync">(
    "general",
  );
  const [syncStatus, setSyncStatus] = createSignal<SyncStatusInfo | null>(null);
  const [updateStatus, setUpdateStatus] = createSignal<UpdateStatus | null>(null);
  const [statusFlash, setStatusFlash] = createSignal<string | null>(null);

  // General settings signals
  const [pasteOnEnter, setPasteOnEnter] = createSignal(true);
  const [showTrayIcon, setShowTrayIcon] = createSignal(true);
  const [retentionMode, setRetentionMode] =
    createSignal<RetentionMode>("count");
  const [maxHistoryItems, setMaxHistoryItems] = createSignal(10000);
  const [maxHistoryDays, setMaxHistoryDays] = createSignal(90);
  const [maxImageMb, setMaxImageMb] = createSignal(5);
  const [hotkey, setHotkey] = createSignal(
    isMac ? "Control+Space" : "Alt+Backquote",
  );
  const [sequentialHotkey, setSequentialHotkey] = createSignal(
    isMac ? "Command+Shift+V" : "Control+Shift+V",
  );
  const [ignoredAppsText, setIgnoredAppsText] = createSignal("");

  // Sync form signals
  const [endpoint, setEndpoint] = createSignal("");
  const [bucket, setBucket] = createSignal("clip-sync");
  const [region, setRegion] = createSignal("auto");
  const [prefix, setPrefix] = createSignal("klip");
  const [accessKeyId, setAccessKeyId] = createSignal("");
  const [secretAccessKey, setSecretAccessKey] = createSignal("");
  const [passphrase, setPassphrase] = createSignal("");
  const [autoSyncSecs, setAutoSyncSecs] = createSignal(300);
  const [pushLatest, setPushLatest] = createSignal(true);
  const [busy, setBusy] = createSignal(false);
  const [syncFeedback, setSyncFeedback] = createSignal<string | null>(null);

  let searchInputRef: HTMLInputElement | undefined;
  let listPaneRef: HTMLDivElement | undefined;
  let flashTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(flashTimer));

  const selectedItem = createMemo(() => items()[selectedIdx()] ?? null);
  const selectedId = createMemo(() => selectedItem()?.id);

  function flash(msg: string) {
    clearTimeout(flashTimer);
    setStatusFlash(msg);
    flashTimer = setTimeout(() => setStatusFlash(null), 3000);
  }

  function reportError(error: unknown) {
    flash(String(error));
  }

  function openSettings() {
    setActionsOpen(false);
    setSyncFeedback(null);
    setSettingsTab("general");
    setSettingsOpen(true);
    void refreshSettings().catch(reportError);
    void refreshSyncStatus(true).catch(reportError);
  }

  function handleListScroll(e: Event) {
    const el = e.currentTarget as HTMLDivElement;
    if (el.scrollTop + el.clientHeight >= el.scrollHeight - 120) {
      void loadMore();
    }
  }

  async function toggleFullImage() {
    const item = selectedItem();
    if (!item || item.kind !== "image") return;
    if (imageExpanded()) {
      setImageExpanded(false);
      return;
    }
    setImageExpanded(true);
    if (!fullImageUrl()) {
      try {
        const url = await invoke<string | null>("get_item_image", {
          id: item.id,
        });
        if (selectedId() !== item.id) return;
        if (!url) throw new Error("Image unavailable");
        setFullImageUrl(url);
      } catch (e) {
        if (selectedId() !== item.id) return;
        setImageExpanded(false);
        flash(String(e));
      }
    }
  }

  async function refreshSettings() {
    const s = await invoke<AppSettings>("get_settings");
    setPasteOnEnter(s.pasteOnEnter);
    setShowTrayIcon(s.showTrayIcon);
    setRetentionMode(s.retentionMode);
    setMaxHistoryItems(s.maxHistoryItems);
    setMaxHistoryDays(s.maxHistoryDays);
    setMaxImageMb(s.maxImageMb);
    setHotkey(s.hotkey);
    setSequentialHotkey(s.sequentialHotkey);
    setIgnoredAppsText(s.ignoredApps.join(", "));
  }

  async function refreshSyncStatus(fillForm = false) {
    const info = await invoke<SyncStatusInfo>("get_sync_status");
    setSyncStatus(info);
    if (!fillForm) return;
    if (info.endpoint) setEndpoint(info.endpoint);
    if (info.bucket) setBucket(info.bucket);
    if (info.region) setRegion(info.region);
    if (info.prefix) setPrefix(info.prefix);
    if (info.accessKeyId) setAccessKeyId(info.accessKeyId);
    setAutoSyncSecs(info.autoSyncSecs);
    setPushLatest(info.pushLatestToClipboard);
  }

  const trimmedSearch = createMemo(() => search().trim());
  createEffect(
    on([trimmedSearch, filter, isComposing], ([term, kind, composing]) => {
      void history.setQuery(term, kind, composing);
    }),
  );

  createEffect(
    on(selectedId, (id) => {
      setImageExpanded(false);
      setFullImageUrl(null);
      setDetail(null);
      setPreviewFailed(false);
      const item = selectedItem();
      if (!item || hasFullPreview(item)) return;
      let current = true;
      onCleanup(() => {
        current = false;
      });
      void invoke<ClipDetail | null>("get_item_detail", { id }).then(
        (res) => {
          if (!current) return;
          setDetail(res);
          setPreviewFailed(!res || (item.kind === "image" && !res.thumbDataUrl));
        },
        (err) => {
          if (!current) return;
          setPreviewFailed(true);
          reportError(err);
        },
      );
    }),
  );

  // Appending a page while scrolling must not jump back to the selected row.
  createEffect(
    on([selectedIdx, selectedId], ([idx]) => {
      listPaneRef?.children[idx]?.scrollIntoView({ block: "nearest" });
    }),
  );

  createEffect(() => {
    if (hasMore() && selectedIdx() >= items().length - 15) {
      void loadMore();
    }
  });

  async function handlePaste(pasteAfter: boolean) {
    const item = selectedItem();
    if (!item) return;
    setActionsOpen(false);
    try {
      await invoke("copy_item", { id: item.id, pasteAfter });
    } catch (e) {
      flash(String(e));
    }
  }

  async function handleSequentialPaste() {
    setActionsOpen(false);
    try {
      await invoke("sequential_paste");
    } catch (e) {
      flash(String(e));
    }
  }

  async function handleItemAction(command: "toggle_pin" | "delete_item") {
    const item = selectedItem();
    if (!item) return;
    setActionsOpen(false);
    await invoke(command, { id: item.id });
    await refreshItems(true);
    await refreshSyncStatus();
  }

  async function handleClearUnpinned() {
    setActionsOpen(false);
    const removed = await invoke<number>("clear_unpinned");
    await refreshItems(false);
    await refreshSyncStatus();
    flash(`Cleared ${removed} items`);
  }

  async function handleSyncNow() {
    if (!syncStatus()?.enabled || busy()) return;
    setSyncFeedback(null);
    setBusy(true);
    try {
      const rep = await invoke<SyncReport>("sync_now");
      // Downloaded events, including pin/delete, already emit klip://updated.
      if (!rep.downloadedEvents) await refreshSyncStatus();
      setSyncFeedback(`Synced ↑${rep.uploadedEvents} ↓${rep.downloadedEvents}`);
    } catch (e) {
      setSyncFeedback(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function handleCheckUpdate() {
    setActionsOpen(false);
    try {
      const res = await invoke<UpdateStatus>("check_for_update");
      setUpdateStatus(res);
      if (!res.available) {
        flash(`Up to date (v${res.currentVersion})`);
      } else if (res.version) {
        flash(`Update v${res.version} available`);
      }
    } catch (e) {
      flash(String(e));
    }
  }

  async function handleInstallUpdate() {
    setActionsOpen(false);
    try {
      await invoke("install_update");
    } catch (e) {
      flash(String(e));
    }
  }

  async function handleSaveGeneral(e: SubmitEvent) {
    e.preventDefault();
    setBusy(true);
    try {
      const ignoredApps = ignoredAppsText()
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      await invoke<AppSettings>("update_settings", {
        settings: {
          pasteOnEnter: pasteOnEnter(),
          showTrayIcon: showTrayIcon(),
          retentionMode: retentionMode(),
          maxHistoryItems: Math.max(1, Number(maxHistoryItems()) || 10000),
          maxHistoryDays: Math.max(1, Number(maxHistoryDays()) || 90),
          maxImageMb: Math.max(1, Number(maxImageMb()) || 5),
          hotkey: hotkey().trim(),
          sequentialHotkey: sequentialHotkey().trim(),
          ignoredApps,
        },
      });
      setSettingsOpen(false);
      // update_settings and setup_sync both emit klip://updated.
      flash("Settings saved");
    } catch (err) {
      flash(String(err));
    } finally {
      setBusy(false);
    }
  }

  async function handleSaveSync(e: SubmitEvent) {
    e.preventDefault();
    if (busy()) return;
    setSyncFeedback(null);
    setBusy(true);
    try {
      const rep = await invoke<SyncReport>("setup_sync", {
        req: {
          endpoint: endpoint(),
          bucket: bucket(),
          region: region(),
          prefix: prefix(),
          accessKeyId: accessKeyId(),
          secretAccessKey: secretAccessKey(),
          passphrase: passphrase(),
          autoSyncSecs: Number(autoSyncSecs()),
          pushLatestToClipboard: pushLatest(),
        },
      });
      setSecretAccessKey("");
      setPassphrase("");
      setSyncFeedback(`R2 connected (↑${rep.uploadedEvents} ↓${rep.downloadedEvents})`);
    } catch (err) {
      setSyncFeedback(String(err));
    } finally {
      setBusy(false);
    }
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (isComposing() || e.isComposing || e.keyCode === 229) {
      return;
    }

    const mod = isMac ? e.metaKey : e.ctrlKey;

    if (mod && e.key === ",") {
      e.preventDefault();
      openSettings();
      return;
    }

    if (settingsOpen()) {
      if (e.key === "Escape") {
        e.preventDefault();
        setSettingsOpen(false);
      }
      return;
    }

    if (e.key === "Escape") {
      e.preventDefault();
      if (actionsOpen()) {
        setActionsOpen(false);
      } else {
        void invoke("hide_panel");
      }
      return;
    }

    if (mod && e.key.toLowerCase() === "k") {
      e.preventDefault();
      setActionsOpen((v) => !v);
      return;
    }

    if (actionsOpen()) {
      return;
    }

    if (e.key === "ArrowDown" || (e.ctrlKey && e.key.toLowerCase() === "n")) {
      e.preventDefault();
      setSelectedIdx((i) => Math.min(i + 1, Math.max(0, items().length - 1)));
      return;
    }

    if (e.key === "ArrowUp" || (e.ctrlKey && e.key.toLowerCase() === "p")) {
      e.preventDefault();
      setSelectedIdx((i) => Math.max(0, i - 1));
      return;
    }

    if (e.key === "Enter") {
      e.preventDefault();
      const paste = mod ? !pasteOnEnter() : pasteOnEnter();
      void handlePaste(paste);
      return;
    }

    if (mod && e.shiftKey && e.key.toLowerCase() === "p") {
      e.preventDefault();
      void handleItemAction("toggle_pin").catch(reportError);
      return;
    }

    if (mod && (e.key === "Backspace" || e.key === "Delete")) {
      e.preventDefault();
      void handleItemAction("delete_item").catch(reportError);
      return;
    }
  }

  onMount(() => {
    void refreshSettings().catch(reportError);
    void refreshSyncStatus().catch(reportError);
    void invoke<UpdateStatus>("get_update_status").then(setUpdateStatus);

    const unlistenShown = listen("klip://shown", () => {
      setActionsOpen(false);
      setSettingsOpen(false);
      void refreshItems(false);
      void refreshSettings().catch(reportError);
      void refreshSyncStatus().catch(reportError);
      requestAnimationFrame(() => {
        searchInputRef?.focus();
        searchInputRef?.select();
      });
    });

    const unlistenUpdated = listen("klip://updated", () => {
      void refreshItems(true);
      void refreshSyncStatus().catch(reportError);
    });

    const unlistenFlash = listen<string>("klip://flash", (e) => {
      flash(e.payload);
    });

    const unlistenUpdateStatus = listen<UpdateStatus>(
      "klip://update-status",
      (e) => {
        setUpdateStatus(e.payload);
      },
    );

    const unlistenUpdateChecked = listen<{ Ok?: UpdateStatus; Err?: string }>(
      "klip://update-checked",
      (e) => {
        if (e.payload?.Ok) {
          setUpdateStatus(e.payload.Ok);
          if (!e.payload.Ok.available) {
            flash(`Up to date (v${e.payload.Ok.currentVersion})`);
          }
        } else if (e.payload?.Err) {
          flash(e.payload.Err);
        }
      },
    );

    window.addEventListener("keydown", handleKeyDown);
    onCleanup(() => {
      window.removeEventListener("keydown", handleKeyDown);
      void unlistenShown.then((fn) => fn());
      void unlistenUpdated.then((fn) => fn());
      void unlistenFlash.then((fn) => fn());
      void unlistenUpdateStatus.then((fn) => fn());
      void unlistenUpdateChecked.then((fn) => fn());
    });
  });

  const syncDotClass = createMemo(() => {
    const s = syncStatus();
    if (!s || !s.enabled) return "dot";
    if (s.lastError) return "dot err";
    if (s.pendingEvents > 0) return "dot pending";
    return "dot ok";
  });

  const countEnabled = createMemo(
    () => retentionMode() === "count" || retentionMode() === "both",
  );
  const daysEnabled = createMemo(
    () => retentionMode() === "days" || retentionMode() === "both",
  );

  const updateLabel = createMemo(() => {
    const u = updateStatus();
    if (!u || !u.available) return null;
    if (u.downloading) {
      if (u.totalBytes && u.totalBytes > 0) {
        const pct = Math.min(
          100,
          Math.round((u.downloadedBytes / u.totalBytes) * 100),
        );
        return `Updating ${pct}%`;
      }
      return "Updating...";
    }
    return `Update v${u.version}`;
  });

  const footerCountLabel = createMemo(() => {
    const total = syncStatus()?.totalItems ?? items().length;
    const isFiltered = search().trim().length > 0 || filter() !== "all";
    if (!isFiltered) {
      return `${total} items`;
    }
    return hasMore()
      ? `${items().length}+ matches (${total} total)`
      : `${items().length} matches (${total} total)`;
  });

  return (
    <div class="shell">
      <div class="header">
        <span class="search-icon">
          <Search size={16} />
        </span>
        <input
          ref={searchInputRef}
          class="search-input"
          type="text"
          placeholder="Search clipboard history..."
          value={search()}
          onInput={(e) => setSearch(e.currentTarget.value)}
          onCompositionStart={() => setIsComposing(true)}
          onCompositionEnd={() => setIsComposing(false)}
          autofocus
        />
        <select
          class="filter-select"
          value={filter()}
          onChange={(e) => setFilter(e.currentTarget.value as FilterValue)}
        >
          <option value="all">All Types</option>
          <option value="text">Text</option>
          <option value="link">Links</option>
          <option value="color">Colors</option>
          <option value="image">Images</option>
          <option value="pinned">Pinned</option>
        </select>
        <button
          class="settings-button"
          type="button"
          onClick={openSettings}
          title="Settings"
          aria-label="Settings"
        >
          <SettingsIcon size={15} aria-hidden="true" />
        </button>
      </div>

      <div class="main">
        <div ref={listPaneRef} class="list-pane" onScroll={handleListScroll}>
          <Show
            when={items().length > 0}
            fallback={
              <div class="empty">
                <Show
                  when={history.status() === "failed"}
                  fallback={history.status() === "loading" ? "Loading..." : "No clipboard items"}
                >
                  <button class="btn" type="button" onClick={() => void refreshItems()}>
                    Retry loading history
                  </button>
                </Show>
              </div>
            }
          >
            <For each={items()}>
              {(item, idx) => (
                <div
                  class="row"
                  classList={{ selected: isSelected(idx()) }}
                  onClick={() => setSelectedIdx(idx())}
                  onDblClick={() => void handlePaste(pasteOnEnter())}
                >
                  <div class="row-icon">
                    {item.kind === "color" && item.colorCss ? (
                      <span
                        class="row-swatch"
                        style={{ background: item.colorCss }}
                      />
                    ) : item.kind === "image" ? (
                      <ImageIcon size={13} />
                    ) : item.kind === "link" ? (
                      <Link2 size={13} />
                    ) : (
                      <FileText size={13} />
                    )}
                  </div>
                  <div class="row-title">{item.title}</div>
                  <div class="row-meta">
                    <Show when={item.pinned}>
                      <span class="pin-mark">
                        <Pin size={11} />
                      </span>
                    </Show>
                    <Show when={item.sourceApp}>
                      <span class="row-source" title={item.sourceApp ?? undefined}>
                        {item.sourceApp}
                      </span>
                    </Show>
                    <span>
                      {formatRelativeTime(item.lastUsedAt ?? item.lastCopiedAt)}
                    </span>
                  </div>
                </div>
              )}
            </For>
          </Show>
        </div>

        <div class="preview-pane">
          <Show
            when={selectedItem()}
            fallback={<div class="empty">Select an item</div>}
          >
            {(item) => (
              <>
                <div class="preview-body">
                  <Show when={item().kind === "image"}>
                    <div class="preview-image-wrap">
                      <Show
                        when={
                          imageExpanded() && fullImageUrl()
                            ? fullImageUrl()
                            : detail()?.thumbDataUrl
                        }
                        fallback={
                          <div class="empty">
                            {previewFailed() ? "Image unavailable" : "Loading image..."}
                          </div>
                        }
                      >
                        {(src) => (
                          <img
                            class="preview-image"
                            src={src()}
                            alt="clipboard"
                            title={
                              imageExpanded()
                                ? "Click to show thumbnail"
                                : "Click to show full image"
                            }
                            onClick={() => void toggleFullImage()}
                            style={{ cursor: "zoom-in" }}
                          />
                        )}
                      </Show>
                    </div>
                  </Show>

                  <Show when={item().kind === "color" && item().colorCss}>
                    <div class="preview-color-wrap">
                      <div
                        class="preview-color-swatch"
                        style={{ background: item().colorCss! }}
                      />
                      <div class="preview-color-code">
                        {detail()?.textContent ?? item().previewText ?? item().colorCss}
                      </div>
                    </div>
                  </Show>

                  <Show when={item().kind === "link"}>
                    <div class="preview-link-card">
                      <div class="preview-link-host">
                        {extractHost(detail()?.textContent ?? item().previewText ?? item().title)}
                      </div>
                      <div class="preview-link-url">
                        {detail()?.textContent ?? item().previewText ?? item().title}
                      </div>
                    </div>
                  </Show>

                  <Show when={item().kind === "text"}>
                    <pre class="preview-text">
                      {detail()?.textContent ?? item().previewText ?? item().title}
                    </pre>
                  </Show>
                </div>

                <div class="meta-panel">
                  <div class="meta-row">
                    <span class="meta-key">Application</span>
                    <span class="meta-val">{item().sourceApp ?? "Unknown"}</span>
                  </div>
                  <div class="meta-row">
                    <span class="meta-key">Content type</span>
                    <span class="meta-val">{kindLabel(item().kind)}</span>
                  </div>
                  <Show
                    when={item().kind === "image"}
                    fallback={
                      <div class="meta-row">
                        <span class="meta-key">Characters / Words</span>
                        <span class="meta-val">
                          {item().charCount ?? 0} / {item().wordCount ?? 0}
                        </span>
                      </div>
                    }
                  >
                    <div class="meta-row">
                      <span class="meta-key">Dimensions</span>
                      <span class="meta-val">
                        {item().imageWidth ?? 0} × {item().imageHeight ?? 0}
                      </span>
                    </div>
                  </Show>
                  <div class="meta-row">
                    <span class="meta-key">Times copied</span>
                    <span class="meta-val">{item().copyCount}</span>
                  </div>
                  <div class="meta-row">
                    <span class="meta-key">Last used</span>
                    <span class="meta-val">
                      {formatFullTime(item().lastUsedAt ?? item().lastCopiedAt)} ·{" "}
                      {item().sourceDevice}
                    </span>
                  </div>
                </div>
              </>
            )}
          </Show>
        </div>
      </div>

      <div class="footer">
        <div class="footer-left">
          <span>{statusFlash() ?? footerCountLabel()}</span>
          <Show when={updateLabel()}>
            {(label) => (
              <button
                class="update-pill"
                type="button"
                disabled={Boolean(updateStatus()?.downloading)}
                onClick={() => void handleInstallUpdate()}
              >
                {label()}
              </button>
            )}
          </Show>
        </div>
        <div class="footer-actions">
          <button
            class="action-btn"
            type="button"
            onClick={() => void handlePaste(pasteOnEnter())}
            disabled={!selectedItem()}
          >
            <span>{pasteOnEnter() ? "Paste" : "Copy"}</span>
            <kbd>↵</kbd>
          </button>
          <button
            class="action-btn"
            type="button"
            onClick={() => setActionsOpen((v) => !v)}
          >
            <span>Actions</span>
            <kbd>{MOD_KEY}K</kbd>
          </button>
        </div>
      </div>

      <Show when={actionsOpen()}>
        <div class="popover-backdrop" onClick={() => setActionsOpen(false)}>
          <div class="action-menu" onClick={(e) => e.stopPropagation()}>
            <button
              class="menu-item"
              type="button"
              onClick={() => void handlePaste(true)}
            >
              <span>Paste to Active App</span>
              <kbd>{pasteOnEnter() ? "↵" : `${MOD_KEY}↵`}</kbd>
            </button>
            <button
              class="menu-item"
              type="button"
              onClick={() => void handlePaste(false)}
            >
              <span>Copy to Clipboard</span>
              <kbd>{pasteOnEnter() ? `${MOD_KEY}↵` : "↵"}</kbd>
            </button>
            <button
              class="menu-item"
              type="button"
              onClick={() => void handleSequentialPaste()}
            >
              <span>Paste in Order</span>
              <kbd>{MOD_KEY}⇧V</kbd>
            </button>
            <button
              class="menu-item"
              type="button"
              onClick={() => void handleItemAction("toggle_pin").catch(reportError)}
            >
              <span>{selectedItem()?.pinned ? "Unpin" : "Pin"}</span>
              <kbd>{MOD_KEY}⇧P</kbd>
            </button>
            <button
              class="menu-item danger"
              type="button"
              onClick={() => void handleItemAction("delete_item").catch(reportError)}
            >
              <span>Delete Item</span>
              <kbd>{MOD_KEY}⌫</kbd>
            </button>
            <div class="menu-sep" />
            <Show
              when={updateStatus()?.available}
              fallback={
                <button
                  class="menu-item"
                  type="button"
                  onClick={() => void handleCheckUpdate()}
                >
                  <span>Check for Updates...</span>
                </button>
              }
            >
              <button
                class="menu-item"
                type="button"
                disabled={Boolean(updateStatus()?.downloading)}
                onClick={() => void handleInstallUpdate()}
              >
                <span>{updateLabel()}</span>
              </button>
            </Show>
            <button
              class="menu-item"
              type="button"
              onClick={() => openSettings()}
            >
              <span>Settings...</span>
              <kbd>{MOD_KEY},</kbd>
            </button>
            <div class="menu-sep" />
            <button
              class="menu-item danger"
              type="button"
              onClick={() => void handleClearUnpinned().catch(reportError)}
            >
              <span>Clear Unpinned</span>
            </button>
          </div>
        </div>
      </Show>

      <Show when={settingsOpen()}>
        <div class="modal-backdrop" onClick={() => setSettingsOpen(false)}>
          <div class="modal" onClick={(e) => e.stopPropagation()}>
            <div class="modal-header">
              <div class="modal-title">Settings</div>
              <div class="modal-tabs">
                <button
                  type="button"
                  class="tab-btn"
                  classList={{ active: settingsTab() === "general" }}
                  onClick={() => setSettingsTab("general")}
                >
                  General
                </button>
                <button
                  type="button"
                  class="tab-btn"
                  classList={{ active: settingsTab() === "sync" }}
                  onClick={() => setSettingsTab("sync")}
                >
                  R2 Sync
                </button>
              </div>
            </div>

            <Show when={settingsTab() === "general"}>
              <form
                style={{ display: "flex", "flex-direction": "column", gap: "10px" }}
                onSubmit={handleSaveGeneral}
              >
                <label class="check-row">
                  <input
                    type="checkbox"
                    checked={pasteOnEnter()}
                    onChange={(e) => setPasteOnEnter(e.currentTarget.checked)}
                  />
                  <span>Paste immediately on Enter</span>
                </label>

                <label class="check-row">
                  <input
                    type="checkbox"
                    checked={showTrayIcon()}
                    onChange={(e) => setShowTrayIcon(e.currentTarget.checked)}
                  />
                  <span>Show menu bar / tray icon</span>
                </label>

                <div class="field-grid">
                  <div class="field">
                    <label>Global Hotkey</label>
                    <input
                      value={hotkey()}
                      onInput={(e) => setHotkey(e.currentTarget.value)}
                      required
                    />
                  </div>
                  <div class="field">
                    <label>Max Image Size (MB)</label>
                    <input
                      type="number"
                      min={1}
                      max={100}
                      value={maxImageMb()}
                      onInput={(e) => setMaxImageMb(Number(e.currentTarget.value))}
                    />
                  </div>
                </div>

                <div class="field">
                  <label>Sequential Paste Hotkey</label>
                  <input
                    value={sequentialHotkey()}
                    onInput={(e) => setSequentialHotkey(e.currentTarget.value)}
                    required
                  />
                </div>

                <div class="field">
                  <label>History Retention Mode</label>
                  <select
                    value={retentionMode()}
                    onChange={(e) =>
                      setRetentionMode(e.currentTarget.value as RetentionMode)
                    }
                  >
                    <option value="both">Both (Max Items & Max Days)</option>
                    <option value="count">Max Items</option>
                    <option value="days">Max Days</option>
                    <option value="unlimited">Unlimited</option>
                  </select>
                </div>

                <div class="field-grid">
                  <div class="field">
                    <label>Max Items</label>
                    <input
                      type="number"
                      min={1}
                      disabled={!countEnabled()}
                      value={maxHistoryItems()}
                      onInput={(e) =>
                        setMaxHistoryItems(Number(e.currentTarget.value))
                      }
                    />
                  </div>
                  <div class="field">
                    <label>Max Age (Days)</label>
                    <input
                      type="number"
                      min={1}
                      disabled={!daysEnabled()}
                      value={maxHistoryDays()}
                      onInput={(e) =>
                        setMaxHistoryDays(Number(e.currentTarget.value))
                      }
                    />
                  </div>
                </div>

                <div class="field">
                  <label>Ignored Apps (comma-separated)</label>
                  <input
                    value={ignoredAppsText()}
                    onInput={(e) => setIgnoredAppsText(e.currentTarget.value)}
                  />
                </div>

                <div class="modal-footer">
                  <div class="version-row">
                    <span>v{updateStatus()?.currentVersion ?? "0.1.4"}</span>
                    <Show
                      when={updateStatus()?.available}
                      fallback={
                        <button
                          class="btn"
                          type="button"
                          disabled={Boolean(updateStatus()?.checking)}
                          onClick={() => void handleCheckUpdate()}
                        >
                          {updateStatus()?.checking
                            ? "Checking..."
                            : "Check for Updates"}
                        </button>
                      }
                    >
                      <button
                        class="btn primary"
                        type="button"
                        disabled={Boolean(updateStatus()?.downloading)}
                        onClick={() => void handleInstallUpdate()}
                      >
                        {updateStatus()?.downloading
                          ? updateLabel()
                          : `Update v${updateStatus()?.version}`}
                      </button>
                    </Show>
                  </div>
                  <div style={{ display: "flex", gap: "8px" }}>
                    <button
                      class="btn"
                      type="button"
                      onClick={() => setSettingsOpen(false)}
                    >
                      Cancel
                    </button>
                    <button class="btn primary" type="submit" disabled={busy()}>
                      {busy() ? "Saving..." : "Save"}
                    </button>
                  </div>
                </div>
              </form>
            </Show>

            <Show when={settingsTab() === "sync"}>
              <form
                style={{ display: "flex", "flex-direction": "column", gap: "10px" }}
                onSubmit={handleSaveSync}
              >
                <div class="sync-status">
                  <span class={syncDotClass()} aria-hidden="true" />
                  <span>
                    {!syncStatus()?.enabled
                      ? "Not configured"
                      : syncStatus()?.lastError
                        ? "Sync error"
                        : syncStatus()?.pendingEvents
                          ? `${syncStatus()?.pendingEvents} pending`
                          : "Connected"}
                  </span>
                  <Show when={syncStatus()?.enabled}>
                    <button
                      class="btn"
                      type="button"
                      disabled={busy()}
                      onClick={() => void handleSyncNow()}
                    >
                      Sync Now
                    </button>
                  </Show>
                </div>
                <Show when={syncFeedback()}>
                  <div class="sync-feedback" role="status">{syncFeedback()}</div>
                </Show>
                <div class="field">
                  <label>Endpoint</label>
                  <input
                    placeholder="https://<account-id>.r2.cloudflarestorage.com"
                    value={endpoint()}
                    onInput={(e) => setEndpoint(e.currentTarget.value)}
                    required
                  />
                </div>
                <div class="field-grid">
                  <div class="field">
                    <label>Bucket</label>
                    <input
                      value={bucket()}
                      onInput={(e) => setBucket(e.currentTarget.value)}
                      required
                    />
                  </div>
                  <div class="field">
                    <label>Prefix</label>
                    <input
                      value={prefix()}
                      onInput={(e) => setPrefix(e.currentTarget.value)}
                    />
                  </div>
                </div>
                <div class="field-grid">
                  <div class="field">
                    <label>Region</label>
                    <input
                      value={region()}
                      onInput={(e) => setRegion(e.currentTarget.value)}
                    />
                  </div>
                  <div class="field">
                    <label>Interval (sec)</label>
                    <input
                      type="number"
                      min={5}
                      value={autoSyncSecs()}
                      onInput={(e) =>
                        setAutoSyncSecs(Number(e.currentTarget.value))
                      }
                    />
                  </div>
                </div>
                <div class="field">
                  <label>Access Key ID</label>
                  <input
                    value={accessKeyId()}
                    onInput={(e) => setAccessKeyId(e.currentTarget.value)}
                    required
                  />
                </div>
                <div class="field">
                  <label>
                    <span>Secret Access Key</span>
                    <Show when={syncStatus()?.hasSecretAccessKey}>
                      <span class="saved-badge">Saved</span>
                    </Show>
                  </label>
                  <input
                    type="password"
                    placeholder={
                      syncStatus()?.hasSecretAccessKey
                        ? "Saved — enter new value to overwrite"
                        : "Enter R2 Secret Access Key"
                    }
                    value={secretAccessKey()}
                    onInput={(e) => setSecretAccessKey(e.currentTarget.value)}
                    required={!syncStatus()?.hasSecretAccessKey}
                  />
                </div>
                <div class="field">
                  <label>
                    <span>E2EE Passphrase</span>
                    <Show when={syncStatus()?.hasPassphrase}>
                      <span class="saved-badge">Saved</span>
                    </Show>
                  </label>
                  <input
                    type="password"
                    placeholder={
                      syncStatus()?.hasPassphrase
                        ? "Saved — enter new passphrase to overwrite"
                        : "Enter E2EE Passphrase"
                    }
                    value={passphrase()}
                    onInput={(e) => setPassphrase(e.currentTarget.value)}
                    required={!syncStatus()?.hasPassphrase}
                  />
                </div>
                <label class="check-row">
                  <input
                    type="checkbox"
                    checked={pushLatest()}
                    onChange={(e) => setPushLatest(e.currentTarget.checked)}
                  />
                  <span>Push latest remote item to local clipboard</span>
                </label>
                <div class="modal-footer">
                  <span />
                  <div style={{ display: "flex", gap: "8px" }}>
                    <button
                      class="btn"
                      type="button"
                      onClick={() => setSettingsOpen(false)}
                    >
                      Cancel
                    </button>
                    <button class="btn primary" type="submit" disabled={busy()}>
                      {busy() ? "Syncing..." : "Save & Sync"}
                    </button>
                  </div>
                </div>
              </form>
            </Show>
          </div>
        </div>
      </Show>
    </div>
  );
}

function kindLabel(kind: ClipKind): string {
  switch (kind) {
    case "text":
      return "Plain Text";
    case "link":
      return "Link";
    case "color":
      return "Color";
    case "image":
      return "Image (PNG)";
  }
}

function extractHost(url: string): string {
  try {
    return new URL(url.trim()).host;
  } catch {
    return "Link";
  }
}

function formatRelativeTime(ms: number): string {
  const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (diffSec < 60) return "now";
  const mins = Math.floor(diffSec / 60);
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h`;
  const days = Math.floor(hrs / 24);
  return `${days}d`;
}

function formatFullTime(ms: number): string {
  return new Date(ms).toLocaleString();
}
