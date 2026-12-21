//! Orchestrates draft repos, commits, and `.draft` file I/O.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use chrono::{Local, TimeZone};
use serde::Serialize;
use tauri::Window;
use tauri_plugin_dialog::DialogExt;

use crate::manuscripts::{Comment, ReviewDecisionRecord};
use crate::storage::Store;

use super::changes::{self, DraftChangeResolve};
use super::format::{self, DraftManifest, DRAFT_FORMAT, DRAFT_FORMAT_VERSION, REPO_DIR};
use super::history_feed::{
    self, DraftRestoreVersionResult, HistoryCompareResponse, HistoryFeedResponse,
    HistoryRestorePreviewResponse,
};
use super::repo::{
    append_trailers, message_trailers, trailer_value, CommitEntry, CommitOptions, DraftRepo,
    DraftRepoError, MilestoneTag,
};
use super::sessions::{self, SessionRecord};
use super::sync;

const CHECKPOINT_DEBOUNCE_MS: u128 = 5000;
const PACK_DEBOUNCE_MS: u128 = 5000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftRecoveryOffer {
    pub manuscript_id: String,
    pub draft_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenDraftResult {
    pub manuscript_id: String,
    pub recovery: Option<DraftRecoveryOffer>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum DraftSaveOutcome {
    Committed { oid: Option<String> },
    NeedsSaveAs,
}

#[derive(Default, Clone)]
struct BotCommentLinks {
    /// Suggestion id → comment ids saved with that suggestion.
    by_change: HashMap<String, Vec<String>>,
    /// Bot comments saved beside a suggestion, without a change id of their own.
    unlinked: Vec<String>,
    change_ids: Vec<String>,
}

struct BotSession {
    branch: String,
    links: BotCommentLinks,
}

type ResolveCache = HashMap<String, (String, HashMap<String, DraftChangeResolve>)>;

pub struct DraftService {
    store_data_dir: PathBuf,
    app_version: String,
    /// manuscript id → working repo path
    working: Mutex<HashMap<String, PathBuf>>,
    last_checkpoint: Mutex<HashMap<String, u128>>,
    last_pack: Mutex<HashMap<String, u128>>,
    /// Author manuscript text landed in git but the linked `.draft` zip has not been rewritten yet.
    /// Review decisions and bot-branch activity do not set this (#366).
    pack_pending: Mutex<HashSet<String>>,
    /// (manuscript id, bot id) → active bot branch session
    bot_sessions: Mutex<HashMap<(String, String), BotSession>>,
    /// Active human editing session for an open manuscript. The git ref is kept after it ends.
    human_sessions: Mutex<HashMap<String, SessionRecord>>,
    /// Missing entry means a human commit may start a session. `false` after the session ends.
    autostart: Mutex<HashMap<String, bool>>,
    /// Change lookups cached until a main, bot, or session tip moves.
    resolve_cache: Mutex<ResolveCache>,
    /// Serialize pack, commit, open, restore (git2 + SQLite hydrate).
    op: Mutex<()>,
    /// Comment commits queued off the caller. Restore and open wait until this is zero
    /// so a rebuild cannot drop a reply that has not landed in git yet.
    main_commit_pending: Mutex<usize>,
    main_commit_cv: Condvar,
    /// Bot comments and document updates saved in SQLite and not yet on a `bot/*` commit.
    /// Reconcile keeps them, and the bot commit writes these bytes rather than the rebuilt cache.
    bot_writes: Mutex<BotWrites>,
    /// Books whose cache was checked against git decisions this run.
    reconciled: Mutex<HashSet<String>>,
    /// Test hook invoked once after restore or open has the op lock and before it rebuilds the cache.
    #[cfg(test)]
    op_entered: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// A bot comment or suggestion saved by `agent_write`, retained until its git commit lands.
#[derive(Clone)]
pub struct BotRetention {
    pub comment: Option<Comment>,
    pub doc_id: Option<String>,
    pub doc_update: Option<Vec<u8>>,
}

struct BotWrites {
    next_token: u64,
    pending: Vec<PendingBotWrite>,
}

#[derive(Clone)]
struct PendingBotWrite {
    token: u64,
    manuscript_id: String,
    comment: Option<Comment>,
    doc_id: Option<String>,
    doc_update: Option<Vec<u8>>,
    /// Suggestion ids this update added. Captured when the bot write is saved, while
    /// the mark is still in the chapter, so a reject can resolve the comment saved
    /// with that change.
    change_ids: Vec<String>,
    bot_agent_id: Option<String>,
    bot_name: Option<String>,
}

impl DraftService {
    pub fn new(data_dir: PathBuf, app_version: String) -> Self {
        Self {
            store_data_dir: data_dir,
            app_version,
            working: Mutex::new(HashMap::new()),
            last_checkpoint: Mutex::new(HashMap::new()),
            last_pack: Mutex::new(HashMap::new()),
            pack_pending: Mutex::new(HashSet::new()),
            bot_sessions: Mutex::new(HashMap::new()),
            human_sessions: Mutex::new(HashMap::new()),
            autostart: Mutex::new(HashMap::new()),
            resolve_cache: Mutex::new(HashMap::new()),
            op: Mutex::new(()),
            main_commit_pending: Mutex::new(0),
            main_commit_cv: Condvar::new(),
            bot_writes: Mutex::new(BotWrites {
                next_token: 1,
                pending: Vec::new(),
            }),
            reconciled: Mutex::new(HashSet::new()),
            #[cfg(test)]
            op_entered: Mutex::new(None),
        }
    }

    /// Run `write` and remember its comment and document update until the bot commit lands.
    /// Suggestion ids in that update are remembered here too, while the mark is still in
    /// the chapter. A later reject can resolve the linked comment before any checkpoint,
    /// including after the editor has already removed the mark. Does not take the draft
    /// op lock: a bot HTTP call still returns while that lock is held. The sqlite write
    /// and the retain share this lock with reconcile, so a rebuild cannot drop the row
    /// in the gap between them.
    pub fn record_bot_write<T, E>(
        &self,
        store: &Store,
        manuscript_id: &str,
        retention: BotRetention,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let mut guard = self.bot_writes.lock().expect("bot writes");
        let result = write()?;
        let (bot_agent_id, bot_name) = bot_identity(&retention.comment, store, &retention);
        let doc_update = retention.doc_update.filter(|update| update.len() > 2);
        if retention.comment.is_some() || doc_update.is_some() {
            let change_ids = match (&retention.doc_id, &doc_update) {
                (Some(doc_id), Some(update)) => {
                    suggestion_ids_added_by_update(store, doc_id, update)
                }
                _ => Vec::new(),
            };
            let token = guard.next_token;
            guard.next_token += 1;
            guard.pending.push(PendingBotWrite {
                token,
                manuscript_id: manuscript_id.to_string(),
                comment: retention.comment,
                doc_id: retention.doc_id,
                doc_update,
                change_ids,
                bot_agent_id,
                bot_name,
            });
        }
        Ok(result)
    }

    fn begin_main_commit(&self) {
        let mut n = self.main_commit_pending.lock().expect("main commits");
        *n += 1;
    }

    fn finish_main_commit(&self) {
        let mut n = self.main_commit_pending.lock().expect("main commits");
        *n = n.saturating_sub(1);
        self.main_commit_cv.notify_all();
    }

    fn main_commits_pending(&self) -> bool {
        *self.main_commit_pending.lock().expect("main commits") > 0
    }

    fn wait_for_main_commits(&self) {
        let mut n = self.main_commit_pending.lock().expect("main commits");
        while *n > 0 {
            n = self.main_commit_cv.wait(n).expect("main commits");
        }
    }

    /// Run `f` under the op lock only after queued comment commits have finished.
    /// A commit that arrives while `f` is waiting is included. `f` must not take the op lock.
    fn with_op_after_queued_commits<T>(
        &self,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        loop {
            self.wait_for_main_commits();
            let _guard = self.op.lock().expect("draft op");
            if self.main_commits_pending() {
                continue;
            }
            #[cfg(test)]
            self.fire_op_entered();
            return f();
        }
    }

    #[cfg(test)]
    fn fire_op_entered(&self) {
        let hook = self.op_entered.lock().expect("op entered").take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn worktree_path(&self, manuscript_id: &str) -> PathBuf {
        self.work_dir(manuscript_id)
    }

    fn with_op<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _guard = self.op.lock().expect("draft op");
        f()
    }

    /// Hold the draft op lock for the duration of `f`.
    /// Path pickers and bot HTTP handlers must not wait on this across UI or the request.
    pub fn with_op_guard<T>(&self, f: impl FnOnce() -> T) -> T {
        let _guard = self.op.lock().expect("draft op");
        f()
    }

    fn work_dir(&self, manuscript_id: &str) -> PathBuf {
        self.store_data_dir.join("draft-repos").join(manuscript_id)
    }

    fn hydrate_from_worktree(
        &self,
        store: &Store,
        manuscript_id: &str,
        worktree: &Path,
    ) -> Result<(), String> {
        // Held across the rebuild and the reapply. A bot write either lands before the
        // deletes, and is put back, or waits and lands after them.
        let guard = self.bot_writes.lock().expect("bot writes");
        sync::sync_worktree_to_store(store, manuscript_id, worktree).map_err(|e| e.to_string())?;
        let pending: Vec<PendingBotWrite> = guard
            .pending
            .iter()
            .filter(|write| write.manuscript_id == manuscript_id)
            .cloned()
            .collect();
        apply_pending_bot_writes(store, manuscript_id, &pending).map(|_| ())
    }

    /// Once per run, before the editor loads a book from its cache (the launch reopen and
    /// the recent list skip the file-open rebuild): settle the marks of suggestions decided
    /// in git, restore those decisions in the cache, and merge bot branches whose own
    /// suggestions are all decided. A book with no working repo yet is left alone.
    pub fn reconcile_on_load(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        if !self.work_dir(manuscript_id).join(".git").is_dir() {
            return Ok(());
        }
        if !self
            .reconciled
            .lock()
            .expect("draft reconciled")
            .insert(manuscript_id.to_string())
        {
            return Ok(());
        }
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            {
                let _guard = self.bot_writes.lock().expect("bot writes");
                sync::reconcile_cache_with_git(store, manuscript_id, &dir)
                    .map_err(|e| e.to_string())?;
            }
            sync::cleanup_orphaned_open_suggestions(store, manuscript_id, &dir)
                .map_err(|e| e.to_string())?;
            self.merge_settled_bot_branches(store, manuscript_id)
        })
    }

    pub fn ensure_open(&self, store: &Store, manuscript_id: &str) -> Result<PathBuf, String> {
        self.with_op(|| self.ensure_open_inner(store, manuscript_id))
    }

    fn ensure_open_inner(&self, store: &Store, manuscript_id: &str) -> Result<PathBuf, String> {
        let mut map = self.working.lock().expect("draft working");
        if let Some(p) = map.get(manuscript_id) {
            return Ok(p.clone());
        }
        let dir = self.work_dir(manuscript_id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut fresh_unpack = false;
        if !dir.join(".git").exists() {
            if let Some(path) = store
                .draft_file_path(manuscript_id)
                .map_err(|e| e.to_string())?
            {
                let archive = Path::new(&path);
                if archive.is_file() {
                    let unpacked = dir.join(".unpack");
                    format::unpack_draft(archive, &unpacked).map_err(|e| e.to_string())?;
                    let bare = unpacked.join(REPO_DIR);
                    copy_bare_to_working(&bare, &dir).map_err(|e| e.to_string())?;
                    DraftRepo::open_working(&dir)
                        .map_err(|e| e.to_string())?
                        .checkout_head()
                        .map_err(|e| e.to_string())?;
                    fresh_unpack = true;
                } else {
                    DraftRepo::init_working(&dir).map_err(|e| e.to_string())?;
                }
            } else {
                DraftRepo::init_working(&dir).map_err(|e| e.to_string())?;
            }
        }
        map.insert(manuscript_id.to_string(), dir.clone());
        drop(map);
        if fresh_unpack {
            self.hydrate_from_worktree(store, manuscript_id, &dir)?;
        }
        Ok(dir)
    }

    pub fn checkpoint_if_due(
        &self,
        store: &Store,
        manuscript_id: &str,
        message: &str,
        immediate: bool,
    ) -> Result<Option<String>, String> {
        self.with_op(|| {
            let now = now_ms();
            let mut last = self.last_checkpoint.lock().expect("draft checkpoint");
            if !immediate {
                if let Some(prev) = last.get(manuscript_id) {
                    if now.saturating_sub(*prev) < CHECKPOINT_DEBOUNCE_MS {
                        return Ok(None);
                    }
                }
            }
            let oid = self.commit_now_inner(
                store,
                manuscript_id,
                message,
                &author_name(store),
                "author@swarmdraft.local",
                false,
                false,
                true,
            )?;
            if oid.is_some() {
                last.insert(manuscript_id.to_string(), now);
            }
            Ok(oid)
        })
    }

    pub fn pack_if_due(
        &self,
        store: &Store,
        manuscript_id: &str,
        immediate: bool,
    ) -> Result<bool, String> {
        self.with_op(|| {
            let pending = self
                .pack_pending
                .lock()
                .expect("pack pending")
                .contains(manuscript_id);
            if !pending {
                return Ok(false);
            }
            if !immediate {
                let now = now_ms();
                let last = self.last_pack.lock().expect("last pack");
                if let Some(prev) = last.get(manuscript_id) {
                    if now.saturating_sub(*prev) < PACK_DEBOUNCE_MS {
                        return Ok(false);
                    }
                }
            }
            self.pack_if_linked_inner(store, manuscript_id)?;
            let now = now_ms();
            self.last_pack
                .lock()
                .expect("last pack")
                .insert(manuscript_id.to_string(), now);
            self.pack_pending
                .lock()
                .expect("pack pending")
                .remove(manuscript_id);
            Ok(true)
        })
    }

    pub fn commit_now(
        &self,
        store: &Store,
        manuscript_id: &str,
        message: &str,
        committer_name: &str,
        committer_email: &str,
    ) -> Result<Option<String>, String> {
        self.with_op(|| {
            self.commit_now_inner(
                store,
                manuscript_id,
                message,
                committer_name,
                committer_email,
                false,
                true,
                true,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_now_inner(
        &self,
        store: &Store,
        manuscript_id: &str,
        message: &str,
        committer_name: &str,
        committer_email: &str,
        allow_empty: bool,
        pack_now: bool,
        track_draft_unsaved: bool,
    ) -> Result<Option<String>, String> {
        let dir = self
            .ensure_open_inner(store, manuscript_id)
            .map_err(|e| format!("ensure_open: {e}"))?;
        // A checkpoint must not be the first thing that touches a suggestion.
        // The bot branch commit happens first, then main records the live text.
        self.flush_pending_bot_suggestions(store, manuscript_id)?;
        let oid = self.commit_synced_main(
            store,
            manuscript_id,
            &dir,
            message,
            committer_name,
            committer_email,
            allow_empty,
        )?;
        // A resolve or a reply updates SQLite, then this commit. The bot comment
        // stays off main, so the same save has to write `resolvedAt` on the bot branch
        // or a rebuild puts the old value back.
        self.record_comment_state_on_open_bot_branches(store, manuscript_id, &dir)?;
        if pack_now {
            self.pack_if_linked_inner(store, manuscript_id)?;
            let now = now_ms();
            self.last_pack
                .lock()
                .expect("last pack")
                .insert(manuscript_id.to_string(), now);
            self.pack_pending
                .lock()
                .expect("pack pending")
                .remove(manuscript_id);
        } else if oid.is_some() && track_draft_unsaved {
            self.pack_pending
                .lock()
                .expect("pack pending")
                .insert(manuscript_id.to_string());
        }
        Ok(oid)
    }

    /// Copy live `resolvedAt` for this bot's comments onto each open `bot/*` tip.
    /// An unchanged thread does not add a commit.
    fn record_comment_state_on_open_bot_branches(
        &self,
        store: &Store,
        manuscript_id: &str,
        dir: &Path,
    ) -> Result<(), String> {
        let repo = DraftRepo::open_working(dir).map_err(|e| e.to_string())?;
        let Some(main) = repo.head_oid().map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let tips = repo.search_ref_tips().map_err(|e| e.to_string())?;
        for tip in tips {
            if !tip.name.starts_with("bot/") {
                continue;
            }
            let Some(base) = repo
                .merge_base(&tip.oid, &main)
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            if base == tip.oid {
                continue;
            }
            let authors = agent_authors_on_tip(&repo, &tip.oid)?;
            for (bot_id, bot_name) in authors {
                let owned =
                    refreshed_bot_comment_files(&repo, &tip.oid, store, manuscript_id, &bot_id)?;
                if owned.is_empty() {
                    continue;
                }
                let files: Vec<(&str, Option<&[u8]>)> = owned
                    .iter()
                    .map(|(path, bytes)| (path.as_str(), Some(bytes.as_slice())))
                    .collect();
                let name = if bot_name.trim().is_empty() {
                    "Bot"
                } else {
                    bot_name.as_str()
                };
                repo.commit_files_on_branch(
                    &tip.name,
                    "Updated comment",
                    name,
                    &bot_committer_email(&bot_id),
                    &files,
                    false,
                )
                .map_err(|e| format!("comment on bot branch: {e}"))?;
            }
        }
        Ok(())
    }

    /// Commit the worktree already synced for `main`. Does not flush bot suggestions:
    /// that calls back into branch creation, and an unborn `main` has to be born first.
    #[allow(clippy::too_many_arguments)]
    fn commit_synced_main(
        &self,
        store: &Store,
        manuscript_id: &str,
        dir: &Path,
        message: &str,
        committer_name: &str,
        committer_email: &str,
        allow_empty: bool,
    ) -> Result<Option<String>, String> {
        let session = self.session_for_commit(store, manuscript_id)?;
        // Held across the read of pending bot writes and the file sync. A bot write
        // waits, then lands in SQLite after this checkpoint's files are already written.
        self.sync_main_worktree(store, manuscript_id, dir)?;
        if let Some(record) = &session {
            sessions::write_session_file(dir, record).map_err(|e| format!("session: {e}"))?;
        }
        let message = message_with_session(message, session.as_ref().map(|s| s.id.as_str()));
        let repo = DraftRepo::open_working(dir).map_err(|e| format!("open_working: {e}"))?;
        let options = CommitOptions {
            allow_empty,
            advance_branch: session.as_ref().map(|s| format!("session/{}", s.id)),
        };
        let oid = repo
            .commit_all(&message, committer_name, committer_email, &options)
            .map_err(|e| format!("commit: {e}"))?;
        Ok(oid)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_review_decision(
        &self,
        store: &Store,
        manuscript_id: &str,
        accepted: bool,
        bot_name: &str,
        chapter_title: &str,
        decided_by: &str,
        bot_agent_id: Option<&str>,
        change_id: Option<&str>,
        change_kind: Option<&str>,
        change_section_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        // The suggestion row knows which bot made the change. Prefer it over the
        // caller's guess, so a decision lands on that bot's own branch and names it
        // even when the editor no longer has the suggestion's author at hand.
        let (owner_id, owner_name) = suggestion_owner(store, change_id);
        let bot_agent_id =
            owner_id.or_else(|| bot_agent_id.filter(|id| !id.is_empty()).map(str::to_string));
        let bot_name = owner_name.unwrap_or_else(|| bot_name.to_string());
        let bot_agent_id = bot_agent_id.as_deref();
        let bot_name = bot_name.as_str();
        self.with_op(|| {
            let verb = if accepted { "Accepted" } else { "Rejected" };
            let base = format!("{verb} {bot_name}'s change in {chapter_title}");
            let decision = if accepted { "accepted" } else { "rejected" };
            let bot_key = bot_agent_id
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| bot_slug(bot_name));
            // The suggestion commit lands before this decision, even when the
            // caller has not run it yet.
            let linked = if accepted {
                Vec::new()
            } else {
                self.comment_ids_for_reject(store, manuscript_id, &bot_key, change_id.unwrap_or(""))
            };
            self.flush_pending_bot_suggestions(store, manuscript_id)?;
            self.persist_review_decision(
                store,
                manuscript_id,
                decision,
                decided_by,
                change_id,
                change_kind,
                change_section_id,
            )?;
            if !accepted {
                self.resolve_comments(store, manuscript_id, &linked)?;
            }
            // A replacement is an insert mark and a delete mark with one id, and the editor
            // reports each. The first call already committed (and maybe merged) this
            // decision; a second commit would open a fresh branch for nothing.
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            if let Some(id) = change_id.filter(|id| !id.is_empty()) {
                if decision_already_on_bot_branch(&repo, &bot_key, id, decision)? {
                    return Ok(None);
                }
            }
            let branch = if let Some(id) = change_id.filter(|id| !id.is_empty()) {
                if let Some(introduced) = branch_for_change_id(&repo, &bot_key, id)? {
                    introduced
                } else {
                    self.ensure_bot_session_inner(store, manuscript_id, &bot_key)?
                }
            } else {
                self.ensure_bot_session_inner(store, manuscript_id, &bot_key)?
            };
            if !accepted && linked.is_empty() {
                let introduced = self.changes_introduced_on_branch(
                    store,
                    manuscript_id,
                    &branch,
                    Some(&bot_key),
                )?;
                if introduced_all_rejected(store, manuscript_id, &introduced)? {
                    self.resolve_bot_originated_comments(
                        store,
                        manuscript_id,
                        &branch,
                        Some(&bot_key),
                    )?;
                }
            }
            let session_id = self.active_record(manuscript_id).map(|record| record.id);
            let msg = decision_message(
                &base,
                decision,
                decided_by,
                change_id,
                change_kind,
                change_section_id,
                session_id.as_deref(),
            );
            let bot_email = bot_committer_email(&bot_key);
            let oid = self.commit_decision_on_bot_branch(
                store,
                manuscript_id,
                &branch,
                &bot_key,
                &msg,
                bot_name,
                &bot_email,
                decision,
                decided_by,
                change_id,
                change_kind,
                change_section_id,
            )?;
            // Main keeps the live chapter. The decision itself stays on the bot branch.
            self.commit_now_inner(
                store,
                manuscript_id,
                "Edited chapter",
                &author_name(store),
                "author@swarmdraft.local",
                false,
                false,
                false,
            )?;
            if self.bot_branch_is_settled(store, manuscript_id, &branch, &bot_key)? {
                self.merge_settled_bot_branch(store, manuscript_id, &branch, &bot_key)?;
            }
            // This decision can also settle an older branch of the same bot.
            self.merge_settled_bot_branches(store, manuscript_id)?;
            Ok(oid)
        })
    }

    /// Start or reuse `bot/{bot}/{session}` from main and commit bot-side suggestions on it.
    /// Pending bot writes are put back into the cache first, so the commit records the row
    /// from the write after a rebuild has replaced the cache. A document the editor has
    /// already replaced is restored after that commit, so the suggestion text stays in
    /// the branch history and the live chapter stays as the editor left it.
    pub fn commit_bot_suggestion(
        &self,
        store: &Store,
        manuscript_id: &str,
        bot_agent_id: &str,
        bot_display_name: &str,
        message: &str,
    ) -> Result<Option<String>, String> {
        self.with_op(|| {
            self.commit_bot_suggestion_inner(
                store,
                manuscript_id,
                bot_agent_id,
                bot_display_name,
                message,
                None,
            )
        })
    }

    fn commit_bot_suggestion_inner(
        &self,
        store: &Store,
        manuscript_id: &str,
        bot_agent_id: &str,
        bot_display_name: &str,
        message: &str,
        only_tokens: Option<&[u64]>,
    ) -> Result<Option<String>, String> {
        let branch = self.ensure_bot_session_inner(store, manuscript_id, bot_agent_id)?;
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let pending = self.pending_bot_writes(manuscript_id, only_tokens);
        self.absorb_bot_links(manuscript_id, bot_agent_id, &pending);
        let snapshots = doc_snapshots_for_reapply(store, &pending)?;
        let tokens = self.reapply_pending_bot_writes(store, manuscript_id, only_tokens)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        repo.checkout_branch(&branch)
            .map_err(|e| format!("checkout bot branch: {e}"))?;
        let _published =
            sync::sync_store_to_worktree(store, manuscript_id, &dir, &sync::SyncOmit::default())
                .map_err(|e| format!("sync: {e}"))?;
        let email = bot_committer_email(bot_agent_id);
        let oid = repo
            .commit_all(message, bot_display_name, &email, &CommitOptions::default())
            .map_err(|e| format!("commit: {e}"))?;
        repo.checkout_main()
            .map_err(|e| format!("checkout main: {e}"))?;
        for (doc_id, bytes) in &snapshots {
            store
                .replace_doc_state(doc_id, bytes)
                .map_err(|e| e.to_string())?;
        }
        if let Some(record) = self.active_record(manuscript_id) {
            if let Err(e) = sessions::write_session_file(&dir, &record) {
                eprintln!("draft session file not rewritten after bot commit: {e}");
            }
        }
        // A tree that already matches the branch still means the suggestion is in git.
        self.clear_pending_bot_writes(&tokens);
        Ok(oid)
    }

    /// Commit every saved bot write onto its branch before a checkpoint or a decision.
    fn flush_pending_bot_suggestions(
        &self,
        store: &Store,
        manuscript_id: &str,
    ) -> Result<(), String> {
        let pending = self.pending_bot_writes(manuscript_id, None);
        if pending.is_empty() {
            return Ok(());
        }
        let mut groups: Vec<(String, String, Vec<u64>)> = Vec::new();
        for write in &pending {
            let (id, name) = pending_bot_identity(write);
            if let Some(group) = groups.iter_mut().find(|(bot_id, _, _)| bot_id == &id) {
                group.2.push(write.token);
            } else {
                groups.push((id, name, vec![write.token]));
            }
        }
        for (bot_id, bot_name, tokens) in groups {
            self.commit_bot_suggestion_inner(
                store,
                manuscript_id,
                &bot_id,
                &bot_name,
                "Bot suggestions",
                Some(&tokens),
            )?;
        }
        Ok(())
    }

    fn pending_bot_writes(
        &self,
        manuscript_id: &str,
        only_tokens: Option<&[u64]>,
    ) -> Vec<PendingBotWrite> {
        self.bot_writes
            .lock()
            .expect("bot writes")
            .pending
            .iter()
            .filter(|write| write.manuscript_id == manuscript_id)
            .filter(|write| {
                only_tokens
                    .map(|tokens| tokens.contains(&write.token))
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }

    /// Put this book's saved bot writes back into SQLite. Returns their tokens so a
    /// successful commit can drop them.
    fn reapply_pending_bot_writes(
        &self,
        store: &Store,
        manuscript_id: &str,
        only_tokens: Option<&[u64]>,
    ) -> Result<Vec<u64>, String> {
        let pending = self.pending_bot_writes(manuscript_id, only_tokens);
        apply_pending_bot_writes(store, manuscript_id, &pending)
    }

    fn clear_pending_bot_writes(&self, tokens: &[u64]) {
        if tokens.is_empty() {
            return;
        }
        let mut guard = self.bot_writes.lock().expect("bot writes");
        guard.pending.retain(|write| !tokens.contains(&write.token));
    }

    /// Write the cache for a `main` commit. Bot suggestion rows and bot comments stay
    /// off `main` until that branch merges. Pending insert text is left out; accepted
    /// text in the live document is kept. The lock covers the skip set and the sync.
    fn sync_main_worktree(
        &self,
        store: &Store,
        manuscript_id: &str,
        dir: &Path,
    ) -> Result<(), String> {
        let git_omit = DraftRepo::open_working(dir)
            .ok()
            .and_then(|repo| unmerged_bot_omit(&repo).ok())
            .unwrap_or_default();
        let guard = self.bot_writes.lock().expect("bot writes");
        let mut omit = git_omit;
        for write in guard
            .pending
            .iter()
            .filter(|write| write.manuscript_id == manuscript_id)
        {
            if let Some(comment) = &write.comment {
                omit.comment_ids.insert(comment.id.clone());
            }
            if let (Some(doc_id), Some(update)) = (&write.doc_id, &write.doc_update) {
                if update.len() > 2 {
                    omit.doc_updates
                        .entry(doc_id.clone())
                        .or_default()
                        .push(update.clone());
                }
            }
            for id in &write.change_ids {
                omit.change_ids.insert(id.clone());
                omit.change_status
                    .entry(id.clone())
                    .or_insert_with(|| "open".into());
            }
        }
        // Ids found while replaying the chapter stay out of this commit inside
        // `chapter_doc_for_sync`. They are not copied onto each pending write:
        // that would link every comment on the chapter to every suggestion.
        // Each write keeps the ids captured when it was saved.
        sync::sync_store_to_worktree(store, manuscript_id, dir, &omit)
            .map_err(|e| format!("sync: {e}"))?;
        drop(guard);
        Ok(())
    }

    pub fn bot_branch_exists(
        &self,
        store: &Store,
        manuscript_id: &str,
        bot_agent_id: &str,
        bot_name: &str,
    ) -> Result<bool, String> {
        self.with_op(|| {
            let branch = self
                .active_bot_branch(manuscript_id, Some(bot_agent_id), bot_name)
                .ok_or_else(|| "no bot session".to_string())?;
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            Ok(repo.has_branch(&branch))
        })
    }

    pub fn save_linked_or_needs_as(
        &self,
        store: &Store,
        manuscript_id: &str,
        message: &str,
    ) -> Result<DraftSaveOutcome, String> {
        self.with_op(|| {
            if store
                .draft_file_path(manuscript_id)
                .map_err(|e| e.to_string())?
                .is_none()
            {
                return Ok(DraftSaveOutcome::NeedsSaveAs);
            }
            let oid = self.commit_now_inner(
                store,
                manuscript_id,
                message,
                &author_name(store),
                "author@swarmdraft.local",
                false,
                true,
                true,
            )?;
            Ok(DraftSaveOutcome::Committed { oid })
        })
    }

    pub fn after_word_import(
        &self,
        store: &Store,
        manuscript_id: &str,
        source_file_name: &str,
    ) -> Result<String, String> {
        self.with_op(|| {
            let _manuscript = store
                .get_manuscript(manuscript_id)
                .map_err(|e| e.to_string())?;
            let drafts_dir = self.store_data_dir.join("drafts");
            std::fs::create_dir_all(&drafts_dir).map_err(|e| e.to_string())?;
            let base = sanitize_filename(source_file_name.trim_end_matches(".docx"));
            let path = unique_draft_path(&drafts_dir, &base);
            store
                .set_draft_file_path(manuscript_id, &path.to_string_lossy())
                .map_err(|e| e.to_string())?;
            let label = Path::new(source_file_name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(source_file_name);
            self.commit_now_inner(
                store,
                manuscript_id,
                &format!("Imported {label}"),
                &author_name(store),
                "author@swarmdraft.local",
                false,
                true,
                true,
            )?;
            Ok(path.to_string_lossy().into_owned())
        })
    }

    pub fn pack_recovery_if_newer(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        self.with_op(|| {
            self.pack_if_linked_inner(store, manuscript_id)?;
            Ok(())
        })
    }

    pub fn pack_if_linked(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        self.with_op(|| self.pack_if_linked_inner(store, manuscript_id))
    }

    /// True when author manuscript text in git is not yet packed into the linked `.draft` file.
    pub fn draft_file_behind(&self, manuscript_id: &str) -> bool {
        self.pack_pending
            .lock()
            .expect("pack pending")
            .contains(manuscript_id)
    }

    fn pack_if_linked_inner(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        let Some(draft_path) = store
            .draft_file_path(manuscript_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let manuscript = store
            .get_manuscript(manuscript_id)
            .map_err(|e| e.to_string())?;
        // Outside the worktree so the export is not committed on the next save.
        let bare = tempfile::tempdir().map_err(|e| e.to_string())?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        repo.export_bare(bare.path()).map_err(|e| e.to_string())?;
        let manifest = DraftManifest {
            format: DRAFT_FORMAT.into(),
            format_version: DRAFT_FORMAT_VERSION,
            app_version: self.app_version.clone(),
            book_id: manuscript_id.to_string(),
            title: manuscript.title,
        };
        if let Some(parent) = Path::new(&draft_path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        format::pack_draft(Path::new(&draft_path), &manifest, bare.path()).map_err(|e| {
            eprintln!("swarmDraft: draft pack failed: {e}");
            e.to_string()
        })?;
        Ok(())
    }

    /// Native Save As. The file picker runs **outside** the draft op lock so checkpoint
    /// and bot commits are not stuck behind the dialog. Cancel returns `Ok(None)`.
    pub fn save_as_dialog(
        &self,
        app: &tauri::AppHandle,
        window: &Window,
        store: &Store,
        manuscript_id: &str,
    ) -> Result<Option<String>, String> {
        let manuscript = store
            .get_manuscript(manuscript_id)
            .map_err(|e| e.to_string())?;
        let default_name = sanitize_filename(&manuscript.title);
        self.save_as_with_picker(store, manuscript_id, || {
            let mut dialog = app
                .dialog()
                .file()
                .set_parent(window)
                .set_title("Save As")
                .set_file_name(format!("{default_name}.draft"))
                .add_filter("swarmDraft draft", &["draft"]);
            if let Some(dir) = crate::save_copy::documents_dir(app) {
                dialog = dialog.set_directory(dir);
            }
            dialog.blocking_save_file().map(|file| file.to_string())
        })
    }

    /// Run `pick` with the op lock free, then link + commit + pack only if a path was chosen.
    /// `pick` returning `None` is cancel and does not take the lock.
    pub fn save_as_with_picker<F>(
        &self,
        store: &Store,
        manuscript_id: &str,
        pick: F,
    ) -> Result<Option<String>, String>
    where
        F: FnOnce() -> Option<String>,
    {
        let Some(raw) = pick() else {
            return Ok(None);
        };
        let path = path_with_draft_extension(&raw);
        self.finish_save_as(store, manuscript_id, &path).map(Some)
    }

    /// Link `path` as the draft file, commit, and pack. Holds the op lock only for that work.
    pub fn finish_save_as(
        &self,
        store: &Store,
        manuscript_id: &str,
        path: &str,
    ) -> Result<String, String> {
        self.with_op(|| self.finish_save_as_inner(store, manuscript_id, path))
    }

    fn finish_save_as_inner(
        &self,
        store: &Store,
        manuscript_id: &str,
        path: &str,
    ) -> Result<String, String> {
        store
            .set_draft_file_path(manuscript_id, path)
            .map_err(|e| e.to_string())?;
        self.commit_now_inner(
            store,
            manuscript_id,
            "Saved",
            &author_name(store),
            "author@swarmdraft.local",
            false,
            true,
            true,
        )?;
        Ok(path.to_string())
    }

    pub fn open_dialog(
        &self,
        app: &tauri::AppHandle,
        store: &Store,
        force_discard_recovery: bool,
    ) -> Result<Option<OpenDraftResult>, String> {
        let picked = app
            .dialog()
            .file()
            .add_filter("swarmDraft draft", &["draft"])
            .blocking_pick_file();
        let Some(file) = picked else {
            return Ok(None);
        };
        let path = file.to_string();
        self.open_draft_path(store, &path, force_discard_recovery)
    }

    pub fn open_draft_path(
        &self,
        store: &Store,
        path: &str,
        force_discard_recovery: bool,
    ) -> Result<Option<OpenDraftResult>, String> {
        self.with_op_after_queued_commits(|| {
            self.open_draft_path_inner(store, path, force_discard_recovery)
        })
    }

    fn open_draft_path_inner(
        &self,
        store: &Store,
        path: &str,
        force_discard_recovery: bool,
    ) -> Result<Option<OpenDraftResult>, String> {
        let archive_path = format::resolve_draft_archive(Path::new(path));
        if !archive_path.is_file() {
            return Err("That file isn't a swarmDraft draft.".into());
        }
        let unpacked = tempfile::tempdir().map_err(|e| e.to_string())?;
        let manifest =
            format::unpack_draft(&archive_path, unpacked.path()).map_err(|e| e.to_string())?;
        let id = manuscript_id_for_open(store, path, &manifest.book_id)?;
        let preview_work = self.work_dir(&id);
        let against_file = compare_worktree_to_archive(&preview_work, &archive_path)?;
        if !force_discard_recovery && against_file == WorktreeVsFile::Newer {
            return Ok(Some(OpenDraftResult {
                manuscript_id: id.clone(),
                recovery: Some(DraftRecoveryOffer {
                    manuscript_id: id,
                    draft_path: path.to_string(),
                }),
            }));
        }
        if store.get_manuscript(&id).is_err() {
            store
                .create_manuscript_with_id(&id, &manifest.title)
                .map_err(|e| e.to_string())?;
        }
        store
            .set_draft_file_path(&id, path)
            .map_err(|e| e.to_string())?;
        let work = self.work_dir(&id);
        if work == preview_work && against_file == WorktreeVsFile::Keep {
            // The working repo already has everything in the file plus local-only
            // commits (an unsaved `bot/*` branch). Rebuilding from the file would drop
            // those suggestions, so open from the working repo instead.
            let repo = DraftRepo::open_working(&work).map_err(|e| e.to_string())?;
            repo.checkout_main().map_err(|e| e.to_string())?;
            repo.checkout_head().map_err(|e| e.to_string())?;
        } else {
            if work.exists() {
                std::fs::remove_dir_all(&work).map_err(|e| e.to_string())?;
            }
            std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
            let bare = unpacked.path().join(REPO_DIR);
            copy_bare_to_working(&bare, &work).map_err(|e| e.to_string())?;
            DraftRepo::open_working(&work)
                .map_err(|e| e.to_string())?
                .checkout_head()
                .map_err(|e| e.to_string())?;
        }
        self.hydrate_from_worktree(store, &id, &work)?;
        self.reconciled
            .lock()
            .expect("draft reconciled")
            .insert(id.clone());
        self.working
            .lock()
            .expect("draft working")
            .insert(id.clone(), work);
        if let Err(e) = self.begin_editing_session_inner(store, &id) {
            eprintln!("draft session start failed: {e}");
        }
        if let Err(e) = self.merge_settled_bot_branches(store, &id) {
            eprintln!("settled bot branch not merged on open: {e}");
        }
        Ok(Some(OpenDraftResult {
            manuscript_id: id,
            recovery: None,
        }))
    }

    pub fn history(
        &self,
        store: &Store,
        manuscript_id: &str,
        limit: usize,
        skip: usize,
    ) -> Result<Vec<CommitEntry>, String> {
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            DraftRepo::open_working(&dir)
                .map_err(|e| e.to_string())?
                .list_main_commits(limit, skip)
                .map_err(|e| e.to_string())
        })
    }

    pub fn restore(
        &self,
        store: &Store,
        manuscript_id: &str,
        oid: &str,
        committer_name: &str,
    ) -> Result<String, String> {
        Ok(self
            .restore_version(store, manuscript_id, oid, committer_name, None)?
            .oid)
    }

    /// Restore a past version after keeping a milestone on the current tip. Open review items
    /// stay on that tagged tip; the restored book is re-hydrated and orphaned open rows are cleared.
    pub fn restore_version(
        &self,
        store: &Store,
        manuscript_id: &str,
        oid: &str,
        committer_name: &str,
        pending_count: Option<u32>,
    ) -> Result<DraftRestoreVersionResult, String> {
        self.with_op_after_queued_commits(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            let head = repo
                .head_oid()
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            let milestone_name = history_feed::before_restoring_milestone_name();
            let milestone_oid = repo
                .create_milestone_tag(&milestone_name, &head, &milestone_name, committer_name)
                .map_err(|e| e.to_string())?;
            let time = repo.commit_time_unix(oid).unwrap_or(0);
            let session = self.session_for_commit(store, manuscript_id)?;
            let msg = message_with_session(
                &format!("Restored version from {}", format_when_human(time)),
                session.as_ref().map(|s| s.id.as_str()),
            );
            let advance = session.as_ref().map(|s| format!("session/{}", s.id));
            let new_oid = repo
                .restore_as_new_commit(
                    oid,
                    committer_name,
                    "author@swarmdraft.local",
                    &msg,
                    advance.as_deref(),
                )
                .map_err(|e| e.to_string())?;
            self.hydrate_from_worktree(store, manuscript_id, &dir)?;
            sync::cleanup_orphaned_open_suggestions(store, manuscript_id, &dir)
                .map_err(|e| e.to_string())?;
            if let Some(record) = self.active_record(manuscript_id) {
                if let Err(e) = sessions::write_session_file(&dir, &record) {
                    eprintln!("draft session file not rewritten after restore: {e}");
                }
            }
            self.pack_if_linked_inner(store, manuscript_id)?;
            Ok(DraftRestoreVersionResult {
                oid: new_oid,
                milestone_name: Some(milestone_name),
                milestone_oid,
                pending_count,
            })
        })
    }

    pub fn history_feed(
        &self,
        store: &Store,
        manuscript_id: &str,
        limit: usize,
    ) -> Result<HistoryFeedResponse, String> {
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            let save_state = if self.draft_file_behind(manuscript_id) {
                "unsaved"
            } else {
                "saved"
            };
            history_feed::list_feed(store, manuscript_id, &repo, save_state, limit)
                .map_err(|e| e.to_string())
        })
    }

    pub fn history_compare(
        &self,
        store: &Store,
        manuscript_id: &str,
        oid: &str,
        include_segments: bool,
    ) -> Result<HistoryCompareResponse, String> {
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            history_feed::compare_versions(store, manuscript_id, &repo, oid, None, include_segments)
                .map_err(|e| e.to_string())
        })
    }

    pub fn history_restore_preview(
        &self,
        store: &Store,
        manuscript_id: &str,
        oid: &str,
    ) -> Result<HistoryRestorePreviewResponse, String> {
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            history_feed::restore_preview(store, manuscript_id, &repo, oid)
                .map_err(|e| e.to_string())
        })
    }

    pub fn milestone_create(
        &self,
        store: &Store,
        manuscript_id: &str,
        name: &str,
        message: Option<&str>,
        tagger_name: &str,
    ) -> Result<String, String> {
        self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            let head = repo
                .head_oid()
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            let body = message.filter(|s| !s.trim().is_empty()).unwrap_or(name);
            repo.create_milestone_tag(name, &head, body, tagger_name)
                .map_err(|e| e.to_string())
        })
    }

    pub fn milestone_remove(&self, manuscript_id: &str, name: &str) -> Result<(), String> {
        self.with_op(|| {
            let dir = self
                .working
                .lock()
                .expect("working")
                .get(manuscript_id)
                .cloned()
                .ok_or_else(|| "manuscript is not open".to_string())?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            repo.delete_milestone_tag(name).map_err(|e| e.to_string())
        })
    }

    pub fn milestone_list(&self, manuscript_id: &str) -> Result<Vec<MilestoneTag>, String> {
        self.with_op(|| {
            let dir = self
                .working
                .lock()
                .expect("working")
                .get(manuscript_id)
                .cloned()
                .ok_or_else(|| "manuscript is not open".to_string())?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            repo.list_milestone_tags().map_err(|e| e.to_string())
        })
    }

    /// Start `session/<id>` at the current main tip. A second call while one is active reuses it.
    pub fn begin_editing_session(
        &self,
        store: &Store,
        manuscript_id: &str,
    ) -> Result<String, String> {
        self.with_op(|| self.begin_editing_session_inner(store, manuscript_id))
    }

    /// Set `endedAt` and keep the session ref. Further commits do not start another session
    /// until [`Self::begin_editing_session`].
    pub fn end_editing_session(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        self.with_op(|| self.end_editing_session_inner(store, manuscript_id))
    }

    /// Drop the in-memory session without a commit. Used when storage was replaced and
    /// writing the ended record would change the restored book.
    pub fn abandon_editing_session(&self, manuscript_id: &str) -> Result<(), String> {
        self.with_op(|| {
            self.human_sessions
                .lock()
                .expect("sessions")
                .remove(manuscript_id);
            self.autostart
                .lock()
                .expect("autostart")
                .insert(manuscript_id.to_string(), false);
            Ok(())
        })
    }

    pub fn resolve_change(
        &self,
        store: &Store,
        manuscript_id: &str,
        change_id: &str,
    ) -> Result<DraftChangeResolve, String> {
        let change_id = change_id.trim();
        if change_id.is_empty() {
            return Ok(DraftChangeResolve::NotFound {
                change_id: change_id.to_string(),
            });
        }
        let change_id = change_id.to_string();
        // Cache check stays under the op lock. The history walk does not: a miss
        // can scan every commit, and Save must not wait on that.
        let prep = self.with_op(|| {
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            let key = changes::tip_cache_key(&repo).map_err(|e| e.to_string())?;
            if key.is_empty() {
                return Ok(ResolvePrep::Cached(DraftChangeResolve::NotFound {
                    change_id: change_id.clone(),
                }));
            }
            let cache = self.resolve_cache.lock().expect("resolve cache");
            if let Some((cached_key, found)) = cache.get(manuscript_id) {
                if cached_key == &key {
                    let hit = found.get(&change_id).cloned().unwrap_or_else(|| {
                        DraftChangeResolve::NotFound {
                            change_id: change_id.clone(),
                        }
                    });
                    return Ok(ResolvePrep::Cached(hit));
                }
            }
            Ok(ResolvePrep::Walk { dir, key })
        })?;
        match prep {
            ResolvePrep::Cached(hit) => Ok(hit),
            ResolvePrep::Walk { dir, key } => {
                let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
                let found = changes::resolve_all(&repo).map_err(|e| e.to_string())?;
                let result = found.get(&change_id).cloned().unwrap_or_else(|| {
                    DraftChangeResolve::NotFound {
                        change_id: change_id.clone(),
                    }
                });
                self.resolve_cache
                    .lock()
                    .expect("resolve cache")
                    .insert(manuscript_id.to_string(), (key, found));
                Ok(result)
            }
        }
    }
}

enum ResolvePrep {
    Cached(DraftChangeResolve),
    Walk { dir: PathBuf, key: String },
}

fn copy_bare_to_working(bare: &Path, work: &Path) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(work)?;
    copy_dir(bare, &work.join(".git"))?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn decision_message(
    base: &str,
    decision: &str,
    decided_by: &str,
    change_id: Option<&str>,
    change_kind: Option<&str>,
    change_section_id: Option<&str>,
    session_id: Option<&str>,
) -> String {
    let msg = match (change_id, change_kind, change_section_id) {
        (Some(id), kind, Some(section)) if !id.is_empty() && !section.is_empty() => {
            let mut trailers = vec![("Change-Id", id), ("Decision", decision)];
            if let Some(kind) = kind.filter(|kind| !kind.is_empty()) {
                trailers.push(("Kind", kind));
            }
            trailers.push(("Section", section));
            if !decided_by.is_empty() {
                trailers.push(("Decided-By", decided_by));
            }
            append_trailers(base, &trailers)
        }
        _ => base.to_string(),
    };
    message_with_session(&msg, session_id)
}

fn decision_timestamp(
    store: &Store,
    manuscript_id: &str,
    change_id: &str,
) -> Result<String, String> {
    let decisions = store
        .review_decisions_for_manuscript(manuscript_id)
        .map_err(|e| e.to_string())?;
    if let Some(record) = decisions.values().flatten().find(|row| row.id == change_id) {
        return Ok(record.decided_at.clone());
    }
    store.now().map_err(|e| e.to_string())
}

fn introduced_all_rejected(
    store: &Store,
    manuscript_id: &str,
    ids: &[String],
) -> Result<bool, String> {
    if ids.is_empty() {
        return Ok(false);
    }
    let decisions = store
        .review_decisions_for_manuscript(manuscript_id)
        .map_err(|e| e.to_string())?;
    Ok(ids.iter().all(|id| {
        decisions
            .values()
            .flatten()
            .any(|row| row.id == *id && row.status == "rejected")
    }))
}

fn decided_ids(store: &Store, manuscript_id: &str) -> std::collections::HashSet<String> {
    let Ok(decisions) = store.review_decisions_for_manuscript(manuscript_id) else {
        return std::collections::HashSet::new();
    };
    decisions
        .values()
        .flatten()
        .filter(|row| row.status == "rejected")
        .map(|row| row.id.clone())
        .collect()
}

fn absorb_write_links(links: &mut BotCommentLinks, write: &PendingBotWrite) {
    for id in &write.change_ids {
        if !links.change_ids.iter().any(|existing| existing == id) {
            links.change_ids.push(id.clone());
        }
    }
    let Some(comment) = &write.comment else {
        return;
    };
    if write.change_ids.is_empty() {
        if !links.unlinked.iter().any(|id| id == &comment.id) {
            links.unlinked.push(comment.id.clone());
        }
        return;
    }
    for id in &write.change_ids {
        let entry = links.by_change.entry(id.clone()).or_default();
        if !entry.iter().any(|existing| existing == &comment.id) {
            entry.push(comment.id.clone());
        }
    }
}

fn pending_bot_identity(write: &PendingBotWrite) -> (String, String) {
    let id = write
        .bot_agent_id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "bot".into());
    let name = write
        .bot_name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.clone());
    (id, name)
}

/// True when one of this bot's `bot/*` branches already has a commit deciding `change_id`
/// the same way.
fn decision_already_on_bot_branch(
    repo: &DraftRepo,
    bot_key: &str,
    change_id: &str,
    decision: &str,
) -> Result<bool, String> {
    let prefix = format!("bot/{}/", bot_slug(bot_key));
    for tip in repo.search_ref_tips().map_err(|e| e.to_string())? {
        if !tip.name.starts_with(&prefix) {
            continue;
        }
        for commit in repo
            .walk_first_parent(&tip.oid)
            .map_err(|e| e.to_string())?
        {
            let trailers = message_trailers(&commit.message);
            if trailer_value(&trailers, "Change-Id").as_deref() == Some(change_id)
                && trailer_value(&trailers, "Decision").as_deref() == Some(decision)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Agent id and display name of the bot that made `change_id`, from the suggestion index.
fn suggestion_owner(store: &Store, change_id: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(id) = change_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return (None, None);
    };
    let Ok(Some(row)) = store.get_suggestion(id) else {
        return (None, None);
    };
    if row.author.kind != "agent" || row.author.id.is_empty() {
        return (None, None);
    }
    let name = Some(row.author.name.trim().to_string()).filter(|n| !n.is_empty());
    (Some(row.author.id), name)
}

fn bot_identity(
    comment: &Option<crate::manuscripts::Comment>,
    store: &Store,
    retention: &BotRetention,
) -> (Option<String>, Option<String>) {
    if let Some(comment) = comment {
        if comment.author.kind == "agent" && !comment.author.id.is_empty() {
            let name = if comment.author.name.is_empty() {
                comment.author.id.clone()
            } else {
                comment.author.name.clone()
            };
            return (Some(comment.author.id.clone()), Some(name));
        }
    }
    if let (Some(doc_id), Some(update)) = (&retention.doc_id, &retention.doc_update) {
        if let Some(id) = agent_id_in_doc(store, doc_id, update) {
            return (Some(id.clone()), Some(id));
        }
    }
    (None, None)
}

fn agent_id_in_doc(store: &Store, doc_id: &str, update: &[u8]) -> Option<String> {
    if doc_already_has_update(store, doc_id, update) {
        let doc = store.load_doc(doc_id).ok()?;
        return first_agent_author(&doc);
    }
    let doc = store.load_doc(doc_id).ok()?;
    use yrs::updates::decoder::Decode;
    use yrs::{Transact, Update};
    let decoded = Update::decode_v1(update).ok()?;
    doc.transact_mut().apply_update(decoded).ok()?;
    first_agent_author(&doc)
}

fn first_agent_author(doc: &yrs::Doc) -> Option<String> {
    for block in crate::content::decode(doc) {
        if let Some(id) = agent_author_in_node(&block.node) {
            return Some(id);
        }
    }
    None
}

fn agent_author_in_node(node: &serde_json::Value) -> Option<String> {
    if node["type"] == "text" {
        if let Some(marks) = node["marks"].as_array() {
            for mark in marks {
                let author = mark["attrs"]["author"].as_str().unwrap_or("");
                if let Some(id) = author.strip_prefix("agent:") {
                    if !id.is_empty() {
                        return Some(id.to_string());
                    }
                }
            }
        }
    }
    for child in node["content"].as_array().into_iter().flatten() {
        if let Some(id) = agent_author_in_node(child) {
            return Some(id);
        }
    }
    None
}

fn doc_already_has_update(store: &Store, doc_id: &str, update: &[u8]) -> bool {
    if update.len() <= 2 {
        return true;
    }
    use yrs::updates::decoder::Decode;
    use yrs::{ReadTxn, StateVector, Transact, Update};
    let Ok(decoded) = Update::decode_v1(update) else {
        return true;
    };
    let Ok(doc) = store.load_doc(doc_id) else {
        return true;
    };
    let before = doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    if doc.transact_mut().apply_update(decoded).is_err() {
        return true;
    }
    let after = doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    before == after
}

fn doc_snapshots_for_reapply(
    store: &Store,
    pending: &[PendingBotWrite],
) -> Result<Vec<(String, Vec<u8>)>, String> {
    use yrs::{ReadTxn, StateVector, Transact};
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for write in pending {
        let Some(doc_id) = &write.doc_id else {
            continue;
        };
        if !seen.insert(doc_id.clone()) {
            continue;
        }
        let missing = pending.iter().any(|other| {
            other.doc_id.as_deref() == Some(doc_id.as_str())
                && other
                    .doc_update
                    .as_ref()
                    .is_some_and(|update| !doc_already_has_update(store, doc_id, update))
        });
        if !missing {
            continue;
        }
        let doc = store.load_doc(doc_id).map_err(|e| e.to_string())?;
        let bytes = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        out.push((doc_id.clone(), bytes));
    }
    Ok(out)
}

fn unmerged_bot_omit(repo: &DraftRepo) -> Result<sync::SyncOmit, String> {
    let mut omit = sync::SyncOmit::default();
    let Some(main) = repo.head_oid().map_err(|e| e.to_string())? else {
        return Ok(omit);
    };
    // A later commit on another open branch snapshots the whole cache, so it
    // copies a comment and a decision that already merged. Those stay on main.
    // This pass only withholds a row the open branch introduced that main lacks.
    let main_decided: std::collections::HashSet<String> = changes::changes_in_commit(repo, &main)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|entry| entry.status == "accepted" || entry.status == "rejected")
        .map(|entry| entry.id)
        .collect();
    // A decision on a bot branch that already merged also counts as on main. An older
    // build merged a branch whose decisions a later checkpoint then left out of
    // main's index, and withholding those ids as open would drop accepted text.
    let mut main_decided = main_decided;
    for tip in repo.search_ref_tips().map_err(|e| e.to_string())? {
        if !tip.name.starts_with("bot/")
            || repo
                .merge_base(&tip.oid, &main)
                .map_err(|e| e.to_string())?
                != Some(tip.oid.clone())
        {
            continue;
        }
        for entry in changes::changes_in_commit(repo, &tip.oid).map_err(|e| e.to_string())? {
            if entry.status == "accepted" || entry.status == "rejected" {
                main_decided.insert(entry.id);
            }
        }
    }
    let main_comments: std::collections::HashSet<String> =
        sync::comment_rows_in_commit(repo, &main)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| row.comment.id)
            .collect();
    for tip in repo.search_ref_tips().map_err(|e| e.to_string())? {
        if !tip.name.starts_with("bot/") {
            continue;
        }
        let Some(base) = repo
            .merge_base(&tip.oid, &main)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        if base == tip.oid {
            continue;
        }
        let base_ids = changes::change_ids_in_commit(repo, &base).map_err(|e| e.to_string())?;
        let base_comments: std::collections::HashSet<String> =
            sync::comment_rows_in_commit(repo, &base)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| row.comment.id)
                .collect();
        for entry in changes::changes_in_commit(repo, &tip.oid).map_err(|e| e.to_string())? {
            if entry.author_kind != "agent" || base_ids.contains(&entry.id) {
                continue;
            }
            if main_decided.contains(&entry.id) {
                continue;
            }
            // One open branch can say open where another already decided it.
            let state = omit.change_status.entry(entry.id.clone()).or_default();
            if state.is_empty() || state == "open" {
                *state = entry.status.clone();
            }
            omit.change_ids.insert(entry.id);
        }
        for row in sync::comment_rows_in_commit(repo, &tip.oid).map_err(|e| e.to_string())? {
            if row.comment.author.kind != "agent" || base_comments.contains(&row.comment.id) {
                continue;
            }
            if main_comments.contains(&row.comment.id) {
                continue;
            }
            omit.comment_ids.insert(row.comment.id);
        }
    }
    Ok(omit)
}

#[allow(clippy::too_many_arguments)]
fn upsert_change_decision(
    existing: Option<&[u8]>,
    id: &str,
    kind: &str,
    section_id: &str,
    status: &str,
    decided_by: &str,
    decided_at: &str,
    bot_name: &str,
    bot_agent_id: &str,
) -> Result<Vec<u8>, String> {
    let mut entries = existing
        .and_then(|bytes| changes::parse_change_index(bytes).ok())
        .unwrap_or_default();
    let decided_by = if decided_by.is_empty() {
        "author"
    } else {
        decided_by
    };
    if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) {
        entry.status = status.to_string();
        entry.decided_by = Some(decided_by.to_string());
        entry.decided_at = Some(decided_at.to_string());
        if entry.section_id.is_empty() {
            entry.section_id = section_id.to_string();
        }
        if !kind.is_empty() {
            entry.kind = changes::map_kind(kind).to_string();
        }
    } else {
        entries.push(changes::ChangeEntry {
            id: id.to_string(),
            kind: changes::map_kind(kind).to_string(),
            section_id: section_id.to_string(),
            author_kind: "agent".into(),
            author_id: bot_agent_id.to_string(),
            author_name: bot_name.to_string(),
            status: status.to_string(),
            quote: String::new(),
            decided_by: Some(decided_by.to_string()),
            decided_at: Some(decided_at.to_string()),
        });
    }
    changes::index_bytes(&entries).map_err(|e| e.to_string())
}

fn refreshed_bot_comment_files(
    repo: &DraftRepo,
    tip: &str,
    store: &Store,
    manuscript_id: &str,
    bot_agent_id: &str,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let live = store
        .comments_for_manuscript(manuscript_id)
        .map_err(|e| e.to_string())?;
    let live_by_id: HashMap<String, crate::manuscripts::Comment> = live
        .iter()
        .cloned()
        .map(|comment| (comment.id.clone(), comment))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::new();
    let all_rows = sync::comment_rows_in_commit(repo, tip).map_err(|e| e.to_string())?;
    let paths = repo
        .list_tree_files(tip, "comments/")
        .map_err(|e| e.to_string())?;
    for path in paths {
        if !path.ends_with(".json") {
            continue;
        }
        let mut rows: Vec<_> = all_rows
            .iter()
            .filter(|row| row_belongs_to_path(row, &path))
            .cloned()
            .collect();
        if rows.is_empty() {
            continue;
        }
        let mut changed = false;
        for row in &mut rows {
            seen.insert(row.comment.id.clone());
            let Some(current) = live_by_id.get(&row.comment.id) else {
                continue;
            };
            if !comment_authored_by_bot(current, Some(bot_agent_id)) {
                continue;
            }
            if current.resolved_at != row.comment.resolved_at {
                row.comment = current.clone();
                changed = true;
            }
        }
        if changed {
            let thread_id = rows
                .first()
                .and_then(|row| row.comment.thread_id.clone())
                .unwrap_or_else(|| {
                    path.trim_start_matches("comments/")
                        .trim_end_matches(".json")
                        .to_string()
                });
            let bytes =
                sync::encode_comment_thread(&thread_id, &rows).map_err(|e| e.to_string())?;
            files.push((path, bytes));
        }
    }
    for comment in live {
        if seen.contains(&comment.id) || comment.resolved_at.is_none() {
            continue;
        }
        if !comment_authored_by_bot(&comment, Some(bot_agent_id)) {
            continue;
        }
        let thread = comment
            .thread_id
            .clone()
            .filter(|id| sessions::safe_file_id(id))
            .unwrap_or_else(|| comment.id.clone());
        if !sessions::safe_file_id(&thread) {
            continue;
        }
        let path = format!("comments/{thread}.json");
        let bytes = sync::encode_comment_thread(
            &thread,
            &[sync::GitComment {
                comment,
                deleted_at: None,
            }],
        )
        .map_err(|e| e.to_string())?;
        files.push((path, bytes));
    }
    Ok(files)
}

fn row_belongs_to_path(row: &sync::GitComment, path: &str) -> bool {
    let file_id = path
        .trim_start_matches("comments/")
        .trim_end_matches(".json");
    let thread = row
        .comment
        .thread_id
        .as_deref()
        .filter(|id| sessions::safe_file_id(id))
        .unwrap_or(row.comment.id.as_str());
    thread == file_id || row.comment.id == file_id
}

fn merge_overlay(repo: &DraftRepo, branch: &str) -> Result<Vec<(String, Vec<u8>)>, DraftRepoError> {
    let main_oid = repo
        .head_oid()?
        .ok_or_else(|| DraftRepoError::Invalid("main has no commits".into()))?;
    let bot_oid = repo
        .branch_target(branch)?
        .ok_or_else(|| DraftRepoError::Invalid(format!("bot branch {branch} is missing")))?;
    let base = repo.merge_base(&bot_oid, &main_oid)?.ok_or_else(|| {
        DraftRepoError::Invalid("bot branch has no common ancestor with main".into())
    })?;
    let base_ids = changes::change_ids_in_commit(repo, &base)?;
    let main_changes = repo.file_bytes(&main_oid, "review/changes.json")?;
    let bot_changes = repo.file_bytes(&bot_oid, "review/changes.json")?;
    let mut files = Vec::new();
    files.push((
        "review/changes.json".into(),
        merge_change_bytes(main_changes.as_deref(), bot_changes.as_deref(), &base_ids)?,
    ));
    let base_comments: std::collections::HashSet<String> =
        sync::comment_rows_in_commit(repo, &base)?
            .into_iter()
            .map(|row| row.comment.id)
            .collect();
    let main_rows = sync::comment_rows_in_commit(repo, &main_oid)?;
    let bot_rows = sync::comment_rows_in_commit(repo, &bot_oid)?;
    for path in repo.list_tree_files(&bot_oid, "comments/")? {
        if !path.ends_with(".json") {
            continue;
        }
        let in_bot: Vec<_> = bot_rows
            .iter()
            .filter(|row| row_belongs_to_path(row, &path))
            .cloned()
            .collect();
        let introduces_bot = in_bot.iter().any(|row| {
            row.comment.author.kind == "agent" && !base_comments.contains(&row.comment.id)
        });
        if !introduces_bot {
            continue;
        }
        let in_main: Vec<_> = main_rows
            .iter()
            .filter(|row| row_belongs_to_path(row, &path))
            .cloned()
            .collect();
        // A reply uses this same path. Main's checkpoint leaves the bot note out,
        // so copying the bot file would drop the reply and any tombstone.
        let bytes = merge_comment_thread(&path, &in_main, &in_bot)?;
        files.push((path, bytes));
    }
    Ok(files)
}

/// Human rows and tombstones already on main stay. Bot-authored rows are added.
/// A live row on main wins over a bot tombstone. A bot note that is also on main
/// keeps the bot copy, which carries the decision's `resolvedAt`.
fn merge_comment_thread(
    path: &str,
    main_rows: &[sync::GitComment],
    bot_rows: &[sync::GitComment],
) -> Result<Vec<u8>, DraftRepoError> {
    let mut by_id: std::collections::BTreeMap<String, sync::GitComment> =
        std::collections::BTreeMap::new();
    for row in main_rows {
        by_id.insert(row.comment.id.clone(), row.clone());
    }
    for row in bot_rows {
        if row.comment.author.kind != "agent" {
            continue;
        }
        if let Some(existing) = by_id.get(&row.comment.id) {
            if existing.deleted_at.is_some() || existing.comment.author.kind != "agent" {
                continue;
            }
            if row.deleted_at.is_some() {
                continue;
            }
        }
        by_id.insert(row.comment.id.clone(), row.clone());
    }
    let thread_id = path
        .trim_start_matches("comments/")
        .trim_end_matches(".json");
    let rows: Vec<_> = by_id.into_values().collect();
    sync::encode_comment_thread(thread_id, &rows)
}

fn merge_change_bytes(
    main: Option<&[u8]>,
    bot: Option<&[u8]>,
    base_ids: &std::collections::HashSet<String>,
) -> Result<Vec<u8>, DraftRepoError> {
    let mut entries = main
        .and_then(|bytes| changes::parse_change_index(bytes).ok())
        .unwrap_or_default();
    let bot_entries = bot
        .and_then(|bytes| changes::parse_change_index(bytes).ok())
        .unwrap_or_default();
    for entry in bot_entries {
        if entry.status != "accepted" && entry.status != "rejected" {
            continue;
        }
        if base_ids.contains(&entry.id) {
            continue;
        }
        if let Some(existing) = entries.iter_mut().find(|row| row.id == entry.id) {
            *existing = entry;
        } else {
            entries.push(entry);
        }
    }
    changes::index_bytes(&entries)
}

fn author_name(store: &Store) -> String {
    store
        .user_display_name()
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Author".to_string())
}

/// Branch that introduced `change_id`, when it is still in the repo.
fn branch_for_change_id(
    repo: &DraftRepo,
    bot_key: &str,
    change_id: &str,
) -> Result<Option<String>, String> {
    let resolved = changes::resolve_all(repo).map_err(|e| e.to_string())?;
    let Some(changes::DraftChangeResolve::Found { introduced_ref, .. }) = resolved.get(change_id)
    else {
        return Ok(None);
    };
    let prefix = format!("bot/{}/", bot_slug(bot_key));
    if introduced_ref.starts_with(&prefix) && repo.has_branch(introduced_ref) {
        Ok(Some(introduced_ref.clone()))
    } else {
        Ok(None)
    }
}

fn bot_slug(bot_id: &str) -> String {
    let slug: String = bot_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if slug.is_empty() {
        "bot".into()
    } else {
        slug
    }
}

fn bot_branch_name(bot_id: &str, session_id: &str) -> String {
    format!("bot/{}/{}", bot_slug(bot_id), session_id)
}

fn bot_committer_email(bot_id: &str) -> String {
    format!("bot-{}@swarmdraft.local", bot_slug(bot_id))
}

/// Where a bot branch stands: its own suggestions and whether all of them are decided.
struct BranchSettlement {
    settled: bool,
    decided: usize,
}

/// `None` when the branch or main is missing, or they share no history.
fn branch_settlement(
    repo: &DraftRepo,
    branch: &str,
    bot_agent_id: Option<&str>,
) -> Result<Option<BranchSettlement>, DraftRepoError> {
    let Some(bot_oid) = repo.branch_target(branch)? else {
        return Ok(None);
    };
    let Some(main_oid) = repo.head_oid()? else {
        return Ok(None);
    };
    let Some(base) = repo.merge_base(&bot_oid, &main_oid)? else {
        return Ok(None);
    };
    let base_ids = changes::change_ids_in_commit(repo, &base)?;
    let foreign = ids_first_on_other_branches(repo, branch, &bot_oid, &base, &main_oid)?;
    let marked = suggestion_marks_in_commit(repo, &bot_oid)?;
    // A decision can sit on another branch of the same bot, or on a legacy branch
    // that already merged. It still decides the suggestion here.
    let elsewhere = sync::git_decisions(repo)?;
    let mut settled = true;
    let mut decided = 0;
    for entry in changes::changes_in_commit(repo, &bot_oid)? {
        if base_ids.contains(&entry.id)
            || foreign.contains(&entry.id)
            || !change_authored_by_bot(&entry, bot_agent_id)
        {
            continue;
        }
        if entry.status == "accepted"
            || entry.status == "rejected"
            || elsewhere.contains_key(&entry.id)
        {
            decided += 1;
        } else if marked.contains(&entry.id) {
            settled = false;
        }
    }
    Ok(Some(BranchSettlement { settled, decided }))
}

/// Earliest commit time of each change id on `tip`'s first-parent line, above `stop`.
fn first_seen_on_line(
    repo: &DraftRepo,
    tip: &str,
    stop: &str,
) -> Result<HashMap<String, i64>, DraftRepoError> {
    let mut seen: HashMap<String, i64> = HashMap::new();
    // `walk_first_parent` lists the oldest commit first.
    for commit in repo.walk_first_parent(tip)?.into_iter().rev() {
        if commit.oid == stop {
            break;
        }
        for id in changes::change_ids_in_commit(repo, &commit.oid)? {
            let at = seen.entry(id).or_insert(commit.time_unix);
            *at = (*at).min(commit.time_unix);
        }
    }
    Ok(seen)
}

/// Ids on `branch` that another unmerged bot branch had strictly earlier. Every bot
/// commit snapshots the whole cache, so an open suggestion from an older branch or
/// session rides along on a newer branch without belonging to it.
fn ids_first_on_other_branches(
    repo: &DraftRepo,
    branch: &str,
    bot_oid: &str,
    base: &str,
    main_oid: &str,
) -> Result<HashSet<String>, DraftRepoError> {
    let mut other: HashMap<String, i64> = HashMap::new();
    for tip in repo.search_ref_tips()? {
        if tip.name == branch || !tip.name.starts_with("bot/") {
            continue;
        }
        let Some(tip_base) = repo.merge_base(&tip.oid, main_oid)? else {
            continue;
        };
        if tip_base == tip.oid {
            continue;
        }
        for (id, at) in first_seen_on_line(repo, &tip.oid, &tip_base)? {
            let earliest = other.entry(id).or_insert(at);
            *earliest = (*earliest).min(at);
        }
    }
    if other.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(first_seen_on_line(repo, bot_oid, base)?
        .into_iter()
        .filter(|(id, at)| other.get(id).is_some_and(|theirs| theirs < at))
        .map(|(id, _)| id)
        .collect())
}

/// Suggestion ids with a mark in any chapter of one commit.
fn suggestion_marks_in_commit(
    repo: &DraftRepo,
    oid: &str,
) -> Result<HashSet<String>, DraftRepoError> {
    let mut ids = HashSet::new();
    for path in repo.list_tree_files(oid, "yjs/")? {
        if !path.ends_with(".bin") {
            continue;
        }
        let Some(bytes) = repo.file_bytes(oid, &path)? else {
            continue;
        };
        if let Some(doc) = sync::doc_from_update(&bytes) {
            ids.extend(changes::suggestion_ids(&doc));
        }
    }
    Ok(ids)
}

fn change_authored_by_bot(entry: &changes::ChangeEntry, bot_agent_id: Option<&str>) -> bool {
    if entry.author_kind != "agent" {
        return false;
    }
    match bot_agent_id {
        Some(id) if !id.is_empty() => entry.author_id == id,
        _ => true,
    }
}

fn agent_authors_on_tip(repo: &DraftRepo, oid: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for row in sync::comment_rows_in_commit(repo, oid).map_err(|e| e.to_string())? {
        if row.deleted_at.is_some() || row.comment.author.kind != "agent" {
            continue;
        }
        let id = row.comment.author.id.clone();
        if id.is_empty() || out.iter().any(|(existing, _)| existing == &id) {
            continue;
        }
        out.push((id, row.comment.author.name.clone()));
    }
    Ok(out)
}

fn comment_authored_by_bot(
    comment: &crate::manuscripts::Comment,
    bot_agent_id: Option<&str>,
) -> bool {
    if comment.author.kind != "agent" {
        return false;
    }
    match bot_agent_id {
        Some(id) if !id.is_empty() => comment.author.id == id,
        _ => true,
    }
}

/// Suggestion ids that `update` adds to `doc_id`. Read while the mark is still in the
/// chapter. Empty when the update adds none, or when the chapter cannot be loaded.
fn suggestion_ids_added_by_update(store: &Store, doc_id: &str, update: &[u8]) -> Vec<String> {
    let full = match store.load_doc(doc_id) {
        Ok(doc) => doc,
        Err(e) => {
            eprintln!("draft bot change id was not recorded; the chapter did not load: {e}");
            return Vec::new();
        }
    };
    let loaded = match store.load_doc_except(doc_id, &[update.to_vec()]) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("draft bot change id was not recorded; the chapter did not load: {e}");
            return Vec::new();
        }
    };
    let mut ids: Vec<String> = changes::suggestion_ids(&full)
        .difference(&changes::suggestion_ids(&loaded.without_skipped))
        .cloned()
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

fn new_bot_session_id() -> String {
    format!("s{}", crate::manuscripts::new_id())
}

fn message_with_session(message: &str, session_id: Option<&str>) -> String {
    let Some(id) = session_id else {
        return message.to_string();
    };
    if message_trailers(message)
        .iter()
        .any(|(key, _)| key == "Session")
    {
        return message.to_string();
    }
    append_trailers(message, &[("Session", id)])
}

impl DraftService {
    #[allow(clippy::too_many_arguments)]
    fn persist_review_decision(
        &self,
        store: &Store,
        manuscript_id: &str,
        decision: &str,
        decided_by: &str,
        change_id: Option<&str>,
        change_kind: Option<&str>,
        change_section_id: Option<&str>,
    ) -> Result<(), String> {
        let (Some(id), Some(kind), Some(section)) = (change_id, change_kind, change_section_id)
        else {
            return Ok(());
        };
        if id.is_empty() || kind.is_empty() || section.is_empty() {
            return Ok(());
        }
        let decided_by = if decided_by.is_empty() {
            "author"
        } else {
            decided_by
        };
        let decided_at = store.now().map_err(|e| e.to_string())?;
        match store.ensure_review_decision(
            manuscript_id,
            section,
            &ReviewDecisionRecord {
                kind: super::changes::map_kind(kind).into(),
                id: id.to_string(),
                status: decision.to_string(),
                decided_at,
                decided_by: decided_by.to_string(),
            },
        ) {
            Ok(()) => Ok(()),
            // A trailer-only decision (no real section row) still commits. The message keeps the kind.
            Err(crate::storage::StorageError::NotFound(_)) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Comment ids this reject should resolve. A comment saved with the suggestion
    /// is linked by that change id. A comment saved on its own write is included
    /// once every suggestion id known for this bot is rejected, including this one.
    fn comment_ids_for_reject(
        &self,
        store: &Store,
        manuscript_id: &str,
        bot_agent_id: &str,
        change_id: &str,
    ) -> Vec<String> {
        let pending = self.pending_bot_writes(manuscript_id, None);
        let mut links = self
            .bot_sessions
            .lock()
            .expect("bot sessions")
            .get(&(manuscript_id.to_string(), bot_agent_id.to_string()))
            .map(|session| session.links.clone())
            .unwrap_or_default();
        for write in &pending {
            absorb_write_links(&mut links, write);
        }
        let mut ids = links.change_ids.clone();
        if !change_id.is_empty() && !ids.iter().any(|id| id == change_id) {
            ids.push(change_id.to_string());
        }
        let decisions = decided_ids(store, manuscript_id);
        let all_rejected = !ids.is_empty()
            && ids
                .iter()
                .all(|id| id == change_id || decisions.contains(id));
        let mut comments = Vec::new();
        if !change_id.is_empty() {
            if let Some(linked) = links.by_change.get(change_id) {
                comments.extend(linked.iter().cloned());
            }
        }
        if all_rejected {
            comments.extend(links.unlinked.iter().cloned());
        }
        comments.sort();
        comments.dedup();
        comments
    }

    fn resolve_comments(
        &self,
        store: &Store,
        manuscript_id: &str,
        comment_ids: &[String],
    ) -> Result<(), String> {
        if comment_ids.is_empty() {
            return Ok(());
        }
        let now = store.now().map_err(|e| e.to_string())?;
        let mut guard = self.bot_writes.lock().expect("bot writes");
        for write in guard
            .pending
            .iter_mut()
            .filter(|write| write.manuscript_id == manuscript_id)
        {
            if let Some(comment) = write.comment.as_mut() {
                if comment_ids.iter().any(|id| id == &comment.id) && comment.resolved_at.is_none() {
                    comment.resolved_at = Some(now.clone());
                }
            }
        }
        drop(guard);
        for id in comment_ids {
            let Some(mut comment) = store.get_comment(id).map_err(|e| e.to_string())? else {
                continue;
            };
            if comment.resolved_at.is_some() {
                continue;
            }
            comment.resolved_at = Some(now.clone());
            store
                .upsert_comment(manuscript_id, &comment)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn absorb_bot_links(
        &self,
        manuscript_id: &str,
        bot_agent_id: &str,
        pending: &[PendingBotWrite],
    ) {
        if pending.is_empty() {
            return;
        }
        let mut sessions = self.bot_sessions.lock().expect("bot sessions");
        let Some(session) =
            sessions.get_mut(&(manuscript_id.to_string(), bot_agent_id.to_string()))
        else {
            return;
        };
        for write in pending {
            absorb_write_links(&mut session.links, write);
        }
    }

    /// True when every bot suggestion on `branch` is accepted or rejected.
    /// A branch with no bot suggestions is settled, so a decision still merges.
    /// A writer suggestion copied into the snapshot does not keep it open, nor does an
    /// open suggestion that another bot branch made first, nor a stale open row with no
    /// mark left in the branch's chapters.
    fn bot_branch_is_settled(
        &self,
        store: &Store,
        manuscript_id: &str,
        branch: &str,
        bot_agent_id: &str,
    ) -> Result<bool, String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        Ok(branch_settlement(&repo, branch, Some(bot_agent_id))
            .map_err(|e| e.to_string())?
            .is_some_and(|s| s.settled))
    }

    /// A settled bot branch left unmerged by an older build merges when the file opens.
    /// Only a branch with at least one decided suggestion of its own merges, so a bot
    /// that only left comments keeps its branch.
    fn merge_settled_bot_branches(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let Some(main_oid) = repo.head_oid().map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let mut ready = Vec::new();
        for tip in repo.search_ref_tips().map_err(|e| e.to_string())? {
            let mut parts = tip.name.splitn(3, '/');
            let (Some("bot"), Some(key), Some(_)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if repo
                .merge_base(&tip.oid, &main_oid)
                .map_err(|e| e.to_string())?
                == Some(tip.oid.clone())
            {
                continue;
            }
            let Some(state) =
                branch_settlement(&repo, &tip.name, Some(key)).map_err(|e| e.to_string())?
            else {
                continue;
            };
            if state.settled && state.decided > 0 {
                ready.push((tip.name.clone(), key.to_string()));
            }
        }
        for (branch, key) in ready {
            self.merge_settled_bot_branch(store, manuscript_id, &branch, &key)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_decision_on_bot_branch(
        &self,
        store: &Store,
        manuscript_id: &str,
        branch: &str,
        bot_agent_id: &str,
        message: &str,
        bot_name: &str,
        bot_email: &str,
        decision: &str,
        decided_by: &str,
        change_id: Option<&str>,
        change_kind: Option<&str>,
        change_section_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let Some(tip) = repo.branch_target(branch).map_err(|e| e.to_string())? else {
            return Err("bot branch is missing".into());
        };
        let mut owned: Vec<(String, Vec<u8>)> = Vec::new();
        if let (Some(id), Some(section)) = (
            change_id.filter(|id| !id.is_empty()),
            change_section_id.filter(|id| !id.is_empty()),
        ) {
            let existing = repo
                .file_bytes(&tip, "review/changes.json")
                .map_err(|e| e.to_string())?;
            let decided_at = decision_timestamp(store, manuscript_id, id)?;
            let bytes = upsert_change_decision(
                existing.as_deref(),
                id,
                change_kind.unwrap_or(""),
                section,
                decision,
                decided_by,
                &decided_at,
                bot_name,
                bot_agent_id,
            )?;
            owned.push(("review/changes.json".into(), bytes));
        }
        for (path, bytes) in
            refreshed_bot_comment_files(&repo, &tip, store, manuscript_id, bot_agent_id)?
        {
            owned.push((path, bytes));
        }
        let files: Vec<(&str, Option<&[u8]>)> = owned
            .iter()
            .map(|(path, bytes)| (path.as_str(), Some(bytes.as_slice())))
            .collect();
        repo.commit_files_on_branch(branch, message, bot_name, bot_email, &files, true)
            .map_err(|e| format!("decision commit: {e}"))
    }

    /// One merge after every bot suggestion is decided. Main's chapter bytes stay.
    /// The overlay is the decision index and the bot's comments.
    fn merge_settled_bot_branch(
        &self,
        store: &Store,
        manuscript_id: &str,
        branch: &str,
        bot_agent_id: &str,
    ) -> Result<(), String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let overlay = merge_overlay(&repo, branch).map_err(|e| e.to_string())?;
        let overlay_refs: Vec<(&str, &[u8])> = overlay
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let advance = self
            .active_record(manuscript_id)
            .map(|record| format!("session/{}", record.id));
        repo.merge_bot_branch(
            branch,
            &author_name(store),
            advance.as_deref(),
            &overlay_refs,
        )
        .map_err(|e| format!("Couldn't merge bot changes: {e}"))?;
        self.end_bot_session(manuscript_id, Some(bot_agent_id), "");
        Ok(())
    }

    /// Change ids this bot added on `branch`. The bot commit also snapshots the cache, so a
    /// writer suggestion that had not reached `main` is on that tip and is not counted.
    fn changes_introduced_on_branch(
        &self,
        store: &Store,
        manuscript_id: &str,
        branch: &str,
        bot_agent_id: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let Some(bot_oid) = repo.branch_target(branch).map_err(|e| e.to_string())? else {
            return Ok(Vec::new());
        };
        let Some(main_oid) = repo.head_oid().map_err(|e| e.to_string())? else {
            return Ok(Vec::new());
        };
        let Some(base) = repo
            .merge_base(&bot_oid, &main_oid)
            .map_err(|e| e.to_string())?
        else {
            return Ok(Vec::new());
        };
        let base_ids = changes::change_ids_in_commit(&repo, &base).map_err(|e| e.to_string())?;
        let foreign = ids_first_on_other_branches(&repo, branch, &bot_oid, &base, &main_oid)
            .map_err(|e| e.to_string())?;
        let mut ids: Vec<String> = changes::changes_in_commit(&repo, &bot_oid)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|entry| !base_ids.contains(&entry.id) && !foreign.contains(&entry.id))
            .filter(|entry| change_authored_by_bot(entry, bot_agent_id))
            .map(|entry| entry.id)
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Comments this bot added on `branch` are marked resolved so the next main commit keeps them.
    /// A checkpoint that already copied the row onto `main` does not exempt it: the
    /// comparison is the branch point, not the current tip. A writer comment that rode along
    /// in the cache snapshot is left alone. The current cache row wins over that snapshot, so
    /// a newer body or a delete is not replaced.
    fn resolve_bot_originated_comments(
        &self,
        store: &Store,
        manuscript_id: &str,
        branch: &str,
        bot_agent_id: Option<&str>,
    ) -> Result<(), String> {
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let Some(bot_oid) = repo.branch_target(branch).map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let Some(main_oid) = repo.head_oid().map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let Some(base) = repo
            .merge_base(&bot_oid, &main_oid)
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let base_ids = sync::comment_rows_in_commit(&repo, &base)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| row.comment.id)
            .collect::<std::collections::HashSet<_>>();
        let live = store
            .comments_for_manuscript(manuscript_id)
            .map_err(|e| e.to_string())?;
        let tombs = store
            .comment_tombstones(manuscript_id)
            .map_err(|e| e.to_string())?;
        let tomb_ids = tombs
            .iter()
            .map(|tomb| tomb.comment.id.clone())
            .collect::<std::collections::HashSet<_>>();
        let mut live_by_id: HashMap<String, crate::manuscripts::Comment> = live
            .into_iter()
            .map(|comment| (comment.id.clone(), comment))
            .collect();
        let now = store.now().map_err(|e| e.to_string())?;
        for row in sync::comment_rows_in_commit(&repo, &bot_oid).map_err(|e| e.to_string())? {
            if row.deleted_at.is_some() || base_ids.contains(&row.comment.id) {
                continue;
            }
            if !comment_authored_by_bot(&row.comment, bot_agent_id) {
                continue;
            }
            if tomb_ids.contains(&row.comment.id) {
                continue;
            }
            if let Some(current) = live_by_id.get_mut(&row.comment.id) {
                if current.resolved_at.is_none() {
                    current.resolved_at = Some(now.clone());
                    store
                        .upsert_comment(manuscript_id, current)
                        .map_err(|e| e.to_string())?;
                }
            } else {
                let mut comment = row.comment;
                if comment.resolved_at.is_none() {
                    comment.resolved_at = Some(now.clone());
                }
                store
                    .upsert_comment(manuscript_id, &comment)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn active_record(&self, manuscript_id: &str) -> Option<SessionRecord> {
        self.human_sessions
            .lock()
            .expect("sessions")
            .get(manuscript_id)
            .cloned()
    }

    fn autostart_enabled(&self, manuscript_id: &str) -> bool {
        self.autostart
            .lock()
            .expect("autostart")
            .get(manuscript_id)
            .copied()
            .unwrap_or(true)
    }

    fn session_for_commit(
        &self,
        store: &Store,
        manuscript_id: &str,
    ) -> Result<Option<SessionRecord>, String> {
        if let Some(record) = self.active_record(manuscript_id) {
            return Ok(Some(record));
        }
        if !self.autostart_enabled(manuscript_id) {
            return Ok(None);
        }
        self.begin_editing_session_inner(store, manuscript_id)?;
        Ok(self.active_record(manuscript_id))
    }

    fn begin_editing_session_inner(
        &self,
        store: &Store,
        manuscript_id: &str,
    ) -> Result<String, String> {
        self.autostart
            .lock()
            .expect("autostart")
            .insert(manuscript_id.to_string(), true);
        if let Some(existing) = self.active_record(manuscript_id) {
            return Ok(existing.id);
        }
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        let base = repo.head_oid().map_err(|e| e.to_string())?;
        let id = crate::manuscripts::new_id();
        let record = SessionRecord {
            id: id.clone(),
            author_name: author_name(store),
            started_at: store
                .now()
                .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".into()),
            base_commit: base.clone(),
            ended_at: None,
        };
        sessions::write_session_file(&dir, &record).map_err(|e| e.to_string())?;
        if let Some(oid) = &base {
            repo.point_branch(&format!("session/{id}"), oid)
                .map_err(|e| e.to_string())?;
        }
        self.human_sessions
            .lock()
            .expect("sessions")
            .insert(manuscript_id.to_string(), record);
        Ok(id)
    }

    fn end_editing_session_inner(&self, store: &Store, manuscript_id: &str) -> Result<(), String> {
        let Some(mut record) = self.active_record(manuscript_id) else {
            self.autostart
                .lock()
                .expect("autostart")
                .insert(manuscript_id.to_string(), false);
            return Ok(());
        };
        let prior_ended = record.ended_at.clone();
        record.ended_at = Some(
            store
                .now()
                .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".into()),
        );
        self.human_sessions
            .lock()
            .expect("sessions")
            .insert(manuscript_id.to_string(), record);
        let pack = self.draft_file_behind(manuscript_id);
        match self.commit_now_inner(
            store,
            manuscript_id,
            "Saved",
            &author_name(store),
            "author@swarmdraft.local",
            false,
            pack,
            true,
        ) {
            Ok(_) => {
                self.human_sessions
                    .lock()
                    .expect("sessions")
                    .remove(manuscript_id);
                self.autostart
                    .lock()
                    .expect("autostart")
                    .insert(manuscript_id.to_string(), false);
                Ok(())
            }
            Err(err) => {
                if let Some(mut current) = self.active_record(manuscript_id) {
                    current.ended_at = prior_ended;
                    self.human_sessions
                        .lock()
                        .expect("sessions")
                        .insert(manuscript_id.to_string(), current);
                }
                Err(err)
            }
        }
    }

    fn ensure_bot_session_inner(
        &self,
        store: &Store,
        manuscript_id: &str,
        bot_agent_id: &str,
    ) -> Result<String, String> {
        let key = (manuscript_id.to_string(), bot_agent_id.to_string());
        let cached = self
            .bot_sessions
            .lock()
            .expect("bot sessions")
            .get(&key)
            .map(|s| s.branch.clone());
        if let Some(branch) = cached {
            // Opening the file again can rebuild the working repo without this ref
            // (the writer chose to discard newer local work). Recreate it from main so
            // the next suggestion still commits instead of failing on checkout.
            let dir = self.ensure_open_inner(store, manuscript_id)?;
            let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
            if !repo.has_branch(&branch) && repo.head_oid().map_err(|e| e.to_string())?.is_some() {
                repo.ensure_bot_branch(&branch)
                    .map_err(|e| format!("create bot branch: {e}"))?;
            }
            return Ok(branch);
        }
        let session_id = new_bot_session_id();
        let branch = bot_branch_name(bot_agent_id, &session_id);
        let dir = self.ensure_open_inner(store, manuscript_id)?;
        // A suggestion can be accepted before the idle checkpoint. The bot branch
        // forks from main, so that first checkpoint has to exist. Pending bot
        // writes stay out of it: this path does not flush them.
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        if repo.head_oid().map_err(|e| e.to_string())?.is_none() {
            let _oid = self.commit_synced_main(
                store,
                manuscript_id,
                &dir,
                "Saved",
                &author_name(store),
                "author@swarmdraft.local",
                false,
            )?;
        }
        let repo = DraftRepo::open_working(&dir).map_err(|e| e.to_string())?;
        if repo.head_oid().map_err(|e| e.to_string())?.is_none() {
            return Err("create bot branch: main has no commit to branch from".into());
        }
        repo.ensure_bot_branch(&branch)
            .map_err(|e| format!("create bot branch: {e}"))?;
        self.bot_sessions.lock().expect("bot sessions").insert(
            key,
            BotSession {
                branch: branch.clone(),
                links: BotCommentLinks::default(),
            },
        );
        Ok(branch)
    }

    fn active_bot_branch(
        &self,
        manuscript_id: &str,
        bot_agent_id: Option<&str>,
        bot_name: &str,
    ) -> Option<String> {
        if let Some(id) = bot_agent_id {
            let key = (manuscript_id.to_string(), id.to_string());
            return self
                .bot_sessions
                .lock()
                .expect("bot sessions")
                .get(&key)
                .map(|s| s.branch.clone());
        }
        let slug = bot_slug(bot_name);
        self.bot_sessions
            .lock()
            .expect("bot sessions")
            .iter()
            .find(|((mid, _), _)| mid == manuscript_id)
            .map(|(_, s)| s.branch.clone())
            .filter(|b| b.starts_with(&format!("bot/{slug}/")))
    }

    fn end_bot_session(&self, manuscript_id: &str, bot_agent_id: Option<&str>, bot_name: &str) {
        let mut sessions = self.bot_sessions.lock().expect("bot sessions");
        if let Some(id) = bot_agent_id {
            sessions.remove(&(manuscript_id.to_string(), id.to_string()));
            return;
        }
        let slug = bot_slug(bot_name);
        sessions.retain(|(mid, _), s| {
            !(mid == manuscript_id && s.branch.starts_with(&format!("bot/{slug}/")))
        });
    }
}

/// True when two draft paths name the same file (Windows-tolerant).
pub(crate) fn draft_paths_equal(a: &str, b: &str) -> bool {
    let na = Path::new(a);
    let nb = Path::new(b);
    if na == nb {
        return true;
    }
    let ca = std::fs::canonicalize(na).unwrap_or_else(|_| na.to_path_buf());
    let cb = std::fs::canonicalize(nb).unwrap_or_else(|_| nb.to_path_buf());
    if ca == cb {
        return true;
    }
    #[cfg(windows)]
    {
        return ca
            .to_string_lossy()
            .eq_ignore_ascii_case(&cb.to_string_lossy());
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Pick the manuscript id for opening `path`. If this book_id is already linked to a
/// *different* file (Save As switched the live link), return a fresh id so the
/// leftover file opens as its own book and does not steal the live Save As link.
fn manuscript_id_for_open(store: &Store, path: &str, book_id: &str) -> Result<String, String> {
    if let Some(existing) = store
        .manuscript_id_for_draft_path(path)
        .map_err(|e| e.to_string())?
    {
        return Ok(existing);
    }
    if let Some(linked) = store.draft_file_path(book_id).map_err(|e| e.to_string())? {
        if !draft_paths_equal(&linked, path) {
            return Ok(crate::manuscripts::new_id());
        }
    }
    Ok(book_id.to_string())
}

pub(crate) fn path_with_draft_extension(path: &str) -> String {
    let p = Path::new(path);
    let file_name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if file_name.len() >= 6 {
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".draft") {
            return path.to_string();
        }
    }
    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        let replace_ext = ext.len() >= 2
            && ext.len() <= 4
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && !ext.chars().all(|c| c.is_ascii_digit());
        if replace_ext {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Untitled draft");
            return match p.parent() {
                Some(parent) if parent.as_os_str().is_empty() => format!("{stem}.draft"),
                Some(parent) => parent
                    .join(format!("{stem}.draft"))
                    .to_string_lossy()
                    .into_owned(),
                None => format!("{stem}.draft"),
            };
        }
    }
    format!("{path}.draft")
}

pub(crate) fn unique_draft_path(dir: &Path, base: &str) -> PathBuf {
    let first = dir.join(format!("{base}.draft"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let p = dir.join(format!("{base} ({n}).draft"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{base}-{}.draft", now_ms()))
}

fn format_when_human(unix: i64) -> String {
    Local
        .timestamp_opt(unix, 0)
        .single()
        .map(|dt| dt.format("%b %d, %Y, %I:%M %p").to_string())
        .unwrap_or_else(|| "unknown time".into())
}

/// How the working repo for a book compares with the `.draft` file being opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeVsFile {
    /// Nothing local would be lost: rebuild the working repo from the file.
    Discard,
    /// Same `main` as the file, every commit in the file, plus local-only commits
    /// (an unsaved `bot/*` branch). Open from the working repo.
    Keep,
    /// The working repo has commits the file lacks and the file has commits the
    /// working repo lacks, or `main` differs. Ask before discarding.
    Newer,
}

fn compare_worktree_to_archive(work: &Path, archive: &Path) -> Result<WorktreeVsFile, String> {
    if !work.join(".git").is_dir() {
        return Ok(WorktreeVsFile::Discard);
    }
    let unpacked = tempfile::tempdir().map_err(|e| e.to_string())?;
    format::unpack_draft(archive, unpacked.path()).map_err(|e| e.to_string())?;
    let file_work = unpacked.path().join("work");
    copy_bare_to_working(&unpacked.path().join(REPO_DIR), &file_work).map_err(|e| e.to_string())?;
    let file_repo = DraftRepo::open_working(&file_work).map_err(|e| e.to_string())?;
    let Some(file_main) = file_repo.main_oid().map_err(|e| e.to_string())? else {
        return Ok(WorktreeVsFile::Discard);
    };
    let repo = DraftRepo::open_working(work).map_err(|e| e.to_string())?;
    let Some(work_main) = repo.main_oid().map_err(|e| e.to_string())? else {
        return Ok(WorktreeVsFile::Discard);
    };
    if work_main != file_main {
        return Ok(WorktreeVsFile::Newer);
    }
    let local_only = repo
        .tips_missing_from(&file_repo)
        .map_err(|e| e.to_string())?;
    if local_only.is_empty() {
        return Ok(WorktreeVsFile::Discard);
    }
    let file_only = file_repo
        .tips_missing_from(&repo)
        .map_err(|e| e.to_string())?;
    if file_only.is_empty() {
        Ok(WorktreeVsFile::Keep)
    } else {
        Ok(WorktreeVsFile::Newer)
    }
}

pub(crate) fn sanitize_filename(title: &str) -> String {
    let mut s: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        "Untitled draft".into()
    } else {
        s
    }
}

/// Put saved bot writes back into SQLite. Tokens whose document update is in the cache
/// (or that had no document update) are returned so a commit can drop them. A document
/// update that does not apply stays pending and is not cleared.
fn apply_pending_bot_writes(
    store: &Store,
    manuscript_id: &str,
    pending: &[PendingBotWrite],
) -> Result<Vec<u64>, String> {
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let tombstones = store
        .comment_tombstones(manuscript_id)
        .map_err(|e| e.to_string())?;
    let mut applied = Vec::with_capacity(pending.len());
    for write in pending {
        if let Some(comment) = &write.comment {
            let buried = tombstones.iter().any(|tomb| tomb.comment.id == comment.id);
            if !buried
                && store
                    .get_comment(&comment.id)
                    .map_err(|e| e.to_string())?
                    .is_none()
            {
                store
                    .insert_comment(manuscript_id, comment)
                    .map_err(|e| e.to_string())?;
            }
        }
        let doc_ok = if let (Some(doc_id), Some(update)) = (&write.doc_id, &write.doc_update) {
            match store.append_doc_update_unless_present(doc_id, update) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!(
                        "draft bot document update stays pending; it does not apply to the rebuilt chapter: {e}"
                    );
                    false
                }
            }
        } else {
            true
        };
        if doc_ok {
            applied.push(write.token);
        }
    }
    Ok(applied)
}

struct FinishMainCommit(Arc<DraftService>);

impl Drop for FinishMainCommit {
    fn drop(&mut self) {
        self.0.finish_main_commit();
    }
}

/// Commit the open book on `main` without blocking the caller. Comment create, reply,
/// resolve, reopen, and delete use this so git never runs on the UI or request thread.
/// Restore and open wait until the commit finishes.
pub fn queue_main_commit(
    drafts: &Arc<DraftService>,
    store: &Store,
    manuscript_id: &str,
    message: &str,
) {
    drafts.begin_main_commit();
    spawn_main_commit(drafts, store, manuscript_id, message);
}

/// Write a comment change and mark its commit as queued under the same op lock.
/// Restore or open cannot rebuild the cache in the gap between the two, and a reply
/// that arrives while one of them holds the lock waits until that rebuild has finished.
pub fn commit_comment_mutation<T>(
    drafts: &Arc<DraftService>,
    store: &Store,
    manuscript_id: &str,
    message: &str,
    write: impl FnOnce(&Store) -> Result<T, String>,
) -> Result<T, String> {
    let result = {
        let _guard = drafts.op.lock().expect("draft op");
        let result = write(store)?;
        drafts.begin_main_commit();
        result
    };
    spawn_main_commit(drafts, store, manuscript_id, message);
    Ok(result)
}

fn spawn_main_commit(
    drafts: &Arc<DraftService>,
    store: &Store,
    manuscript_id: &str,
    message: &str,
) {
    let drafts = Arc::clone(drafts);
    let store = store.clone();
    let manuscript_id = manuscript_id.to_string();
    let message = message.to_string();
    let work = move || {
        let _finish = FinishMainCommit(Arc::clone(&drafts));
        let name = author_name(&store);
        if let Err(e) = drafts.commit_now(
            &store,
            &manuscript_id,
            &message,
            &name,
            "author@swarmdraft.local",
        ) {
            eprintln!("draft comment commit: {e}");
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let _task = handle.spawn(async move {
                if let Err(e) = tokio::task::spawn_blocking(work).await {
                    eprintln!("draft comment commit task failed: {e}");
                }
            });
        }
        Err(_) => {
            std::thread::spawn(work);
        }
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod path_tests {
    use super::path_with_draft_extension;

    #[test]
    fn save_as_appends_draft_extension() {
        assert!(path_with_draft_extension("/tmp/My Book").ends_with("My Book.draft"));
        assert!(path_with_draft_extension("/tmp/book.txt").ends_with("book.draft"));
        assert_eq!(
            path_with_draft_extension("/tmp/book.draft"),
            "/tmp/book.draft"
        );
        assert_eq!(
            path_with_draft_extension("/tmp/Vol. 2"),
            "/tmp/Vol. 2.draft"
        );
        assert_eq!(
            path_with_draft_extension("/tmp/Mr. Smith"),
            "/tmp/Mr. Smith.draft"
        );
        assert_eq!(
            path_with_draft_extension("/tmp/book.DRAFT"),
            "/tmp/book.DRAFT"
        );
    }

    #[test]
    fn draft_paths_equal_matches_same_path() {
        assert!(super::draft_paths_equal("/tmp/a.draft", "/tmp/a.draft"));
        assert!(!super::draft_paths_equal("/tmp/a.draft", "/tmp/b.draft"));
    }
}

#[cfg(test)]
mod save_as_lock_tests {
    use super::*;
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    /// The native picker is the `pick` closure. While it runs, the op lock must be free so a
    /// checkpoint or bot commit (both `with_op`) does not wait for the dialog.
    #[test]
    fn save_as_picker_does_not_hold_op_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let svc_pick = Arc::clone(&svc);
        let store_pick = store.clone();
        let id_pick = id.clone();
        let path = dir.path().join("picked.draft");
        let path_pick = path.clone();
        let worker = thread::spawn(move || {
            svc_pick.save_as_with_picker(&store_pick, &id_pick, || {
                let free = svc_pick.op.try_lock();
                assert!(
                    free.is_ok(),
                    "draft op lock held while the Save As path is being chosen"
                );
                drop(free);
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Some(path_pick.to_string_lossy().into_owned())
            })
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("picker did not start");
        let started = Instant::now();
        svc.with_op(|| Ok(()))
            .expect("draft op while picker is open");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "a draft op waited for Save As path selection"
        );
        release_tx.send(()).unwrap();
        let saved = worker.join().unwrap().expect("save as");
        assert_eq!(saved.as_deref(), Some(path.to_str().unwrap()));
        assert!(
            path.is_file(),
            "draft file was not written after the picker"
        );
        assert_eq!(
            store.draft_file_path(&id).unwrap().as_deref(),
            Some(path.to_str().unwrap())
        );
    }

    /// The caller returns while the draft op lock is still held, so the git commit cannot
    /// be running on this thread.
    #[test]
    fn comment_commit_queue_returns_while_the_op_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let chapter = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        svc.commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap();
        store
            .insert_comment(
                &id,
                &crate::manuscripts::Comment {
                    id: "cq1".into(),
                    section_id: chapter.section.id.clone(),
                    block_id: None,
                    quote: None,
                    body: "Queued.".into(),
                    thread_id: Some("cq1".into()),
                    author: crate::manuscripts::Author {
                        kind: "human".into(),
                        id: "local".into(),
                        name: "Author".into(),
                    },
                    created_at: "2026-03-01T00:00:00.000Z".into(),
                    resolved_at: None,
                },
            )
            .unwrap();
        let guard = svc.op.lock().expect("draft op");
        let started = Instant::now();
        queue_main_commit(&svc, &store, &id, "Comment reply");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "queueing a comment commit waited on git"
        );
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let repo = DraftRepo::open_working(&svc.worktree_path(&id)).unwrap();
            let head = repo.head_oid().unwrap().unwrap();
            let message = repo.commit_message(&head).unwrap();
            if message.starts_with("Comment reply") {
                let bytes = repo
                    .file_bytes(&head, "comments/cq1.json")
                    .unwrap()
                    .expect("queued comment file");
                assert!(String::from_utf8(bytes).unwrap().contains("Queued."));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "queued comment commit did not land"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn root_comment(section_id: &str) -> crate::manuscripts::Comment {
        crate::manuscripts::Comment {
            id: "cq1".into(),
            section_id: section_id.into(),
            block_id: None,
            quote: None,
            body: "Root.".into(),
            thread_id: Some("cq1".into()),
            author: crate::manuscripts::Author {
                kind: "human".into(),
                id: "local".into(),
                name: "Author".into(),
            },
            created_at: "2026-03-01T00:00:00.000Z".into(),
            resolved_at: None,
        }
    }

    /// Reply, then restore, before the queued commit runs. The reply is still there.
    #[test]
    fn queued_reply_survives_restore_that_starts_before_the_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        let draft_path = dir.path().join("drafts").join("race-restore.draft");
        store
            .set_draft_file_path(&id, &draft_path.to_string_lossy())
            .unwrap();
        store
            .insert_comment(&id, &root_comment(&section_id))
            .unwrap();
        let baseline = svc
            .commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        store
            .human_comment_reply(&id, &section_id, "cq1", "Queued reply.", "Author", "local")
            .unwrap();
        let guard = svc.op.lock().expect("draft op");
        queue_main_commit(&svc, &store, &id, "Comment reply");
        let svc_restore = Arc::clone(&svc);
        let store_restore = store.clone();
        let id_restore = id.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            tx.send(svc_restore.restore(&store_restore, &id_restore, &baseline, "Author"))
                .ok();
        });
        drop(guard);
        let restored = rx
            .recv_timeout(Duration::from_secs(8))
            .expect("restore did not finish");
        restored.expect("restore");
        assert!(store
            .comments_for_manuscript(&id)
            .unwrap()
            .iter()
            .any(|c| c.body == "Queued reply."));
    }

    /// Reply, then reopen the packed book, before the queued commit runs. The reply is still there.
    #[test]
    fn queued_reply_survives_reopen_that_starts_before_the_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        let draft_path = dir.path().join("drafts").join("race-reopen.draft");
        let path = draft_path.to_string_lossy().into_owned();
        store.set_draft_file_path(&id, &path).unwrap();
        store
            .insert_comment(&id, &root_comment(&section_id))
            .unwrap();
        svc.commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        store
            .human_comment_reply(&id, &section_id, "cq1", "Queued reply.", "Author", "local")
            .unwrap();
        let guard = svc.op.lock().expect("draft op");
        queue_main_commit(&svc, &store, &id, "Comment reply");
        let svc_open = Arc::clone(&svc);
        let store_open = store.clone();
        let path_open = path.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            tx.send(svc_open.open_draft_path(&store_open, &path_open, true))
                .ok();
        });
        drop(guard);
        let opened = rx
            .recv_timeout(Duration::from_secs(8))
            .expect("reopen did not finish");
        let opened = opened.expect("reopen").expect("draft opened");
        assert!(store
            .comments_for_manuscript(&opened.manuscript_id)
            .unwrap()
            .iter()
            .any(|c| c.body == "Queued reply."));
    }

    /// Reply while restore already holds the op lock. The reply is written after the rebuild
    /// and the queued commit keeps it.
    #[test]
    fn reply_while_restore_holds_the_lock_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        let draft_path = dir.path().join("drafts").join("race-inside-restore.draft");
        store
            .set_draft_file_path(&id, &draft_path.to_string_lossy())
            .unwrap();
        store
            .insert_comment(&id, &root_comment(&section_id))
            .unwrap();
        let baseline = svc
            .commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        *svc.op_entered.lock().expect("op entered") = Some(Box::new(move || {
            entered_tx.send(()).ok();
            release_rx.recv().ok();
        }));
        let svc_restore = Arc::clone(&svc);
        let store_restore = store.clone();
        let id_restore = id.clone();
        let restore_thread = thread::spawn(move || {
            svc_restore.restore(&store_restore, &id_restore, &baseline, "Author")
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("restore did not take the lock");
        let svc_reply = Arc::clone(&svc);
        let store_reply = store.clone();
        let id_reply = id.clone();
        let section_reply = section_id.clone();
        let reply_thread = thread::spawn(move || {
            commit_comment_mutation(&svc_reply, &store_reply, &id_reply, "Comment reply", |s| {
                s.human_comment_reply(
                    &id_reply,
                    &section_reply,
                    "cq1",
                    "During restore.",
                    "Author",
                    "local",
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
        });
        let quiet_until = Instant::now() + Duration::from_millis(200);
        while Instant::now() < quiet_until {
            assert!(
                store
                    .comments_for_manuscript(&id)
                    .unwrap()
                    .iter()
                    .all(|c| c.body != "During restore."),
                "reply was written while restore held the lock"
            );
            thread::sleep(Duration::from_millis(20));
        }
        release_tx.send(()).unwrap();
        restore_thread
            .join()
            .expect("restore thread")
            .expect("restore");
        reply_thread.join().expect("reply thread").expect("reply");
        assert!(store
            .comments_for_manuscript(&id)
            .unwrap()
            .iter()
            .any(|c| c.body == "During restore."));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let repo = DraftRepo::open_working(&svc.worktree_path(&id)).unwrap();
            let head = repo.head_oid().unwrap().unwrap();
            let message = repo.commit_message(&head).unwrap();
            if message.starts_with("Comment reply") {
                let bytes = repo
                    .file_bytes(&head, "comments/cq1.json")
                    .unwrap()
                    .expect("queued reply file");
                assert!(String::from_utf8(bytes)
                    .unwrap()
                    .contains("During restore."));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "queued reply commit did not land"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn bot_comment(section_id: &str, body: &str) -> crate::manuscripts::Comment {
        crate::manuscripts::Comment {
            id: "cbot-race".into(),
            section_id: section_id.into(),
            block_id: None,
            quote: None,
            body: body.into(),
            thread_id: Some("cbot-race".into()),
            author: crate::manuscripts::Author {
                kind: "agent".into(),
                id: "agent-test-1".into(),
                name: "Line Editor".into(),
            },
            created_at: "2026-03-01T00:00:00.000Z".into(),
            resolved_at: None,
        }
    }

    fn record_bot_comment(
        svc: &DraftService,
        store: &Store,
        manuscript_id: &str,
        comment: &crate::manuscripts::Comment,
    ) {
        svc.record_bot_write(
            store,
            manuscript_id,
            BotRetention {
                comment: Some(comment.clone()),
                doc_id: None,
                doc_update: None,
            },
            || {
                store
                    .insert_comment(manuscript_id, comment)
                    .map_err(|e| e.to_string())
            },
        )
        .expect("record bot comment");
    }

    fn assert_comment_body(store: &Store, manuscript_id: &str, body: &str) {
        assert!(
            store
                .comments_for_manuscript(manuscript_id)
                .unwrap()
                .iter()
                .any(|comment| comment.body == body),
            "missing bot comment {body}"
        );
    }

    fn bot_tree_text(svc: &DraftService, manuscript_id: &str, path: &str) -> String {
        let repo = DraftRepo::open_working(&svc.worktree_path(manuscript_id)).unwrap();
        let tips = repo.search_ref_tips().unwrap();
        let tip = tips
            .iter()
            .find(|tip| tip.name.starts_with("bot/"))
            .expect("bot tip");
        let bytes = repo
            .file_bytes(&tip.oid, path)
            .unwrap()
            .unwrap_or_else(|| panic!("missing {path} on {}", tip.name));
        String::from_utf8(bytes).unwrap()
    }

    /// Insert the bot comment, then restore, before `commit_bot_suggestion` runs.
    #[test]
    fn bot_comment_survives_restore_before_its_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = DraftService::new(store.data_dir().to_path_buf(), "0.2.2".into());
        let draft_path = dir.path().join("drafts").join("bot-restore.draft");
        store
            .set_draft_file_path(&id, &draft_path.to_string_lossy())
            .unwrap();
        let baseline = svc
            .commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        let comment = bot_comment(&section_id, "Bot note before restore.");
        record_bot_comment(&svc, &store, &id, &comment);
        svc.restore(&store, &id, &baseline, "Author")
            .expect("restore");
        assert_comment_body(&store, &id, "Bot note before restore.");
        svc.commit_bot_suggestion(&store, &id, "agent-test-1", "Line Editor", "Bot comment")
            .unwrap()
            .expect("bot comment commit");
        assert_comment_body(&store, &id, "Bot note before restore.");
        let text = bot_tree_text(&svc, &id, "comments/cbot-race.json");
        assert!(
            text.contains("Bot note before restore."),
            "commit stored the rebuilt cache without the write: {text}"
        );
    }

    /// Insert the bot comment, then reopen the packed book, before the bot commit runs.
    #[test]
    fn bot_comment_survives_reopen_before_its_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = DraftService::new(store.data_dir().to_path_buf(), "0.2.2".into());
        let path = dir
            .path()
            .join("drafts")
            .join("bot-reopen.draft")
            .to_string_lossy()
            .into_owned();
        store.set_draft_file_path(&id, &path).unwrap();
        svc.commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        let comment = bot_comment(&section_id, "Bot note before reopen.");
        record_bot_comment(&svc, &store, &id, &comment);
        let opened = svc
            .open_draft_path(&store, &path, true)
            .expect("reopen")
            .expect("draft opened");
        assert_comment_body(&store, &opened.manuscript_id, "Bot note before reopen.");
        svc.commit_bot_suggestion(
            &store,
            &opened.manuscript_id,
            "agent-test-1",
            "Line Editor",
            "Bot comment",
        )
        .unwrap()
        .expect("bot comment commit");
        assert_comment_body(&store, &opened.manuscript_id, "Bot note before reopen.");
        let text = bot_tree_text(&svc, &opened.manuscript_id, "comments/cbot-race.json");
        assert!(text.contains("Bot note before reopen."), "{text}");
    }

    /// Insert while restore already holds the op lock, before the cache rebuild.
    /// The write returns without waiting on that lock, and both the cache and the bot commit keep it.
    #[test]
    fn bot_comment_inserted_while_restore_holds_the_lock_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let section_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .id
            .clone();
        let svc = Arc::new(DraftService::new(
            store.data_dir().to_path_buf(),
            "0.2.2".into(),
        ));
        let draft_path = dir.path().join("drafts").join("bot-inside-restore.draft");
        store
            .set_draft_file_path(&id, &draft_path.to_string_lossy())
            .unwrap();
        let baseline = svc
            .commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        *svc.op_entered.lock().expect("op entered") = Some(Box::new(move || {
            entered_tx.send(()).ok();
            release_rx.recv().ok();
        }));
        let svc_restore = Arc::clone(&svc);
        let store_restore = store.clone();
        let id_restore = id.clone();
        let restore_thread = thread::spawn(move || {
            svc_restore.restore(&store_restore, &id_restore, &baseline, "Author")
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("restore did not take the lock");
        let svc_write = Arc::clone(&svc);
        let store_write = store.clone();
        let id_write = id.clone();
        let section_write = section_id.clone();
        let write_thread = thread::spawn(move || {
            let comment = bot_comment(&section_write, "During restore.");
            record_bot_comment(&svc_write, &store_write, &id_write, &comment);
            svc_write
                .commit_bot_suggestion(
                    &store_write,
                    &id_write,
                    "agent-test-1",
                    "Line Editor",
                    "Bot comment",
                )
                .expect("bot comment commit")
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let present = store
                .comments_for_manuscript(&id)
                .unwrap()
                .iter()
                .any(|comment| comment.body == "During restore.");
            if present {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "bot comment was not saved while restore held the lock"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            svc.op.try_lock().is_err(),
            "restore released the lock before the bot comment was saved"
        );
        release_tx.send(()).unwrap();
        restore_thread
            .join()
            .expect("restore thread")
            .expect("restore");
        assert_comment_body(&store, &id, "During restore.");
        write_thread
            .join()
            .expect("write thread")
            .expect("bot commit");
        assert_comment_body(&store, &id, "During restore.");
        let text = bot_tree_text(&svc, &id, "comments/cbot-race.json");
        assert!(text.contains("During restore."), "{text}");
    }

    /// A suggestion mark saved by the bot, then restored before its commit, stays in the chapter
    /// and is what the bot commit records.
    #[test]
    fn bot_suggestion_survives_restore_before_its_commit() {
        use yrs::{ReadTxn, Transact};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stored = store.create_blank_manuscript_with_progress(None).unwrap();
        let id = stored.manuscript.id.clone();
        let doc_id = stored
            .sections
            .iter()
            .find(|s| s.section.kind == "chapter")
            .unwrap()
            .section
            .doc_id
            .clone();
        let svc = DraftService::new(store.data_dir().to_path_buf(), "0.2.2".into());
        let draft_path = dir
            .path()
            .join("drafts")
            .join("bot-suggestion-restore.draft");
        store
            .set_draft_file_path(&id, &draft_path.to_string_lossy())
            .unwrap();
        let baseline_doc = crate::content::new_doc();
        crate::content::encode(
            &baseline_doc,
            &serde_json::json!({"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"version-one"}]}]}),
        )
        .unwrap();
        let baseline_state = baseline_doc
            .transact()
            .encode_state_as_update_v1(&yrs::StateVector::default());
        store.replace_doc_state(&doc_id, &baseline_state).unwrap();
        let baseline = svc
            .commit_now(&store, &id, "Baseline", "Author", "author@swarmdraft.local")
            .unwrap()
            .expect("baseline");
        let doc = store.load_doc(&doc_id).unwrap();
        let since = crate::manuscripts::state_vector(&doc);
        crate::content::encode(
            &doc,
            &serde_json::json!({"type":"doc","content":[{"type":"paragraph","content":[{
                "type":"text",
                "text":"guttered",
                "marks":[{"type":"suggestion_insert","attrs":{"id":"chg-race","author":"agent:agent-test-1","ts":"t"}}]
            }]}]}),
        )
        .unwrap();
        let update = crate::manuscripts::doc_update_since(&doc, &since);
        svc.record_bot_write(
            &store,
            &id,
            BotRetention {
                comment: None,
                doc_id: Some(doc_id.clone()),
                doc_update: Some(update.clone()),
            },
            || {
                store
                    .append_doc_update(&doc_id, &update)
                    .map_err(|e| e.to_string())
            },
        )
        .expect("record bot suggestion");
        svc.restore(&store, &id, &baseline, "Author")
            .expect("restore");
        let markdown =
            crate::content::markdown(&crate::content::decode(&store.load_doc(&doc_id).unwrap()));
        assert!(
            markdown.contains("guttered"),
            "restore dropped the bot suggestion: {markdown}"
        );
        assert!(markdown.contains("version-one"), "{markdown}");
        svc.commit_bot_suggestion(
            &store,
            &id,
            "agent-test-1",
            "Line Editor",
            "Bot suggestions",
        )
        .unwrap()
        .expect("bot suggestion commit");
        let changes = bot_tree_text(&svc, &id, "review/changes.json");
        assert!(
            changes.contains("chg-race"),
            "commit stored the rebuilt cache without the suggestion: {changes}"
        );
    }
}
