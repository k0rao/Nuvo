import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CatalogPort } from "./adapters";
import { createWave } from "./wave";
import { toSnapshot } from "./snapshot";
import { advance, BASE, createHarness, FakeDaemon, flush, track, y } from "./test/harness";
import { isStation, isWave } from "./types";

const catalog = (search: Record<string, ReturnType<typeof track>[]>, radio: ReturnType<typeof track>[] = []): CatalogPort & { queries: string[] } => {
  const queries: string[] = [];
  return {
    queries,
    searchFiltered: async (query) => {
      queries.push(query);
      return search[query] ?? [];
    },
    radio: async () => radio,
  };
};

describe("createWave", () => {
  it("searches the catalog for the plan and ranks only fresh candidates", async () => {
    const daemon = new FakeDaemon();
    const seed = track(y("a"), { title: "Seed Song", artists: "Seed Artist" });
    const close = track("close", { title: "Close Song", artists: "Close Artist" });
    const second = track("second", { title: "Second Song", artists: "Second Artist" });
    const radio = track("radio-song", { title: "Radio Song", artists: "Radio Artist" });
    const recent = track("recent-id", { title: "Recent", artists: "Recent Artist" });
    const port = catalog({ "Close Artist Close Song": [close, recent], "Second Artist Second Song": [second, close] }, [radio, seed]);
    let rankBody: { candidates: Array<{ id: string }>; seed: { id: string }; recent: string[]; limit: number } | null = null;
    daemon.on("POST /v1/recs/wave/plan", async () =>
      Response.json({
        seedId: seed.id,
        source: "lastfm",
        cached: false,
        queries: [
          { query: "Close Artist Close Song", kind: "track" },
          { query: "Second Artist Second Song", kind: "track" },
          { query: "   ", kind: "artist" },
        ],
        similarArtists: [],
      }),
    );
    daemon.on("POST /v1/recs/wave/rank", async (request) => {
      rankBody = await request.json();
      return Response.json({
        batchId: "b1",
        source: "lastfm",
        items: [
          { track: toSnapshot(second), reason: { kind: "similar", name: "Seed Song" } },
          { track: toSnapshot(close), reason: { kind: "similar", name: "Seed Song" } },
        ],
      });
    });
    const got = await createWave(BASE, port, daemon.fetch).next({
      context: `wave:${seed.id}`,
      seeds: [seed.id],
      seedTracks: [seed],
      recent: [recent.id],
      sessionId: "s1",
      limit: 10,
    });
    expect(port.queries).toEqual(["Close Artist Close Song", "Second Artist Second Song"]);
    expect(got.map((t) => t.id)).toEqual(["second", "close"]);
    expect(got[0].reason).toEqual({ kind: "similar", name: "Seed Song" });
    expect(rankBody!.seed.id).toBe(seed.id);
    expect(rankBody!.recent).toEqual([recent.id]);
    expect(rankBody!.limit).toBe(10);
    expect(rankBody!.candidates.map((c) => c.id).sort()).toEqual(["close", "radio-song", "second"]);
    expect(daemon.callsTo("POST", "/v1/recs/wave/plan")[0].body).toContain("Seed Song");
  });

  it("falls back to radio tracks with a per-artist cap when ranking fails", async () => {
    const daemon = new FakeDaemon();
    const seed = track(y("a"));
    const one = track("x1", { artists: "Band X" });
    const two = track("x2", { artists: "Band X" });
    const three = track("x3", { artists: "Band X" });
    const other = track("y1", { artists: "Band Y" });
    daemon.on("POST /v1/recs/wave/plan", () => new Response(null, { status: 500 }));
    daemon.on("POST /v1/recs/wave/rank", () => new Response(null, { status: 500 }));
    const got = await createWave(BASE, catalog({}, [one, two, three, other]), daemon.fetch).next({
      context: `wave:${seed.id}`,
      seeds: [seed.id],
      seedTracks: [seed],
      recent: [],
      sessionId: null,
      limit: 10,
    });
    expect(got.map((t) => t.id)).toEqual(["x1", "x2", "y1"]);
    expect(daemon.callsTo("POST", "/v1/recs/wave/rank")).toHaveLength(1);
  });

  it("respects suppressions when the fallback runs", async () => {
    const daemon = new FakeDaemon();
    const seed = track(y("a"));
    const hidden = track("hidden", { title: "Hidden", artists: "Band" });
    const visible = track("visible", { title: "Visible", artists: "Band" });
    daemon.on("POST /v1/recs/wave/rank", () => new Response(null, { status: 500 }));
    daemon.on("GET /v1/recs/suppressions", () =>
      Response.json({
        items: [{ id: 1, scope: "exact", origin: "user", track: toSnapshot(hidden), fadesAt: null }],
      }),
    );
    const got = await createWave(BASE, catalog({}, [hidden, visible]), daemon.fetch).next({
      context: `wave:${seed.id}`,
      seeds: [seed.id],
      seedTracks: [seed],
      recent: [],
      sessionId: null,
      limit: 10,
    });
    expect(got.map((t) => t.id)).toEqual(["visible"]);
  });

  it("asks for nothing without a seed snapshot", async () => {
    const daemon = new FakeDaemon();
    const port = catalog({});
    const got = await createWave(BASE, port, daemon.fetch).next({
      context: "wave:gone",
      seeds: ["gone"],
      recent: [],
      sessionId: null,
      limit: 10,
    });
    expect(got).toEqual([]);
    expect(port.queries).toEqual([]);
    expect(daemon.calls).toHaveLength(0);
  });
});

const list = (...letters: string[]) => letters.map((l) => track(y(l)));
const ids = (h: ReturnType<typeof createHarness>) => h.engine.getView().entries.map((e) => [e.track.id, e.origin]);

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date("2026-12-30T12:00:00Z"));
});
afterEach(() => vi.useRealTimers());

describe("engine wave", () => {
  it("starts from the seed and appends wave entries that grow from the current song", async () => {
    const h = createHarness();
    const seed = track(y("a"));
    h.engine.setRepeat("all");
    h.wave.answers = [[track(y("b")), track(y("c"))], [track(y("d"))]];
    h.engine.startWave(seed);
    await flush();

    let view = h.engine.getView();
    expect(view.context).toBe(`wave:${seed.id}`);
    expect(isWave(view.context)).toBe(true);
    expect(isStation(view.context)).toBe(true);
    expect(view.repeat).toBe("off");
    expect(view.continuing).toBe(true);
    expect(ids(h)).toEqual([
      [seed.id, "list"],
      [y("b"), "wave"],
      [y("c"), "wave"],
    ]);
    expect(h.continuation.requests).toHaveLength(0);
    expect(h.wave.requests[0]).toMatchObject({ context: `wave:${seed.id}`, seeds: [seed.id], limit: 10 });
    expect(h.wave.requests[0].seedTracks?.map((t) => t.id)).toEqual([seed.id]);

    h.engine.next();
    await flush();
    await advance(500);
    expect(h.engine.getView().current?.track.id).toBe(y("b"));
    const second = h.wave.requests[1];
    expect(second.context).toBe(`wave:${y("b")}`);
    expect(second.seeds).toEqual([y("b")]);
    expect(second.seedTracks?.map((t) => t.id)).toEqual([y("b")]);
    expect(ids(h).at(-1)).toEqual([y("d"), "wave"]);
    expect(h.engine.getView().continuing).toBe(true);
  });

  it("turns off on the second press, keeping the playing song and manual entries", async () => {
    const h = createHarness();
    const seed = track(y("a"));
    h.wave.answers = [[track(y("b")), track(y("c"))]];
    h.engine.startWave(seed);
    await flush();
    h.engine.next();
    await flush();
    h.engine.next();
    await flush();
    expect(h.engine.getView().current?.track.id).toBe(y("c"));

    h.engine.toggleWave();
    await flush();
    const view = h.engine.getView();
    expect(view.context).toBeNull();
    expect(isStation(view.context)).toBe(false);
    expect(view.current?.track.id).toBe(y("c"));
    expect(view.entries.every((e) => e.origin !== "wave")).toBe(true);
    expect(view.entries.every((e) => e.origin === "list")).toBe(true);
    // The seed stays as a manual entry and the playing wave song becomes one; past wave songs are dropped.
    expect(ids(h).map(([id]) => id)).toEqual([seed.id, y("c")]);
    expect(view.continuing).toBe(false);

    // No refill is scheduled once Wave is off.
    const requests = h.wave.requests.length;
    await advance(1500);
    expect(h.wave.requests).toHaveLength(requests);
  });

  it("discards a batch that arrives after Wave was turned off", async () => {
    const h = createHarness();
    const seed = track(y("a"));
    h.wave.hold = true;
    h.engine.startWave(seed);
    await flush();
    expect(h.wave.pendingResolve).not.toBeNull();
    h.engine.toggleWave();
    h.wave.pendingResolve!(list("d", "e"));
    await flush();
    expect(ids(h)).toEqual([[seed.id, "list"]]);
    expect(h.engine.getView().context).toBeNull();
  });

  it("starts from whatever is playing when no track is passed", async () => {
    const h = createHarness();
    h.engine.playList(list("q"));
    await flush();
    h.engine.toggleWave();
    await flush();
    expect(h.engine.getView().context).toBe(`wave:${y("q")}`);
    expect(h.wave.requests[0].seedTracks?.map((t) => t.id)).toEqual([y("q")]);
    h.engine.toggleWave();
    expect(h.engine.getView().context).toBeNull();
  });
});
