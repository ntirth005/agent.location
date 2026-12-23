import { useRef, useState, type FormEvent } from 'react';
import { MessageSquare, Star, X } from 'lucide-react';

/** Web3Forms emails each entry to the key's owner. The key is public by design; without it, set at
 * build time, there is no button. */
const ACCESS_KEY = (import.meta.env.VITE_WEB3FORMS_KEY ?? '').trim();

const LABEL = 'block text-xs font-medium text-[var(--text-primary)] space-y-1';
const FIELD =
  'block w-full px-3 py-2 rounded-lg text-sm font-normal bg-[var(--surface-subtle)] border border-[var(--border-hairline)] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:border-teal-600 dark:focus:border-teal-400';

export function FeedbackButton() {
  const dialog = useRef<HTMLDialogElement>(null);
  const [rating, setRating] = useState<number | null>(null);
  const [status, setStatus] = useState<'idle' | 'sending' | 'sent'>('idle');
  const [error, setError] = useState<string | null>(null);

  if (!ACCESS_KEY) return null;

  const open = () => {
    if (status === 'sent') setStatus('idle');
    setError(null);
    dialog.current?.showModal();
  };

  const submit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const fields = Object.fromEntries(new FormData(e.currentTarget));
    setStatus('sending');
    setError(null);
    try {
      const res = await fetch('https://api.web3forms.com/submit', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        body: JSON.stringify({
          access_key: ACCESS_KEY,
          subject: 'agent.location feedback',
          rating: rating === null ? 'none' : `${rating} of 5`,
          ...fields,
        }),
      });
      const data = await res.json();
      if (!res.ok || !data.success) {
        throw new Error(data.message || data.body?.message || `HTTP ${res.status}`);
      }
      setStatus('sent');
      setRating(null);
    } catch (err) {
      setStatus('idle');
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <>
      <button
        type="button"
        onClick={open}
        className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-subtle)] rounded-md transition-colors whitespace-nowrap"
      >
        <MessageSquare className="w-3.5 h-3.5" />
        Feedback
      </button>
      <dialog
        ref={dialog}
        aria-labelledby="feedback-title"
        className="m-auto w-[min(26rem,calc(100%-2rem))] p-5 rounded-xl bg-[var(--surface)] text-[var(--text-primary)] border border-[var(--border-hairline)] shadow-xl backdrop:bg-black/40"
      >
        <div className="flex items-center justify-between">
          <h2 id="feedback-title" className="text-base font-semibold">
            Send feedback
          </h2>
          <button type="button" aria-label="Close" onClick={() => dialog.current?.close()}>
            <X className="w-4 h-4" />
          </button>
        </div>
        {status === 'sent' ? (
          <p role="status" className="mt-3 text-sm">
            Thank you! Your feedback was sent. We may reply to your email.
          </p>
        ) : (
          <form onSubmit={(e) => void submit(e)} className="mt-1 space-y-3">
            <p className="text-sm text-[var(--text-muted)]">
              Tell us what worked, what went wrong, or what you would like to see.
            </p>
            <label className={LABEL}>
              <span>Name</span>
              <input name="name" type="text" required maxLength={100} autoComplete="name" className={FIELD} />
            </label>
            <label className={LABEL}>
              <span>Email</span>
              <input
                name="email"
                type="email"
                required
                maxLength={200}
                autoComplete="email"
                placeholder="you@example.com"
                className={FIELD}
              />
            </label>
            <label className={LABEL}>
              <span>Description</span>
              <textarea
                name="message"
                required
                rows={4}
                maxLength={2000}
                placeholder="For example: the route to the airport missed my pharmacy stop."
                className={FIELD}
              />
            </label>
            <div role="group" aria-label="Rating (optional)" className="flex items-center gap-1">
              <span className="mr-1 text-xs font-medium">Rating (optional)</span>
              {[1, 2, 3, 4, 5].map((n) => (
                <button
                  key={n}
                  type="button"
                  aria-label={`${n} of 5`}
                  aria-pressed={rating === n}
                  onClick={() => setRating(rating === n ? null : n)}
                  className="p-1"
                >
                  <Star
                    className={`w-5 h-5 ${
                      rating !== null && n <= rating
                        ? 'fill-amber-400 text-amber-500'
                        : 'text-[var(--text-muted)]'
                    }`}
                  />
                </button>
              ))}
            </div>
            {/* Hidden from people; only bots tick it. */}
            <input type="checkbox" name="botcheck" tabIndex={-1} aria-hidden="true" className="hidden" />
            <p className="text-xs text-[var(--text-muted)]">
              Only what you type here is sent (through Web3Forms), not your chat, route or location.
            </p>
            {error && (
              <p role="alert" className="text-sm text-red-700 dark:text-red-300">
                {error}
              </p>
            )}
            <button
              type="submit"
              disabled={status === 'sending'}
              className="w-full py-2 rounded-lg text-sm font-medium bg-slate-900 text-white hover:bg-slate-800 dark:bg-teal-500 dark:text-slate-950 dark:hover:bg-teal-400 disabled:opacity-40 transition-colors"
            >
              {status === 'sending' ? 'Sending…' : 'Send'}
            </button>
          </form>
        )}
      </dialog>
    </>
  );
}
