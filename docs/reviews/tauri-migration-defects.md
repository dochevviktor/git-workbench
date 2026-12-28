# Known defects and differences after the Tauri port

What is known to be wrong, different or unverified after the move from Electron to Tauri, compiled from the work packages' reports.
"Seen" means observed in the running original or the port, "by reading" means not reproduced; "e2" and the like name the work package whose report the item comes from (table at the end).

## Known defects kept from the original

Items without "seen" or "by reading" are those where the report does not say. A few lines are limits that remain in the port itself, not faults taken over from the original.

### Opening and sessions

- **Data loss:** If saving migrated tab settings fails because a file is missing, the workspace is reset to empty (a2, by reading).
- **Data loss:** Two damaged settings files set aside in the same millisecond get the same name, and the second replaces the first (a2, by reading).
- Two repositories opened at the same moment can together pass the tab limit (b10, by reading).
- When saving tab or fetch settings fails, the error is shown but the change stays and is written by the next save that works (a2, by reading).
- The repository manager's "first commit" date is the smallest text, not the earliest moment, when time zones differ (b10, by reading).
- Every open repository is refreshed every 30 s even when all its folders are watched; possibly intended (a6).
- For a very large folder tree, a refresh during a scan can say "active" although not every folder is watched (a6, by reading).
- Only the first 1,024 folders of a repository are watched; changes elsewhere are noticed only every 30 s (a6).

### History and diffs

- Saving an old version of a file over 8 MiB, or one from a revision that is gone, shows only the generic internal error, not the reason (e1, by reading).
- Saving an old version of a file into a missing folder, or a write that fails, shows only the generic internal error (e1, by reading).
- A saved old version always gets file mode 0600, also when it replaces a file with other permissions (e1, by reading).
- When saving an old version of a file, the repository's other linked worktrees are not protected as destinations (e1, by reading).
- History pages, file histories and blames of all tabs of a window share four places; a fifth request is refused (e1, by reading).
- A history, file history or blame read that hits the 20 s limit is reported as cancelled, not as too slow (e1, by reading).
- The check read made before a blame inspector opens cannot be cancelled; its read ID is ignored (e1, by reading).
- More than 10,000 references are cut without a notice, and about 80,000 exceed the 8 MiB read (e1 and b3, by estimate).
- Cancelling a diff does not stop its short first Git commands; they run to their end (e1, by reading).
- Listing stashes counts as a write, so every history page stops later requests from joining reads that already run (e1, by reading).
- Entries beyond the 105,000th of one folder in a revision cannot be listed (b1, by reading).
- The working diff of a deleted file fails with an internal error when its folder has been replaced by a file (b1 and d1, seen).
- A line history of a file over 8 MiB says "Historical Save As supports files up to 8 MiB.", which names another feature (a5, by reading).
- A blame never reaches its 100,000-line cut; it fails with an output-limit error first, at 80,000 lines for example (a5).
- A quoted path in blame output with an escaped emoji or a missing closing quote is read wrongly (a5).
- The lookup of an LFS payload for an image diff cannot be stopped once it has started; it ends after at most 20 s (b1).

### Staging, commit and stash

- **Data loss:** Dropping a stash uses its position in a list read earlier; if another program adds a stash in between, a different stash is deleted (e2, by reading).
- **Data loss:** Aborting a stash application overwrites an edit in a file marked assume-unchanged that the stash contains, even after Git refused the stash (c3 and e5, seen with real Git).
- **Data loss:** Aborting a stash application can remove an index entry that was there before, if its file was not on disk (a3, by reading).
- "Save all" as a stash fails with "pathspec did not match" when a rename or a deletion is staged (d1 and e2, by reading; the Git command was run).
- "Save all" with a copied file also stashes the changes of the file it was copied from (e2, by reading).
- "Save all" with thousands of files fails, because every path is a command-line argument and the system's limit is exceeded (e2, by reading).
- When a stash was made but a later step failed, "Save all" can still say "Git could not save those changes as a stash." (e2, by reading).
- When Git had nothing to stash, the message says "Saved stash" with the name of an older stash, or a generic failure if there is none (c3 and e2, by reading).
- A stash beyond the newest 100 "no longer exists" for the application (e2, by reading).
- With 100 or more stashes, a rename always ends with "The stash was renamed, but the list changed …" and leaves a duplicate (e2, by reading).
- If Git refuses to apply a stash without changing anything, the worktree stays in a pending "stash" state until Recovery's Abort (e2, by reading).
- Pop: when the drop fails or the list changed, the operation is shown as failed although the stash was applied (e2, by reading).
- A stash failure is called a conflict when the word "conflict" or "unmerged" appears anywhere in Git's output, a file name included (e2, by reading).
- A stash action that is cancelled or times out is reported so without checking whether the stash was already made or applied (e2, by reading).
- Nothing checks for edits hidden by assume-unchanged or skip-worktree before "Save all" or before a stash is applied (e2, by reading).
- When files were staged, unstaged or discarded but the status read afterwards fails, the change is reported as an error (e2, by reading).
- Problems in the steps after a commit are not shown and, in the port, not logged either (e2 and c1, by reading).
- A cancellation or the output limit that arrives after Git made the commit shows a cancelled or failed commit, with no hint that it may exist (c1 and e2).
- "Stage all" is refused as an invalid request, and nothing is staged, while an untracked nested repository is listed (d1 and e2, by reading).
- If a selected-files stash was saved but could not be cleaned up, the operation reads as failed instead of "saved" (e2).
- No more than 100 files can be discarded at once: "Select between 1 and 100 tracked files." (d1).
- A discarded file whose line endings or content Git converts comes back from Recovery as Git stores it, for example CRLF as LF (d1, seen).
- A Recovery copy that is no longer needed stays behind when the check after saving finds a change (d1).
- A file that changed type cannot be selected by hunk (d1).
- A partial stash, or one of only staged deletions, needs a configured Git identity, while `git stash` has a fallback (d1).
- If the message of the current commit is over the length limit, the commit composer cannot open (c1, seen).
- When any commit hook exists, every unrecognised commit failure, a full disk for example, is blamed on a hook and skipping hooks is offered (c1).
- If the commit at `HEAD` has a date Git cannot interpret, the commit composer does not open (b3, seen).
- If the commit at `HEAD` is dated before 1970, amending is blocked with "The current commit could not be read." (b3, seen).
- If recording a stash application fails at the last step, a temporary file stays in the Git folder (a3, by reading).

### Branches, tags, worktrees and submodules

- **Data loss:** Updating a submodule overwrites an ignored file in it that the new commit tracks, without a warning (b4, confirmed with Git alone).
- **Data loss:** An edit to a file marked assume-unchanged or skip-worktree, made between the check and a worktree's removal, is lost (b5).
- Cancelling during the submodule update after a finished checkout reports the checkout as cancelled; stashed changes stay in Recovery (e3, by reading).
- If Git refuses a checkout with "stash" or "discard", the saved changes stay in Recovery although nothing was checked out (e3, by reading).
- Cancelling after the saving step leaves the changes in Recovery without a checkout; the operation only reads "cancelled" (e3, by reading).
- Cancelling just after a completed checkout reports it as cancelled, and the saved changes are not reapplied (e3, by reading).
- If saved changes cannot be reapplied for a reason other than a conflict, the operation fails although the checkout completed (e3, by reading).
- When several branches are deleted and Git refuses one, the result is "blocked" for all although the others are gone (e3, by reading).
- A checkout that was cancelled or timed out is reported without checking which branch is now checked out (e3, by reading).
- A Git failure while comparing a submodule shows as an internal error (e3, by reading).
- Tabs of a removed worktree close only after Git removed the folder; a read running there meanwhile fails with Git's error (e3, by reading).
- The operation title quotes the old or remote name for a rename and a remote checkout, and quotes "3 selected" like a name (e3, by reading).
- Opening or comparing a submodule refreshes the session twice, and removing one reads the whole submodule list twice (e3, by reading).
- The removal dialog of a worktree shows how many paths are changed, not which; hidden edits are counted but not named (b5).
- The worktree list stops at 1,000 without saying so, and the current worktree can be among those left out (b5).
- A later edit to a file whose name is not UTF-8 does not make the review before a removal expire (a3 and b5, by reading).
- Adding a submodule that fails after cloning leaves the clone in place; the port says so (b4).
- A failed update of a submodule with an `ext::` URL leaves that URL in `.git/config` (b4).

### Fetch, pull, push and clone

- A clone is trusted without asking the user (e4, by reading).
- The clone command shown is not the one that runs (e4, by reading).
- A failed or cancelled clone leaves its partly written folder, and a retry under the same name is refused as existing (e4, by reading).
- "Test connection" of a configured remote does not check its URL against the transport rules; only `ext::` is switched off (e4, by reading).
- A push review that ends after its tab was closed drops all reviews of that window and repository, also those of a reopened tab (e4, by reading).
- A failure to read the current branch before a push is planned shows as an internal error (e4, by reading).
- A branch beyond the first 10,000 cannot be pushed; it is refused as no longer existing (e4, by reading).
- Every push from a bare repository fails with "This repository has no working tree." (e4, by reading).
- An invalid branch name makes a network operation fail with "Git returned a non-zero exit status." and no explanation (e4, by reading).
- A pull with saved changes that stops in conflicts is a plain failure instead of the conflict state (e4, by reading).
- A push that completed is reported as failed when writing the upstream setting fails afterwards (e4, by reading).
- The transport check reads only the fetch URL; a push or remote-branch deletion goes to the push URL unchecked (e4, by reading).
- A configured URL with embedded credentials is refused with the "will not run the configured transport" message (e4, by reading).
- Fast-forwarding the checked-out branch ignores the local-changes options; colliding changes fail it with only the exit-status message (e4, by reading).
- A pull into a named branch while no branch is checked out is titled "Pull 'null'" (a4, by reading).
- Pushing a local branch that does not exist says "The remote branch moved since it was last fetched…" (a4, by reading).
- A remote address such as `example.test:team/repo.git` is refused, while the same address with `git@` is accepted (a4, by reading).
- Any URL with a one-letter scheme, such as `x://y`, is accepted as a remote (a4, by reading).
- Addresses that are not valid URLs, such as `https://exa mple.test/repo.git`, are accepted as remotes (a4, by reading).
- An empty answer from Git in a push preview is shown as 0 replaced commits (a4, by reading).
- A fetch setting for a 101st remote of a repository is dropped silently (a2, by reading).
- A fetch setting for a 1,001st repository makes the settings file unreadable, and it is set aside at the next start (a2, by reading).
- While an automatic fetch starts, another background operation of the same repository can be taken for it (a6, by reading).

### Merge, rebase, cherry-pick, recovery and patches

- **Data loss:** Aborting or skipping a rebase overwrites any edit in a file marked assume-unchanged (c3 and e5, seen with real Git).
- **Data loss:** A real merge that Git refuses overwrites edits in files marked assume-unchanged while it restores its state (c3 and e5, seen with real Git).
- **Data loss:** Saving a patch writes straight onto the chosen file: a failed write leaves a partial file, and a symbolic link is followed (e5, by reading).
- The patch save does not keep the destination out of the working tree or `.git`, and sets mode 0600 only on a file it creates (e5, by reading).
- The merge or rebase preview shows the generic internal error when the source no longer exists or Git fails (e5, by reading).
- Copying a patch shows the generic internal error for a missing commit or stash, a merge without a chosen parent or a too large patch (e5, by reading).
- A copied patch has no size limit of its own for the clipboard (e5, by reading).
- The patch save dialog opens before the repository is checked, so a closed tab or bare repository is refused only afterwards (e5, by reading).
- A failed patch save can show the raw system error, with the file's path (e5, by reading).
- Every failed `git apply` gets the same message about conflicts, whether part of the patch was applied or none (e5, by reading).
- When applying a patch times out or is cancelled, the operation does not say what was applied (e5, by reading).
- In Recovery, a Continue that stops at the next conflict is not reported as a conflict (e5, by reading).
- A Recovery action that completed, but whose saved changes could not be applied again, is reported as failed (e5, by reading).
- One patch preview refreshes the repository four times and reads the status three times (e5, by reading).
- After a checkout made outside the application, the title of a rebase or reset names the old branch (e5, seen).
- A merge stopped while Git is still writing files leaves some of them as unstaged or untracked changes (d2).
- After a rebase stopped while writing files, Git's own abort leaves new files it had already written as untracked (d2).
- When a merge or rebase is cancelled, the message about what it left behind appears only in Activity's output (d2).
- With `rerere.autoUpdate`, a stop with every conflict already resolved reads as "could not complete" instead of conflicts (d2, by reasoning).
- A cancelled hard reset is not rolled back: index and files are replaced but the branch has not moved; the Recovery copy exists (d3).
- Files that differ only in the case of non-ASCII letters are not seen as obstacles to a reset, pick or revert (d3, by reading).
- A merge preview against a commit that does not exist says "Merge will cause conflicts." instead of "unknown" (a3, seen).
- The path check of a patch's header does not decode all of Git's escapes; Git's own names are still checked (a5, by reading).
- An empty line that lost its leading space makes later file headers of a patch skip the header check (a5, by reading).
- A mailbox patch series that repeats an identical edit previews as clean; not clearly a defect (a5).

### Conflicts

- The conflicts view fails when merge state such as `MERGE_HEAD` cannot be read safely, or with more than 1,000 conflicted files (c2).
- The reason why a conflicted file cannot be resolved here is shown only after "Resolve and Stage"; the choice buttons stay enabled (c2).
- A conflict from a no-commit cherry-pick is always labelled "Cherry-picked 'selected commit'" (b0).

### Interactive rebase

- Previewing autosquash after the repository changed says "Git could not read the interactive rebase plan." and not to review it again (d4 and e5, by reading).
- If a dependent branch is locked when a rebase that updates it ends, the outcome says "paused" although the branch was rewritten (d4, checked with Git).
- An "edit" step after a dropped or reordered commit reads as "ready to continue", so the composer blocks the amend it stopped for (b0 and d4, seen).
- One commit with an unusual date, for example before 1970, makes the whole rebase plan fail (b3, seen).
- With more than 100 backups, or one unreadable one, listing, cleaning up and dismissing rebase backups all fail (a3, by reading).
- A rebase backup folder without its record is never cleaned up, so its plan and messages stay (a3, by reading).
- Appending to a commit with an empty message produces a message that starts with two blank lines (a3, by reading).
- An amend made outside the application that changes only the committer or dates still reads as "needs amend" (b0).

### Hosting accounts and pull requests

- A browser that does not open for a pull request shows only the generic internal error (e7, by reading).
- A failure to read the remote's URL for a pull request shows only the generic internal error (e7, by reading).
- A pull request for a branch beyond the branch list's limit is refused as if the branch did not exist (e7, by reading).
- A token renewal that takes longer than five seconds at quit is stopped, and the account needs a new authorization (b7).
- The user is not told that an account's renewed credential could not be saved yet (b7).
- Replacing a credential during a notification check can pause the account's checks until a manual refresh (b7, by reading).
- After 20 remembered credentials, an invalid request for a later page makes another browsing session start over (a7, seen).
- A Bitbucket workspace named `.` or `..` is accepted and changes the request's path; no token leaks (a7, by reading).

### AI

- Configuring or disabling AI is not announced, so other windows show the old state (e6, by reading).
- An AI preview or send is refused while any operation runs in the repository, although neither changes it (e6, by reading).
- If an AI preview or send is the window's first request, the answer can be "The owning window has closed." (e6, by reading).
- After a setup is cancelled while its file dialog is open, new AI setups in every window are refused until the dialog is answered (b8).
- An Ollama catalogue with more than 1,000 models is refused as a whole (a8, by reading).

### Custom commands and external tools

- **Data loss:** An external tool still open after 300 s is stopped; a longer editor or merge session loses its temporary files and its saved merge (d6, seen).
- **Data loss:** A merge tool that saves and then exits with an error status has its saved result discarded (d6, seen).
- **Data loss:** A tool that hands over to a running instance returns at once: its files are deleted while open, and the merge is read before it is saved (d6, by reading).
- **Data loss:** A tool that prints more than 64 KiB is stopped ("Output limit reached (64 KiB)."), also a graphical one in the middle of a session (d6, seen).
- **Data loss:** If the tool leaves a folder that cannot be removed, a completed run fails, a saved merge included, and the folder stays (d6, seen).
- **Data loss:** In an unstaged diff the tool gets a copy of the working file; what the user edits there is discarded without notice (d6, by reading).
- **Data loss:** Exporting custom commands overwrites the chosen file in place, so a failed write leaves it cut off; mode 0600 applies only to a new file (e6, by reading).
- A merge tool that exits normally without saving returns the unchanged file, conflict markers included, as "ready for review" (d6, seen).
- If the conflict changes while a merge tool is open, its result is ignored later without a message (d6, seen).
- Merge output over 2 MiB is refused with "External tools support regular files up to 8 MiB.", the wrong number (d6, seen).
- A merge tool that deletes its output file gives a raw system error as the message (d6, seen).
- While an external tool is open, every other change to the repository waits and any second operation is refused (d6, seen).
- A staged deletion cannot be shown in a diff tool: "The selected file is no longer available." (d6, seen).
- A text conflict that is not UTF-8 is refused for a merge tool as "binary or submodule" (d6, seen); so is one over the size limit (by reading).
- A file after the 10,000th change of a commit cannot be shown in a diff tool, though an editor opens it (d6, seen).
- A missing program, a folder and a file that may not be executed all give the same message (d6, seen).
- A tool name without `/` in a hand-edited settings file is checked in the working directory but started through `PATH` (d6, seen).
- An editor is refused for a working file over 8 MiB although it is given the file itself (d6, by reading).
- The copy given to a tool keeps the file's own name, which can contain a line break or control characters (d6, seen).
- The folders for each side of a comparison are created with the default mode; only the 0700 parent protects them (d6).
- A terminal tool cannot be asked for Git credentials, and `XAUTHORITY` is not passed on to tools (d6, by reading).
- The repository name and text the user typed can begin with `-` and reach a custom command's program as an option (b9).
- Inside a Bash custom command, programs are found through `PATH` as it is, relative entries included (b9).
- Stopping a command could in theory signal another process that has since received the same process or group number (b9, by reading).
- A command that is not waited for stays in the application's session, so systemd may end it with the application's unit (b9).
- Saving a 101st custom command shows only an internal error; only the import explains the limit (a2, by reading).

### Git LFS

- The message asks for Git LFS 3.8 or newer although 3.7.1 works (b2, b10 and e6, seen).
- Any LFS initialization failure whose output contains "not found" is reported as "Git LFS is not installed." (e6, by reading).
- Saving LFS content to a file blocks all other changes to the repository for the whole download (e6, by reading).
- The LFS save dialog opens before the repository is checked, so the user can choose a file and then be refused (e6, by reading).
- A link inside the working tree, or a folder, in place of an LFS file is shown as "missing" (b2).

### Settings, signing, statistics, bisect, lean branching and Git-flow

- **Data loss:** A commit that another program adds to a Git-flow topic just before the finish deletes it would lose its branch (d5).
- With four statistics reads running, a repeated request for one of them is refused instead of replacing it (e8, by reading).
- A statistics read stopped by its time limit says "The Git operation was cancelled." (e8, by reading).
- Statistics, repository settings and signature checks are refused while an operation runs, although they only read (e8, by reading).
- In settings and signing, a missing Git, a timeout or an existing `config.lock` shows as an internal error (e8 and b6, by reading).
- A Git failure in a bisect is not translated into a readable message (e8, by reading).
- A commit subject with an unusual line separator followed by Git's "first bad commit" text could be read as the bisect result (c1, by reading).
- A bisect cannot be aborted here while there are local changes, and one with custom terms not at all; probably intended (c1).
- A tag the user deletes while a Git-flow finish is stopped is created again on Continue (d5).
- The note about branches left out of the Git-flow view ("Not shown: …") is not displayed (d5, by reading).
- With an incomplete Git-flow configuration, the Initialize dialog cannot fill in the values already stored (d5, by reading).
- The message that a signed object has a different type is never shown; the user sees an internal error (b6, by reading).
- Saving signing settings can leave the configuration file with fewer permissions than before (b6, by reading).
- Statistics fail with the 12,000-month message when a commit's year is outside 0000 to 9999 (b6, seen).
- One configuration value over 4,096 characters, a long `user.name` for example, keeps the Preferences dialog from opening (b6, by reading).
- An empty `HOME` or `XDG_CONFIG_HOME` is used as a relative path, unlike in Git (b6, by reading).
- An issue rule stored as an empty text is treated as no rule, without an error (b6, by reading).

### Credentials and security

- After signing out of an account for a path on a server, its repositories get the credential of an account for the whole server (b7).
- A folder path such as `lab/project/`, which names no repository, is still answered with the account's own credential (b7).
- After one failed read of the trust file, nothing is trusted and no change is saved until a restart (a1, by reading).
- The trust file may be written larger than the 2 MiB that can be read back, and the next start then refuses it (a1, by reading).
- A damaged file with the selected Git program blocks every later save until it is deleted by hand; may be intended (a1).
- The trust check of an unregistered folder reached through a symbolic link can look at a different folder (a1, by reading).
- An answer over the credential helper's size limit can still be accepted if the part received is complete (a1, by reading).
- A window could listen to events addressed to another window; all windows run the same trusted page (shell).

### Application shell and windows

- If the process's working directory has a folder with the suggested file name, the save dialog opens in it and suggests no name (e1, by reading).
- A failed save of the window position leaves its temporary file behind (a2, by reading).
- A passing read error on the saved window position sets the file aside, as if it were damaged (a2, by reading).
- An event sent in the first moments of a page can arrive before the page listens and is then lost (shell; not seen).

## Defects of the original that the port no longer has

The Rust backend behaves correctly here; the lines describe what the original did, or what is better now.

### Opening and sessions

- A window that was closed could get the default workspace's tabs back, kept until the application quit (b10, by reading).
- A read still running for a replaced tab could answer for the new tab (b10, by reading).
- Reordering tabs of a window that was just closed gave an internal error (b10, by reading).
- One commit dated before 1970 or without a date made the repository manager's overview fail (b10).
- An invalidation could still be sent after the application had shut down (b10).
- After a repository's parent folder was deleted and created again, changes were seen only every 30 s (a6, by reading).
- A folder replaced by one with the same inode number was no longer watched (a6, by reading).

### History and diffs

- Closing a tab ends its running diffs; reloading a window ends its diffs and investigations (e1).
- A read that finishes after its tab was closed says that the tab was closed (e1, e5).
- One unusual commit date made the history page, file history or blame fail (b3 and a5).
- A stash without a message, or with a very long one, made every history page fail (b3).
- More than 10,000 references, very long commit text or more than 128 parents made history pages fail (b3).
- A cancelled count of commits ahead and behind was ignored (b3).
- A stash whose text outgrew the limit once decoded failed instead of saying that it is too large (b3).
- A missing commit was described with the wording for a missing stash when saving its patch (b3).
- Image files whose signature differs in one bit were taken for that format (b1).
- An SVG with a style sheet instruction was displayed (b1).
- Images with a zero or negative size were called too large (b1).
- A cancelled read of a binary file's size was ignored, and an unknown size was shown as 0 bytes (b1).
- An LFS image that could not be looked up made the whole diff fail (b1).
- Opening a file that a revision does not have gave a raw Git error (b1).
- A large diff that is not UTF-8 failed instead of saying that it is too large (b1).
- For a renamed image without changes, Git ran more often than needed (b1).

### Staging, commit and stash

- Discarding `n*.t` also discarded `notes.t`, because names were treated as patterns (d1, seen).
- Discarding a deleted file destroyed an untracked folder in its place, without a Recovery copy (d1, seen).
- With `submodule.recurse=true`, a discard wiped uncommitted work in a submodule (d1, seen).
- A stale selection is named as such when a discard is previewed or selected files are stashed, not as a generic failure (e2).
- A stash save that made the stash but failed afterwards shows the service's own message (e2; see the "Save all" item in the first list).
- A hunk could be staged, unstaged or discarded at the wrong copy of repeated lines (d1, seen).
- Stashing a staged hunk of a file edited again removed the wrong copy from the working tree (d1, seen).
- Staging a submodule that is only changed inside reported success although nothing was staged (d1, seen).
- Selections beside a last line without a line break joined two lines or failed (d1, seen).
- Staging a hunk of a file that is not UTF-8 wrote replacement characters into the index (d1, seen).
- `diff.noprefix=true` staged a hunk of `dir/f` into `f`; `diff.suppressBlankEmpty=true` made selections fail (d1, seen).
- A failing `post-checkout` hook made a finished discard look failed (d1, seen).
- On a branch without commits, one file edited after staging made the whole unstage fail (d1, seen).
- Unstaging a copy also unstaged the changes of the file it was copied from (d1, seen).
- One file name that is not UTF-8 made "stage all" fail (d1, seen).
- Selecting one line of a symbolic-link change produced a wrong link target (d1, seen).
- Stashing selected files failed when one was a staged rename or deletion (d1, seen).
- Stashing selected files reported failure although the stash existed, and success when there was nothing to save (d1, seen).
- The default stash message could exceed 512 characters (d1, by reading).
- A failure half way through staging 10,000 files could leave part of them staged (d1).
- A discard that changed nothing, and files Git refused to stage, are now reported as such (d1).
- Recent commit messages without a body were partly missing from the composer's list (c1, seen).
- A commit that was made was reported as failed when its derived subject was too long (c1, seen) or a later step failed (by reading).
- More than 1 MiB of recent messages, or one over-long message, kept the commit composer closed (c1).

### Branches, tags, worktrees and submodules

- Checking out a branch named `-f` silently discarded local changes and reported success (c4).
- "Stash" or "discard" at a checkout reset an edited assume-unchanged file without saving it; the port refuses first (c3 and e3).
- If changes vanished before they were stashed, the user's own older stash was applied and dropped instead (c3, seen).
- A stash added by another program could be dropped in place of the automatic one; it is now put back (c3, by reading).
- Removing a submodule without force deleted edits hidden by assume-unchanged or skip-worktree (b4, by reading).
- Removing a worktree without force deleted edits hidden by assume-unchanged or skip-worktree, without a warning (b5, confirmed with Git).
- Creating a worktree from a branch named like an option, `-Bfeature` for example, moved another branch (b5, confirmed with Git).
- A checkout that completed was reported as failed because of a failing `post-checkout` hook, and stashed changes were not reapplied (c4).
- Listing references was slow in large repositories, because Git opened every object (c4, measured).
- The note about submodules added to a checkout's result could exceed the 512-character limit (e3).
- Adding a submodule at a path beginning with `-` skipped Git's checks and left an unusable entry (b4, seen).
- A crafted submodule path with a line break made Git run in a neighbouring repository (b4, seen).
- A hostile repository could clone any local repository through a nested submodule (b4).
- Updating a submodule named `lib*` also moved `library`, which was not selected (b4).
- A submodule URL with a password was accepted and written to `.gitmodules` (b4).
- A completed submodule action was reported as failed because of a hook, a nested submodule or a failed re-read (b4, seen for the hook).
- One submodule with over 10,000 changed or ignored files, or a damaged one, made the whole list fail (b4, seen).
- The submodule list failed in repositories with more than 4 MiB of file listing (b4).
- Removing a submodule that is not checked out was refused as if it had changes (b4).
- A renamed file with a crafted old name could falsify a submodule's status (b4).
- One commit date Git cannot print made a submodule comparison fail (b4).
- A completed worktree creation or removal was reported as failed because of a hook, a long path or much output (b5).
- Reasons for a failed worktree action were read from words in the output (b5).
- The first letter of a new worktree's name was dropped in the check when its parent is the root folder (b5, by reading).
- A worktree created below a linked folder got an ID that matched no listed worktree (b5).
- A worktree with a large ignored folder such as `node_modules` could never be removed here (b5).
- Worktrees after the first 1,000 were not seen by the safety checks (b5).

### Fetch, pull, push and clone

- A connection test whose tab closed first ended with a programming error's text (e4).
- Push reviews were kept when the window reloaded (e4).
- A fetch that took longer than the interval kept the processor busy until it ended (a6, by reading).

### Merge, rebase, cherry-pick, recovery and patches

- A hard reset silently replaced edits in files marked assume-unchanged; it is now refused (d3).
- Patch previews were kept when the window reloaded, up to 16 for ten minutes (e5, by reading).
- A pick or revert of a commit with a very long subject stashed the changes, failed, and made Recovery unreadable (c3, seen).
- A Recovery preview could list more than 10,000 paths, which the window refuses (c3, by reading).
- A Recovery document that could not be replaced left its temporary file behind (c3, by reading).
- A saved copy or rebase backup whose reference was gone could never be dismissed (c3, seen).
- A merge or rebase that completed was reported as failed when the saved changes did not apply again (d2).
- A merge stopped before it was recorded left staged changes that would be committed without recording a merge (d2).
- A merge or rebase with nothing to do did not say so; now "already up to date" (d2).
- Conflicts were recognised by words in Git's or a hook's output; now by the index (d2, d3, d4).
- A completed cherry-pick or revert was reported as failed when the saved changes could not be reapplied (d3).
- A cherry-pick, revert or reset that changed nothing claimed success, or a conflict (d3).
- The check for obstacles ignored `core.ignorecase` (d3, by reading).
- A no-commit pick or revert with stashing did not say where the user's own changes are (d3).
- A stopped or refused revert, or a cherry-pick stopped early, left staged changes that nothing could abort (d3).

### Conflicts

- When staging a chosen side failed, an edit made meanwhile by another program was overwritten (c2).
- A conflict below line 100,000 of a file made the whole conflicts view fail (c2).
- Resolving a file whose name is not UTF-8 created and staged a file under a wrong name (c2).
- The process's umask changed the mode of a replaced file (c2).
- A conflicted name with a line break, or an invalid path, made the whole conflicts view fail (c2).
- A conflicted file behind a link or that cannot be read made the whole view fail (c2).
- A resolution that was staged was reported as failed when the next state could not be read (c2).

### Interactive rebase

- A completed interactive rebase was reported as failed when the saved changes did not apply again (d4).
- A rebase backup could be recorded without its reference and then never be dismissed (d4).
- Each refused start left a backup, and at 100 backups no plan could be opened (d4).
- A commit message containing the byte 0x1E kept a rebase plan from opening (d4).
- A stopped rebase mentioned saved changes in Recovery although none had been saved (d4).
- Writing an invalid rebase backup record broke every later listing (a3).

### Hosting accounts and pull requests

- A renewed GitHub token was lost when quitting or when it could not be saved, so the account needed a new authorization (b7 and e7).
- A credential request for an impossible address, such as `github.com:99999`, failed with an internal error (b7).
- A reader of a new credential could be told that the old credential's renewal was cancelled (b7).

### AI

- A running model discovery blocked an AI setup in another window (b8).
- "Too many AI requests" also used up the preview, so it could not be sent again (b8).
- One of the Git commands behind an AI preview ran without a time limit (b8).
- One bad entry made the whole list of Ollama models fail (a8).

### Custom commands and external tools

- A branch, file or submodule name beginning with `-` could reach a custom command as an option; the preview is now refused (b9).
- With a relative `PATH` entry, a custom command could start a program planted in the repository (b9).
- Messages of a stopped command did not say that changes already made are not rolled back (b9).
- A chosen input file that could not be read was reported as not existing (b9).
- An untracked file or folder with a crafted name could pass as a submodule or file for a custom command (b9).
- The "wait for exit" setting of a custom command was ignored (b9).

### Git LFS

- The `lfs.storage` setting was resolved differently from Git LFS (b2).
- In a linked worktree, LFS content was looked up in a folder where Git LFS keeps nothing (b2).
- An LFS transfer's progress phase was wrong when a remote or file was named "push" (b2).
- A deleted LFS file was shown as "unavailable" instead of "missing" (b2).

### Settings, signing, statistics, bisect, lean branching and Git-flow

- A failing `post-checkout` hook stopped a Git-flow finish at the same place every time (d5, seen).
- With merge options in `.git/config`, a Git-flow release could be tagged on a commit that was never merged (d5, seen).
- A tag named like a destination branch blocked continuing a Git-flow finish after a conflict (d5).
- A Git-flow tag prefix beginning with a dash was accepted, and finishing a release then failed (d5, seen).
- A Git-flow prefix plus name over 255 characters made every later Git-flow read fail (d5, seen).
- Finishing a pushed topic with newer local commits stopped at the last step for good (d5).
- One unusable branch name, or more than 1,000 topics, made the whole Git-flow view unreadable (d5).
- An interrupted Git-flow initialization could not be repaired, or silently lost its tag prefix (d5).
- A tag message with very many control characters left a Git-flow finish that could be neither continued nor stopped (d5).
- Lean Branching reported a start as failed, and stopped a finish, because of a failing `post-checkout` hook (d2).

### Credentials and security

- A read outside a trusted action could receive the result of an identical trusted read, and the reverse (a1, by reading).
- An empty password put "<redacted>" between all characters of Git's output (a1).
- A later malformed credential request replaced the account's own error message (a1).
- On Windows, the credential session's secret was part of a name any local user can list; the fix is unverified (a1, by reading).

## Where the port behaves differently on purpose

- A byte count after saving a patch or LFS content is always grouped with commas; the original used the system's locale (e5, e6).
- System errors have Rust's wording, for example "Permission denied (os error 13)" instead of "EACCES: permission denied, open '…'" (d6, e5).
- For a destination without a file name, saving an old version always says "Choose a regular destination file without links." (e1).
- On Windows, the file name suggested by the save dialog is also cut at a backslash (e1).
- Text cut at a length limit never ends in half a character (b9, c1, c3, c4, d3, d5, e2).
- After stashing chosen paths, the new stash is found by the commit ID the save returned, not by reading the list (e2).
- A network operation refreshes the session once, where the original did it up to three times (e4).
- The remote list after a remote action, or after changing automatic fetch, is read from Git fewer times (e4).
- Opening a pull request looks the tab up once instead of twice (e7).
- Quitting waits for a token renewal under way (e7).
- Reloading a window drops its custom-command preview (e6).
- An AI preview whose tab closes at the last moment answers "not open" and is dropped (e6).
- A statistics read looks its session up a second time, so a tab closed in between leaves nothing running (e8).
- The temporary folder of an external tool is also removed when its run is abandoned (d6).
- Tool and command programs without `/` in their name are looked up only in the absolute folders of `PATH` (b9, d6).
- A process that left the group and still holds the output is waited for one second only; the original waited as long as it lived (b9, d6).
- A command runs in its own process group, not in its own session (b9).
- A custom command that is not waited for returns "Started." at once and is not stopped when the application ends (b9).
- A dashed name is refused for a custom command wherever its placeholder is used, `--path=${file}` included (b9).
- A literal `^` in the path of a custom command's URL is written `%5E` (b9).
- A URL host with roughly 1,000 or more non-ASCII characters is refused as invalid (b9).
- A NUL character in a command argument gives a failed result instead of an exception (b9).
- A failed proof that the saved copy is the one just made stops the action: "Local changes changed after the preview. …" (c3).
- Titles in Recovery are cut to 512 units (c3).
- References are listed with three Git commands instead of one; small repositories are 0.2–0.4 ms slower (c4).
- In a damaged repository, a branch that points at a missing object may still be listed (c4, not tested).
- Checkout, single delete, rename and set-upstream of a branch whose name begins with a dash are refused, with the Git command to use (c4).
- Staging uses `git update-index` instead of `git add`, in one step (d1).
- The staging preview shows `a/` and `b/` prefixes whatever `diff.*` is configured (d1).
- Discarding a submodule, a conflicted file, a `git add -N` file or a name that is not UTF-8 is refused (d1).
- Stashing part of a staged file is refused when that file has an edit Git was told to ignore (d1).
- A new file in the place of a stashed staged deletion stays where it is and then shows as modified (d1).
- Conflicted files are sorted without regard to case, then by character code; this can change which file is selected first (c2).
- A conflict result containing half a character is refused as invalid instead of being written with a replacement character (c2).
- A chosen side always gets mode 0644 or 0755, whatever the umask (c2).
- A stopped merge is rolled back only when that cannot touch other staged work; otherwise the message says what may still be staged (d2).
- An empty no-commit revert ends Git's revert state, so that it does not block the next operation (d3).
- An over-limit rebase plan is refused before Git starts, not by the editor (d4).
- A refused rebase start takes its backup branch back (d4).
- Git-flow merges override `--no-commit` and `--squash` from the branch configuration (d5).
- Git-flow names that begin with a dash, contain a control character or exceed 255 characters are refused (d5).
- Git-flow deletes a finished topic with `--force` after checking itself that it was merged; the upstream plays no part (d5).
- A Git-flow finish does not start when its tag message is too long to be saved with it (d5).
- Accounts saved by the Electron version, if their file is used, stay listed but cannot be unlocked; they need a new token (a7).
- The credential store's first use may show the system's unlock prompt, again after 30 seconds if dismissed (a7, by reading).
- On Linux, any Secret Service provider counts as a credential store; Electron accepted only GNOME's and KWallet's (a7, by reading).
- A retry time from a hosting server is rounded up, and fewer date spellings are understood (a7).
- The poll interval of a notification answer that is too large is not taken over (a7).
- Preference changes for hosting accounts run to their end even if the window stops waiting (a7).
- A renewed token that cannot be saved is used from memory and saved at the next occasion (b7).
- After shutdown has begun, changes to hosting accounts are refused as cancelled (b7).
- An AI preview that expired stays in memory until the next AI request, but cannot be sent (b8).
- An AI agent gets 1 s instead of 300 ms to stop before it is killed, so quitting can take a second longer (a8, b8).
- An AI agent is stopped early only when one output stream passes 512 KiB, not both together (a1, a8).
- Processes an AI agent leaves in the background are not stopped after it ends; the original did (a1, b9, by reading; not a decision).
- "The AI agent stopped accepting input." is never shown; the agent's exit status decides (a8).
- Ollama's two generation requests each get 120 s (a8).
- The folder for an AI agent's request follows `TMPDIR` only, not `TMP` and `TEMP` (a8).
- A new Git program chosen in Preferences is read at the first Git command, not at startup; the effect is the same (b10).
- A window's saved tabs are restored at the same time, in a task shared by all waiting requests (b10).
- With verbose output, two identical commands in a row are listed once (b10).
- Settings files that were set aside are listed in name order (b10).
- Dates in the repository manager show UTC as `Z` instead of `+00:00` (b10).
- Names outside ASCII sort by character code: `é` comes after `z` (a6, b3, b4, b6, c2).
- A date Git cannot interpret is shown as 1970-01-01 (b3, b4, a5).
- History keeps at most 10,000 references, 128 parents and shortened text instead of failing; the list can differ between pages (b3).
- The lost-commit limit always reads "20,000", whatever the locale (b3).
- Lost commits are read with one Git command fewer (b3).
- The PNG made from a TGA image is compressed differently, so the 4 MiB limit can decide differently (b1).
- Listing a revision's folder from beyond entry 100,000 is refused before the commit is looked up (b1).
- A settings file with an invalid half character, or that is not UTF-8, is treated as damaged (a2, a7, b6).
- After a restart, tab colours are stored in ID order (a2).
- Workspace names are compared without the special rules of Turkish, Azeri and Lithuanian systems (a2).
- Text in stored journals is read more strictly: repeated keys and `1.0` for whole numbers are refused (a3).
- All folder watchers share one system watcher, and opening or reading a file no longer triggers a refresh (a6).
- When the system's queue of file changes overflows, a refresh follows; the original lost it silently (a6).
- Folder scans of the repository manager list names that differ only in case with capitals first (a6).
- The file transport is allowed only for a submodule address the user typed; otherwise the refusal explains the global setting (b4).
- Submodule addresses, paths and branches beginning with a dash are refused; removal still accepts such a path (b4).
- A submodule that cannot be read is listed as unknown, with every action on it refused (b4).
- Before a submodule is removed, its folder is searched for other repositories for up to 60 seconds (b4).
- A submodule action that worked although a hook failed says "The change is complete, but Git or a hook reported a failure." (b4).
- A worktree registered under a path that is not valid Unicode is listed but cannot be changed here (b5).
- A worktree removal that leaves files behind says where they are (b5).
- Pruning with nothing to prune says so (b5).
- A worktree beyond the first 1,000 can be locked and unlocked but not removed here (b5).
- On Windows, a new worktree's path without a drive is refused (b5).
- The validity of an issue rule's URL is judged by a different library; unusual addresses may be judged differently (b6).
- `~` and surrounding spaces in `lfs.storage` are taken literally, as Git LFS does (b2).
- Saving LFS content to `/` or a path ending in `..` always gives the same refusal (b2).
- The credential helper is the application itself, started with a hidden argument; so is the rebase editor (a1, a3).
- A credential request with a repeated key is refused (a1).
- The application's page has its own browser storage; Electron's is not taken over (shell).
- Zoom is remembered per kind of window in a file of its own (shell).
- A window appears when its page has loaded (shell).
- A failed first load ends the start only on Linux (shell).
- Development builds log the detail of an internal failure; release builds log only the channel (shell).
- The About dialog shows the versions of Tauri and the web view (shell).
- The page may connect to Tauri's own message channel; the security policy is otherwise the original's (shell).
- `npm run dev` starts the Tauri application; the Electron one is `npm run dev:electron` (shell).

## Not ported, not tested or not verified

Nothing was compiled or run for Windows or macOS; only Linux was tested. The platform notes below are the specific ones the reports give, and each line is as of the report it comes from.

- No test covers the limit of four investigation reads, the 20 s limit, or the reload and shutdown clean-up of reads (e1).
- The history benchmark `history-performance.test.ts` was not ported (e1).
- Requests that are refused are checked in the tests but not by the contract check (e1, e5).
- Not ported: `p06-workflows.test.ts` "aborts an external %s merge …"; only its reading half is (e2).
- Not ported through the channels: `p06-workflows.test.ts` lines 107, 226, 240, 275, 684, 695 and 738 (e2).
- Not ported: `review-regressions.test.ts` line 993, which stages a file between a pull and Recovery's Continue (e2).
- Not tested: failures of stash rename and drop, a stash list that changes during a pop, timeouts and cancellation of stash or commit (e2).
- No test cancels a running checkout, worktree or submodule command, closes the tab during one, or makes a submodule comparison fail (e3).
- Left out of the ported reference cases: the stale drop, "recover continue", and the preference conflict and persistence (e3).
- No test reaches a remote host; HTTPS and SSH remotes are not exercised through the network channels (e4).
- The abort and continue halves of `review-regressions.test.ts` 959 and 993 are tested only at service level (e4).
- The pull outcomes, hidden edits, authentication, clone names and clone trust were not investigated (e4).
- No test covers patch and recovery reads whose tab closed, a cancelled open dialog, a stopped `git apply`, or the 120 s and 64 KiB limits (e5).
- Hostile patch paths and commit messages were not investigated (e5).
- Without `git-lfs` on `PATH` or `GW_TEST_GIT_LFS_DIR`, the five tests with real Git LFS print "skipped" and pass (e6).
- The LFS server in the channel tests is plain HTTP without credentials (e6).
- The command and tool tests are Unix only; the check that a process was killed is Linux only (e6).
- No test covers a token renewal during quit through the whole backend (e7).
- Not tested: a pull request on a connected account's server, Git being offered an account's credential (e7).
- Not tested: a browser that does not open for an activity, a notification or a pull request (e7).
- Not ported here: `ipc-routing.test.ts` 117 (a destroyed window is cleaned up once) and the subframe half of 309 (e7).
- No test covers the limit of four statistics reads, replacing a read with the same ID, or its time limit (e8).
- Left out of the signing cases: the missing-key check of case 1 and the foreign `config.lock` checks of case 4 (e8).
- The external-tool service was not compared again with the running original (d6).
- The end-to-end tests for external tools were not touched (d6).
- The 32 custom-command run scenarios were not rerun after the second round of changes (b9).
- Other users of the shared process runner were compared with their originals only by reading (b9).
- The default 300 s timeout of custom commands was not waited out; it was tested at 100 ms and 500 ms (b9).
- Whether the repository is refreshed after a failed custom command was not traced (b9).
- End-to-end tests that expect the old timeout, output-limit or "do not wait" texts of custom commands need a change (b9).
- Which other Git commands overwrite edits in files marked assume-unchanged was not examined completely (c3).
- Stashing at 10,000 files was not measured (d1).
- Reference snapshots were not compared with the original's (c4, d5).
- Leftover changes in working files after a stopped pick or revert were not reproduced in a test (d3).
- Cherry-pick, revert and reset results were not compared with the running original (d3).
- Case-insensitive name comparison was tested on names only, not on such a file system (d3).
- That the packaged application works as Git's sequence editor is not tested; the tests use the test program (d4).
- The Git-flow message "Git did not merge the topic into …" is reached by no test (d5).
- Tag signing during a Git-flow finish is not tested (d5).
- Windows: the link count and case-insensitive path comparison of saved files were not compiled (e1).
- Windows: every regular file counts as an executable tool (d6) and as a commit hook (c1).
- Windows: a reserved file name fails for an external tool with a raw error (d6, by reading).
- Windows: exit status display, finding Bash, starting programs, and two messages about Bash and programs are unexercised (b9).
- Windows: whether a command that is not waited for should get no console window is not decided (b9).
- Windows: Recovery and conflict snapshots use the creation time, because the change time is not available (c2, c3).
- Windows: creating links, the read-only attribute and link targets in conflict resolution were not compiled (c2).
- Windows: conversion of worktree paths to backslashes in the reference list is unverified (c4).
- Windows: the branches for paths and link targets in the hidden-edit check were not compiled (d3).
- Tests with hooks, real links or permission bits run on Unix only (c1, c2, c4, d2, d3, d4, d5).
- The system's credential store was never used: that code was compiled but has not run on any platform (a7).
- No real hosting server, OpenAI, Ollama or AI agent was contacted (a7, b7, a8, b8).
- No real credential exchange through the application binary was tried (shell).
- Moving a window and resizing it by its edges with a real pointer were not tried, and X11 was not run (shell).
- Not tried end to end: minimize, full screen, zoom, edit commands and copying to the clipboard (shell).
- Not tried end to end: native file dialogs, opening links and folders, and the error dialog for a path given at start (shell).
- Not tried: the dialog after a page crash, the exit after a failed first load, and restoring a window's position (shell).
- The commit details window was not opened in the shell's own checks (shell).
- Refusing permission requests and downloads is written but was not exercised (shell).
- Installation packages (`tauri build`) were not built (shell).
- `npm run dev` itself was not started; its two halves were run separately (shell).
- When the shell report was written, `npm run typecheck` failed on `tests/contract/rust-samples.test.ts:97` (shell).
- The full unit suite, `npm run check` and the Electron build were not run for the shell work (shell).
- No WebP or BMP image was looked at in the Linux web view (b1).
- Only Git 2.55.0 was available; the oldest supported version was not tried (a1).
- Only Git LFS 3.7.1 was available; 3.8 was not tried, and fetching again with an old version was only simulated (b2).
- The diff benchmark was not run again after the first version (b1).
- The time limits of the push review (10 s) and of the search for nested repositories (60 s) were not waited out (a4, b4, b5).
- Stopping a submodule clone half way, and a real sign-in prompt there, were not tested (b4).
- A real timeout or cancellation of a running worktree command, and a worktree directly under `/`, were not tested (b5).
- The time measurements of folder watching and statistics are from debug builds (a6, b6).
- Not ported here: `tests/e2e/hosting.test.ts`, `hosting-providers.test.ts` and `p11-hosting.test.ts` (b7, e7).
- The tests of the page's own checks in `desktop-api.test.ts`, `ai.test.ts` and `ai-models.test.ts` were not ported to Rust (a5, b8, e6).
- The saved formats of tabs, workspaces, window position and journals cannot be checked against the original's schemas (a2, a3).
- The contract check passes only when samples are recorded with one test thread (b10).
- Two transfer tests, and seven with Git LFS, skip themselves when their tools are missing (b7, b2).
- One test of the credential helper program failed once on a busy machine; the reason is unknown (b3).
- Windows: the credential channel, its client and the identity of folders were not compiled (a1).
- Windows: whether the application, started by Git's shell as a helper or rebase editor, can write its output is unknown (a1, a3).
- Windows: the credential channel keeps the system's default access rights (a1).
- Windows: path rules were tested only as functions on Linux; case-insensitive paths and replacing files are unverified (a2, a4).
- Windows: replacing a read-only configuration file is unverified (b6).
- Windows: a watched folder's handle may be closed late or leak, which would block renaming it (a6, by reading).
- Windows: link and junction detection for patches, and the hard-link count for LFS files, were not run (a5, b2).
- Windows: frameless resizing and snapping, the profile folder and the web view were not tried; a page crash is not detected (shell).
- macOS: the title bar, menu, reopening, separate web data per profile and page crashes were not tried (shell).
- macOS: every change of watched folders restarts one shared stream, and folders must be given by their real path (a6, by reading).
- macOS and others: outside Linux, a file replaced through its parent folder while an image is read is not fully guarded against (b1).
- Linux packages: whether the rebase editor works from inside an AppImage is unverified (a3).

## Requests for later

- A log that the backend's channels can write to, so that problems after a commit are not lost (e2, c1).
- A mark on untracked nested repositories in the working-changes result, so that "stage all" can leave them out and explain it (e2).
- An environment option for the user's global Git configuration, so that tests cannot read or change the developer's own (e8).
- Turn the errors of reading an old file version into their own messages when saving it (e1).
- The commit ID in the error of a selected-files stash that was saved but not cleaned up (e2).
- Keep an operation's own message after a cancellation, so that it reaches the status line (d2).
- Compare what is left of a stopped AI agent's process handling with the original; three differences could be closed (b9, by reading).
- A function that tells whether a Git-flow journal fits its size limit, in place of a temporary copy (d5).
- A neutral place for the person and date types that history and commit share (c1).
- Let the test steps made directly with Git use the other channels now that all are in one build (e2).
- A list of the changed paths per worktree, with hidden edits marked, for the removal dialog (b5).
- A sign that the worktree list or a count of changes is incomplete (b5).
- A sign on a history page that its list of references is incomplete (b3).
- A field that says an account's renewed authorization could not be saved yet (b7).
- Writing Git's commit-graph file, which cut a first history page from about 240 ms to 67 ms in a test repository (b3).
- Reading references beside the history, which would save about 15 to 25 ms on the test repository (b3).
- Treating "not a folder" like "not found" when a working file is looked at (b1, d1).
- A way to cancel the lookup of LFS payloads (b1).
- Reporting every command of an operation, for exact lists with verbose output (b10).
- The strict UUID rule of the contract in the shared check, which accepts more (a2, a4, b6; state unclear in the reports).
- Writing each contract sample in one piece, so that tests can record them in parallel (b10).
- One definition of the type for a changed file's status, now defined twice (a5, b0; state unclear in the reports).
- Shared helpers for optional and empty request fields instead of private copies (a3, b6; state unclear in the reports).
- Clearing the secrets of a credential session as soon as Git's output has been cleaned (a1).
- The response head for answers that are too large, and all values of a repeated header (a7).
- Reporting whether an AI agent read all its input, to show the original's message again (a8).
- Removal of the unused older search for nested repositories (b4).
- Git LFS on the build server, so that its tests do not skip themselves (b2, e6).
- Tests should remove the temporary configuration folder that each test process leaves behind (a1).
- A check at startup that every channel has a handler (shell).
- `AGENTS.md`, `docs/architecture.md` and the plan still describe Electron; they need the Tauri test recipe (shell).
- Closing or refreshing tabs of a worktree whose removal left files behind (b5).
- Saying after a cancelled submodule action that part of the work may remain (b4).
- A migration of accounts saved by the Electron version, if it is wanted (a7).

## Packages

| Package | Area                                                                                     | Main Rust source                                                                       |
| ------- | ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| shell   | Application windows and the bridge to the page                                           | `src-tauri/src/`                                                                       |
| a1      | Git infrastructure: trust, credentials for Git, shared reads                             | `src-tauri/crates/core/src/git/`                                                       |
| a2      | Stored settings: recent repositories, workspaces, tabs, commands, tools, window position | `src-tauri/crates/core/src/stores/`                                                    |
| a3      | Working tree status, snapshots, stash and Git-flow journals, rebase editor and backups   | `src-tauri/crates/core/src/repositories/working_tree.rs`                               |
| a4      | Remotes, network operations, push preview                                                | `src-tauri/crates/core/src/repositories/network.rs`                                    |
| a5      | File history, blame, patches                                                             | `src-tauri/crates/core/src/repositories/file_history.rs`, `patch.rs`                   |
| a6      | Folder watching, source scan, automatic fetch schedule                                   | `src-tauri/crates/core/src/watch/`                                                     |
| a7      | Hosting providers, stored accounts, encryption of secrets                                | `src-tauri/crates/core/src/hosting/`                                                   |
| a8      | AI providers                                                                             | `src-tauri/crates/core/src/ai/`                                                        |
| b0      | Pending operations and lists of changed files                                            | `src-tauri/crates/core/src/repositories/pending_operation.rs`, `raw_changes.rs`        |
| b1      | Diffs, revision contents, images                                                         | `src-tauri/crates/core/src/repositories/diff.rs`, `revision.rs`, `image_diff.rs`       |
| b2      | Git LFS                                                                                  | `src-tauri/crates/core/src/repositories/lfs.rs`, `lfs_management.rs`, `lfs_payload.rs` |
| b3      | Commit history and stash list                                                            | `src-tauri/crates/core/src/repositories/history.rs`, `stash.rs`                        |
| b4      | Submodules                                                                               | `src-tauri/crates/core/src/repositories/submodule.rs`                                  |
| b5      | Worktrees                                                                                | `src-tauri/crates/core/src/repositories/worktree.rs`                                   |
| b6      | Git settings, statistics, signing                                                        | `src-tauri/crates/core/src/repositories/settings.rs`, `statistics.rs`, `signing.rs`    |
| b7      | Hosting service                                                                          | `src-tauri/crates/core/src/hosting/service.rs`                                         |
| b8      | AI service                                                                               | `src-tauri/crates/core/src/ai/service.rs`                                              |
| b9      | Custom commands                                                                          | `src-tauri/crates/core/src/commands/service.rs`                                        |
| b10     | Backend object, sessions, repository manager, operations                                 | `src-tauri/crates/core/src/backend/`                                                   |
| c1      | Commit and bisect                                                                        | `src-tauri/crates/core/src/repositories/commit.rs`, `bisect.rs`                        |
| c2      | Merge conflicts                                                                          | `src-tauri/crates/core/src/repositories/conflict.rs`                                   |
| c3      | Recovery                                                                                 | `src-tauri/crates/core/src/repositories/recovery.rs`                                   |
| c4      | References: branches, tags, checkout                                                     | `src-tauri/crates/core/src/repositories/reference.rs`                                  |
| d1      | Staging and partial stash                                                                | `src-tauri/crates/core/src/repositories/staging.rs`, `partial_stash.rs`                |
| d2      | Merge, rebase, Lean Branching                                                            | `src-tauri/crates/core/src/repositories/merge_rebase.rs`, `lean_branching.rs`          |
| d3      | Cherry-pick, revert, reset                                                               | `src-tauri/crates/core/src/repositories/history_operation.rs`                          |
| d4      | Interactive rebase                                                                       | `src-tauri/crates/core/src/repositories/interactive_rebase.rs`                         |
| d5      | Git-flow                                                                                 | `src-tauri/crates/core/src/repositories/gitflow.rs`                                    |
| d6      | External tools                                                                           | `src-tauri/crates/core/src/tools/service.rs`                                           |
| e1      | Channels for history, diffs, file history and blame                                      | `src-tauri/crates/core/src/backend/slices/e1.rs`                                       |
| e2      | Channels for staging, commit, conflicts and stashes                                      | `src-tauri/crates/core/src/backend/slices/e2.rs`                                       |
| e3      | Channels for references, worktrees and submodules                                        | `src-tauri/crates/core/src/backend/slices/e3/`                                         |
| e4      | Channels for remotes, network operations, push preview and clone                         | `src-tauri/crates/core/src/backend/slices/e4.rs`                                       |
| e5      | Channels for merge, rebase, history operations, recovery and patches                     | `src-tauri/crates/core/src/backend/slices/e5/`                                         |
| e6      | Channels for AI, external tools, custom commands and Git LFS                             | `src-tauri/crates/core/src/backend/slices/e6.rs`                                       |
| e7      | Channels for hosting and pull requests                                                   | `src-tauri/crates/core/src/backend/slices/e7.rs`                                       |
| e8      | Channels for settings, signing, statistics, bisect, Lean Branching and Git-flow          | `src-tauri/crates/core/src/backend/slices/e8/`                                         |
