# Known defects and differences after the Tauri port

What is known to be wrong, different or unverified after the move from Electron to Tauri, compiled from the work packages' reports.
"Seen" means observed in the running original or the port, "by reading" means not reproduced; "e2" and the like name the work package whose report the item comes from (table at the end).

## Open defects

None is open. All 204 defects that came over from the original backend were examined again by 2026-12-30: they are
corrected, were gone already, or are under "Known limits that stay" with the reason. A defect that is found from
here on is added below this line.

## Fixed after the port

Defects taken over from the original and corrected since, with the commit that explains each.

### macOS, found by the second run of the tests there (2026-12-30)

- A change is no longer missed because a folder was added or another repository opened at the same moment (4f777aa).

### Windows, found by the first run of the tests there (2026-12-30)

- A watched repository no longer has every folder open, which kept its folders from being renamed or removed, and reading it no longer causes a refresh (4f94b9f).
- Blame of a file with many commits, a push with many tags, and the check for files in the way of long paths no longer need a command line longer than Windows allows (b64bc4c, bf6943c, 68391a2, 0162e49). Every backend test now fails on a command that is too long for Windows (b5f00d6).
- Stashing more than about a thousand selected files takes them out of the working tree. Git saves them and then fails on Windows (518a61c).
- An edit kept in a file that was changed in place is no longer reported as not put back (f65b42f).
- A folder in the place of the saved window position is set aside (48a97ba).

### External tools and custom commands

- A tool runs until the user closes it: no time limit, and output beyond 64 KiB no longer stops it (3fd684a).
- An open tool no longer keeps the repository busy; up to eight can be open (a110dcc).
- What a merge tool saved decides the result, not its exit status, and each case has its own message (a0a64bb).
- A folder the tool leaves behind no longer fails the run (fd8ce1c).
- The files of a tool that hands over to a running instance stay until the window closes (ab25730).
- A merge saved while the conflict changed is kept, reported and can still be reviewed (2c1dee7).
- A diff tool gets the working file itself, so edits made there are not lost (ce91a31).
- A staged deletion, and every file of a commit with more than 10,000 changes, can be shown in a diff tool (9db92f3, b7c91f5).
- An editor opens a working file of any size (bbe559c).
- A missing program, a folder and a file that may not be executed have different messages (e450686).
- Control characters are left out of the names of a tool's copies (55a23f6).
- The 101st custom command is refused with the limit (fdabf60).

### Files saved where the user chose

- An old version, a patch and an exported custom command are written beside the destination and moved into place. An existing file keeps its permissions; a link, a file with a second name and a read-only file are refused (008d20e, d293148, b9b7de6).

### Edits, stashes and branches that could be lost

- Edits in files Git was told to ignore (assume-unchanged) survive aborting or skipping a rebase and a merge that Git refuses (3033276, 64a4f41).
- A stash that touches such an edit is refused before anything changes, and an abort refuses instead of overwriting (47ba38a).
- Applying a stash over a file that is staged but missing on disk is refused (34b221a).
- A stash is deleted by its commit, not by its place in a list read earlier (e1e2c98).
- Renaming a stash works in a list of any length, and for the newest stash (d6d7131).
- "Save all" refuses a file with staged changes and a hidden edit instead of saving half of it (c94fa25).
- Updating a submodule refuses to overwrite an ignored file (c316513).
- A worktree is compared with the review once more directly before it is removed (b1dc492).
- A Git-flow topic and a branch deleted by force are deleted only at the commit that was reviewed (c9e7f51, 707f694).

### Settings that could be lost

- The tabs of an older settings file are used even when the file cannot be rewritten (3edd7a6).
- Damaged settings files that are set aside never share a name (dbef668).

### Stashes

- "Save all" works with staged renames and deletions and with any number of files. It refuses while an unsaved file stands in the place of a deleted one, because Git would delete it (dcf5704).
- Stashing a copied file leaves the file it was copied from alone (296f2a6).
- After a failure, a timeout or a cancellation the message says whether there is a stash now, names it, and says what may still be in the working tree (6751938).
- A stash that Git refused without changing anything leaves nothing pending (11909e5).
- A stash failure is a conflict only when the index has unmerged entries (57b9a78).
- Unstaging or stashing `a[1].txt` no longer takes `a1.txt` along (4f15607).

### More edits and commits that could be lost

- A remote branch is deleted only at the commit the last fetch brought, together with a local branch or alone (39c9c22, 57f8f24).
- Aborting a merge, pick or revert keeps an edit made before it in a file the other side deleted (ea60e43).
- Recovery names the folders with edits that were kept safe and never put back (1fbaf7f).

### What the application says

- A nested repository is marked, and "Stage All" stages everything else (2169635).
- The dialog that removes a worktree lists the changed paths, edits hidden from Git's status first (3620c00).
- The sidebar says when not every reference is listed (60b7978).
- The accounts panel says that a renewed authorization is not saved yet (ce89d06).
- A cancelled operation shows its own message about what it left (36f53b3), a submodule action too (a45cee9).
- The tabs of a worktree whose removal left files behind are closed (a95e91f).
- Saving an old version of a file says why it failed: too large, a folder, a commit that is gone (0678387).
- A deleted file whose folder became a file counts as deleted for images, patches, submodules and conflicts (c5f5017).

### Saved changes that did not come back

- A pull, merge, rebase or checkout that did nothing gives the changes back that were saved for it. If something changed meanwhile they stay in Recovery, and the message says so (5d5225b, 3a1a609).
- A checkout that was cancelled or timed out says which branch is checked out, and one that had completed counts as done (5d5225b).
- Nested repositories and changed submodules no longer keep the other files from being stashed or discarded; the dialog names what is left out (344b5ff).
- A file that stands in the place of a deleted one is not lost when changes are saved before an operation (a97adc0).
- An edit in a skip-worktree file is kept when a merge, pull, pick or revert stops there (df537af).
- Undoing a stash application works with any number of files (b31d96c).

### Remotes, worktrees and AI agents

- A tag is deleted on a remote only if it is the same one as here (506d371).
- The remote of a branch is found in the list of remotes, so one called `team/fork` works (1a32b81).
- The sidebar says when not every worktree is listed, and the current one always is (f34c05b).
- A text at the limit of the contract is accepted in any script; emoji counted twice before (c8d4c38).
- An AI agent's background processes end with it, its output limit covers both streams, and an answer to half a request is refused (b4c8a58).
- What goes wrong after a commit was made is written to the log (dd7b54f).

### Found by running the end-to-end suite on Ubuntu 24.04

- A refresh no longer disables "Merge" in a conflict for a moment, nor undoes the choice of a side (ccfb057).
- The history list no longer takes back a scroll made right after "Home", "End" or a search result (cae6831).
- The preview of a merge, cherry-pick or rebase says "unknown" for a commit Git cannot find, not "will cause conflicts" (2983bf5).

### Fetch, pull, push and clone

- Activity shows the command that runs, for a clone and for the connection test (d6bfcea).
- A clone that failed or was cancelled removes the folder it created, so the same name can be used again; a folder that holds any file not from the clone stays, and the message says so (dfb1939).
- The connection test refuses the same addresses as fetch and push, before anything is contacted (3db3664).
- Closing a tab drops only the push review of that tab; a reopened tab keeps its own (bba3eae).
- The branch to push is looked up by its name, however many branches there are. Branches of a bare repository can be pushed (e63666c).
- An invalid branch name is refused before Git runs, and the message says that the name is not one Git accepts (19999c5).
- A pull that stops with conflicts says so, and that Recovery continues or aborts it (e840c36).
- A push whose upstream could not be saved is reported as completed, with that note (5b5606a).
- Push and remote deletion check the address the push goes to, including pushurl and pushInsteadOf (04ea82f).
- A remote whose URL holds a password or token is refused with that reason and where credentials belong (2b4e910).
- A fast-forward of the checked-out branch says when local changes stand in its way and what to do with them. It offers no choice for them, unlike Pull (3f16a49).
- The title of a pull into a named branch names it, also while no branch is checked out (7ff1ba0).
- Pushing a branch that was deleted meanwhile says so, instead of blaming the remote (2baa78b).
- A remote address is read as Git reads it: `host:path` needs no user, only schemes the application talks to are accepted, and an address that is not one is refused with the right form (691d288).
- A push review whose count of replaced commits is missing fails and says so, instead of showing 0 (bc1c1d0).
- The automatic-fetch settings of up to 1,000 repositories with 1,000 remotes each are kept; beyond that the ones unused for longest are dropped, and a longer file is shortened instead of set aside (a5efe83).
- Only the operation that was accepted for the automatic fetch counts as it, so turning a remote off stops its fetch and the schedule goes on (503701b).

### Branches, tags, worktrees and submodules

- When Git deletes only some of the selected branches or tags, the message says how many, which ones it kept and why (2868a27).
- A failed comparison of a submodule says so, and why where that is known (85cbda1).
- A tab whose folder was removed says that the folder does not exist any more, instead of "Git could not be started." (a20eb01).
- Titles of operations name what they do: "rename branch 'old' to 'new'", "checkout remote branch 'origin/topic' as 'mine'" and "delete 3 branches" (53328db).
- Comparing, opening and removing a submodule reads the repository once before it starts, not twice (5eb74e0).
- An edit to a file whose name is not UTF-8, made after the review of a removal, asks for a new review (591da15).
- When adding a submodule fails or is cancelled after cloning, the clone, its repository inside `.git` and the recorded URL are removed again; a folder with other files is kept (a48ca86).
- Init, update and sync of a submodule whose URL would run a program are refused before Git starts, so the URL no longer reaches `.git/config` (68fe3cf).

### Staging, commit and stash

- Every stash can be applied, popped, dropped and inspected; 1,000 are listed and the menu and the sidebar say when there are more. A stash is identified by its commit; entries with the same commit are the same stash, shown once and dropped together (bb67064).
- A pop whose stash cannot be deleted counts as a success and says that the stash is still in the list (661e52b).
- A change that was made is reported as made; only the list of changes is missing until the next refresh (d2a4bb1).
- What a commit leaves undone after it, a merge state that could not be ended for example, is said with the commit and which button ends it (a65afda).
- A commit that exists is shown as made even when Git was cancelled, too slow or too talkative after it: `HEAD` is compared before and after (1581caa).
- Up to 10,000 files can be staged or discarded at once; the discard dialog shows the changes of the first 100 and names all others. The Recovery copy holds all of them (724340c).
- Recovery gives back the exact bytes that were on disk, for line endings, identifiers, encodings and other filters; Git LFS files come back through Git LFS as before (30a8449).
- A Recovery copy is removed again when the discard was stopped or changed nothing (117ddb1).
- A file whose type changed, a file that became a link for example, is only used as a whole, as Git has no patch for a part of it; the buttons for hunks and lines are disabled with that reason (8911b5e).
- A partial stash works without a configured identity, with the same replacement as git stash (83062c2).
- The commit composer opens on a commit with a message over the length limit; only amending it is blocked, with the reason (7faaed2).
- A hook is named, and skipping hooks offered, only for a failure a hook can have caused and Git does not explain otherwise (3f42ed9).
- No temporary file stays when recording a stash application fails at its last step (786f8af).
- A stash is applied in a repository of any size (93b72fc).

### Conflicts

- Unreadable merge state costs only the name of the incoming side; beyond 1,000 files the first are listed, all are counted, and each can be opened and resolved (b6a80b5).
- Why a conflicted file cannot be resolved here is shown with the file, and the choices that are not possible are disabled (5c363bb).
- The conflict of a cherry-pick or revert without commit is labelled with its branch or commit (54e4b44).

### History and diffs

- An old version of a file is not saved into another worktree of the repository either (39263a9).
- Each tab has four places of its own for slow reads: history pages, file histories, blames and diffs (977dd8c).
- A history, file history or blame that reaches its time limit says "Git took too long to respond." (2be72cd).
- The read made before a blame window opens can be cancelled (3159e5b).
- The history of a repository with any number of references is shown. The first 50,000 are read, those of the current branch first, and the sidebar says that some are missing (b26de70).
- Every Git command of a cancelled diff ends with it, the lookup of a Git LFS file included (be9c765).
- Listing stashes is a read, and other reads are shared meanwhile (bc77cfc).
- Folders are listed up to a million entries; beyond that the list says that the limit is reached (8da0853).
- A line history of a file over 8 MiB names the right feature and points to the history of the whole file (b170b37).
- A blame shows the first 100,000 lines of a longer file, with the note that the file is cut (d4f0253).
- Escaped characters in the file names of a blame are read as they are (ab41ffd).

### Settings, signing, statistics, bisect, lean branching and Git-flow

- A repeated request takes the place of the running one for the same view, also when four are running (bc2f384).
- Statistics that reach their time limit say so, and to narrow the date range or raise the Computation limit (0e0c4ea).
- Statistics, repository settings and signature checks open while an operation runs (40711f2).
- When settings or signatures cannot be read or saved, the message names the reason: Git is missing, it took too long, or another program holds the lock of the configuration file (cfed694).
- A failed bisect step names its reason (8bc97f6).
- Only a line that Git itself starts with the result ends a bisect (e83f66a).
- A bisect can be aborted beside local changes and with custom terms whenever Git can go back without touching them; otherwise the reason is shown (36d4e70).
- Continuing a Git-flow finish does not create a tag again that the user deleted meanwhile, and says so (3418c96).
- The Git-flow dialogs name the branches they leave out (a9cea36).
- With an incomplete Git-flow configuration, the Initialize dialog starts with the values already stored (412d05c).
- When a signed object has a different type than expected, the signature window says so and to refresh (ee685b6).
- Saving signing settings keeps the permissions of the configuration file (4445865).
- A commit with an impossible date counts in January 1970, the date the history shows for it, and the statistics open. A range over 12,000 months is still refused with that message (ffeadb8).
- Preferences opens with a very long configuration value; it is shown shortened and never written back shortened (2917242).
- An empty `XDG_CONFIG_HOME` or `HOME` is read as Git reads it (87ef622).

### Credentials and security

- After signing out of an account for a path on a server, Git asks to log in there again; the account of the whole server is not used for its repositories. The addresses of such servers are remembered in the hosting preferences, without secrets (882ddcf).
- No credential is given for a path that names no repository, such as `lab/project/` (5e02fd6).
- The trust file is read again at the next use after a failed read (0747c96).
- A list of trusted repositories that would be too long to read back is not written; the message asks to revoke one that is no longer used (4ac9376).
- A damaged file with the selected Git program is set aside, the default Git is used, and Workspace Recovery lists the file (3c2f1fa).
- For a folder reached through a symbolic link, the trust of the repository it leads to is checked (769a926).
- An answer over the credential helper's size limit is refused as a whole (c09c5aa).

### Opening and sessions

- A tab or fetch change that cannot be saved has no effect, as the message says (4fd49fe).
- The repository manager's "first commit" is the earliest moment, whatever the time zones (b0275f5).
- A fully watched repository is refreshed 30 s after it is opened, then every 5 minutes and when the window gets the focus; every 30 s only while some folders are not watched (b1fb19e).
- Until a scan is complete, the result of the last one counts. Same commit as the next point: both are the rewrite of one scan. On Linux all folders are watched, nearest first, up to half of the watches other programs leave free and at most 32,768 for all open repositories (16,384 for one). Windows and macOS keep 1,024, now nearest first: watching recursively there could not be tried on this host (63809a8).

### Application shell and windows

- Every save dialog suggests the file name (3fa97da).
- A failed save of the window position leaves no file behind (db1ba4c).
- A saved window position that cannot be read for a moment stays; only a damaged one is set aside (e6f73cf).
- A request waits until the subscriptions made with it are in place, so the first state a page reads includes everything sent before (f792cb9).

### Merge, rebase, cherry-pick, recovery and patches

- A patch cannot be saved over a file Git tracks or into `.git`. What can be refused is refused before the dialog opens, and a patch that cannot be written says so without the path (08517f0).
- The review of a merge or rebase says that the source is gone, or what Git could not do (46023a6).
- A patch that cannot be copied names the reason: commit or stash gone, parent not chosen, or larger than 8 MiB, which is also the most that can be imported (ede6745).
- A patch that failed, was cancelled or took too long says whether there are conflicts to resolve, no file was changed, or some files may be (d8f08de).
- Continue or Skip in Recovery that stops at the next commit is reported as a conflict, with how to go on (7fb860f).
- A Recovery action that completed is reported as completed also when the saved changes could not be applied again; it says that they are kept and why (251ecc2).
- The preview of a patch reads repository and changes once (e094948).
- The title of a rebase or reset names the branch that is checked out when it runs (aad5b9d).
- All of Git's escapes in the paths of a patch are decoded before a path is checked (b3c322a).
- An empty line in a patch that lost its leading space counts as context, so every file header after it is checked (2cbef53).
- A patch of many selected files can be exported on Windows too, and names with `[`, `*` or `?` are not read as patterns (217ad67).
- A merge that was stopped while Git wrote files names them and says to discard them before merging again. They are not removed, because they cannot be told from the user's for certain (92fa040).
- Aborting a rebase that was stopped while Git wrote files names the new files it leaves (eedfd7c).
- When Git resolved every conflict itself from an earlier resolution (`rerere.autoUpdate`), the operation says so, and to review them and continue (9e460c1).
- A hard reset that was cancelled or took too long says that nothing was changed, or is completed and says so; the Recovery copy is kept (e1fbde3).
- An untracked or ignored file whose name differs only in the case of a letter outside ASCII is seen as in the way, too (236c22d, 7cbd303).
- Edits in files Git was told to ignore (assume-unchanged) survive a rebase that makes merges of several branches again (428df59).
- A hard reset that unstages a submodule names the commit that was staged for it (54e9f8a).

### Interactive rebase

- Previewing autosquash after the repository changed says so, and to review the plan again (b6a463b).
- A rebase, or a pull with rebase, that cannot move a dependent branch along because it is locked ends as completed and names that branch and the commit it belongs at (aa93ad9, 0ef01b9).
- Whether an "edit" step still waits for its amend is told by Git's own record, also after a dropped commit and after an amend made outside the application (b1c59cb).
- One damaged rebase backup, or more than 100, no longer block the others; what an ended rebase left behind is removed (98ca597).
- Appending to a commit with an empty message leaves no blank lines before the text (4ae260a).

### Found while the list was worked off

- **A file Git ignores is never replaced without a word.** A checkout, merge, pull, fast-forward, rebase, cherry-pick, revert, Git-flow step and stash application stop before anything changes when the incoming commits track a file of that name, and name it. A pull runs as a fetch and a merge or rebase for this (454e605, d2c24c2).
- The reason of a failed network operation is not taken from the name of a file in Git's output (3b2ef8e).
- The checked-out branch can be pulled and fast-forwarded however many branches there are (e969205).
- The URL of a nested submodule that would run a program does not stay in the configuration (304358a).
- Up to 10,000 selected files can be stashed or saved as a patch, and a patch of as many files can be applied (5a10672).
- "Save as Patch" of a renamed file also removes the old file (e0ede7e).
- The blame of a file with more than 2,000 lines opens without a wait (bc48c8a).
- Damaged settings of the automatic fetch are listed in Workspace Recovery (2d7f5a2).
- Closing the selected tab saves the tab and the new selection together, or neither (56d78aa).

### Custom commands and external tools

- A text conflict that is not UTF-8, or is up to 64 MiB large, can be given to a merge tool, which then merges in the working file as with `git mergetool`. A binary file, a link and a submodule are refused, each with its own reason (ed308aa).
- A tool named without a folder in a hand-edited settings file is looked up on the search path both in the check and at the start; a relative path is refused with what to do (623612a).
- The folders for the sides of a comparison are readable by the user only (771f515).
- Git may ask for credentials in a terminal opened from the window, and every program that gets `DISPLAY` gets `XAUTHORITY` too (cda6fdf).
- A custom command that uses the name of the repository's folder is refused when that name begins with a dash and would be read as an option. What the user typed is passed on as typed (d744e72).
- A custom command and what it starts see only the absolute folders of the search path, so never a program the repository brought along (136cb9b).
- A process group is signalled only while its leader has not been collected, so its number cannot belong to anybody else (71ea3cd).

### Git LFS

- An old Git LFS is named with the version that is needed, 3.2 or newer (e37b66e).
- When Git LFS cannot be initialized, only Git's own answer that there is no `lfs` command is taken for a missing Git LFS; every other failure is shown (84f5181).
- Other operations of the repository run while the content of an LFS file is downloaded and saved (a9c5c1e).
- An LFS file that cannot be saved is refused before the save dialog opens (265da20).
- A link or a folder in the place of an LFS file is no longer called missing (bff45ab).

### AI

- Every window hears of a change of the AI settings; an open dialog follows, except for what is being typed (6e45aa5).
- An AI preview is written and sent also while an operation runs in the repository (4af7f66).
- An AI or command preview can be the first request of a window: its saved tabs are restored first (d117f92).
- A cancelled AI setup ends at once, so another can begin; a late answer of its file dialog is ignored (d565a07).
- Of a larger number of local models the first 1,000 are listed, and the dialog says how many more there are (7736b40).

### Hosting accounts and pull requests

- When the browser does not open for a pull request, the message says so (d1a7319).
- When the address of a remote cannot be read for a pull request, the message says so, and why (c611b33).
- A pull request can be opened for any branch, however many there are (46c4bf5).
- After the last window is closed, a token renewal that has asked GitHub gets up to 15 seconds to end, so its answer is not lost (5f9a10c).
- A check of the notifications always uses the present credential of the account (9d29bc5).
- An invalid request for a page of repositories does not make another list start over (41a94f0).
- A Bitbucket workspace named `.` or `..` is refused (0484bd4).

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
- "The AI agent stopped accepting input." is shown only when the agent reported success; one that failed is reported with the message about its version, model and login (a8).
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
- `npm run dev` starts the Tauri application (shell).

## Not ported, not tested or not verified

Each line is as of the report it comes from, except that lines settled since were taken out. Windows and macOS have been
compiled and linted since, tests included, but nothing has run there: read "not compiled" below as "not run".

- No test covers the limit of four investigation reads, the 20 s limit, or the reload and shutdown clean-up of reads (e1).
- The history benchmark `history-performance.test.ts` was not ported; the opt-in budget test in `tests/e2e/p03-history.test.ts` measures a history of 100,000 commits (e1).
- Requests that are refused are checked in the tests but not by the contract check (e1, e5).
- Not ported: `p06-workflows.test.ts` "aborts an external %s merge …"; only its reading half is (e2).
- Not ported through the channels: `p06-workflows.test.ts` lines 107, 226, 240, 275, 684, 695 and 738 (e2).
- Not ported: `review-regressions.test.ts` line 993, which stages a file between a pull and Recovery's Continue (e2).
- Not tested: failures of stash rename and drop, a stash list that changes during a pop, timeouts and cancellation of stash or commit (e2).
- No test cancels a running checkout, worktree or submodule command, closes the tab during one, or makes a submodule comparison fail (e3).
- Left out of the ported reference cases: the stale drop, "recover continue", and the preference conflict and persistence (e3).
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
- The 32 custom-command run scenarios were not rerun after the second round of changes (b9).
- Other users of the shared process runner were compared with their originals only by reading (b9).
- The default 300 s timeout of custom commands was not waited out; it was tested at 100 ms and 500 ms (b9).
- Whether the repository is refreshed after a failed custom command was not traced (b9).
- Which other Git commands overwrite edits in files marked assume-unchanged was not examined completely (c3).
- Stashing at 10,000 files was not measured (d1).
- Reference snapshots were not compared with the original's (c4, d5).
- Leftover changes in working files after a stopped pick or revert were not reproduced in a test (d3).
- Cherry-pick, revert and reset results were not compared with the running original (d3).
- Case-insensitive name comparison was tested on names only, not on such a file system (d3).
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
- No real hosting server, OpenAI, Ollama or AI agent was contacted (a7, b7, a8, b8).
- Moving a window and resizing it by its edges with a real pointer were not tried, and X11 was not run (shell).
- Not tried end to end: minimize, full screen, zoom, edit commands and copying to the clipboard (shell).
- Not tried end to end: native file dialogs, opening links and folders, and the error dialog for a path given at start (shell).
- Not tried: the dialog after a page crash, the exit after a failed first load, and restoring a window's position (shell).
- Refusing permission requests and downloads is written but was not exercised (shell).
- `npm run dev` itself was not started; its two halves were run separately (shell).
- Only Git LFS 3.7.1 was available; 3.8 was not tried, and fetching again with an old version was only simulated (b2).
- The diff benchmark was not run again after the first version (b1).
- The time limits of the push review (10 s) and of the search for nested repositories (60 s) were not waited out (a4, b4, b5).
- Stopping a submodule clone half way, and a real sign-in prompt there, were not tested (b4).
- A real timeout or cancellation of a running worktree command, and a worktree directly under `/`, were not tested (b5).
- The time measurements of folder watching and statistics are from debug builds (a6, b6).
- The tests of the page's own checks in `desktop-api.test.ts`, `ai.test.ts` and `ai-models.test.ts` were not ported to Rust (a5, b8, e6).
- The saved formats of tabs, workspaces, window position and journals cannot be checked against the original's schemas (a2, a3).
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

None is open. What came of them is under "Fixed after the port" or below.

## Decided against

Requests of the work packages that were looked at and will not be done, with the reason.

- Writing Git's commit-graph file (b3). It made a first history page faster in a test repository (67 ms against 240 ms), but it writes into the user's repository without being asked, and Git's own maintenance writes the same file.
- A migration of accounts saved by the Electron version (a7). Their credentials are sealed with a key only Electron can read. The accounts stay listed and ask for a new token.
- Reporting every command of an operation (b10). The verbose output lists the commands the operation shows while it runs. Reads are left out, and a command that directly repeats is listed once; that is enough to follow what happened.
- Test steps through the application's channels instead of Git (e2). A fixture made by the code under test would hide its mistakes.
- The response head of answers that are too large, and all values of a repeated header (a7). No provider needs either.
- A way to cancel the lookup of LFS payloads (b1). It only reads, and ends by itself after at most 20 seconds.
- One `for-each-ref` for the three listings of references (b3). Measured, it is slower: 130 ms instead of 83 ms with 5,000 loose references, 87 ms instead of 59 ms with packed ones. The three run side by side.

## Known limits that stay

Points of the original list that were examined and left as they are, with the reason.

- A clone is trusted without asking the user. **Stays:** nothing a remote sends sets configuration or hooks; those of a fresh clone come from this application, Git and the user's own template (reason and test in b99457a).
- A file written into a submodule between the check for ignored files and the checkout is not protected; nor is an edit saved while Git already deletes a worktree (found with the data-loss fixes). **Stays:** Both are inside one Git command: `submodule update` has no option to keep ignored files and `worktree remove` none to stop at a new edit; both scopes are examined again directly before the command, and the comment at refuse_overwriting says what remains.
- An issue rule stored as an empty text is treated as no rule, without an error (b6, by reading). **Stays:** An empty value is Git's way to clear a setting, so "no rule" is the right reading and not an error.
- A window could listen to events addressed to another window; all windows run the same trusted page (shell). **Stays:** Every event is already addressed to its one window (`emit_to` with the window as target), and the page listens through its own window. Only a page that asks for another target on purpose could hear more, and all windows run the same trusted page.
- A mailbox patch series that repeats an identical edit previews as clean; not clearly a defect (a5). **Stays:** Git itself applies such a series without complaint (`git am --3way` treats an applied patch as no change), and the previewed result is the one the user gets.
- When a rebase that makes merges again fails at a merge of more than two branches, `git rebase --continue` reports success without that merge (seen with Git 2.55). **Stays:** this is Git's own result; the backup of the rebase and the reflog keep the merge.
- `git bisect` replaces ignored files at each checkout. **Stays:** Git has no option against it.
- Continuing or aborting a stopped operation can replace an ignored file that was created during the stop, and a checkout with `submodule.recurse` one inside a submodule. **Stays:** both happen inside one Git command.
- When a rebase is stopped while writing a file that the original branch also has, the abort refuses because of that file. **Stays:** the message shows Git's output with the name; after moving the file the abort works.
- Pull is not offered on a branch without commits, such as after cloning an empty repository. **Stays:** fetching and checking out the remote branch does the same.
- A command that is not waited for stays in the application's session, so systemd may end it with the application's unit (b9). **Stays:** the command outlives the application when that ends normally. Only systemd's own clean-up of the unit ends it, and a session of its own does not prevent that (tried); leaving the unit would need `systemd-run`.
- Quitting from the menu while GitHub renews a token waits five seconds, not fifteen; when GitHub takes longer, the account needs a new authorization. **Stays:** the windows close only after the shutdown and would seem to hang.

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
