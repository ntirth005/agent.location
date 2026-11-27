import { useState } from 'react';
import type { WireFrame, WorkbenchState } from '../types';

interface ProtocolInspectorPanelProps {
  runtime: WorkbenchState['runtime'];
  agentCard: Record<string, unknown> | null;
  boardState: Record<string, unknown>;
  wireLog: WireFrame[];
}

export function ProtocolInspectorPanel({
  runtime,
  agentCard,
  boardState,
  wireLog,
}: ProtocolInspectorPanelProps) {
  const [channelFilter, setChannelFilter] = useState<'all' | WireFrame['channel']>('all');
  const [expandedFrameId, setExpandedFrameId] = useState<string | null>(null);

  const filteredFrames =
    channelFilter === 'all'
      ? wireLog
      : wireLog.filter((f) => f.channel === channelFilter);

  const tools = Array.isArray(agentCard?.tools)
    ? (agentCard.tools as Array<Record<string, unknown>>)
    : [];
  const boardEntries = Object.entries(boardState).filter(([k]) => !k.startsWith('_'));

  return (
    <div className="space-y-6">
      {/* Socket Endpoints & Handshake Verification */}
      <div className="bg-white border border-slate-200 rounded-lg p-5">
        <div className="flex flex-wrap items-center justify-between gap-3 mb-4">
          <div>
            <h2 className="text-sm font-semibold text-slate-900">
              Live Saiy Unix Domain Socket Handshake
            </h2>
            <p className="text-xs text-slate-500 mt-0.5">
              Unmodified compiled Rust <span className="font-mono">locationd</span> speaking
              newline-delimited JSON over real UDS sockets.
            </p>
          </div>
          <span
            className={`text-xs font-mono font-medium ${
              runtime.agentOfferReceived ? 'text-teal-700' : 'text-amber-700'
            }`}
          >
            {runtime.agentOfferReceived ? 'agent_offer received' : 'awaiting agent_offer'}
          </span>
        </div>

        <div className="grid grid-cols-1 md:grid-cols-3 gap-4 text-xs">
          <div className="p-3 rounded-md bg-slate-50 border border-slate-200">
            <div className="text-slate-500 font-medium">location.sock (Tool Calls)</div>
            <div className="font-mono text-slate-800 mt-1 break-all">{runtime.locationSock}</div>
          </div>
          <div className="p-3 rounded-md bg-slate-50 border border-slate-200">
            <div className="text-slate-500 font-medium">agent.sock (Proactive Push)</div>
            <div className="font-mono text-slate-800 mt-1 break-all">{runtime.agentSock}</div>
          </div>
          <div className="p-3 rounded-md bg-slate-50 border border-slate-200">
            <div className="text-slate-500 font-medium">board.sock (Typed Blackboard)</div>
            <div className="font-mono text-slate-800 mt-1 break-all">{runtime.boardSock}</div>
          </div>
        </div>
      </div>

      {/* Blackboard Keys + Discovered AgentCard */}
      <div className="grid grid-cols-1 lg:grid-cols-2 gap-6">
        {/* Typed Blackboard Keys */}
        <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
          <div className="px-5 py-3.5 border-b border-slate-200">
            <h3 className="text-sm font-semibold text-slate-900">
              Live <span className="font-mono">board.sock</span> Typed Namespace
            </h3>
            <p className="text-xs text-slate-500 mt-0.5">
              Only typed <span className="font-mono">location.*</span> scalar keys published (zero
              free-string blobs).
            </p>
          </div>
          {boardEntries.length === 0 ? (
            <div className="p-5 text-xs text-slate-500">
              Move the pin or simulate a ride to see typed blackboard frames arrive.
            </div>
          ) : (
            <table className="w-full text-left text-xs">
              <thead className="bg-slate-50 border-b border-slate-200 text-slate-600">
                <tr>
                  <th className="px-4 py-2 font-medium">Key</th>
                  <th className="px-4 py-2 font-medium">Value</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-200 font-mono">
                {boardEntries.map(([k, v]) => (
                  <tr key={k}>
                    <td className="px-4 py-2 text-slate-800">{k}</td>
                    <td className="px-4 py-2 text-teal-800">{JSON.stringify(v)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>

        {/* Discovered AgentCard Tools */}
        <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
          <div className="px-5 py-3.5 border-b border-slate-200">
            <h3 className="text-sm font-semibold text-slate-900">
              Discovered <span className="font-mono">AgentCard</span> Tools ({tools.length})
            </h3>
            <p className="text-xs text-slate-500 mt-0.5">
              Fetched live via <span className="font-mono">agent.describe</span> on{' '}
              <span className="font-mono">location.sock</span>.
            </p>
          </div>
          <div className="divide-y divide-slate-200">
            {tools.map((t) => {
              const name = String(t.name ?? '');
              const offered = t.offered !== false;
              const desc = String(t.description ?? '');
              return (
                <div key={name} className="px-5 py-3 text-xs">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-mono font-semibold text-slate-900">{name}</span>
                    <span
                      className={`font-mono text-[11px] ${
                        offered ? 'text-teal-700' : 'text-amber-700'
                      }`}
                    >
                      {offered ? 'offered: true (LLM visible)' : 'offered: false (runtime-only)'}
                    </span>
                  </div>
                  <p className="text-slate-600 mt-1 leading-relaxed">{desc}</p>
                </div>
              );
            })}
          </div>
        </div>
      </div>

      {/* Live Wire Frame Log */}
      <div className="bg-white border border-slate-200 rounded-lg overflow-hidden">
        <div className="px-5 py-3.5 border-b border-slate-200 flex flex-wrap items-center justify-between gap-3">
          <div>
            <h3 className="text-sm font-semibold text-slate-900">
              Live Protocol Wire Log ({filteredFrames.length})
            </h3>
            <p className="text-xs text-slate-500 mt-0.5">
              Click any frame to inspect exact newline-delimited JSON envelopes.
            </p>
          </div>
          <div className="flex items-center gap-1.5 text-xs">
            {(['all', 'location.sock', 'agent.sock', 'board.sock', 'telemetry_http'] as const).map(
              (ch) => (
                <button
                  key={ch}
                  type="button"
                  onClick={() => setChannelFilter(ch)}
                  className={`px-2.5 py-1 rounded-md font-mono text-[11px] border transition-colors whitespace-nowrap shrink-0 ${
                    channelFilter === ch
                      ? 'bg-slate-900 text-white border-slate-900'
                      : 'bg-white text-slate-600 border-slate-300 hover:bg-slate-50'
                  }`}
                >
                  {ch}
                </button>
              ),
            )}
          </div>
        </div>

        <div className="divide-y divide-slate-200 max-h-[380px] overflow-y-auto">
          {filteredFrames.length === 0 ? (
            <div className="p-5 text-xs text-slate-500">No protocol frames captured yet.</div>
          ) : (
            filteredFrames.map((frame) => {
              const isOpen = expandedFrameId === frame.id;
              return (
                <div key={frame.id} className="text-xs">
                  <button
                    type="button"
                    onClick={() => setExpandedFrameId(isOpen ? null : frame.id)}
                    className="w-full px-5 py-2.5 flex items-center justify-between gap-3 text-left hover:bg-slate-50"
                  >
                    <div className="flex items-center gap-3 min-w-0 font-mono">
                      <span className="text-slate-400 tabular-nums shrink-0">
                        {new Date(frame.ts).toLocaleTimeString()}
                      </span>
                      <span className="text-teal-800 shrink-0">{frame.channel}</span>
                      <span className="text-slate-500 shrink-0">
                        {frame.direction === 'outbound' ? 'OUT' : 'IN'}
                      </span>
                      <span className="text-slate-800 truncate">{frame.summary}</span>
                    </div>
                  </button>
                  {isOpen && (
                    <pre className="px-5 py-3 bg-slate-50 border-t border-slate-200 font-mono text-[11px] text-slate-700 overflow-x-auto">
                      {JSON.stringify(frame.payload, null, 2)}
                    </pre>
                  )}
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
