// Pure helpers, mirroring crates/bf-app/src/gdrive.rs so the Worker and the
// app pick the same files.

/** Folder ID, or the ID out of a `.../folders/<id>` link. Only ID characters
 *  pass, since it goes into the Drive query. */
export function folderId(s) {
  s = (s || "").trim();
  const i = s.indexOf("/folders/");
  const id = i >= 0 ? s.slice(i + 9).split(/[?/#]/)[0] : s;
  if (!id) return null;
  if (!/^[A-Za-z0-9_-]+$/.test(id)) throw new Error(`FOLDER is not a Drive folder ID or link: ${s}`);
  return id;
}

export function buildQuery(cfg, cursor) {
  let q = "mimeType != 'application/vnd.google-apps.folder'";
  q += { drive: " and trashed = false", trash: " and trashed = true", both: "" }[cfg.source] ?? " and trashed = false";
  const f = folderId(cfg.folder);
  if (f) q += ` and '${f}' in parents`;
  // `>=`: files sharing the cursor's timestamp are deduped by `seen`.
  if (cursor) q += ` and modifiedTime >= '${cursor}'`;
  return q;
}

/** Native Google Docs/Sheets/... have no bytes to download, so never pulled. */
export function wanted(cfg, name, mime) {
  if (mime.startsWith("application/vnd.google-apps.") || !name.startsWith((cfg.namePrefix || "").trim())) return false;
  const exts = (cfg.extensions || "")
    .split(/[,; ]/)
    .map((e) => e.trim().replace(/^\.+/, "").toLowerCase())
    .filter(Boolean);
  const dot = name.lastIndexOf(".");
  const ext = dot >= 0 ? name.slice(dot + 1).toLowerCase() : "";
  return exts.length === 0 || exts.includes(ext);
}

export function normalizePrefix(p) {
  const t = (p || "").trim().replace(/^\/+|\/+$/g, "");
  return t ? `${t}/` : "";
}

/** Drive allows "/" in names; keys don't get surprise folders. */
export function objectKey(prefix, name) {
  return normalizePrefix(prefix) + name.replace(/[/\\]/g, "_");
}

/** Move the cursor past `f`; entries older than the cursor are dropped
 *  (the next listing can't return them). Mutates `state`. */
export function advance(state, f) {
  if (state.cursor !== f.modifiedTime) {
    state.cursor = f.modifiedTime;
    for (const [id, m] of Object.entries(state.seen)) if (m < f.modifiedTime) delete state.seen[id];
  }
  state.seen[f.id] = f.modifiedTime;
}

/** Changing what's pulled starts over, like the app does. */
export function filterKey(cfg) {
  return JSON.stringify([cfg.folder, cfg.source, cfg.namePrefix, cfg.extensions]);
}
