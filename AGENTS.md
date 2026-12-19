# AGENTS.md

## Workflow

Work is tracked with `tk` tickets (stored in `.tickets/`, **not git-tracked**; see `tk help`).

1. **Pick a ticket**: `tk ready`, then `tk show <id>` and `tk start <id>`.
   No ticket for the work? `tk create "title"` first.
   **Exception:** "meta" tasks (e.g. rethinking the backlog) need no ticket; just proceed.
2. **One ticket = one worktree + branch**, never work on `main` directly:
   `git worktree add .worktrees/<id> -b <id> main`
   Run this from the repo root. Several agents may work at once, so stay in your own worktree.
3. **Implement** inside that worktree. Small, focused commits.
4. **Finish**: `tk close <id>`, then keep history linear. Rebase onto `main` and fast-forward merge:
   ```
   git -C .worktrees/<id> rebase main
   git merge --ff-only <id>        # run from the main worktree
   ```
   No merge commits. Squash/fixup noise commits during the rebase.
5. **Clean up**: `git worktree remove .worktrees/<id> && git branch -d <id>`.

## Rules
- Don't commit `.tickets/`.
- Don't merge or push without the user's go-ahead.
- Found unrelated work? `tk create` a new ticket, don't widen the current one.
- Comments in code are forbidden.
