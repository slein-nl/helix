# Diff mode

Diff mode opens two files side-by-side with hunks aligned. Added lines get a green tint, deleted lines red, and modified lines amber. Characters that changed within a line get their own highlight.

## Opening a diff

To compare the current file against Git without leaving the editor:

```text
:diff
:diff master
:diff HEAD~3
```

`:diff` opens a read-only historical buffer on the right and keeps your current
buffer on the left, including unsaved edits, selections, and undo history.
The initial comparison revision is `HEAD`. An optional branch, tag, commit ID,
or revision expression changes the comparison base for the current repository.
Running `:diff` again refreshes the existing comparison instead of opening more panes.
Files absent from the selected commit are compared against an empty buffer.

The base is shared by Git gutters, both changed-file pickers, and open
Git diff sessions in the same repository:

```text
:diff-base master
:diff-base
:diff-base HEAD
```

With no argument, `:diff-base` reports the current base. The setting lasts for
the editor session and survives buffer reloads. It does not check out a branch,
change `HEAD`, or modify the Git index. Other repositories keep their own bases.
The picker compares saved files on disk, including staged and untracked files;
gutters and side-by-side comparisons also include unsaved buffer edits.

For example, use `:diff-base master`, then select a file with `Space g` to open
its comparison automatically. Your bindings for `goto_prev_change` and `goto_next_change` work in
the comparison. To open the comparison with `Space D`, add:

```toml
[keys.normal.space]
D = ":diff"
```

`Space g` runs `changed_file_picker_diff`, opening the comparison automatically.
`Space G` runs the original `changed_file_picker`, opening files without starting
a comparison or jumping to the first change. Both commands are also available
from the command palette (`Space ?`). The experimental Debug menu has moved to
`Space B`.

The diff picker opens the working buffer on the left and its Git comparison
base on the right. Newly opened buffers jump to the first change. Buffers already
loaded in the editor are not automatically repositioned; if the buffer is
visible, ordinary picker selection reuses that view. Picker split actions still
open a new view. The comparison follows `:diff-base`, and includes unsaved edits
in existing buffers. Files without textual changes stay at their initial position.

`:diff-off` closes the historical pane and returns to your working buffer.
Opening another file in either paired view also ends the Git comparison.
The historical buffer cannot be edited or written, even with `:write!`.
Use `:diffget` from the working buffer to restore a hunk from the selected revision,
or `:diffput` from the historical buffer. These changes can be undone normally.

To compare two files independently of Git, use the commands below.

From the command line:

```sh
hx --diff file1 file2
hx -d file1 file2
```

From inside the editor, with two file paths:

```text
:diff-open file1 file2
```

To diff two buffers you already have open, run `:diff-this` in each view in turn. Running it in the second view links both into a diff session.

## Navigating

Use `]g` and `[g` to jump between changed hunks, the same bindings that navigate VCS diff hunks.

## Transferring changes

| Command              | Aliases              | What it does                                                                                                      |
| -------------------- | -------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `:diff-put`          | `:diffput`, `:diffp` | Push the hunk under the cursor to the partner buffer.                                                             |
| `:reset-diff-change` | `:diffget`, `:diffg` | In a diff session: pull the hunk from the partner buffer. Outside a diff session: reset the hunk to the VCS base. |

## Ending a diff session

`:diff-off` closes the diff session for the current view. For Git comparisons,
the historical pane is closed. For two-file comparisons, both buffers stay open
as independent documents.

## Resolving Git conflicts

After a merge, rebase, or cherry-pick reports conflicts, open a conflicted file
with `Space G` and run `:merge`. Your editable result stays on the left, including
unsaved edits and any conflicts you have already resolved. The right pane shows
a read-only reference, initially **theirs**. Opening merge mode never regenerates
the result file or changes the Git index.

| Command | Action |
| ------- | ------ |
| `:merge` | Open merge mode for the current conflicted file. |
| `:merge-show ours` | Show Git index stage 2 on the right. |
| `:merge-show theirs` | Show Git index stage 3 on the right. |
| `:merge-show base` | Show the common ancestor, Git index stage 1. |
| `:merge-ours` | Keep the current conflict's ours section. |
| `:merge-theirs` | Keep the current conflict's theirs section. |
| `:merge-both` | Keep ours followed by theirs. |
| `:merge-off` | Close the reference pane, preserving your edits. |

In merge mode, `]g` / `[g` (and any bindings for `goto_next_change` /
`goto_prev_change`, such as `Alt-e` / `Alt-q`) navigate unresolved conflict
markers rather than all differences. Navigation from the reference pane returns
to the result. Place the cursor anywhere inside a conflict in the **result pane**
before accepting a version. Each acceptance is one undoable edit; it removes
the markers, affects only that conflict, and preserves surrounding edits.
You can also edit and remove markers manually. Acceptance uses the current
sections inside the markers, including your edits, rather than replacing the
whole file with an index version. `:diffget` and `:diffput` are disabled in merge
mode to avoid accidentally copying unrelated changes or partial markers.

References come from the actual unmerged index entries, not branch names.
**During a rebase, ours is the branch being rebased onto, and theirs is the
commit being replayed.** The labels always use Git's stage semantics.
`:diff-base` still changes ordinary Git comparisons, but never merge references.
References are captured when merge mode opens; close and reopen it if another
process changes the conflict stages.

This first version supports regular text conflicts with standard, diff3, or
zdiff3 markers, including custom marker widths. Add/add conflicts work, but
have no base reference. Binary files, symlinks, and conflicts with a missing
ours/theirs stage (such as modify/delete) require manual resolution. Rename
and file-mode decisions are not managed by merge mode. Malformed or nested
markers must be repaired manually before automated acceptance can proceed.

Once the result looks correct, `:write`, then explicitly run `git add -- <file>`
in your shell. Continue the merge, rebase, or cherry-pick using Git. Neither
closing merge mode nor removing all markers stages anything or guarantees that
the resulting code is correct. This is not yet a `git mergetool` adapter.

## Theme keys

These scopes apply in diff mode:

| Scope             | Purpose                       |
| ----------------- | ----------------------------- |
| `diff.delta`      | Modified line background      |
| `diff.delta.text` | Intra-line changed characters |
| `diff.minus`      | Deleted line background       |
| `diff.plus`       | Added line background         |

These scopes apply to the VCS diff gutter (the bar to the left of line numbers showing uncommitted changes), not diff mode:

| Scope                 | Purpose                          |
| --------------------- | -------------------------------- |
| `diff.delta.conflict` | Merge conflict marker in pickers |
| `diff.delta.gutter`   | `▍` bar for modified lines       |
| `diff.delta.moved`    | Renamed or moved file in pickers |
| `diff.minus.gutter`   | `▔` mark for deleted lines       |
| `diff.plus.gutter`    | `▍` bar for added lines          |
