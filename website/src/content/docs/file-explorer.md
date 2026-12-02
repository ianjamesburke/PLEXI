---
title: File Explorer
description: Browse your filesystem without leaving Plexi.
order: 8
---

The file explorer is a built-in overlay for browsing and opening files from any Plexi context. Open it with `⌘E` from a terminal pane.

The layout adapts to the pane width. Narrow splits use a compact list, medium and wide panes switch to a details table, and wide panes can show an explicit inspector with preview metadata for the selected item. Press `Space` for Quick Look in any width.

## Opening the File Explorer

Press `⌘E` from any focused terminal pane. The overlay opens over your current layout. A fresh Explorer starts at the invoking terminal’s current working directory, including changes made with `cd`. When no live terminal directory is available, it falls back to the context root, then your home directory. Reopening an existing Explorer preserves its navigation state.

## Navigation

| Action | Key |
|--------|-----|
| Move down | `j` or `↓` |
| Move up | `k` or `↑` |
| Open file / enter directory | `Enter` or `→` |
| Go up one directory | `Backspace` or `←` |
| Filter by name | Type, or `⌘F` |
| Show or hide hidden files | `⌘⇧.` |
| Quick Look selected item | `Space` |
| Close | `Escape` |

Files open in the focused terminal pane. Directories are entered in place, and the overlay stays open until you press `Escape`.

## Selection And File Operations

Use `Shift+↑` and `Shift+↓` to extend the current selection, or `⌘A` to select every visible item. Mouse selection supports normal single select, `Shift` range select, and `⌘` toggle select.

| Action | Key |
|--------|-----|
| Select all visible items | `⌘A` |
| Rename selected item | `F2` |
| Copy path | `⌘⇧C` |
| Copy selected items | `⌘C` |
| Cut selected items | `⌘X` |
| Paste into current folder | `⌘V` |
| Move selected items to trash | `⌘Backspace` |

More commands are in `⌘P` while the Explorer is focused, in the Actions menu at the top of the Explorer, and on a right-click or `Ctrl+Enter` on an item.

| Command | Action |
|---------|--------|
| New File | Asks for a name, creates the file in the current folder and opens it. A name with no extension gets `.md`. A name that is taken is refused and nothing changes. |
| New Folder | Asks for a name and creates the folder in the current folder. |
| Go to Folder | Asks for a path. `Tab` completes folder names; `~` and relative paths work. |
| Reveal in Finder | Show the selected items in Finder. |
| Open With Default App | Open the selected items in their default macOS apps. |
| Sort by | Sort the list by a column; again to reverse. |
| Folders on Top | Keep folders above files, or sort them in with files. |
| cd Terminal Here | Change the terminal the Explorer opened beside to this folder. |

Moving items to trash opens a confirmation modal before changing the filesystem. File operations log success and failure details to the Plexi log.

## Search

Start typing to filter. `j` and `k` move the selection until the filter has text, so press `⌘F` first for a name that starts with one of them. Press `Escape` to exit search and return to normal navigation, or `Enter` to open the highlighted match.

## Details Columns

Medium and wide panes show a details table. Click a column header to sort by that metadata, click the same header again to reverse direction, drag the header sideways to reorder columns, and drag the right edge of a header to resize it.

The toolbar can show or hide metadata columns for kind, size, modified time, creation time, extension, permissions, and tags. The folders-on-top toggle keeps directories grouped above files. Column widths and order persist with the pane.

Hidden files, folders first, sort order and visible columns are one setting for every Explorer. A change in one shows in the others, and new Explorers and later launches keep it. They are stored under `[explorer]` in the [config](/docs/config).

## Inspector And Quick Look

Turn the inspector on in the View menu when the pane is wide enough. Drag the divider to resize it. The inspector shows image previews, text previews for common plain-text and source files, folder counts, and generic metadata.

Press `Space` to open Quick Look for the selected item without changing directory or opening a separate app. Press `Space` or `Escape` to dismiss it. Audio and video files still open through the existing Plexi media-player handoff when activated with `Enter`.
