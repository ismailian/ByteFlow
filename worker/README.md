# ByteFlow Google Drive Worker

A Cloudflare Worker that runs on a schedule. It copies new or changed Google Drive files into an R2 bucket, with no PC needed. It picks files the same way as the app's **Google Drive** card on the Sync page (folder, Drive/trash, name prefix, file types, delete after fetch).

**Files are stored unencrypted.** ByteFlow can still list and download them, but anyone with access to the bucket can read them. If you need vault encryption, use the in-app pull instead.

## Setup

1. **Install:** run `npm install` in `worker/`.
2. **Google credentials:** use a Google Cloud OAuth client of type *Desktop app*. ByteFlow's client works.
3. **Refresh token:** run `npm run token -- <client-id> <client-secret>`, open the link it prints and sign in. It prints a refresh token.
4. **KV namespace:** run `npx wrangler kv namespace create STATE` and put the ID it prints into `wrangler.toml`.
5. **Bucket and filters:** in `wrangler.toml`, set `bucket_name` and edit the `[vars]` filters.
6. **Secrets:** store the three values as Worker secrets:
   ```
   npx wrangler secret put GOOGLE_CLIENT_ID
   npx wrangler secret put GOOGLE_CLIENT_SECRET
   npx wrangler secret put GOOGLE_REFRESH_TOKEN
   ```
7. **Deploy:** run `npm run deploy`.

The Worker runs every 5 minutes (`[triggers] crons`). It has no public URL. Logs are available with `npx wrangler tail`.

## How it works

- Each run lists Drive files changed since the last cursor and skips files it has already copied. Native Google Docs, Sheets and Slides are skipped too, because they have no file to download.
- It writes each file to `REMOTE_PREFIX + name` in the bucket. Any `/` in a Drive name becomes `_`. A file with the same name overwrites the earlier copy.
- With `DELETE_AFTER_FETCH = "true"`, a file is moved to the Drive trash only after it is in R2. A file that was already in the trash is deleted for good.
- **Saved state:** the cursor is saved in KV at the end of each run.
- **Limits per run:** `MAX_FILES_PER_RUN` and `MAX_RUN_SECONDS` cap each run, and anything left over is copied on the next run. On the free plan (50 subrequests per run), keep `MAX_FILES_PER_RUN` at about 15.
- **Changing filters:** if you change any filter, the Worker starts over and checks all matching files again.
- **Large files:** files over 5 GB are skipped and logged.

## Local test

1. Put the three secrets in `worker/.dev.vars` as `KEY=value` lines. This file is git-ignored.
2. Run `npm run dev`.
3. Trigger a run with `curl "http://localhost:8787/__scheduled"`.

Run `npm test` to check the filter logic.
