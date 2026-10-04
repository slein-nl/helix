use super::*;
use crate::{
    document::from_reader,
    merge::{conflicts, MergeSession},
};
use anyhow::{ensure, Context};
use helix_core::Transaction;

impl Editor {
    pub fn open_merge(&mut self) -> Result<(), Error> {
        if let Some(session) = self.diff_session_for(self.tree.focus) {
            if session.merge.is_some() {
                self.focus(session.view_b());
                return Ok(());
            }
            anyhow::bail!("Use :diff-off before opening merge mode");
        }
        let path = self.git_diff_path()?;
        ensure!(
            doc!(self).git_snapshot.is_none(),
            "Open merge mode from the working file"
        );
        let trust_full = self
            .workspace_trust
            .query(&helix_loader::find_workspace_in(&path).0, TrustQuery::Git)
            .is_trusted();
        self.diff_providers.add(&path, trust_full);
        let stages = self.diff_providers.conflict_stages(&path);
        self.diff_providers.remove(&path);
        let stages = stages?;
        let ours = stages
            .ours
            .context("The ours stage is absent; resolve deletion/rename conflicts manually")?;
        let theirs = stages
            .theirs
            .context("The theirs stage is absent; resolve deletion/rename conflicts manually")?;
        let source = doc!(self);
        let decode = |bytes: Vec<u8>| -> Result<helix_core::Rope, Error> {
            let (text, ..) = from_reader(&mut bytes.as_slice(), Some(source.encoding()))?;
            Ok(text)
        };
        let merge = MergeSession {
            base: stages.base.map(decode).transpose()?,
            ours: decode(ours)?,
            theirs: decode(theirs)?,
        };
        let count = conflicts(source.text())?.len();
        let reference = merge.theirs.clone();
        self.open_git_comparison(
            path,
            "merge:theirs (stage 3)".to_owned(),
            reference,
            Some(merge),
        );
        self.set_status(format!(
            "Merge mode: {count} unresolved conflicts; save and git add when ready"
        ));
        Ok(())
    }

    pub fn show_merge_reference(&mut self, name: &str) -> Result<(), Error> {
        let session = self
            .diff_session_for(self.tree.focus)
            .context("Not in merge mode")?;
        let merge = session.merge.as_ref().context("Not in merge mode")?;
        let text = merge.reference(name)?;
        let stage = match name {
            "base" => 1,
            "ours" => 2,
            _ => 3,
        };
        let document_id = session.doc_a();
        let view_id = session.view_a();
        self.documents
            .get_mut(&document_id)
            .unwrap()
            .update_git_snapshot(
                text,
                format!("merge:{name} (stage {stage})"),
                self.tree.get_mut(view_id),
            );
        self.refresh_merge_diff();
        self.set_status(format!("Merge reference: {name} (Git index stage {stage})"));
        Ok(())
    }

    fn refresh_merge_diff(&mut self) {
        let focus = self.tree.focus;
        let session = self
            .diff_sessions
            .iter_mut()
            .find(|session| session.contains_view(focus))
            .unwrap();
        session.compute_hunks(
            self.documents[&session.doc_a()].text(),
            self.documents[&session.doc_b()].text(),
        );
        self.sync_diff_scroll(focus);
    }

    pub fn accept_merge_conflict(&mut self, choice: &str) -> Result<(), Error> {
        let session = self
            .diff_session_for(self.tree.focus)
            .context("Not in merge mode")?;
        ensure!(session.merge.is_some(), "Not in merge mode");
        let view_id = session.view_b();
        ensure!(
            self.tree.focus == view_id,
            "Resolve conflicts from the editable result pane (left)"
        );
        let document_id = session.doc_b();
        let document = &self.documents[&document_id];
        ensure!(!document.readonly, "The result buffer is read-only");
        let blocks = conflicts(document.text())?;
        let cursor = document
            .selection(view_id)
            .primary()
            .cursor(document.text().slice(..));
        let conflict = blocks
            .iter()
            .find(|block| block.range.contains(&cursor))
            .context("No unresolved conflict under the cursor; use the change-navigation keys")?;
        let replacement = conflict.replacement(document.text(), choice)?;
        let transaction = Transaction::change(
            document.text(),
            [(conflict.range.start, conflict.range.end, Some(replacement))].into_iter(),
        );
        let scrolloff = self.config().scrolloff;
        let document = self.documents.get_mut(&document_id).unwrap();
        let view = self.tree.get_mut(view_id);
        document.append_changes_to_history(view);
        ensure!(
            document.apply(&transaction, view_id),
            "Could not apply conflict resolution"
        );
        document.append_changes_to_history(view);
        view.ensure_cursor_in_view(document, scrolloff);
        self.refresh_merge_diff();
        self.set_status(format!(
            "Accepted {choice}; {} unresolved conflicts remain (not staged)",
            blocks.len() - 1
        ));
        Ok(())
    }

    pub fn goto_merge_conflict(&mut self, forward: bool, count: usize) -> Result<(), Error> {
        let session = self
            .diff_session_for(self.tree.focus)
            .context("Not in merge mode")?;
        ensure!(session.merge.is_some(), "Not in merge mode");
        let view_id = session.view_b();
        let document_id = session.doc_b();
        let blocks = conflicts(self.documents[&document_id].text())?;
        ensure!(
            !blocks.is_empty(),
            "No unresolved conflict markers remain; review, save, then git add"
        );
        self.focus(view_id);
        let document = self.documents.get_mut(&document_id).unwrap();
        let cursor = document
            .selection(view_id)
            .primary()
            .cursor(document.text().slice(..));
        let target = if forward {
            blocks
                .iter()
                .filter(|block| block.range.start > cursor)
                .nth(count.saturating_sub(1))
        } else {
            blocks
                .iter()
                .rev()
                .filter(|block| block.range.start < cursor)
                .nth(count.saturating_sub(1))
        };
        let target = target.context("No more conflicts in this direction")?;
        document.set_selection(view_id, Selection::point(target.range.start));
        Ok(())
    }
}
