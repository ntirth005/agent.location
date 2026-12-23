import { useRef, useState, type FormEvent } from 'react';
import { MessageSquare, Star, X } from 'lucide-react';

/** The Worker in `cloudflare/feedback`, set at build time. Without it there is no button. */
const FEEDBACK_URL = (import.meta.env.VITE_FEEDBACK_URL ?? '').trim();

const FIELD =
  'w-full px-3 py-2 rounded-lg text-sm bg-[var(--surface-subtle)] border border-[var(--border-hairline)] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:border-teal-600 dark:focus:border-teal-400';

export function FeedbackButton() {
  const dialog = useRef<HTMLDialogElement>(null);
  const [rating, setRating] = useState<number | null>(null);
  const [message, setMessage] = useState('');
  const [contact, setContact] = useState('');
  const [status, setStatus] = useState<'idle' | 'sending' | 'sent'>('idle');
  const [error, setError] = useState<string | null>(null);

  if (!FEEDBACK_URL) return null;

  const open = () => {
    if (status === 'sent') setStatus('idle');
    setError(null);
    dialog.current?.showModal();
  };

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setStatus('sending');
    setError(null);
    try {
      const res = await fetch(FEEDBACK_URL, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ rating, message, contact }),
      });
      const data = await res.json();
      if (!res.ok || !data.ok) throw new Error(data.error || `HTTP ${res.status}`);
      setStatus('sent');
      setRating(null);
      setMessage('');
      setContact('');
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
        <div className="flex items-center justify-between mb-3">
          <h2 id="feedback-title" className="text-base font-semibold">
            Send feedback
          </h2>
          <button type="button" aria-label="Close" onClick={() => dialog.current?.close()}>
            <X className="w-4 h-4" />
          </button>
        </div>
        {status === 'sent' ? (
          <p role="status" className="text-sm">
            Thank you! Your feedback was sent.
          </p>
        ) : (
          <form onSubmit={(e) => void submit(e)} className="space-y-3">
            <div role="group" aria-label="Rating (optional)" className="flex gap-1">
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
            <textarea
              required
              rows={4}
              maxLength={2000}
              value={message}
              onChange={(e) => setMessage(e.target.value)}
              aria-label="Your feedback"
              placeholder="What worked, and what didn't?"
              className={FIELD}
            />
            <input
              type="text"
              maxLength={200}
              value={contact}
              onChange={(e) => setContact(e.target.value)}
              aria-label="Contact (optional)"
              placeholder="Email or phone, if you want a reply (optional)"
              className={FIELD}
            />
            <p className="text-xs text-[var(--text-muted)]">
              Only what you type here is sent, not your chat, route or location.
            </p>
            {error && (
              <p role="alert" className="text-sm text-red-700 dark:text-red-300">
                {error}
              </p>
            )}
            <button
              type="submit"
              disabled={status === 'sending' || !message.trim()}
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
