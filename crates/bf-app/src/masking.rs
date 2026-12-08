//! Name masking: bucket keys become keyed HMACs of the real path, per folder
//! segment and/or file name (two per-bucket toggles; needs an encryption key).
//!
//! - [`NameMasker`] is the client's [`KeyMask`]: it maps real ↔ bucket keys
//!   and seals each masked object's real path into its `x-amz-meta-bfn`
//!   attribute. Its name map (`name_masking.json`) is a local copy only: when
//!   it's lost, the next listing restores each unknown name from its
//!   attribute once, then names come from the map again.
//! - [`MaskService`] moves existing objects to the keys the toggles (and the
//!   current key) call for: on a toggle, after a key change, and at session
//!   start until a run finishes cleanly. Moves are server-side copies.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::{StreamExt, stream};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use bf_core::crypto::name_crypto::{self, NAME_META_HEADER};
use bf_core::failures_ui::message_for;
use bf_core::{AppFailure, AppResult, log_warn};
use bf_data::r2::mask::{KeyMask, WriteTarget, derive_mask_key, looks_masked, masked_key};

use crate::SharedNotifier;
use crate::encryption::EncryptionEngine;
use crate::session::ClientHandle;

pub const MASK_STATE_FILE: &str = "name_masking.json";
const MOVE_CONCURRENCY: usize = 8;
const RESTORE_CONCURRENCY: usize = 8;
/// Automatic re-runs (after a run with failures) wait at least this long.
const RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MaskState {
    #[serde(default)]
    folders: bool,
    #[serde(default)]
    files: bool,
    /// Objects may not match the toggles yet; cleared by a clean run.
    #[serde(default)]
    dirty: bool,
    /// The toggles were set on this computer. Until then a restore infers
    /// them from the bucket, so a new computer keeps masking new uploads.
    #[serde(default)]
    configured: bool,
    /// Salt id of the key the last clean run masked with (a key change re-runs).
    #[serde(default)]
    key_salt: Option<String>,
    /// Bucket key → real key, for masked objects only.
    #[serde(default)]
    names: BTreeMap<String, String>,
}

struct Inner {
    state: MaskState,
    by_real: HashMap<String, String>,
}

impl Inner {
    fn reindex(&mut self) {
        self.by_real = self.state.names.iter().map(|(r, k)| (k.clone(), r.clone())).collect();
    }
}

pub struct NameMasker {
    path: PathBuf,
    inner: RwLock<Inner>,
    /// Masked-looking keys that turned out to carry no attribute (this session).
    no_attr: Mutex<HashSet<String>>,
    engine: RwLock<Weak<EncryptionEngine>>,
    save: Arc<Notify>,
    /// Wakes the job when a listing shows keys that don't match the toggles.
    wake: Arc<Notify>,
}

impl NameMasker {
    /// A corrupt or missing file loads as empty: the bucket restores it.
    pub fn load(path: PathBuf) -> Arc<Self> {
        let state: MaskState = std::fs::read(&path)
            .ok()
            .and_then(|b| {
                serde_json::from_slice(&b)
                    .map_err(|_| log_warn!("name masking state corrupt; names restore from the bucket"))
                    .ok()
            })
            .unwrap_or_default();
        let mut inner = Inner { state, by_real: HashMap::new() };
        inner.reindex();
        Arc::new(Self { path, inner: RwLock::new(inner), no_attr: Mutex::new(HashSet::new()), engine: RwLock::new(Weak::new()), save: Arc::new(Notify::new()), wake: Arc::new(Notify::new()) })
    }

    pub fn attach(&self, engine: &Arc<EncryptionEngine>) {
        *self.engine.write() = Arc::downgrade(engine);
    }

    /// The single serialised writer (coalesces bursts; final flush on cancel).
    fn spawn_writer(self: &Arc<Self>, cancel: CancellationToken) {
        let me = Arc::downgrade(self);
        let notify = self.save.clone();
        tokio::spawn(async move {
            loop {
                let stop = tokio::select! {
                    _ = cancel.cancelled() => true,
                    _ = notify.notified() => false,
                };
                let Some(m) = me.upgrade() else { return };
                let json = serde_json::to_vec(&m.inner.read().state);
                let p = m.path.clone();
                drop(m);
                if let Ok(json) = json {
                    let _ = tokio::task::spawn_blocking(move || bf_data::secure::store::atomic_write(&p, &json)).await;
                }
                if stop {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    fn write<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let r = f(&mut self.inner.write());
        self.save.notify_one();
        r
    }

    pub fn flags(&self) -> (bool, bool) {
        let s = &self.inner.read().state;
        (s.folders, s.files)
    }

    /// Masked names exist or masking is on (encryption can't be removed then).
    pub fn in_use(&self) -> bool {
        let s = &self.inner.read().state;
        s.folders || s.files || !s.names.is_empty()
    }

    pub fn masked_count(&self) -> usize {
        self.inner.read().state.names.len()
    }

    fn engine(&self) -> Option<Arc<EncryptionEngine>> {
        self.engine.read().upgrade()
    }

    /// The bucket key `real` should live at now.
    fn desired(&self, real: &str) -> AppResult<String> {
        let (folders, files) = self.flags();
        if !folders && !files {
            return Ok(real.to_string());
        }
        let key = self.engine().and_then(|e| e.name_key()).ok_or_else(no_key)?;
        Ok(masked_key(real, folders, files, &derive_mask_key(&key.key)))
    }

    /// Seal `real` for the object at `remote`.
    fn seal(&self, real: &str, remote: &str) -> AppResult<String> {
        let key = self.engine().and_then(|e| e.name_key()).ok_or_else(no_key)?;
        let kdf = key.kdf.as_ref().ok_or_else(no_key)?;
        name_crypto::seal_name(real, remote, &key.key, kdf)
    }

    fn record(&self, remote: &str, real: &str) {
        self.write(|i| {
            if let Some(old) = i.by_real.get(real).cloned()
                && old != remote
            {
                i.state.names.remove(&old);
            }
            if remote == real {
                i.state.names.remove(remote);
                i.by_real.remove(real);
            } else {
                i.state.names.insert(remote.to_string(), real.to_string());
                i.by_real.insert(real.to_string(), remote.to_string());
            }
        });
    }

    fn drop_remote(&self, remote: &str) {
        self.write(|i| {
            if let Some(real) = i.state.names.remove(remote)
                && i.by_real.get(&real).is_some_and(|r| r == remote)
            {
                i.by_real.remove(&real);
            }
        });
    }

    /// A restored masked key shows which toggles were on when it was written.
    fn infer_flags(&self, remote: &str, real: &str) {
        let (r, k): (Vec<&str>, Vec<&str>) = (remote.trim_end_matches('/').split('/').collect(), real.trim_end_matches('/').split('/').collect());
        if self.inner.read().state.configured || r.len() != k.len() {
            return;
        }
        let n = r.len();
        let folder_seg = |i: usize| bf_data::r2::mask::is_masked_segment(r[i]) && r[i] != k[i];
        let folders = (0..n.saturating_sub(1)).any(folder_seg) || (real.ends_with('/') && folder_seg(n - 1));
        let files = !real.ends_with('/') && folder_seg(n - 1);
        let (f0, f1) = self.flags();
        if (folders && !f0) || (files && !f1) {
            self.write(|i| {
                i.state.folders |= folders;
                i.state.files |= files;
            });
        }
    }

    fn key_salt(&self) -> Option<String> {
        self.engine().and_then(|e| e.name_key()).and_then(|k| k.kdf.as_ref().map(|k| k.salt_id()))
    }
}

fn no_key() -> AppFailure {
    AppFailure::conflict("Name masking needs your encryption key, and it isn't loaded.")
}

impl KeyMask for NameMasker {
    fn remote(&self, real: &str) -> String {
        self.inner.read().by_real.get(real).cloned().unwrap_or_else(|| real.to_string())
    }

    fn write_key(&self, real: &str) -> String {
        if let Some(r) = self.inner.read().by_real.get(real) {
            return r.clone();
        }
        self.desired(real).unwrap_or_else(|_| real.to_string())
    }

    fn for_write(&self, real: &str) -> AppResult<WriteTarget> {
        let known = self.inner.read().by_real.get(real).cloned();
        let remote = match known {
            Some(r) => r,
            None => self.desired(real)?,
        };
        if remote == real {
            return Ok(WriteTarget { remote, attr: None });
        }
        let attr = self.seal(real, &remote)?;
        self.record(&remote, real);
        Ok(WriteTarget { remote, attr: Some(attr) })
    }

    fn real(&self, remote: &str) -> Option<String> {
        if let Some(r) = self.inner.read().state.names.get(remote) {
            return Some(r.clone());
        }
        if looks_masked(remote) && !self.no_attr.lock().contains(remote) {
            return None;
        }
        Some(remote.to_string())
    }

    fn learn<'a>(&'a self, remote: &'a str, attr: Option<String>) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let Some(attr) = attr else {
                self.no_attr.lock().insert(remote.to_string());
                return None;
            };
            let sealed = name_crypto::parse_name(&attr).ok()?;
            let key = self.engine()?.resolve_info(&sealed.info).await.ok()?;
            let real = sealed.open(remote, &key).ok()?;
            self.record(remote, &real);
            self.infer_flags(remote, &real);
            Some(real)
        })
    }

    fn forget(&self, real: &str) {
        self.write(|i| {
            if let Some(r) = i.by_real.remove(real) {
                i.state.names.remove(&r);
            }
        });
    }

    fn retain(&self, present: &HashSet<String>) {
        let stale = self.inner.read().state.names.keys().any(|r| !present.contains(r));
        if stale {
            self.write(|i| {
                i.state.names.retain(|r, _| present.contains(r));
                i.reindex();
            });
        }
        // A clear name where the toggles want a masked one (e.g. uploaded by
        // another computer): wake the job. Shape only, no key needed.
        let (folders, files) = self.flags();
        let off = |remote: &String| {
            let segs: Vec<&str> = remote.trim_end_matches('/').split('/').collect();
            let leaf_is_file = !remote.ends_with('/');
            segs.iter().enumerate().any(|(i, s)| {
                let leaf = i + 1 == segs.len() && leaf_is_file;
                (if leaf { files } else { folders }) && !bf_data::r2::mask::is_masked_segment(s)
            })
        };
        if (folders || files) && !self.inner.read().state.dirty && present.iter().any(off) {
            self.write(|i| i.state.dirty = true);
            self.wake.notify_one();
        }
    }

    fn active(&self) -> bool {
        self.in_use()
    }
}

// ------------------------------------------------------------------- job --

/// One object of a listing: bucket key, real key, last modified.
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    pub remote: String,
    pub real: String,
    pub modified: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Copy to the key the toggles call for, then delete the old one.
    Move { from: String, to: String, real: String },
    /// An older duplicate of a real key that also lives elsewhere.
    Drop { remote: String },
}

/// What a run must do. Per real key the newest copy wins; it moves to
/// `desired(real)` (overwriting an older copy there), older copies go.
pub(crate) fn plan(objects: Vec<Listed>, desired: impl Fn(&str) -> String) -> Vec<Step> {
    let mut by_real: BTreeMap<String, Vec<Listed>> = BTreeMap::new();
    for o in objects {
        by_real.entry(o.real.clone()).or_default().push(o);
    }
    let mut steps = vec![];
    for (real, mut copies) in by_real {
        copies.sort_by_key(|c| std::cmp::Reverse(c.modified));
        let to = desired(&real);
        let newest = copies.remove(0);
        if newest.remote != to {
            steps.push(Step::Move { from: newest.remote, to: to.clone(), real });
        }
        for c in copies.into_iter().filter(|c| c.remote != to) {
            steps.push(Step::Drop { remote: c.remote });
        }
    }
    steps
}

#[derive(Debug, Clone, Default)]
pub struct MaskStatus {
    pub running: bool,
    pub done: usize,
    pub total: usize,
    /// Real (or bucket) key → reason, from the last run.
    pub failed: Vec<(String, String)>,
    pub last_error: Option<String>,
}

pub struct MaskService {
    masker: Arc<NameMasker>,
    client: ClientHandle,
    enc: Arc<EncryptionEngine>,
    notifier: SharedNotifier,
    status: RwLock<MaskStatus>,
    running: AtomicBool,
    /// A kick arrived mid-run: run again when this one ends.
    again: AtomicBool,
    last_run: Mutex<Option<Instant>>,
    cancel: CancellationToken,
    /// Captured at start: `set` is called from the UI thread.
    rt: tokio::runtime::Handle,
}

impl MaskService {
    pub fn start(masker: Arc<NameMasker>, client: ClientHandle, enc: Arc<EncryptionEngine>, notifier: SharedNotifier, cancel: CancellationToken) -> Arc<Self> {
        masker.attach(&enc);
        masker.spawn_writer(cancel.clone());
        let svc = Arc::new(Self {
            masker,
            client,
            enc,
            notifier,
            status: RwLock::new(MaskStatus::default()),
            running: AtomicBool::new(false),
            again: AtomicBool::new(false),
            last_run: Mutex::new(None),
            cancel,
            rt: tokio::runtime::Handle::current(),
        });
        // A key change (or a run left unfinished) re-runs once things settle.
        let (weak, mut rx, wake) = (Arc::downgrade(&svc), svc.enc.subscribe(), svc.masker.wake.clone());
        let cancel = svc.cancel.clone();
        svc.rt.spawn(async move {
            loop {
                if let Some(s) = weak.upgrade() {
                    s.auto_kick();
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    r = rx.changed() => if r.is_err() { return },
                    _ = wake.notified() => {}
                }
            }
        });
        svc
    }

    pub fn masker(&self) -> Arc<NameMasker> {
        self.masker.clone()
    }

    pub fn flags(&self) -> (bool, bool) {
        self.masker.flags()
    }

    pub fn in_use(&self) -> bool {
        self.masker.in_use()
    }

    pub fn status(&self) -> MaskStatus {
        self.status.read().clone()
    }

    /// Turn masking of folder and/or file names on or off; existing objects
    /// follow in the background.
    pub fn set(self: &Arc<Self>, folders: bool, files: bool) -> AppResult<()> {
        if (folders || files) && (self.enc.removing() || self.masker.key_salt().is_none()) {
            return Err(AppFailure::conflict("Name masking needs an encryption key. Set one first."));
        }
        self.masker.write(|i| {
            i.state.folders = folders;
            i.state.files = files;
            i.state.dirty = true;
            i.state.configured = true;
        });
        self.notifier.changed();
        self.kick();
        Ok(())
    }

    /// Re-run when objects may not match: never ran clean, or the key changed.
    fn auto_kick(self: &Arc<Self>) {
        let (dirty, key_salt, any) = {
            let s = &self.masker.inner.read().state;
            (s.dirty, s.key_salt.clone(), s.folders || s.files)
        };
        let rekeyed = any && self.masker.key_salt().is_some_and(|k| key_salt.as_deref() != Some(k.as_str()));
        let recent = self.last_run.lock().is_some_and(|t| t.elapsed() < RETRY_AFTER);
        if (dirty || rekeyed) && !recent && !self.enc.rotating() {
            self.kick();
        }
    }

    pub fn kick(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            self.again.store(true, Ordering::SeqCst);
            return;
        }
        let me = self.clone();
        self.rt.spawn(async move {
            me.set_status(|s| *s = MaskStatus { running: true, ..Default::default() });
            let r = me.run().await;
            *me.last_run.lock() = Some(Instant::now());
            me.running.store(false, Ordering::SeqCst);
            me.set_status(|s| {
                s.running = false;
                s.last_error = r.err().map(|e| message_for(&e));
            });
            if me.again.swap(false, Ordering::SeqCst) {
                me.kick();
            }
        });
    }

    fn set_status(&self, f: impl FnOnce(&mut MaskStatus)) {
        f(&mut self.status.write());
        self.notifier.changed();
    }

    async fn run(&self) -> AppResult<()> {
        let flags_at_start = self.masker.flags();
        let salt_at_start = self.masker.key_salt();
        let c = self.client.get();
        let raw = c.list_all_raw("", Some(&self.cancel)).await?;

        // Real key of every object (restoring unknown names on the way).
        let mut listed = vec![];
        let mut failed: Vec<(String, String)> = vec![];
        let mut unknown = vec![];
        for o in raw {
            match self.masker.real(&o.key) {
                Some(real) => listed.push(Listed { remote: o.key, real, modified: o.last_modified_ms }),
                None => unknown.push(o),
            }
        }
        let masker = &self.masker;
        let restored: Vec<(bf_data::r2::ObjectInfo, Option<String>)> = stream::iter(unknown)
            .map(|o| {
                let c = c.clone();
                async move {
                    let attr = c.head_attr(&o.key).await.ok().flatten();
                    let real = masker.learn(&o.key, attr).await;
                    (o, real)
                }
            })
            .buffer_unordered(RESTORE_CONCURRENCY)
            .collect()
            .await;
        for (o, real) in restored {
            match real {
                Some(real) => listed.push(Listed { remote: o.key, real, modified: o.last_modified_ms }),
                // Plain names that merely look masked stay where they are.
                None if self.masker.no_attr.lock().contains(&o.key) => {}
                None => failed.push((o.key, "Its real name can't be read with the keys this computer holds.".into())),
            }
        }

        let desired: HashMap<String, String> = {
            let mut d = HashMap::new();
            for o in &listed {
                if !d.contains_key(&o.real) {
                    d.insert(o.real.clone(), self.masker.desired(&o.real)?);
                }
            }
            d
        };
        let steps = plan(listed, |real| desired[real].clone());
        let total = steps.len();
        self.set_status(|s| s.total = total);
        let locked = self.enc.locked_keys();

        let results: Vec<(String, AppResult<()>)> = stream::iter(steps)
            .map(|step| {
                let (c, locked) = (c.clone(), &locked);
                async move {
                    let r = match &step {
                        Step::Move { real, .. } if locked.contains(real) => Err(AppFailure::conflict("busy with an encryption task")),
                        Step::Move { from, to, real } => self.move_one(&c, from, to, real).await,
                        Step::Drop { remote } => {
                            let r = c.delete_raw(remote).await;
                            if r.is_ok() {
                                self.masker.drop_remote(remote);
                            }
                            r
                        }
                    };
                    self.set_status(|s| s.done += 1);
                    let label = match step {
                        Step::Move { real, .. } => real,
                        Step::Drop { remote } => remote,
                    };
                    (label, r)
                }
            })
            .buffer_unordered(MOVE_CONCURRENCY)
            .collect()
            .await;
        failed.extend(results.into_iter().filter_map(|(k, r)| r.err().map(|e| (k, message_for(&e)))));

        let clean = failed.is_empty() && self.masker.flags() == flags_at_start && self.masker.key_salt() == salt_at_start;
        if clean {
            self.masker.write(|i| {
                i.state.dirty = false;
                i.state.key_salt = salt_at_start;
            });
        }
        self.set_status(|s| s.failed = failed);
        Ok(())
    }

    async fn move_one(&self, c: &bf_data::r2::R2Client, from: &str, to: &str, real: &str) -> AppResult<()> {
        let headers = if to == real {
            vec![("content-type".to_string(), bf_core::media::content_type_for(real).to_string())]
        } else {
            vec![("content-type".to_string(), "application/octet-stream".to_string()), (NAME_META_HEADER.to_string(), self.masker.seal(real, to)?)]
        };
        c.copy_raw(from, to, Some(headers)).await?;
        self.masker.record(to, real);
        c.delete_raw(from).await
    }
}

#[cfg(test)]
mod tests;
