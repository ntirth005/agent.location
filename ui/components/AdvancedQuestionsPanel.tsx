import { ArrowUpRight } from 'lucide-react';
import { ADVANCED_SPATIAL_PROMPTS } from '../lib/polyline';

interface AdvancedQuestionsPanelProps {
  onAskQuestion: (prompt: string) => void;
}

export function AdvancedQuestionsPanel({ onAskQuestion }: AdvancedQuestionsPanelProps) {
  return (
    <div className="space-y-6">
      <div className="bg-white border border-slate-200 rounded-lg p-5">
        <h2 className="text-base font-semibold text-slate-900">
          High-Advanced Spatial Questions Beyond Google Maps
        </h2>
        <p className="text-xs text-slate-600 mt-1 max-w-3xl leading-relaxed">
          Each prompt below tests a deterministic spatial capability built into{' '}
          <span className="font-mono">locationd</span> that standard map apps do not natively model:
          ordered errand VRP with detour caps, weather-gated personal flood memory, passive H3
          corridor radar, BreathBudget PM2.5 routing, time-space isochrone reachability, EWMA
          personal speed history, and speed-adaptive braking advisories. Click any card to send it
          directly to the live Gemini agent on the <strong>Map &amp; Agent</strong> view.
        </p>
      </div>

      <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
        {ADVANCED_SPATIAL_PROMPTS.map((item, idx) => (
          <div
            key={item.id}
            className="bg-white border border-slate-200 rounded-lg p-5 flex flex-col justify-between gap-4"
          >
            <div className="space-y-2">
              <div className="flex items-center justify-between gap-2 text-xs">
                <span className="font-mono font-medium text-teal-800">
                  {String(idx + 1).padStart(2, '0')} · {item.category}
                </span>
              </div>
              <h3 className="text-sm font-semibold text-slate-900">{item.label}</h3>
              <p className="text-sm text-slate-800 bg-slate-50 border border-slate-200/80 rounded-md p-3 leading-relaxed">
                &ldquo;{item.prompt}&rdquo;
              </p>
              <p className="text-xs text-slate-600 leading-relaxed">
                <span className="font-semibold text-slate-700">Why beyond Google Maps:</span>{' '}
                {item.whyBeyondGoogleMaps}
              </p>
            </div>

            <div>
              <button
                type="button"
                onClick={() => onAskQuestion(item.prompt)}
                className="inline-flex items-center gap-1.5 px-3.5 py-2 text-xs font-medium text-white bg-slate-900 rounded-md hover:bg-slate-800"
              >
                Ask Live Agent
                <ArrowUpRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}
