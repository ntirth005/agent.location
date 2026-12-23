# Feedback (Cloudflare Worker + D1)

The page shows its Feedback button only when it is built with `VITE_FEEDBACK_URL`.

```bash
cd cloudflare/feedback
npx wrangler login
npx wrangler d1 create feedback             # copy database_id into wrangler.jsonc
npx wrangler d1 migrations apply feedback --remote
openssl rand -hex 32 | npx wrangler secret put SALT
npx wrangler deploy                         # prints the address
```

Then set `VITE_FEEDBACK_URL` to that address in Render and redeploy. Read entries with:

```bash
npx wrangler d1 execute feedback --remote \
  --command "SELECT created_at, rating, message, contact FROM feedback ORDER BY id DESC LIMIT 50"
```

Try it locally: put `SALT=test` in `.dev.vars`, run `npx wrangler d1 migrations apply feedback --local`,
then `npx wrangler dev`.
