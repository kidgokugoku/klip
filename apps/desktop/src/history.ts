import { batch, createSignal } from "solid-js";
import type { ClipItem, ClipKind, FilterValue } from "./types";

const PAGE_SIZE = 48;
const QUERY_LIMIT = 500; // ClipStore::query_items caps each request.

interface Query {
  search: string | null;
  kind: ClipKind | null;
  pinnedOnly: boolean;
  offset: number;
  limit: number;
}

export function hasFullPreview(item: ClipItem) {
  // compact_preview trims whitespace and adds an ellipsis on truncation.
  // Match Rust's char count by counting Unicode code points, not UTF-16 units.
  const text = item.previewText;
  return (
    item.kind !== "image" &&
    text != null &&
    !text.endsWith("…") &&
    Array.from(text).length === item.charCount
  );
}

export function createHistory(
  fetchPage: (query: Query) => Promise<ClipItem[]>,
  reportError: (message: string) => void,
) {
  const [items, setItems] = createSignal<ClipItem[]>([]);
  const [selectedIdx, setSelectedIdx] = createSignal(0);
  const [hasMore, setHasMore] = createSignal(false);
  const [status, setStatus] = createSignal<"idle" | "loading" | "failed">("idle");
  let criteria: Omit<Query, "offset" | "limit"> = {
    search: null,
    kind: null,
    pinnedOnly: false,
  };
  let generation = 0;
  let paging = false;
  let composing = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  function cancel() {
    clearTimeout(timer);
    generation++;
    paging = false;
  }

  function clear() {
    batch(() => {
      setItems([]);
      setSelectedIdx(0);
      setHasMore(false);
    });
  }

  function setQuery(search: string, filter: FilterValue, isComposing: boolean) {
    const debounce = search && (criteria.search !== search || composing);
    composing = isComposing;
    criteria = {
      search: search || null,
      kind: filter === "all" || filter === "pinned" ? null : filter,
      pinnedOnly: filter === "pinned",
    };
    if (!composing && !debounce) return refreshItems();

    // Invalidate the selection and any outstanding pages before the delay.
    cancel();
    setStatus("loading");
    clear();
    if (!composing) timer = setTimeout(() => void refreshItems(), 40);
  }

  async function refreshItems(keepSelection = false) {
    cancel();
    if (composing) return;
    const token = generation;
    setStatus("loading");
    if (!keepSelection) clear();
    // Leave room for new entries to push the selection past the old boundary.
    const count = Math.max(items().length, selectedIdx() + PAGE_SIZE);
    const list: ClipItem[] = [];
    try {
      // Read one extra row so a full final page doesn't imply another page.
      while (list.length <= count) {
        const limit = Math.min(QUERY_LIMIT, count + 1 - list.length);
        const page = await fetchPage({ ...criteria, offset: list.length, limit });
        if (token !== generation) return;
        list.push(...page);
        if (page.length < limit) break;
      }
      const id = items()[selectedIdx()]?.id;
      const more = list.length > count;
      if (more) list.pop();
      const idx = id ? list.findIndex((item) => item.id === id) : -1;
      const fallback = Math.max(0, Math.min(selectedIdx(), list.length - 1));
      batch(() => {
        setItems(list);
        setSelectedIdx(idx >= 0 ? idx : fallback);
        setHasMore(more);
        setStatus("idle");
      });
    } catch (err) {
      if (token !== generation) return;
      clear();
      setStatus("failed");
      reportError(String(err));
    }
  }

  async function loadMore() {
    if (status() !== "idle" || paging || !hasMore()) return;
    const token = generation;
    paging = true;
    try {
      const page = await fetchPage({
        ...criteria,
        offset: items().length,
        limit: PAGE_SIZE + 1,
      });
      if (token !== generation) return;
      batch(() => {
        setHasMore(page.length > PAGE_SIZE);
        if (page.length) setItems((prev) => [...prev, ...page.slice(0, PAGE_SIZE)]);
      });
    } catch (err) {
      if (token === generation) reportError(String(err));
    } finally {
      if (token === generation) paging = false;
    }
  }

  return {
    items, selectedIdx, setSelectedIdx, hasMore, status,
    setQuery, refreshItems, loadMore, cancel,
  };
}
