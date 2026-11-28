import { ArrowUpRight, Copy, Check, MapPin } from 'lucide-react';
import { useState } from 'react';
import {
  ADVANCED_SPATIAL_PROMPTS,
  RANCHI_ANCHOR_PIN,
  type AdvancedTestPrompt,
} from '../lib/polyline';

interface AdvancedQuestionsPanelProps {
  onAskQuestion: (
    prompt: string,
    recommendedPin?: { lat: number; lon: number; label: string },
  ) => void;
  onDropRanchiPin: () => void;
}

export function AdvancedQuestionsPanel({
  onAskQuestion,
  onDropRanchiPin,
}: AdvancedQuestionsPanelProps) {
  const [copiedId, setCopiedId] = useState<string | null>(null);

  const ranchiStressPrompts = ADVANCED_SPATIAL_PROMPTS.filter(
    (p) => p.group === 'ranchi_stress',
  );
  const coreSpatialPrompts = ADVANCED_SPATIAL_PROMPTS.filter(
    (p) => p.group === 'core_spatial',
  );

  const handleCopy = async (item: AdvancedTestPrompt) => {
    try {
      await navigator.clipboard.writeText(item.prompt);
      setCopiedId(item.id);
      setTimeout(() => setCopiedId((prev) => (prev === item.id ? null : prev)), 1800);
    } catch {
      // Clipboard API may be unavailable in restricted iframe contexts.
    }
  };

  const renderCard = (item: AdvancedTestPrompt, idx: number, badgeColor: string) => (
    <div
      key={item.id}
      className="bg-white border border-slate-200 rounded-lg p-5 flex flex-col justify-between gap-4"
    >
      <div className="space-y-2">
        <div className="flex items-center justify-between gap-2 text-xs">
          <span className={`font-mono font-medium ${badgeColor}`}>
            {String(idx + 1).padStart(2, '0')} · {item.category}
          </span>
          {item.recommendedPin && (
            <span className="font-mono text-[11px] text-slate-500">
              {item.recommendedPin.lat.toFixed(4)}, {item.recommendedPin.lon.toFixed(4)}
            </span>
          )}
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

      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          onClick={() => onAskQuestion(item.prompt, item.recommendedPin)}
          className="inline-flex items-center gap-1.5 px-3.5 py-2 text-xs font-medium text-white bg-slate-900 rounded-md hover:bg-slate-800"
        >
          {item.recommendedPin ? 'Drop Ranchi Pin & Ask' : 'Ask Live Agent'}
          <ArrowUpRight className="w-3.5 h-3.5" />
        </button>
        <button
          type="button"
          onClick={() => void handleCopy(item)}
          className="inline-flex items-center gap-1.5 px-3 py-2 text-xs font-medium text-slate-700 bg-white border border-slate-300 rounded-md hover:bg-slate-50"
        >
          {copiedId === item.id ? (
            <>
              <Check className="w-3.5 h-3.5 text-emerald-600" />
              Copied
            </>
          ) : (
            <>
              <Copy className="w-3.5 h-3.5" />
              Copy Prompt
            </>
          )}
        </button>
      </div>
    </div>
  );

  return (
    <div className="space-y-8">
      {/* Intro Header */}
      <div className="bg-white border border-slate-200 rounded-lg p-5">
        <h2 className="text-base font-semibold text-slate-900">
          High-Advanced Spatial Questions Beyond Google Maps
        </h2>
        <p className="text-xs text-slate-600 mt-1 max-w-4xl leading-relaxed">
          Every prompt below exercises deterministic spatial capabilities compiled inside Rust{' '}
          <span className="font-mono">locationd</span> (zero LLM wrapper daemon) that standard
          navigation apps do not natively model: chained Indian road abbreviations &amp; strict
          road-number locking, ephemeral per-trip vs persistent avoidances, joint partial-order VRP
          with <span className="font-mono">before_via</span> / <span className="font-mono">after_via</span>{' '}
          stops + live stop-arrival alerts, landmark-anchored unnamed roads, calibrated target-distance
          running loops, weather-gated flood memory, passive H3 corridor radar, BreathBudget PM2.5
          routing, time-space isochrones, and physics-based deceleration advisories.
        </p>
      </div>

      {/* Section 1: 7 Multi-Constraint Ranchi Stress-Test Prompts */}
      <section className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h3 className="text-sm font-semibold text-slate-900">
              Multi-Constraint Path &amp; Robustness Stress Tests (Ranchi · Pundag / Argora)
            </h3>
            <p className="text-xs text-slate-500 mt-0.5">
              Anchored near <span className="font-mono">{RANCHI_ANCHOR_PIN.lat}, {RANCHI_ANCHOR_PIN.lon}</span>.
              Clicking any card automatically aligns your pin to Ranchi and runs the prompt live.
            </p>
          </div>
          <button
            type="button"
            onClick={onDropRanchiPin}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-teal-800 bg-teal-50 border border-teal-200 rounded-md hover:bg-teal-100 whitespace-nowrap shrink-0"
          >
            <MapPin className="w-3.5 h-3.5" />
            Drop Ranchi Pin ({RANCHI_ANCHOR_PIN.lat}, {RANCHI_ANCHOR_PIN.lon})
          </button>
        </div>

        <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
          {ranchiStressPrompts.map((item, idx) => renderCard(item, idx, 'text-teal-800'))}
        </div>
      </section>

      {/* Section 2: Core Spatial Intelligence Beyond Standard Maps */}
      <section className="space-y-4">
        <div>
          <h3 className="text-sm font-semibold text-slate-900">
            Personal Spatial Memory, Radar, AQI &amp; Isochrone Capabilities
          </h3>
          <p className="text-xs text-slate-500 mt-0.5">
            Core deterministic capabilities spanning personal spatial overlays, proactive corridor watches,
            pollution-aware routing, reachability prisms, and speed-adaptive braking.
          </p>
        </div>

        <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
          {coreSpatialPrompts.map((item, idx) => renderCard(item, idx, 'text-slate-700'))}
        </div>
      </section>
    </div>
  );
}
