import { ArrowUpRight, Check, Copy, MapPin } from 'lucide-react';
import { useState } from 'react';
import {
  ADVANCED_SPATIAL_PROMPTS,
  RANCHI_ANCHOR_PIN,
  type AdvancedTestPrompt,
} from '../lib/polyline';
import { CARD, PageHeader, PRIMARY_BUTTON, Segmented } from './page';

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

  const count = (group: PromptFilter) =>
    ADVANCED_SPATIAL_PROMPTS.filter((p) => p.group === group).length;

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
    <div className="space-y-10 pb-12">
      <PageHeader
        title="Things you can ask it."
        aside={
          <button
            type="button"
            onClick={onDropRanchiPin}
            className={`inline-flex items-center gap-2 px-3.5 py-2.5 text-xs font-medium text-teal-700 dark:text-teal-400 ${CARD}`}
          >
            <MapPin className="w-4 h-4" />
            Move pin to Ranchi
          </button>
        }
      >
        Pick an example and press Run. It goes to the chat on the map, so you can watch the route
        being drawn. The examples are set in Ranchi, where the built-in map is.
      </PageHeader>

      <Segmented
        value={filter}
        onChange={setFilter}
        options={[
          { id: 'all', label: `All (${ADVANCED_SPATIAL_PROMPTS.length})` },
          { id: 'ranchi_stress', label: `Tricky routes (${count('ranchi_stress')})` },
          { id: 'core_spatial', label: `Memory, alerts and search (${count('core_spatial')})` },
        ]}
      />

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        {visiblePrompts.map((item) => (
          <article key={item.id} className={`p-6 flex flex-col gap-4 ${CARD}`}>
            <div className="space-y-1">
              <div className="text-xs font-semibold text-teal-700 dark:text-teal-400">{item.category}</div>
              <h2 className="text-base font-semibold text-[var(--text-primary)]">{item.label}</h2>
            </div>
            <p className="text-sm text-[var(--text-primary)] leading-relaxed rounded-lg bg-[var(--surface-subtle)] px-4 py-3">
              &ldquo;{item.prompt}&rdquo;
            </p>
            <details className="text-xs text-[var(--text-muted)]">
              <summary className="cursor-pointer font-medium">How it works</summary>
              <p className="mt-2 leading-relaxed">{item.whyBeyondGoogleMaps}</p>
            </details>
            <div className="mt-auto flex items-center justify-between gap-3">
              <button
                type="button"
                onClick={() => void handleCopy(item)}
                className="inline-flex items-center gap-1.5 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)]"
              >
                {copiedId === item.id ? <Check className="w-4 h-4" /> : <Copy className="w-4 h-4" />}
                {copiedId === item.id ? 'Copied' : 'Copy'}
              </button>
              <button type="button" onClick={() => onAskQuestion(item.prompt, item.recommendedPin)} className={PRIMARY_BUTTON}>
                Run
                <ArrowUpRight className="w-4 h-4" />
              </button>
            </div>
          </article>
        ))}
      </div>
    </div>
  );
}
