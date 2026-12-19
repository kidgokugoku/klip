import { expect, test } from "bun:test";
import { createHistory, hasFullPreview } from "./history";

const rows = (count) => Array.from({ length: count }, (_, i) => ({ id: String(i) }));

function pendingHistory() {
  const requests = [];
  const errors = [];
  const history = createHistory((query) => {
    const request = Promise.withResolvers();
    requests.push({ ...request, query });
    return request.promise;
  }, (error) => errors.push(error));
  return { history, requests, errors };
}

test("search invalidates the selection and in-flight page before debounce", async () => {
  const { history, requests } = pendingHistory();
  const first = history.setQuery("", "all", false);
  requests[0].resolve(rows(49));
  await first;
  history.setSelectedIdx(4);
  const page = history.loadMore();
  history.setQuery("abc", "all", false);
  expect(requests).toHaveLength(2);
  expect(history.items()).toEqual([]);
  expect(history.selectedIdx()).toBe(0);
  requests[1].resolve([{ id: "old" }]);
  await page;
  expect(history.items()).toEqual([]);
  const latest = history.setQuery("abc", "pinned", false);
  expect(requests[2].query).toMatchObject({ offset: 0, search: "abc", pinnedOnly: true });
  requests[2].resolve([{ id: "current" }]);
  await latest;
  expect(history.items()).toEqual([{ id: "current" }]);
});

test("composition suppresses intermediate searches and background refreshes", async () => {
  const { history, requests } = pendingHistory();
  history.setQuery("pin", "all", true);
  history.setQuery("拼", "all", true);
  await history.refreshItems(true);
  expect(requests).toHaveLength(0);
  history.setQuery("拼", "all", false);
  const refresh = history.refreshItems(true);
  expect(requests).toHaveLength(1);
  expect(requests[0].query.search).toBe("拼");
  requests[0].resolve([]);
  await refresh;
  expect(history.status()).toBe("idle");
});

test("an obsolete page cannot unlock or overwrite a newer page", async () => {
  const { history, requests, errors } = pendingHistory();
  const first = history.setQuery("", "all", false);
  requests[0].resolve(rows(49));
  await first;
  const oldPage = history.loadMore();
  const refresh = history.setQuery("", "image", false);
  requests[2].resolve(rows(49));
  await refresh;
  const newPage = history.loadMore();
  requests[1].reject("old error");
  await oldPage;
  await history.loadMore();
  expect(requests).toHaveLength(4);
  expect(requests[3].query).toMatchObject({ offset: 48, kind: "image" });
  requests[3].resolve([{ id: "new" }]);
  await newPage;
  expect(history.items().at(-1).id).toBe("new");
  expect(history.hasMore()).toBe(false);
  expect(errors).toEqual([]);
});

test("refresh respects the 500 row cap and keeps the selected ID after reordering", async () => {
  const data = rows(48 * 12);
  const calls = [];
  const history = createHistory(async ({ offset, limit }) => {
    calls.push([offset, limit]);
    return data.slice(offset, offset + Math.min(500, limit));
  }, () => {});
  await history.refreshItems();
  for (let i = 1; i < 12; i++) await history.loadMore();
  expect(history.hasMore()).toBe(false);
  history.setSelectedIdx(520);
  data.unshift({ id: "new" });
  await history.refreshItems(true);
  expect(calls.slice(-2)).toEqual([[0, 500], [500, 77]]);
  expect(history.items()[history.selectedIdx()].id).toBe("520");
  expect(history.hasMore()).toBe(true);
});

test("only current failures are shown, and a failed refresh leaves no stale selection", async () => {
  const { history, requests, errors } = pendingHistory();
  const old = history.refreshItems();
  const current = history.refreshItems();
  requests[1].resolve([{ id: "current" }]);
  await current;
  requests[0].reject("ignored");
  await old;
  expect(history.items()[0].id).toBe("current");
  const next = history.refreshItems(true);
  requests[2].reject("failed");
  await next;
  expect(errors).toEqual(["failed"]);
  expect(history.items()).toEqual([]);
  expect(history.status()).toBe("failed");
  const retry = history.refreshItems();
  requests[3].resolve([]);
  await retry;
  expect(history.status()).toBe("idle");
});

test("a new clipboard item cannot displace the selection at the end of the list", async () => {
  const data = rows(48);
  const history = createHistory(
    async ({ offset, limit }) => data.slice(offset, offset + limit),
    () => {},
  );
  await history.refreshItems();
  history.setSelectedIdx(47);
  data.unshift({ id: "new" });
  await history.refreshItems(true);
  expect(history.items()[history.selectedIdx()].id).toBe("47");
  expect(history.hasMore()).toBe(false);
});

test("preview reuse accounts for trimming, Unicode and the truncation ellipsis", () => {
  const complete = (previewText, charCount) =>
    hasFullPreview({ kind: "text", previewText, charCount });
  expect(complete("A🧡", 2)).toBe(true);
  expect(complete("A🧡", 3)).toBe(false);
  expect(complete("abc", 4)).toBe(false);
  expect(complete("a".repeat(400) + "…", 401)).toBe(false);
  expect(complete(null, null)).toBe(false);
  expect(hasFullPreview({ kind: "image" })).toBe(false);
});
