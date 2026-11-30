// Cron Worker: pulls new or modified Google Drive files into R2 (unencrypted).
import { advance, buildQuery, filterKey, objectKey, wanted } from "./filters.js";

const FILES_URL = "https://www.googleapis.com/drive/v3/files";
const STATE_KEY = "state";
// Single R2 put limit; bigger files would need multipart.
const MAX_PUT = 5 * 1024 ** 3 - 1;

export default {
  async scheduled(_event, env, ctx) {
    ctx.waitUntil(run(env));
  },
};

function config(env) {
  return {
    folder: env.FOLDER || "",
    source: (env.SOURCE || "drive").toLowerCase(),
    namePrefix: env.NAME_PREFIX || "",
    extensions: env.EXTENSIONS || "",
    remotePrefix: env.REMOTE_PREFIX ?? "gdrive/",
    deleteAfter: env.DELETE_AFTER_FETCH === "true",
    maxFiles: Number(env.MAX_FILES_PER_RUN) || 15,
    maxMs: (Number(env.MAX_RUN_SECONDS) || 240) * 1000,
  };
}

export async function run(env) {
  const started = Date.now();
  const cfg = config(env);
  const saved = (await env.STATE.get(STATE_KEY, "json")) || {};
  const state = saved.filters === filterKey(cfg) ? saved : { filters: filterKey(cfg), cursor: null, seen: {} };
  const token = await accessToken(env);

  let pulled = 0;
  try {
    for (const f of await listFiles(token, buildQuery(cfg, state.cursor))) {
      if (pulled >= cfg.maxFiles || Date.now() - started > cfg.maxMs) break;
      const done = state.seen[f.id] === f.modifiedTime;
      if (!done && wanted(cfg, f.name, f.mimeType)) {
        if (Number(f.size) > MAX_PUT) {
          // shortcut: files over 5 GB are skipped, add R2 multipart if they matter.
          console.warn(`skipped ${f.name}: over 5 GB`);
        } else {
          await pull(env, token, cfg, f);
          pulled++;
        }
      }
      advance(state, f);
    }
  } finally {
    // Saved once per run (KV write limits); a crash re-pulls, which just overwrites.
    await env.STATE.put(STATE_KEY, JSON.stringify(state));
    console.log(`pulled ${pulled} file(s), cursor ${state.cursor}`);
  }
}

async function accessToken(env) {
  const r = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    body: new URLSearchParams({
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      refresh_token: env.GOOGLE_REFRESH_TOKEN,
      grant_type: "refresh_token",
    }),
  });
  if (!r.ok) throw new Error(`Google token refresh failed: ${r.status} ${await r.text()}`);
  return (await r.json()).access_token;
}

async function drive(token, url, init = {}) {
  const r = await fetch(url, { ...init, headers: { ...init.headers, authorization: `Bearer ${token}` } });
  if (!r.ok) throw new Error(`Google Drive ${init.method || "GET"} ${url.split("?")[0]}: ${r.status} ${await r.text()}`);
  return r;
}

async function listFiles(token, q) {
  const files = [];
  let page = null;
  do {
    const p = new URLSearchParams({
      q,
      fields: "nextPageToken,files(id,name,mimeType,modifiedTime,trashed,size)",
      pageSize: "1000",
      orderBy: "modifiedTime",
      spaces: "drive",
    });
    if (page) p.set("pageToken", page);
    const list = await (await drive(token, `${FILES_URL}?${p}`)).json();
    files.push(...(list.files || []));
    page = list.nextPageToken;
  } while (page);
  return files;
}

async function pull(env, token, cfg, f) {
  const id = encodeURIComponent(f.id);
  const r = await drive(token, `${FILES_URL}/${id}?alt=media`);
  // A known length lets R2 stream the body instead of buffering it.
  const body = f.size != null ? r.body.pipeThrough(new FixedLengthStream(Number(f.size))) : r.body;
  await env.BUCKET.put(objectKey(cfg.remotePrefix, f.name), body, {
    httpMetadata: { contentType: f.mimeType },
    customMetadata: { driveId: f.id, driveModified: f.modifiedTime },
  });
  if (cfg.deleteAfter) {
    // Only after the put succeeded. Already-trashed files are deleted for good.
    if (f.trashed) await drive(token, `${FILES_URL}/${id}`, { method: "DELETE" });
    else
      await drive(token, `${FILES_URL}/${id}`, {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: '{"trashed":true}',
      });
  }
}
