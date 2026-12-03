Stint: 1554 (this spec); built by 1937, 1940, 1938, 1959, 1939, 1934, 1935, 1936, 1394, 1965, 1905, 1672, 1964, 1966, 1510
Status: active

# The Explorer: files without Finder

The Explorer is where a person and an agent operate files through Plexi instead of Finder. Every job below is a command with an id (`EXPLORER_COMMANDS`), so Cmd+P, the Actions menu, the row menu and the keys all run the same thing, and an agent can read the folder and selection through `plexi pane state`.

## Finder jobs

| Job in Finder | What the Explorer does | Stint |
|---|---|---|
| See a folder's files | Lists the folder off the UI thread; the header stays pinned; a very large folder does not slow every frame | 1935 Explorer listing, paste and cut run off the UI thread; 1905 Explorer: header stays pinned and search field text scales with UI size; 1964 A huge folder in the Explorer does not slow every frame |
| Open Finder in a place | Cmd+E opens one persistent Explorer per context as a right split; a second press focuses it | 1934 Explorer: Cmd+E opens one persistent right split |
| Go into a folder, back out | Enter goes in, Esc goes back one layer (dialog, Quick Look, deep search to folder filter, folder filter, multi-selection, then up a folder, stopping at the context root) | 1934 |
| Back and Forward through visited folders | Go Back and Go Forward, Ctrl+[ and Ctrl+] | 1939 Explorer: Duplicate, and back and forward through visited folders |
| Go to Folder | Asks for a path in the palette; Tab completes | 1394 Explorer v1: slash bar and intent parsers deleted |
| Open a file | Enter opens it; Open With Default App sends it to its macOS app. An open lands beside the Explorer that asked, in that Explorer's own window, whichever window is active. A file outside the context is refused, and the message says so | 1937 Commands can target the focused view: Explorer's no-input actions in Cmd+P; 1672 Explorer directory and plugin opens land in the active window, not the requester's; 1965 Explorer overhaul: fix the independent tester's findings on PR 3485 |
| Find by name | Cmd+F filters this folder by name; a second Cmd+F searches names and contents under it; Enter opens the match | 1966 Explorer: Enter opens from the filter field; 1991 Explorer search: Cmd+F filters this folder, a second Cmd+F searches subfolders and contents |
| Sort, show hidden, choose columns | Sort commands, Show / Hide Hidden Files, Folders on Top, columns; one setting for every Explorer | 1904; 1959 Actions menu submenus |
| Quick Look | Space, or the Quick Look command | 1937 |
| New Folder, new file | New Folder and New File ask for a name in the palette; a taken name is refused | 1394 |
| Rename | F2 or the Rename command | 1394; 1937 |
| Copy, Cut, Paste | Run as one job on a worker; cut works across volumes; none overwrites a name | 1935; 1510 Explorer no-overwrite follow-ups |
| Duplicate | Copies beside the original as "name copy", Ctrl+D | 1939 |
| Copy as Pathname | Copy Path, Cmd+Shift+C | 1937 |
| Move to Trash | Cmd+Backspace or the command; confirms first; the entry is visible in the Actions menu | 1938 Explorer: Actions menu and row menu run command ids |
| Show in Finder | Reveal in Finder command | 1937 |
| Right-click menu | Right-click or Ctrl+Enter opens the host Actions menu; sort choices fold into a Sort by submenu | 1940 Ctrl+Enter is the keyboard right-click; 1938; 1959 |
| cd a terminal here | Cd Terminal Here command | 1937 |
| Let an agent see what you see | Folder and selection in pane state | 1936 Agents can read the Explorer's folder and selection through pane state |

Stint 1965 Explorer overhaul: fix the independent tester's findings on PR 3485 carries fixes to the rows above and owns no job of its own.

## v1 cut line

v1 is the table. The Explorer's inspector and details columns shipped before this overhaul and are not part of the cut.

## Later

- Drag and drop between folders and panes.
- Favourite places.
- An open-with chooser. Open With Default App is the v1 answer.
- Undo for Move to Trash. It belongs to a Plexi-wide undo history, noted on stint 1201 feat(host): Plexi-wide undo history with redo and 'Undid' toasts.
- Measuring copy and cut on network volumes, the open item of stint 1510.

## Settled

- The in-Explorer `/` palette is deleted. Its jobs live in Cmd+P (stint 1394).
- View preferences live in `config.toml` under `[explorer]` (stint 1904). See `docs/CONFIG.md`.
- Cmd+E opens one persistent Explorer per context as a right split (stint 1934).
- Enter goes in and Esc goes back, up to the context root and no further. At the root with nothing left to clear, Esc does nothing and the footer drops its back hint. Breadcrumb clicks, Go to Folder, Back and Forward and the arrow keys can still leave the root, and Esc keeps going up from a folder already above it. Backspace does not navigate; with a filter open it deletes a character.
- Only Cmd+F opens search (stint 1991). The first press filters this folder's names; a second widens to subfolders and contents, keeping the query. Esc steps back one scope per press. No plain letter starts a search, so j and k always move.
- Ctrl+Enter is the keyboard right-click. It opens the same host Actions menu a right-click does (stint 1940). Terminals and text being edited keep the key.
- Explorer-only keys use Ctrl chords, such as Ctrl+D for Duplicate and Ctrl+[ and Ctrl+] for Back and Forward (`EXPLORER_KEYS`).
- Copy, paste and cut never overwrite a name. A taken name gets the next free one, and copy and cleanup act on file identity (device and inode), not on a path looked up again (stints 1496, 1506, 1510).
- Move to Trash puts items in the real Trash through `NSFileManager`, which needs no Automation permission.
