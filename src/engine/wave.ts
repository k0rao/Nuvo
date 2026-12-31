import { capPerArtist, hiddenBy, localRelatedFor, post, radioListFor, type CatalogPort } from "./adapters";
import type { ContinuationPort, ContinuationRequest, Suggested } from "./continuation";
import { fromSnapshot, toSnapshot } from "./snapshot";
import type { MatchPort } from "./sources/ports";
import { idKind, type RankReason, type Track } from "./types";

export const WAVE_QUERY_LIMIT = 14;
export const WAVE_CANDIDATES = 400;

interface WaveQuery {
  query?: unknown;
  kind?: unknown;
}

interface WavePlan {
  queries?: WaveQuery[];
}

interface WaveRankItem {
  track: unknown;
  reason?: RankReason;
}

export function createWave(base: string, catalog: CatalogPort, doFetch: typeof fetch = (i, n) => fetch(i, n), match?: MatchPort): ContinuationPort {
  const listFor = radioListFor(base, catalog, doFetch);
  const localRelated = localRelatedFor(base, doFetch);
  return {
    async next(request: ContinuationRequest): Promise<Suggested[]> {
      const seed = request.seedTracks?.[0];
      if (!seed) return [];
      const signal = AbortSignal.timeout(30_000);
      const seedSnapshot = toSnapshot(seed);
      const recent = new Set(request.recent);

      const localSeed = idKind(seed.id) === "local";
      const radioAndPlan = async (): Promise<{ plan: WavePlan | null; lists: Track[][] }> => {
        const plan = await post<WavePlan>(doFetch, `${base}/v1/recs/wave/plan`, { seed: seedSnapshot, recent: request.recent }, signal).catch(() => null);
        const queries = (Array.isArray(plan?.queries) ? plan.queries : [])
          .map((q) => (typeof q.query === "string" && q.query.trim() ? q.query.trim() : null))
          .filter((q): q is string => q !== null)
          .slice(0, WAVE_QUERY_LIMIT);
        const searches = await Promise.all(
          queries.map(async (query) => {
            try {
              return await catalog.searchFiltered(query, "songs", signal);
            } catch {
              return [] as Track[];
            }
          }),
        );
        const related = await localRelated(seed.id, signal);
        const local = (related?.items ?? []).map(fromSnapshot).filter((t): t is Track => t !== null);
        let streamed: Track[] = [];
        if (localSeed) {
          const seedTrack = related?.seed ? fromSnapshot(related.seed) : seed;
          const standIn = seedTrack && match ? await match.approvedOn("youtube", seedTrack, signal).catch(() => null) : null;
          streamed = standIn ? await listFor(standIn.track.id, signal) : [];
        } else {
          streamed = await listFor(seed.id, signal);
        }
        return { plan, lists: [...searches, streamed, local] };
      };

      const { lists } = await radioAndPlan();
      const byId = new Map<string, Track>();
      for (const list of lists) {
        for (const track of list) {
          if (!track || typeof track.id !== "string" || track.id === "" || track.id === seed.id) continue;
          if (recent.has(track.id) || byId.has(track.id)) continue;
          byId.set(track.id, track);
        }
      }
      const raw = [...byId.values()].slice(0, WAVE_CANDIDATES);
      if (raw.length === 0) return [];

      const ranked = await post<{ items?: WaveRankItem[] }>(
        doFetch,
        `${base}/v1/recs/wave/rank`,
        {
          seed: seedSnapshot,
          recent: request.recent,
          candidates: raw.map(toSnapshot),
          sessionId: request.sessionId ?? undefined,
          limit: request.limit,
          tzOffsetMin: new Date().getTimezoneOffset(),
        },
        signal,
      ).catch(() => null);

      if (ranked && Array.isArray(ranked.items)) {
        const tracks = new Map(raw.map((t) => [t.id, t]));
        const picked: Suggested[] = [];
        for (const item of ranked.items) {
          if (picked.length >= request.limit) break;
          const id = (item.track as { id?: unknown } | null)?.id;
          const track = (typeof id === "string" ? tracks.get(id) : undefined) ?? fromSnapshot(item.track);
          if (!track) continue;
          picked.push(item.reason ? { ...track, reason: item.reason } : track);
        }
        return picked;
      }

      // The daemon could not rank: keep the local rules so Wave never goes silent.
      const hidden = await hiddenBy(base, doFetch, signal).catch(() => () => false);
      return capPerArtist(raw.filter((t) => !hidden(t))).slice(0, request.limit);
    },
  };
}
