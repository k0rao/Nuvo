import { describe, expect, it } from "vitest";
import * as Q from "./queue";
import { seededRandom } from "./shuffle";
import { isStation, isWave, type QueueEntry, type Track } from "./types";

const track = (id: string, artists = `Artist ${id}`): Track => ({ id, title: `Song ${id}`, artists, coverUrl: "", durationMs: 200_000 });
let next = 0;
const newId = () => `e${++next}`;

const base = (): Q.QueueState => ({
  entries: [
    { entryId: "l1", track: track("seed"), origin: "list", order: 0 },
    { entryId: "w1", track: track("wave-b"), origin: "wave", order: 1 },
    { entryId: "w2", track: track("wave-c"), origin: "wave", order: 2 },
    { entryId: "x1", track: track("queued"), origin: "queued", order: 3 },
  ],
  index: 1,
});

describe("wave queue", () => {
  it("appendBatch tags entries with the given origin", () => {
    const state = Q.fromList([track("seed")], 0, false, seededRandom(1), newId);
    const withContinue = Q.appendBatch(state, [track("cont")], false, seededRandom(1), newId);
    expect(withContinue.entries.map((e) => e.origin)).toEqual(["list", "continuation"]);
    const withWave = Q.appendBatch(withContinue, [track("w")], false, seededRandom(1), newId, undefined, "wave");
    expect(withWave.entries.map((e) => e.origin)).toEqual(["list", "continuation", "wave"]);
    expect(withWave.entries.map((e) => e.track.id)).toEqual(["seed", "cont", "w"]);
  });

  it("dropWave removes wave entries and keeps the playing wave song as a list entry", () => {
    const state = base();
    const dropped = Q.dropWave(state);
    expect(dropped.entries.map((e) => e.track.id)).toEqual(["seed", "wave-b", "queued"]);
    expect(dropped.entries.map((e) => e.origin)).toEqual(["list", "list", "queued"]);
    expect(Q.current(dropped)?.track.id).toBe("wave-b");
    expect(dropped.index).toBe(1);
  });

  it("dropWave leaves a manual queue alone and removes all wave entries when the current one is manual", () => {
    const manual: Q.QueueState = { entries: [base().entries[0], base().entries[3]], index: 0 };
    expect(Q.dropWave(manual)).toBe(manual);
    const state = base();
    state.index = 0;
    const dropped = Q.dropWave(state);
    expect(dropped.entries.map((e) => e.track.id)).toEqual(["seed", "queued"]);
    expect(dropped.index).toBe(0);
  });

  it("dropWave shrinks a queue that held only wave songs to the current one", () => {
    const state: Q.QueueState = {
      entries: [
        { entryId: "w1", track: track("a"), origin: "wave", order: 0 },
        { entryId: "w2", track: track("b"), origin: "wave", order: 1 },
      ] as QueueEntry[],
      index: 0,
    };
    const dropped = Q.dropWave(state);
    expect(dropped.entries.map((e) => [e.track.id, e.origin])).toEqual([["a", "list"]]);
    expect(dropped.index).toBe(0);
    expect(Q.dropWave(Q.EMPTY_QUEUE)).toBe(Q.EMPTY_QUEUE);
  });

  it("treats wave as a station context", () => {
    expect(isStation("wave:abc")).toBe(true);
    expect(isStation("radio:abc")).toBe(true);
    expect(isStation("continue:queue")).toBe(false);
    expect(isWave("wave:abc")).toBe(true);
    expect(isWave("wave")).toBe(true);
    expect(isWave("radio:abc")).toBe(false);
    expect(isWave(null)).toBe(false);
  });

  it("a wave station asks for more instead of wrapping", () => {
    const state = Q.fromList([track("seed")], 0, false, seededRandom(1), newId);
    expect(Q.nextStep(state, "off", true, true)).toEqual({ kind: "more" });
    expect(Q.nextStep(state, "one", true, false)).toEqual({ kind: "more" });
  });
});
