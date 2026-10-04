use super::*;
use crate::diff_session::{DiffSession, DiffSide};
use crate::document::from_reader;
use anyhow::Context;

impl Editor {
    pub fn open_git_diff_file(&mut self, path: &Path, action: Action) -> Result<(), Error> {
        let path = helix_stdx::path::canonicalize(path);
        let existing = self.document_id_by_path(&path);
        let existing_view = existing.and_then(|document_id| {
            if self.tree.get(self.tree.focus).doc == document_id {
                return Some(self.tree.focus);
            }
            self.tree
                .views()
                .find_map(|(view, _)| (view.doc == document_id).then_some(view.id))
        });
        if let Some(view_id) = existing_view.filter(|_| matches!(action, Action::Replace)) {
            let document_id = self.tree.get(view_id).doc;
            let selection = self.documents[&document_id].selection(view_id).clone();
            self.focus(view_id);
            self.documents
                .get_mut(&document_id)
                .unwrap()
                .set_selection(view_id, selection);
            self.ensure_cursor_in_view(view_id);
        } else {
            self.open(&path, action)?;
        }
        self.open_git_diff(None)?;

        if existing.is_none() {
            let session = self.diff_session_for(self.tree.focus).unwrap();
            if let Some(hunk) = session.hunks().first() {
                let view_id = session.view_b();
                let document_id = session.doc_b();
                let line = hunk.after.start as usize;
                let scrolloff = self.config().scrolloff;
                let document = self.documents.get_mut(&document_id).unwrap();
                let line = line.min(document.text().len_lines() - 1);
                let position = document.text().line_to_char(line);
                document.set_selection(view_id, Selection::point(position));
                self.tree
                    .get(view_id)
                    .ensure_cursor_in_view_center(document, scrolloff);
                self.sync_diff_scroll(view_id);
            }
        }
        Ok(())
    }

    pub fn git_diff_path(&self) -> Result<PathBuf, Error> {
        let document = doc!(self);
        document
            .git_snapshot
            .as_ref()
            .map(|(path, _)| path.clone())
            .or_else(|| document.path().map(|path| path.to_path_buf()))
            .context("The current buffer has no file path")
    }

    pub fn set_git_diff_revision(&mut self, path: &Path, revision: &str) -> Result<(), Error> {
        let trust_full = self
            .workspace_trust
            .query(&helix_loader::find_workspace_in(path).0, TrustQuery::Git)
            .is_trusted();
        self.diff_providers.add(path, trust_full);
        let result = self.update_git_diff_revision(path, revision);
        self.diff_providers.remove(path);
        result
    }

    fn update_git_diff_revision(&mut self, path: &Path, revision: &str) -> Result<(), Error> {
        let mut bases = Vec::new();
        for document in self.documents() {
            if let Some(document_path) = document.path() {
                if self.diff_providers.same_repository(path, document_path) {
                    let bytes = self.diff_providers.diff_base_at(document_path, revision)?;
                    bases.push((document.id(), bytes));
                }
            }
        }

        let mut snapshots = Vec::new();
        for session in &self.diff_sessions {
            if session.merge.is_some() {
                continue;
            }
            let document = &self.documents[&session.doc_a()];
            if let Some((source_path, _)) = &document.git_snapshot {
                if self.diff_providers.same_repository(path, source_path) {
                    let bytes = self.diff_providers.diff_base_at(source_path, revision)?;
                    let (text, ..) = from_reader(&mut bytes.as_slice(), Some(document.encoding()))?;
                    snapshots.push((document.id(), session.view_a(), text));
                }
            }
        }

        self.diff_providers.set_diff_revision(path, revision)?;
        for (document_id, bytes) in bases {
            self.documents
                .get_mut(&document_id)
                .unwrap()
                .set_diff_base(bytes);
        }
        for (document_id, view_id, text) in snapshots {
            self.documents
                .get_mut(&document_id)
                .unwrap()
                .update_git_snapshot(text, revision.to_owned(), self.tree.get_mut(view_id));
        }
        for session in &mut self.diff_sessions {
            session.compute_hunks(
                self.documents[&session.doc_a()].text(),
                self.documents[&session.doc_b()].text(),
            );
        }
        self.sync_diff_scroll(self.tree.focus);
        Ok(())
    }

    pub fn open_git_diff(&mut self, revision: Option<&str>) -> Result<(), Error> {
        let path = self.git_diff_path()?;
        if let Some(session) = self.diff_session_for(self.tree.focus) {
            anyhow::ensure!(
                session.merge.is_none(),
                "Use :merge-off before opening a Git diff"
            );
            anyhow::ensure!(
                self.documents[&session.doc_a()].git_snapshot.is_some(),
                "Already comparing two buffers; use :diff-off first"
            );
        }
        let revision = revision
            .unwrap_or_else(|| self.diff_providers.diff_revision(&path))
            .to_owned();
        self.set_git_diff_revision(&path, &revision)?;

        let focus = self.tree.focus;
        if let Some(session) = self.diff_session_for(focus) {
            self.focus(session.view_b());
            return Ok(());
        }

        let source_id = self.tree.get(focus).doc;
        let source = &self.documents[&source_id];
        let bytes = self.diff_providers.diff_base(&path)?;
        let (text, ..) = from_reader(&mut bytes.as_slice(), Some(source.encoding()))?;
        self.open_git_comparison(path, revision, text, None);
        Ok(())
    }

    pub(super) fn open_git_comparison(
        &mut self,
        path: PathBuf,
        label: String,
        text: helix_core::Rope,
        merge: Option<crate::merge::MergeSession>,
    ) {
        let focus = self.tree.focus;
        let source_id = self.tree.get(focus).doc;
        let source = &self.documents[&source_id];
        let source_line = source
            .selection(focus)
            .primary()
            .cursor_line(source.text().slice(..));
        let snapshot = source.git_snapshot_document(path, label, text);
        let snapshot_id = self.new_file_from_document(Action::VerticalSplit, snapshot);
        let snapshot_view = self.tree.focus;

        let mut session = DiffSession::new(snapshot_view, focus, snapshot_id, source_id);
        session.merge = merge;
        session.compute_hunks(
            self.documents[&snapshot_id].text(),
            self.documents[&source_id].text(),
        );
        let snapshot = self.documents.get_mut(&snapshot_id).unwrap();
        let snapshot_line = session.map_to_real_line(
            DiffSide::B,
            source_line as u32,
            snapshot.text().len_lines() as u32,
        );
        snapshot.set_selection(
            snapshot_view,
            Selection::point(snapshot.text().line_to_char(snapshot_line as usize)),
        );
        self.focus(focus);
        self.diff_sessions.push(session);
        self.sync_diff_scroll(focus);
    }

    pub fn end_git_diff(&mut self, view_id: ViewId) -> Option<ViewId> {
        let session_index = self.diff_sessions.iter().position(|session| {
            session.contains_view(view_id)
                && self.documents[&session.doc_a()].git_snapshot.is_some()
        })?;
        let session = self.diff_sessions.remove(session_index);
        let source_view = session.view_b();
        self.close(session.view_a());
        let _ = self.close_document(session.doc_a(), true);
        self.focus(source_view);
        Some(source_view)
    }
}
