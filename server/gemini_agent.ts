import {
  GoogleGenAI,
  Type,
  type Content,
  type FunctionDeclaration,
} from '@google/genai';
import type { CallContextWire, SaiyUdsHost } from './uds_host';

export interface ToolCallTrace {
  tool: string;
  locationTool: string;
  args: Record<string, unknown>;
  ok: boolean;
  errorCode?: string;
  reply: Record<string, unknown>;
  durationMs: number;
}

export interface AgentTurnResponse {
  reply: string;
  toolCalls: ToolCallTrace[];
  model: string;
}

export type SupportedAgentModel = 'gemini-3.1-flash-lite' | 'gemini-4-hydrogen';

const DEFAULT_MODEL: SupportedAgentModel = 'gemini-3.1-flash-lite';
const FALLBACK_MODEL: SupportedAgentModel = 'gemini-4-hydrogen';

function isTransientDemandError(err: unknown): boolean {
  const msg = err instanceof Error ? err.message : String(err);
  return (
    msg.includes('503') ||
    msg.includes('UNAVAILABLE') ||
    msg.includes('high demand') ||
    msg.includes('overloaded') ||
    msg.includes('429')
  );
}

function formatGeminiError(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err);
  try {
    const parsed = JSON.parse(raw) as { error?: { code?: number; message?: string; status?: string } };
    if (parsed?.error?.message) {
      const code = parsed.error.code ? `HTTP ${parsed.error.code}` : 'API error';
      return `Gemini ${code}: ${parsed.error.message}`;
    }
  } catch {
    // Keep original message if not raw JSON.
  }
  return raw;
}

const LOCATION_TOOLS: FunctionDeclaration[] = [
  {
    name: 'location_execute',
    description:
      'Compute routes, ETAs, nearby POIs, corridor stops, time-space isochrones, trip history, or live snapshot using the deterministic Rust spatial engine.',
    parameters: {
      type: Type.OBJECT,
      properties: {
        action: {
          type: Type.STRING,
          enum: [
            'route',
            'eta',
            'search_corridor',
            'search_nearby',
            'snapshot',
            'isochrone',
            'trip_history',
          ],
          description: 'Spatial query action to execute.',
        },
        vehicle: {
          type: Type.STRING,
          enum: ['two_wheeler', 'car', 'walk', 'run'],
          description: 'Vehicle profile (default two_wheeler).',
        },
        origin: {
          type: Type.STRING,
          description: 'Optional origin place name or lat,lon. Omit to use live current location.',
        },
        destination: {
          type: Type.STRING,
          description: 'Destination place name, personal alias (e.g. Home, last_parked), or lat,lon.',
        },
        start_guidance: {
          type: Type.BOOLEAN,
          description: 'Set true to start active turn-by-turn guidance; false for quick ETA checks.',
        },
        stops: {
          type: Type.ARRAY,
          description:
            'Optional places/landmarks to STOP at along the route (e.g. flower shop, pharmacy, ATM). Do NOT put roads/streets here — use via_roads for roads/paths.',
          items: {
            type: Type.OBJECT,
            properties: {
              category: {
                type: Type.STRING,
                description: 'Stop category (e.g. pharmacy, florist, supermarket, fuel, cafe).',
              },
              query: {
                type: Type.STRING,
                description:
                  'Specific shop name or keyword (e.g. "Flower Shop", "Appolo pharmcy", "flowers", "medicines").',
              },
              order: { type: Type.STRING, enum: ['any', 'first', 'last'] },
              before_hhmm: { type: Type.STRING },
              before_via: {
                type: Type.STRING,
                description: 'Optional road/junction/area name that this stop must happen BEFORE reaching (e.g. "Argora Chowk").',
              },
              after_via: {
                type: Type.STRING,
                description: 'Optional road/junction/area name that this stop must happen AFTER passing (e.g. "Harmu").',
              },
              near: {
                type: Type.STRING,
                description: 'Optional landmark/locality anchor to bias stop selection near (e.g. "Firayalal", "Ashok Nagar").',
              },
            },
            required: ['category'],
          },
        },
        via_roads: {
          type: Type.ARRAY,
          items: { type: Type.STRING },
          description:
            'Specific roads, streets, lanes, highways, junctions/chowks, or landmark-anchored roads to drive THROUGH continuously (e.g. ["Ashok Nagar, Road Number 1"], ["Argora Chowk", "Ranchi Ring Road"], ["road beside Ashok Nagar Park"]). Always use via_roads (never stops) for roads/junctions.',
        },
        via_areas: {
          type: Type.ARRAY,
          items: { type: Type.STRING },
          description:
            'Broad neighborhoods, localities, or zones to pass through (e.g. ["Doranda"], ["Kanke"]). Use via_areas instead of via_roads when the user names an area/locality rather than a specific street.',
        },
        avoid_places: {
          type: Type.ARRAY,
          items: { type: Type.STRING },
          description:
            'Ephemeral one-trip roads, junctions, or areas to AVOID on this route only (e.g. ["Kadru Road"], ["Kantatoli Chowk"]). Never mutates personal memory unless the user explicitly says "always avoid".',
        },
        route_prefs: {
          type: Type.ARRAY,
          items: {
            type: Type.STRING,
            enum: [
              'main_roads',
              'no_flyovers',
              'fewer_turns',
              'shortest',
              'avoid_highways',
              'avoid_tolls',
              'scenic',
              'lit_only',
            ],
          },
          description:
            'Route style preferences: main_roads (stay on wide arterials / skip narrow lanes), no_flyovers (stay on ground roads), fewer_turns (simplest route), shortest, avoid_highways, avoid_tolls, scenic, lit_only.',
        },
        target_distance_km: {
          type: Type.NUMBER,
          description:
            'Target round-trip loop distance in km (e.g. 5.0 for "5 km morning run loop" when origin == destination or destination is "round trip").',
        },
        category: {
          type: Type.STRING,
          description: 'POI category for search_nearby/search_corridor/isochrone (e.g. pharmacy, supermarket, cafe, fuel, hospital).',
        },
        query: { type: Type.STRING, description: 'Free-text POI or place search filter.' },
        radius_m: { type: Type.NUMBER, description: 'Search radius in meters.' },
        limit: { type: Type.INTEGER, description: 'Max number of POIs to return.' },
        depart_at: { type: Type.STRING, description: 'Optional departure time HH:MM or ISO.' },
        arrive_by: { type: Type.STRING, description: 'Optional target arrival time HH:MM.' },
        history_days: { type: Type.INTEGER, description: 'Days of trip history for trip_history.' },
        avoid_tags: {
          type: Type.ARRAY,
          items: { type: Type.STRING },
          description: 'Optional overlay tags to avoid (e.g. waterlogged_rain, rough_surface).',
        },
        max_detour_min: {
          type: Type.NUMBER,
          description:
            'Maximum allowed stop detour in minutes (default 10; set 25-45 when user says they have time or want to include further stops).',
        },
        time_budget_min: { type: Type.NUMBER, description: 'Isochrone travel time budget in minutes.' },
        aqi_aware: { type: Type.BOOLEAN, description: 'Enable BreathBudget AQI exposure route scoring.' },
        allow_web_lookup: { type: Type.BOOLEAN, description: 'Allow lazy web metadata lookup.' },
      },
      required: ['action'],
    },
  },
  {
    name: 'location_memory',
    description: 'Read or manage saved personal places, avoid rules, or ETA geofences.',
    parameters: {
      type: Type.OBJECT,
      properties: {
        op: {
          type: Type.STRING,
          enum: ['upsert_note', 'add_avoid_rule', 'set_geofence', 'delete', 'list'],
        },
        target: { type: Type.STRING, description: 'Place alias or rule target name.' },
        rule_type: { type: Type.STRING },
        osm_id: { type: Type.STRING },
        lat: { type: Type.NUMBER },
        lon: { type: Type.NUMBER },
        note: { type: Type.STRING },
        tags: { type: Type.ARRAY, items: { type: Type.STRING } },
        valid_hours: { type: Type.STRING },
        weight_delta: { type: Type.NUMBER },
        eta_threshold_min: { type: Type.INTEGER },
        min_speed_kph: { type: Type.NUMBER },
        webhook_action: { type: Type.STRING },
      },
      required: ['op'],
    },
  },
  {
    name: 'location_watch',
    description:
      'Set, remove, or list passive corridor POI watches such as supermarket or pharmacy.',
    parameters: {
      type: Type.OBJECT,
      properties: {
        op: { type: Type.STRING, enum: ['set', 'remove', 'list'] },
        watch_id: { type: Type.STRING },
        owner_module: { type: Type.STRING },
        categories: { type: Type.ARRAY, items: { type: Type.STRING } },
        max_detour_m: { type: Type.INTEGER },
        ttl_s: { type: Type.INTEGER },
      },
      required: ['op'],
    },
  },
  {
    name: 'location_snapshot',
    description:
      'Read current road, locality, landmark, speed, ETA, rain flag, upcoming turn, deceleration advisory, and hands-free recommendation.',
    parameters: {
      type: Type.OBJECT,
      properties: {
        refresh: { type: Type.BOOLEAN, description: 'Optional no-op flag.' },
      },
    },
  },
];

function mapToolName(fnName: string): 'execute' | 'memory' | 'watch' | 'snapshot' | null {
  switch (fnName) {
    case 'location_execute':
      return 'execute';
    case 'location_memory':
      return 'memory';
    case 'location_watch':
      return 'watch';
    case 'location_snapshot':
      return 'snapshot';
    default:
      return null;
  }
}

export class GeminiConversationAgent {
  private history: Content[] = [];

  reset() {
    this.history = [];
  }

  private getClient(): GoogleGenAI {
    const apiKey = process.env.GEMINI_API_KEY;
    if (!apiKey || !apiKey.trim()) {
      throw new Error(
        'GEMINI_API_KEY is not configured in the server environment. Configure it in Settings > Secrets to chat with the Gemini agent.',
      );
    }
    return new GoogleGenAI({
      apiKey,
      httpOptions: {
        headers: {
          'User-Agent': 'aistudio-build',
        },
      },
    });
  }

  async runTurn(
    userMessage: string,
    host: SaiyUdsHost,
    callContext?: Partial<CallContextWire>,
    requestedModel?: string,
  ): Promise<AgentTurnResponse> {
    const ai = this.getClient();
    const primaryModel: SupportedAgentModel =
      requestedModel === 'gemini-4-hydrogen' ? 'gemini-4-hydrogen' : DEFAULT_MODEL;
    let activeModel: SupportedAgentModel = primaryModel;
    const snapshot = await host.getSnapshot();
    const systemInstruction = [
      'You are Saiy conversation_agent connected to the deterministic Rust spatial engine (locationd) strictly via Saiy agent_link tools.',
      'Never invent distances, ETAs, coordinates, or turn directions — ALWAYS call the provided location_* tools to compute routes, nearby POIs, personal memory, watches, isochrones, or live snapshots.',
      `Live ambient context from locationd: pin=(${host.currentPin.lat.toFixed(5)}, ${host.currentPin.lon.toFixed(5)}), locality=${String(snapshot.locality ?? host.currentPin.label)}, motion=${String(snapshot.motion_state ?? 'STATIONARY')}, speed_kph=${String(snapshot.speed_kph ?? 0)}, rain_hazard=${String(snapshot.rain_hazard_active ?? false)}, hands_free=${String(snapshot.hands_free_recommended ?? false)}.`,
      'When the user asks to go somewhere or navigate, call location_execute with start_guidance=true unless they only asked for a quick ETA check.',
      'CRITICAL DISTINCTION — Paths vs Areas vs Landmarks vs Avoids:',
      '- Use via_roads (NEVER stops) for specific roads, streets, lanes, highways, chowks/junctions, or landmark-anchored roads (e.g. ["Ashok Nagar, Road Number 1"], ["Argora Chowk", "Ranchi Ring Road"], ["road beside Ashok Nagar Park"]).',
      '- Use via_areas for broad neighborhoods/localities to pass through (e.g. ["Doranda"], ["Kanke"]).',
      '- Use avoid_places for one-shot per-trip avoidances ("avoid Kadru Road", "skip Kantatoli Chowk"). ONLY call location_memory(op="add_avoid_rule") when the user explicitly asks to ALWAYS/permanently avoid a place.',
      '- Use route_prefs for qualitative style requests ("stick to main roads" -> ["main_roads"], "no flyovers" -> ["no_flyovers"], "simplest / fewest turns" -> ["fewer_turns"], "avoid highways" -> ["avoid_highways"], "scenic" -> ["scenic"], "well-lit" -> ["lit_only"]).',
      '- For round-trip running/riding loops (e.g. "5 km loop and back here", "20 minute ride loop"), set action="route", destination="round trip", and pass target_distance_km (or time_budget_min).',
      '- Use stops ONLY for discrete places/shops/landmarks where the user stops (e.g. flowers, medicines, ATM, fuel). Use stops[].before_via, stops[].after_via, or stops[].near when the user specifies ordering or proximity relative to a junction/area.',
      'When routing with intermediate errand stops (e.g. flowers, medicines, groceries), pass BOTH category AND query in each stop entry. If specific shop names were already found earlier in the conversation (e.g. "Flower Shop", "Appolo pharmcy"), pass those exact names in stops[].query so locationd routes directly through them.',
      'When the user says they have extra time or want to include further stops (e.g. "I have time", "get through those also", "detour is fine"), pass a generous max_detour_min such as 30 (or 45 if shops are farther away) instead of leaving the 10-minute default.',
      'When the user asks to find specific places, dishes, shops, or restaurants (e.g. "biryani houses", "petrol pump", "hospital"), call location_execute ONCE with action="search_nearby", query="<the specific thing>", radius_m=60000 (omit category when using a dish/brand/name query so matches are not filtered out; locationd automatically expands beyond 60 km up to 250 km if nothing is closer).',
      'Make at most 1-2 tool calls per turn. Report exact place names, distances in km, estimated travel time, and any engine notes/warnings from the tool result clearly.',
      'When the user asks to permanently remember a place or ALWAYS avoid a road/area, call location_memory (passing the current pin lat/lon if they say "here" or "my current spot"). If locationd returns error_code="forbidden", explain clearly that persistent writes require preapproved owner authorization.',
      'Keep final replies crisp, practical, and grounded strictly in the tool outputs.',
    ].join('\n');

    const contents: Content[] = [
      ...this.history.slice(-8),
      { role: 'user', parts: [{ text: userMessage }] },
    ];

    const toolCalls: ToolCallTrace[] = [];
    let finalText = '';

    const callModelWithRetry = async () => {
      const secondary: SupportedAgentModel =
        activeModel === DEFAULT_MODEL ? FALLBACK_MODEL : DEFAULT_MODEL;
      const attempts: Array<{ model: SupportedAgentModel; delayMs: number; timeoutMs: number }> = [
        { model: activeModel, delayMs: 0, timeoutMs: 14_000 },
        { model: secondary, delayMs: 300, timeoutMs: 14_000 },
        { model: DEFAULT_MODEL, delayMs: 500, timeoutMs: 14_000 },
      ];

      let lastErr: unknown;
      for (const attempt of attempts) {
        if (attempt.delayMs > 0) {
          await new Promise((r) => setTimeout(r, attempt.delayMs));
        }
        try {
          const res = await ai.models.generateContent({
            model: attempt.model,
            contents,
            config: {
              systemInstruction,
              tools: [{ functionDeclarations: LOCATION_TOOLS }],
              abortSignal: AbortSignal.timeout(attempt.timeoutMs),
            },
          });
          activeModel = attempt.model;
          return res;
        } catch (err) {
          lastErr = err;
          const isTimeout = err instanceof Error && (err.name === 'TimeoutError' || err.message.includes('timeout') || err.message.includes('aborted'));
          if (!isTransientDemandError(err) && !isTimeout) {
            throw new Error(formatGeminiError(err));
          }
        }
      }
      throw new Error(formatGeminiError(lastErr));
    };

    for (let step = 0; step < 3; step++) {
      const response = await callModelWithRetry();

      const modelContent = response.candidates?.[0]?.content;
      const calls = response.functionCalls;

      if (!calls || calls.length === 0) {
        finalText = response.text?.trim() || 'Completed spatial query.';
        if (modelContent) {
          contents.push(modelContent);
        }
        break;
      }

      if (modelContent) {
        contents.push(modelContent);
      }

      const responseParts = [];
      for (const call of calls) {
        const fnName = call.name ?? '';
        const locationTool = mapToolName(fnName);
        const rawArgs =
          call.args && typeof call.args === 'object'
            ? ({ ...(call.args as Record<string, unknown>) } as Record<string, unknown>)
            : {};

        // Strip UI-only helper property for snapshot before sending to location.sock.
        if (locationTool === 'snapshot') {
          delete rawArgs.refresh;
        }

        const t0 = Date.now();
        let reply: Record<string, unknown>;
        if (!locationTool) {
          reply = {
            ok: false,
            error_code: 'unknown_tool',
            error: `Unsupported tool ${fnName}`,
          };
        } else {
          reply = await host.callTool(locationTool, rawArgs, callContext);
        }
        const durationMs = Date.now() - t0;

        toolCalls.push({
          tool: fnName,
          locationTool: locationTool ?? fnName,
          args: rawArgs,
          ok: Boolean(reply.ok),
          errorCode: typeof reply.error_code === 'string' ? reply.error_code : undefined,
          reply,
          durationMs,
        });

        responseParts.push({
          functionResponse: {
            id: call.id,
            name: fnName,
            response: reply,
          },
        });
      }

      contents.push({
        role: 'user',
        parts: responseParts,
      });
    }

    // Store compact user/assistant turn in memory for follow-up continuity.
    this.history.push(
      { role: 'user', parts: [{ text: userMessage }] },
      { role: 'model', parts: [{ text: finalText }] },
    );

    return {
      reply: finalText,
      toolCalls,
      model: activeModel,
    };
  }
}
