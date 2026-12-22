import { ArrowUpRight, Check, Copy, MapPin } from 'lucide-react';
import { useState } from 'react';
import {
  ADVANCED_SPATIAL_PROMPTS,
  RANCHI_ANCHOR_PIN,
  type AdvancedTestPrompt,
} from '../lib/polyline';

type PromptFilter = 'all' | 'ranchi_stress' | 'core_spatial';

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
  const [filter, setFilter] = useState<PromptFilter>('all');
  const [copiedId, setCopiedId] = useState<string | null>(null);

  const visiblePrompts =
    filter === 'all'
      ? ADVANCED_SPATIAL_PROMPTS
      : ADVANCED_SPATIAL_PROMPTS.filter((p) => p.group === filter);

  const handleCopy = async (item: AdvancedTestPrompt) => {
    try {
      await navigator.clipboard.writeText(item.prompt);
      setCopiedId(item.id);
      setTimeout(() => setCopiedId((prev) => (prev === item.id ? null : prev)), 1800);
    } catch {
      // Clipboard API may be unavailable in restricted iframe contexts.
    }
  };

  return (
    <div className="space-y-8">
      {/* Minimal Editorial Header */}
      <div className="flex flex-wrap items-end justify-between gap-4 pb-6 border-b border-[var(--border-hairline)]">
        <div className="space-y-1.5">
          <h1 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">
            Capability prompt index
          </h1>
          <p className="text-sm text-[var(--text-muted)] max-w-[64ch]">
            Deterministic queries exercising road-number locking, partial-order VRP, flood memory,
            corridor radar, PM2.5 scoring, isochrones, and braking physics.
          </p>
        </div>

        <button
          type="button"
          onClick={onDropRanchiPin}
          className="inline-flex items-center gap-1.5 px-3 py-2 text-xs font-medium rounded-lg border border-[var(--border-hairline)] bg-[var(--surface)] text-teal-700 dark:text-teal-400 hover:bg-[var(--surface-subtle)] transition-colors whitespace-nowrap shrink-0"
        >
          <MapPin className="w-3.5 h-3.5" />
          Align pin to Ranchi ({RANCHI_ANCHOR_PIN.lat}, {RANCHI_ANCHOR_PIN.lon})
        </button>
      </div>

      {/* Filter Tabs */}
      <div className="flex items-center gap-6 border-b border-[var(--border-hairline)]">
        {(
          [
            { id: 'all', label: `All (${ADVANCED_SPATIAL_PROMPTS.length})` },
            { id: 'ranchi_stress', label: 'Ranchi robustness (7)' },
            { id: 'core_spatial', label: 'Memory, radar & AQI (8)' },
          ] as const
        ).map((tab) => {
          const active = filter === tab.id;
          return (
            <button
              key={tab.id}
              type="button"
              onClick={() => setFilter(tab.id)}
              className={`relative pb-3 text-sm font-medium transition-colors whitespace-nowrap shrink-0 ${
                active
                  ? 'text-[var(--text-primary)]'
                  : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
              }`}
            >
              {tab.label}
              {active && (
                <span
                  aria-hidden="true"
                  className="absolute bottom-0 left-0 right-0 h-[2px] bg-teal-700 dark:bg-teal-400"
                />
              )}
            </button>
          );
        })}
      </div>

      {/* Spacious Editorial Hairline List (Zero card box clones!) */}
      <div className="divide-y divide-[var(--border-hairline)]">
        {visiblePrompts.map((item, idx) => (
          <article
            key={item.id}
            className="py-6 grid grid-cols-1 lg:grid-cols-12 gap-5 items-start"
          >
            <div className="lg:col-span-3 space-y-1">
              <div className="font-mono text-xs text-teal-700 dark:text-teal-400">
                {String(idx + 1).padStart(2, '0')}. {item.category}
              </div>
              <h2 className="text-sm font-semibold text-[var(--text-primary)] leading-snug">
                {item.label}
              </h2>
            </div>

            <div className="lg:col-span-6 space-y-2">
              <p className="text-base text-[var(--text-primary)] leading-relaxed">
                &ldquo;{item.prompt}&rdquo;
              </p>
              <p className="text-xs text-[var(--text-muted)] leading-relaxed">
                {item.whyBeyondGoogleMaps}
              </p>
            </div>

            <div className="lg:col-span-3 flex lg:justify-end items-center gap-3 pt-1">
              <button
                type="button"
                onClick={() => void handleCopy(item)}
                className="inline-flex items-center gap-1 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors whitespace-nowrap"
              >
                {copiedId === item.id ? (
                  <>
                    <Check className="w-3.5 h-3.5 text-teal-600 dark:text-teal-400" />
                    Copied
                  </>
                ) : (
                  <>
                    <Copy className="w-3.5 h-3.5" />
                    Copy
                  </>
                )}
              </button>
              <button
                type="button"
                onClick={() => onAskQuestion(item.prompt, item.recommendedPin)}
                className="inline-flex items-center gap-1 px-3.5 py-2 text-xs font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 transition-colors whitespace-nowrap"
              >
                Run live
                <ArrowUpRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </article>
        ))}
      </div>
    </div>
  );
}
