// Building blocks shared by the Memory, Protocols and Prompts tabs, so they read like Architecture.
import { ChevronDown, ChevronUp, type LucideIcon } from 'lucide-react';
import { useState, type ReactNode } from 'react';

export const CARD = 'rounded-xl bg-[var(--surface)] border border-[var(--border-hairline)]';
export const INPUT =
  'w-full px-3 py-2.5 text-sm bg-[var(--surface)] border border-[var(--border-hairline)] rounded-lg text-[var(--text-primary)]';
export const PRIMARY_BUTTON =
  'inline-flex items-center justify-center gap-2 px-4 py-2.5 text-sm font-medium rounded-lg bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-50 transition-colors whitespace-nowrap';

export function PageHeader({
  title,
  children,
  aside,
}: {
  title: string;
  children: ReactNode;
  aside?: ReactNode;
}) {
  return (
    <header className="flex flex-wrap items-end justify-between gap-6 pb-10 border-b border-[var(--border-hairline)]">
      <div className="space-y-4">
        <h1 className="text-3xl sm:text-4xl font-bold tracking-tight leading-[1.15] text-[var(--text-primary)]">
          {title}
        </h1>
        <p className="text-base leading-relaxed text-[var(--text-muted)] max-w-[60ch]">{children}</p>
      </div>
      {aside}
    </header>
  );
}

export function SectionTitle({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className="space-y-1">
      <h2 className="text-2xl font-semibold tracking-tight text-[var(--text-primary)]">{title}</h2>
      {children && <p className="text-sm text-[var(--text-muted)]">{children}</p>}
    </div>
  );
}

export function Segmented<T extends string>({
  options,
  value,
  onChange,
}: {
  options: ReadonlyArray<{ id: T; label: string }>;
  value: T;
  onChange: (id: T) => void;
}) {
  return (
    <div className="inline-flex flex-wrap items-center gap-1 p-1 rounded-lg bg-[var(--surface-subtle)] border border-[var(--border-hairline)]">
      {options.map((option) => (
        <button
          key={option.id}
          type="button"
          aria-pressed={value === option.id}
          onClick={() => onChange(option.id)}
          className={`px-3.5 py-1.5 text-xs font-medium rounded-md transition-colors ${
            value === option.id
              ? 'bg-[var(--surface)] text-[var(--text-primary)] shadow-sm'
              : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'
          }`}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

export function Details({
  icon: Icon,
  title,
  summary,
  children,
}: {
  icon: LucideIcon;
  title: string;
  summary: string;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const Chevron = open ? ChevronUp : ChevronDown;
  return (
    <section className={CARD}>
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        className="w-full flex items-center gap-4 px-6 py-4 text-left"
      >
        <Icon className="w-5 h-5 shrink-0 text-teal-700 dark:text-teal-400" />
        <span className="flex-1 min-w-0">
          <span className="block text-sm font-semibold text-[var(--text-primary)]">{title}</span>
          <span className="block text-xs text-[var(--text-muted)]">{summary}</span>
        </span>
        <span className="hidden sm:inline-flex items-center gap-1.5 text-xs font-semibold text-teal-700 dark:text-teal-400">
          {open ? 'Hide details' : 'Show details'}
        </span>
        <Chevron className="w-4 h-4 shrink-0 text-teal-700 dark:text-teal-400" />
      </button>
      {open && (
        <div className="border-t border-[var(--border-hairline)] p-6 space-y-8">{children}</div>
      )}
    </section>
  );
}
