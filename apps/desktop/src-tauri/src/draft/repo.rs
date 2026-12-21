//! Embedded git (git2-rs) for draft working repos.

use std::path::{Path, PathBuf};

use git2::{BranchType, Commit, Repository, Signature};

use super::format::DraftFormatError;

#[derive(Debug, thiserror::Error)]
pub enum DraftRepoError {
    #[error("git: {0}")]
    Git(#[from] git2::Error),
    #[error("format: {0}")]
    Format(#[from] DraftFormatError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneTag {
    pub name: String,
    pub oid: String,
    pub time_unix: i64,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitEntry {
    pub oid: String,
    pub time_unix: i64,
    pub committer_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    /// When false, a tree identical to HEAD is not committed.
    pub allow_empty: bool,
    /// Also move this `refs/heads/…` name (for example `session/<id>`) to the new commit.
    pub advance_branch: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HistoryCommit {
    pub oid: String,
    pub time_unix: i64,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct RefTip {
    /// Short name under `refs/heads/` (`main`, `bot/…`, `session/…`).
    pub name: String,
    pub oid: String,
}

pub struct DraftRepo {
    repo: Repository,
    path: PathBuf,
}

impl DraftRepo {
    pub fn init_working(path: &Path) -> Result<Self, DraftRepoError> {
        std::fs::create_dir_all(path)?;
        let repo = if path.join(".git").exists() {
            Repository::open(path)?
        } else {
            Repository::init(path)?
        };
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn open_working(path: &Path) -> Result<Self, DraftRepoError> {
        let repo = Repository::open(path)?;
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn head_oid(&self) -> Result<Option<String>, DraftRepoError> {
        Ok(self
            .repo
            .head()
            .ok()
            .and_then(|h| h.target().map(|o| o.to_string())))
    }

    pub fn commit_time_unix(&self, oid: &str) -> Result<i64, DraftRepoError> {
        Ok(self.repo.find_commit(parse_oid(oid)?)?.time().seconds())
    }

    pub fn checkout_branch(&self, branch_name: &str) -> Result<(), DraftRepoError> {
        let reference = format!("refs/heads/{branch_name}");
        let obj = self
            .repo
            .revparse_single(&reference)
            .or_else(|_| self.repo.revparse_single(branch_name))?;
        let tree = obj.peel_to_tree()?;
        self.repo.checkout_tree(
            tree.as_object(),
            Some(
                git2::build::CheckoutBuilder::default()
                    .force()
                    .remove_untracked(true)
                    .remove_ignored(true),
            ),
        )?;
        self.repo.set_head(&reference)?;
        Ok(())
    }

    pub fn checkout_main(&self) -> Result<(), DraftRepoError> {
        if self.repo.find_branch("main", BranchType::Local).is_ok() {
            return self.checkout_branch("main");
        }
        self.checkout_branch("master")
    }

    pub fn commit_all(
        &self,
        message: &str,
        committer_name: &str,
        committer_email: &str,
        options: &CommitOptions,
    ) -> Result<Option<String>, DraftRepoError> {
        let mut index = self.repo.index()?;
        // Older packs left a bare-repo scratch dir inside the worktree. Drop it so it is not committed.
        let scratch = self.path.join(".bare-export");
        if scratch.exists() {
            std::fs::remove_dir_all(&scratch)?;
        }
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
        // Stage deletions so a removed comment file does not linger in the next commit.
        index.update_all(["*"].iter(), None)?;
        index.write()?;
        if index.is_empty() {
            return Ok(None);
        }
        let tree_id = index.write_tree()?;
        let tree = self.repo.find_tree(tree_id)?;
        let sig = placeholder_signature(committer_name, committer_email)?;
        let parent = self.repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        if !options.allow_empty {
            if let Some(parent) = &parent {
                if parent.tree_id() == tree_id {
                    return Ok(None);
                }
            }
        }
        let oid = if let Some(parent) = parent {
            self.repo
                .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])?
        } else {
            self.repo
                .commit(Some("HEAD"), &sig, &sig, message, &tree, &[])?
        };
        if let Some(branch) = &options.advance_branch {
            self.point_branch(branch, &oid.to_string())?;
        }
        Ok(Some(oid.to_string()))
    }

    pub fn head_name(&self) -> Result<Option<String>, DraftRepoError> {
        match self.repo.head() {
            Ok(head) => Ok(head.shorthand().map(|s| s.to_string())),
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => Ok(None),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn branch_target(&self, branch: &str) -> Result<Option<String>, DraftRepoError> {
        match self.repo.find_reference(&format!("refs/heads/{branch}")) {
            Ok(reference) => Ok(reference.target().map(|oid| oid.to_string())),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Create or move `refs/heads/{branch}` without changing HEAD.
    pub fn point_branch(&self, branch: &str, oid: &str) -> Result<(), DraftRepoError> {
        let reference = format!("refs/heads/{branch}");
        let oid = parse_oid(oid)?;
        match self.repo.find_reference(&reference) {
            Ok(mut existing) => {
                existing.set_target(oid, "advance")?;
            }
            Err(_) => {
                self.repo.reference(&reference, oid, false, "create")?;
            }
        }
        Ok(())
    }

    pub fn commit_message(&self, oid: &str) -> Result<String, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        Ok(commit.message().unwrap_or("").to_string())
    }

    pub fn history_commit(&self, oid: &str) -> Result<HistoryCommit, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        Ok(HistoryCommit {
            oid: commit.id().to_string(),
            time_unix: commit.time().seconds(),
            message: commit.message().unwrap_or("").to_string(),
        })
    }

    /// Best common ancestor of two commits, when git can find one.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, DraftRepoError> {
        match self.repo.merge_base(parse_oid(a)?, parse_oid(b)?) {
            Ok(oid) => Ok(Some(oid.to_string())),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// First parent, when this commit has one.
    pub fn parent_oid(&self, oid: &str) -> Result<Option<String>, DraftRepoError> {
        Ok(self.parent_oids(oid)?.into_iter().next())
    }

    /// Every parent, first parent first. A bot merge has main, then the bot tip.
    pub fn parent_oids(&self, oid: &str) -> Result<Vec<String>, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        let mut out = Vec::new();
        for index in 0..commit.parent_count() {
            out.push(commit.parent_id(index)?.to_string());
        }
        Ok(out)
    }

    pub fn committer_name(&self, oid: &str) -> Result<String, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        let name = commit.committer().name().unwrap_or("Author").to_string();
        Ok(name)
    }

    pub fn file_bytes(&self, oid: &str, path: &str) -> Result<Option<Vec<u8>>, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        let tree = commit.tree()?;
        match tree.get_path(std::path::Path::new(path)) {
            Ok(entry) => {
                let blob = self.repo.find_blob(entry.id())?;
                Ok(Some(blob.content().to_vec()))
            }
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// First-parent history of `tip_oid`, oldest commit first.
    pub fn walk_first_parent(&self, tip_oid: &str) -> Result<Vec<HistoryCommit>, DraftRepoError> {
        let mut commit = self.repo.find_commit(parse_oid(tip_oid)?)?;
        let mut out = Vec::new();
        loop {
            out.push(HistoryCommit {
                oid: commit.id().to_string(),
                time_unix: commit.time().seconds(),
                message: commit.message().unwrap_or("").to_string(),
            });
            if commit.parent_count() == 0 {
                break;
            }
            commit = commit.parent(0)?;
        }
        out.reverse();
        Ok(out)
    }

    /// `main` (or `master`), then `bot/*`, then `session/*`.
    pub fn search_ref_tips(&self) -> Result<Vec<RefTip>, DraftRepoError> {
        let mut out = Vec::new();
        if let Some(oid) = self.branch_target("main")? {
            out.push(RefTip {
                name: "main".into(),
                oid,
            });
        } else if let Some(oid) = self.branch_target("master")? {
            out.push(RefTip {
                name: "master".into(),
                oid,
            });
        }
        let mut extra = Vec::new();
        for reference in self.repo.references()? {
            let reference = reference?;
            let Some(full) = reference.name() else {
                continue;
            };
            let Some(short) = full.strip_prefix("refs/heads/") else {
                continue;
            };
            if short.starts_with("bot/") || short.starts_with("session/") {
                if let Some(oid) = reference.target() {
                    extra.push(RefTip {
                        name: short.to_string(),
                        oid: oid.to_string(),
                    });
                }
            }
        }
        extra.sort_by(|a, b| {
            let rank = |name: &str| if name.starts_with("bot/") { 0 } else { 1 };
            rank(&a.name).cmp(&rank(&b.name)).then(a.name.cmp(&b.name))
        });
        out.extend(extra);
        Ok(out)
    }

    pub fn list_main_commits(
        &self,
        limit: usize,
        skip: usize,
    ) -> Result<Vec<CommitEntry>, DraftRepoError> {
        let mut out = Vec::new();
        let obj = self
            .repo
            .revparse_single("main")
            .or_else(|_| self.repo.revparse_single("HEAD"))?;
        let mut commit = obj.peel_to_commit()?;
        let mut skipped = 0usize;
        while out.len() < limit {
            if skipped < skip {
                skipped += 1;
            } else {
                out.push(commit_to_entry(&commit));
            }
            if commit.parent_count() == 0 {
                break;
            }
            commit = commit.parent(0)?;
        }
        Ok(out)
    }

    /// New commit on the current branch. Manuscript text (`book.json`, `chapters/`, `yjs/`)
    /// comes from `oid`. Comments, notes, sessions, and the review index stay at HEAD.
    pub fn restore_as_new_commit(
        &self,
        oid: &str,
        committer_name: &str,
        committer_email: &str,
        message: &str,
        advance_branch: Option<&str>,
    ) -> Result<String, DraftRepoError> {
        let target = self.repo.find_commit(parse_oid(oid)?)?;
        let parent = self.repo.head()?.peel_to_commit()?;
        let target_tree = target.tree()?;
        let parent_tree = parent.tree()?;
        let mut builder = self.repo.treebuilder(Some(&target_tree))?;
        for name in ["comments", "notes", "sessions", "review"] {
            if let Some(entry) = parent_tree.get_name(name) {
                builder.insert(name, entry.id(), entry.filemode())?;
            } else if builder.get(name)?.is_some() {
                builder.remove(name)?;
            }
        }
        let tree_id = builder.write()?;
        let tree = self.repo.find_tree(tree_id)?;
        let sig = placeholder_signature(committer_name, committer_email)?;
        let new_oid = self
            .repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])?;
        self.checkout_head()?;
        if let Some(branch) = advance_branch {
            self.point_branch(branch, &new_oid.to_string())?;
        }
        Ok(new_oid.to_string())
    }

    /// Blob paths under `prefix` (`comments/` includes `comments/thread.json`).
    pub fn list_tree_files(&self, oid: &str, prefix: &str) -> Result<Vec<String>, DraftRepoError> {
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        let tree = commit.tree()?;
        let mut out = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
            if entry.kind() != Some(git2::ObjectType::Blob) {
                return git2::TreeWalkResult::Ok;
            }
            let name = entry.name().unwrap_or("");
            let path = if root.is_empty() {
                name.to_string()
            } else {
                format!("{root}{name}")
            };
            if path.starts_with(prefix) {
                out.push(path);
            }
            git2::TreeWalkResult::Ok
        })?;
        Ok(out)
    }

    pub fn checkout_head(&self) -> Result<(), DraftRepoError> {
        let head = self.repo.head()?.peel_to_commit()?;
        let tree = head.tree()?;
        self.repo.checkout_tree(
            tree.as_object(),
            Some(
                git2::build::CheckoutBuilder::default()
                    .force()
                    .remove_untracked(true)
                    .remove_ignored(true),
            ),
        )?;
        Ok(())
    }

    /// Tip of `main` (or `master`), ignoring which branch HEAD is on.
    pub fn main_oid(&self) -> Result<Option<String>, DraftRepoError> {
        match self.branch_target("main")? {
            Some(oid) => Ok(Some(oid)),
            None => self.branch_target("master"),
        }
    }

    /// Local branches (`refs/heads/*`) whose tip commit `other` does not have.
    /// Used to tell whether the working repo holds commits the packed `.draft` lacks,
    /// such as an unsaved `bot/*` branch.
    pub fn tips_missing_from(&self, other: &DraftRepo) -> Result<Vec<String>, DraftRepoError> {
        let mut out = Vec::new();
        for reference in self.repo.references()? {
            let reference = reference?;
            let Some(short) = reference.name().and_then(|n| n.strip_prefix("refs/heads/")) else {
                continue;
            };
            let Some(oid) = reference.target() else {
                continue;
            };
            if other.repo.find_commit(oid).is_err() {
                out.push(short.to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn has_branch(&self, branch_name: &str) -> bool {
        self.repo
            .find_branch(branch_name, BranchType::Local)
            .is_ok()
    }

    pub fn ensure_bot_branch(&self, branch_name: &str) -> Result<(), DraftRepoError> {
        if self
            .repo
            .find_branch(branch_name, BranchType::Local)
            .is_ok()
        {
            return Ok(());
        }
        let head = self.repo.head()?.peel_to_commit()?;
        self.repo.branch(branch_name, &head, false)?;
        Ok(())
    }

    /// Commit `files` onto `branch` without moving HEAD or the worktree.
    /// `None` bytes delete that path. An unchanged tree is skipped unless
    /// `allow_empty` is set, so a decision still records its message.
    pub fn commit_files_on_branch(
        &self,
        branch: &str,
        message: &str,
        committer_name: &str,
        committer_email: &str,
        files: &[(&str, Option<&[u8]>)],
        allow_empty: bool,
    ) -> Result<Option<String>, DraftRepoError> {
        let reference = format!("refs/heads/{branch}");
        let parent = self.repo.find_reference(&reference)?.peel_to_commit()?;
        let mut tree_id = parent.tree_id();
        for (path, bytes) in files {
            let tree = self.repo.find_tree(tree_id)?;
            tree_id = upsert_tree_path(&self.repo, &tree, path, *bytes)?;
        }
        if !allow_empty && tree_id == parent.tree_id() {
            return Ok(None);
        }
        let tree = self.repo.find_tree(tree_id)?;
        let sig = placeholder_signature(committer_name, committer_email)?;
        let oid = self
            .repo
            .commit(Some(&reference), &sig, &sig, message, &tree, &[&parent])?;
        Ok(Some(oid.to_string()))
    }

    /// Merge `branch_name` into `main` once the branch is settled.
    /// The tree starts as main's, so chapter text, notes, and a chapter the
    /// writer deleted stay as they are on main. `overlay` replaces those
    /// paths (the decision index and bot comments). The real merge base is
    /// required. The bot ref is kept.
    pub fn merge_bot_branch(
        &self,
        branch_name: &str,
        committer_name: &str,
        advance_branch: Option<&str>,
        overlay: &[(&str, &[u8])],
    ) -> Result<String, DraftRepoError> {
        let sig = placeholder_signature(committer_name, "author@swarmdraft.local")?;
        let main_commit = self
            .repo
            .find_branch("main", BranchType::Local)
            .or_else(|_| self.repo.find_branch("master", BranchType::Local))?
            .get()
            .peel_to_commit()?;
        let bot_commit = self
            .repo
            .find_branch(branch_name, BranchType::Local)?
            .get()
            .peel_to_commit()?;
        match self.repo.merge_base(main_commit.id(), bot_commit.id()) {
            Ok(_) => {}
            Err(e) if e.code() == git2::ErrorCode::NotFound => {
                return Err(DraftRepoError::Invalid(
                    "bot branch has no common ancestor with main".into(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        let mut tree_id = main_commit.tree_id();
        for (path, bytes) in overlay {
            let tree = self.repo.find_tree(tree_id)?;
            tree_id = upsert_tree_path(&self.repo, &tree, path, Some(bytes))?;
        }
        let tree = self.repo.find_tree(tree_id)?;
        let main_ref = if self.repo.find_branch("main", BranchType::Local).is_ok() {
            "refs/heads/main"
        } else {
            "refs/heads/master"
        };
        let oid = self.repo.commit(
            Some(main_ref),
            &sig,
            &sig,
            &format!("Merged {branch_name}"),
            &tree,
            &[&main_commit, &bot_commit],
        )?;
        self.repo.set_head(main_ref)?;
        self.checkout_head()?;
        if let Some(branch) = advance_branch {
            self.point_branch(branch, &oid.to_string())?;
        }
        Ok(oid.to_string())
    }

    /// Annotated tags under `refs/tags/milestone/*`, newest first.
    pub fn list_milestone_tags(&self) -> Result<Vec<MilestoneTag>, DraftRepoError> {
        let mut out = Vec::new();
        for reference in self.repo.references()? {
            let reference = reference?;
            let Some(full) = reference.name() else {
                continue;
            };
            let Some(short) = full.strip_prefix("refs/tags/milestone/") else {
                continue;
            };
            if short.is_empty() {
                continue;
            }
            let target = reference
                .peel(git2::ObjectType::Tag)
                .or_else(|_| reference.peel(git2::ObjectType::Commit));
            let (time_unix, message, oid) = match target {
                Ok(obj) if obj.kind() == Some(git2::ObjectType::Tag) => {
                    let tag = obj.peel_to_tag()?;
                    let target = tag.target_id();
                    let oid = self
                        .repo
                        .find_commit(target)
                        .map(|c| c.id().to_string())
                        .unwrap_or_else(|_| target.to_string());
                    let time_unix = tag
                        .tagger()
                        .map(|s| s.when().seconds())
                        .unwrap_or_else(|| self.commit_time_unix(&oid).unwrap_or(0));
                    (time_unix, tag.message().unwrap_or("").to_string(), oid)
                }
                Ok(obj) if obj.kind() == Some(git2::ObjectType::Commit) => {
                    let commit = obj.peel_to_commit()?;
                    (
                        commit.time().seconds(),
                        String::new(),
                        commit.id().to_string(),
                    )
                }
                _ => continue,
            };
            let display = if message.trim().is_empty() {
                short.replace('-', " ")
            } else {
                message.trim().to_string()
            };
            out.push(MilestoneTag {
                name: display,
                oid,
                time_unix,
                message,
            });
        }
        out.sort_by_key(|tag| std::cmp::Reverse(tag.time_unix));
        Ok(out)
    }

    /// Tag `oid` with an annotated milestone. Returns the tagged commit oid.
    pub fn create_milestone_tag(
        &self,
        name: &str,
        oid: &str,
        message: &str,
        tagger_name: &str,
    ) -> Result<String, DraftRepoError> {
        let display = name.trim();
        if display.is_empty() {
            return Err(DraftRepoError::Invalid("milestone name is invalid".into()));
        }
        let commit = self.repo.find_commit(parse_oid(oid)?)?;
        let sig = placeholder_signature(tagger_name, "author@swarmdraft.local")?;
        let body = if message.trim().is_empty() {
            display
        } else {
            message
        };
        // If the display name is taken (same-second restore, or an older
        // date-only name), keep restoring: append a short suffix instead of failing.
        let mut label = display.to_string();
        for attempt in 0..8 {
            let ref_segment = sanitize_tag_name(&label);
            let tag_name = format!("milestone/{ref_segment}");
            let full_ref = format!("refs/tags/{tag_name}");
            if self.repo.find_reference(&full_ref).is_err() {
                self.repo
                    .tag(&tag_name, commit.as_object(), &sig, body, false)?;
                return Ok(oid.to_string());
            }
            label = format!("{display} · {}", attempt + 2);
        }
        Err(DraftRepoError::Invalid(
            "a milestone with that name already exists".into(),
        ))
    }

    pub fn delete_milestone_tag(&self, name: &str) -> Result<(), DraftRepoError> {
        let display = name.trim();
        let ref_segment = sanitize_tag_name(display);
        let refname = format!("refs/tags/milestone/{ref_segment}");
        match self.repo.find_reference(&refname) {
            Ok(mut reference) => {
                reference.delete()?;
                Ok(())
            }
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Copy the working repo's `.git` directory into bare layout (`repo.git/` in the zip).
    pub fn export_bare(&self, bare_path: &Path) -> Result<(), DraftRepoError> {
        let git_dir = self.path.join(".git");
        if !git_dir.is_dir() {
            return Err(DraftRepoError::Invalid(
                "working repo has no .git directory".into(),
            ));
        }
        if bare_path.exists() {
            std::fs::remove_dir_all(bare_path)?;
        }
        copy_dir_all(&git_dir, bare_path)?;
        Ok(())
    }
}

fn copy_dir_all(from: &Path, to: &Path) -> Result<(), DraftRepoError> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// Replace or delete one path inside `tree`, returning the new tree id.
/// `bytes` of `None` removes the blob. Missing parent directories are created.
fn upsert_tree_path(
    repo: &git2::Repository,
    tree: &git2::Tree,
    path: &str,
    bytes: Option<&[u8]>,
) -> Result<git2::Oid, DraftRepoError> {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err(DraftRepoError::Invalid(
            "refusing to write an empty git path".into(),
        ));
    }
    upsert_tree_parts(repo, Some(tree), &parts, bytes)
}

fn upsert_tree_parts(
    repo: &git2::Repository,
    tree: Option<&git2::Tree>,
    parts: &[&str],
    bytes: Option<&[u8]>,
) -> Result<git2::Oid, DraftRepoError> {
    let name = parts[0];
    let mut builder = repo.treebuilder(tree)?;
    if parts.len() == 1 {
        match bytes {
            Some(bytes) => {
                let blob = repo.blob(bytes)?;
                builder.insert(name, blob, i32::from(git2::FileMode::Blob))?;
            }
            None => {
                let _ = builder.remove(name);
            }
        }
    } else {
        let child = tree.and_then(|tree| tree.get_name(name)).and_then(|entry| {
            entry
                .to_object(repo)
                .ok()
                .and_then(|object| object.into_tree().ok())
        });
        let child_id = upsert_tree_parts(repo, child.as_ref(), &parts[1..], bytes)?;
        builder.insert(name, child_id, i32::from(git2::FileMode::Tree))?;
    }
    Ok(builder.write()?)
}

fn sanitize_tag_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == ' ' || ch == '-' || ch == '·' {
            out.push(if ch == ' ' { '-' } else { ch });
        }
    }
    if out.is_empty() {
        "milestone".to_string()
    } else {
        out
    }
}

fn parse_oid(oid: &str) -> Result<git2::Oid, DraftRepoError> {
    git2::Oid::from_str(oid).map_err(|e| DraftRepoError::Invalid(format!("bad commit oid: {e}")))
}

fn commit_to_entry(c: &Commit) -> CommitEntry {
    CommitEntry {
        oid: c.id().to_string(),
        time_unix: c.time().seconds(),
        committer_name: c.committer().name().unwrap_or("Author").to_string(),
        message: c.summary().unwrap_or("").to_string(),
    }
}

fn placeholder_signature(name: &str, email: &str) -> Result<Signature<'static>, DraftRepoError> {
    Ok(Signature::now(name, email)?)
}

/// Append git trailers after a blank line. An existing trailer block is extended in place.
pub fn append_trailers(message: &str, trailers: &[(&str, &str)]) -> String {
    if trailers.is_empty() {
        return message.trim_end().to_string();
    }
    let mut out = message.trim_end().to_string();
    let already = message_trailers(&out);
    if already.is_empty() {
        out.push_str("\n\n");
    } else {
        out.push('\n');
    }
    for (key, value) in trailers {
        let value = value.replace(['\n', '\r'], " ");
        out.push_str(key);
        out.push_str(": ");
        out.push_str(&value);
        out.push('\n');
    }
    out
}

pub fn message_trailers(message: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = message.lines().collect();
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && split_trailer(lines[start - 1]).is_some() {
        start -= 1;
    }
    if start == end {
        return Vec::new();
    }
    if start > 0 && !lines[start - 1].trim().is_empty() {
        return Vec::new();
    }
    lines[start..end]
        .iter()
        .filter_map(|line| split_trailer(line))
        .collect()
}

pub fn trailer_value(trailers: &[(String, String)], key: &str) -> Option<String> {
    trailer_values(trailers, key).into_iter().next_back()
}

/// Every value for `key`, in message order. A commit can name more than one change.
pub fn trailer_values(trailers: &[(String, String)], key: &str) -> Vec<String> {
    trailers
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .collect()
}

fn split_trailer(line: &str) -> Option<(String, String)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some((key.to_string(), value.trim().to_string()))
}

#[cfg(test)]
mod trailer_tests {
    use super::{append_trailers, message_trailers, trailer_value, trailer_values};

    #[test]
    fn trailers_stay_off_the_first_line() {
        let msg = append_trailers(
            "Accepted Bot's change in One",
            &[
                ("Change-Id", "abc"),
                ("Decision", "accepted"),
                ("Section", "s1"),
                ("Session", "sess"),
            ],
        );
        assert_eq!(msg.lines().next(), Some("Accepted Bot's change in One"));
        assert!(!msg.lines().next().unwrap().contains("Change-Id"));
        let trailers = message_trailers(&msg);
        assert_eq!(
            trailer_value(&trailers, "Change-Id").as_deref(),
            Some("abc")
        );
        assert_eq!(
            trailer_value(&trailers, "Decision").as_deref(),
            Some("accepted")
        );
        assert_eq!(trailer_value(&trailers, "Section").as_deref(), Some("s1"));
        assert_eq!(trailer_value(&trailers, "Session").as_deref(), Some("sess"));
    }

    #[test]
    fn a_second_trailer_joins_the_same_block() {
        let once = append_trailers("Saved", &[("Change-Id", "abc")]);
        let twice = append_trailers(&once, &[("Session", "sess")]);
        let trailers = message_trailers(&twice);
        assert_eq!(
            trailer_value(&trailers, "Change-Id").as_deref(),
            Some("abc")
        );
        assert_eq!(trailer_value(&trailers, "Session").as_deref(), Some("sess"));
        assert_eq!(twice.matches("\n\n").count(), 1);
    }

    #[test]
    fn every_change_id_trailer_is_kept() {
        let msg = append_trailers(
            "Accepted Bot's change in One",
            &[("Change-Id", "one"), ("Decision", "accepted")],
        );
        let msg = append_trailers(&msg, &[("Change-Id", "two"), ("Decision", "rejected")]);
        let trailers = message_trailers(&msg);
        assert_eq!(
            trailer_values(&trailers, "Change-Id"),
            vec!["one".to_string(), "two".to_string()]
        );
        assert_eq!(
            trailer_value(&trailers, "Decision").as_deref(),
            Some("rejected")
        );
    }
}
