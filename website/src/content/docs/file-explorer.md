---
title: File Explorer
description: Browse your filesystem without leaving Plexi.
order: 8
---

The file explorer is a built-in pane for browsing and operating on files from any Plexi context. Open it with `⌘E`.

## Opening the File Explorer

Press `⌘E`. A context has one Explorer. If it has none, one opens as a split to the right of the focused pane. If it has one, `⌘E` focuses it. A new Explorer starts at the focused terminal's current working directory, including changes made with `cd`. When there is no live terminal directory, it starts at the context root, then your home directory.

The Explorer closes only with the close-pane command. `Escape` never closes it.

## Navigation

| Action | Key |
|--------|-----|
| Move down | `j` or `↓` |
| Move up | `k` or `↑` |
| Open file / enter directory | `Enter` or `→` |
| Go up one directory | `←` |
| Back to the previous folder | `Ctrl+[` |
| Forward again | `Ctrl+]` |
| Filter this folder by name | `⌘F` |
| Search subfolders and contents | `⌘F` again |
| Show or hide hidden files | `⌘⇧.` |
| Quick Look selected item | `Space` |
| Step back | `Escape` |

`Escape` steps back one layer per press: a dialog or Quick Look, then deep search back to the folder filter, then the folder filter, then a multi-selection, then up one folder. Esc stops at your context root: there it does nothing, and the footer no longer shows the back hint. The breadcrumb, Go to Folder and `Left` can still take you above the root, and Esc keeps going up from there. `Backspace` does not change folder. While you type a filter it deletes a character.

Opening a file hands it to Plexi's file handlers: your `[file_handlers]` config, then the views that declare the file type, then the media players, then the macOS default app. The file opens beside the Explorer, in the Explorer's own window. A file outside the context is refused.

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
| Duplicate selected items | `Ctrl+D` |
| Move selected items to trash | `⌘Backspace` |

Every command is also in `⌘P` while the Explorer is focused, in the Actions button at the top of the Explorer, and in the menu on a right-click. `Ctrl+Enter` opens the same menu for the selected item, the way a right-click does. In a terminal, `Ctrl+Enter` still goes to the terminal.

| Command | Action |
|---------|--------|
| New File | Asks for a name, creates the file in the current folder and opens it. A name with no extension gets `.md`. A name that is taken is refused and nothing changes. |
| New Folder | Asks for a name and creates the folder in the current folder. |
| Go to Folder | Asks for a path. `Tab` completes folder names. |
| Duplicate | Copies the selected items beside themselves as "name copy". |
| Go Back, Go Forward | Move through the folders you visited. |
| Reveal in Finder | Show the selected items in Finder. |
| Open With Default App | Open the selected items in their default macOS apps. |
| Sort by | A submenu of the columns. Choose one again to reverse. |
| Folders on Top | Keep folders above files, or sort them in with files. |
| cd Terminal Here | Change the terminal the Explorer opened beside to this folder. |

Copy, cut, paste and duplicate never overwrite a file. When a name is taken, the new item gets the next free name.

Moving items to the Trash asks first. The items go to the real macOS Trash and Empty Trash removes them. Finder may not offer Put Back for them. To restore one, drag it out of the Trash.

File operations log success and failure details to the Plexi log.

## Search

Press `⌘F` to filter the current folder by name. The rows stay in their sort order, and you can still select several, rename and use the row menu. Press `⌘F` again, or click the hint in the search field, to search file names and file contents in every subfolder as well; your query carries over. Press `Enter` to open the highlighted match. `Escape` takes deep search back to the folder filter, and from there closes the filter.

Letters never start a search, so `j` and `k` always move the selection. Both searches are also commands in `⌘P`: Filter This Folder and Search Subfolders and Contents.

## Details Columns

The Explorer lists files in a details table. Click a column header to sort by it, and click it again to reverse. Drag a header sideways to reorder columns, and drag the right edge of a header to resize it.

The View menu shows or hides the Kind, Size, Modified, Created, Extension and Permissions columns, and toggles Folders first and Show hidden files.

Hidden files, folders first, sort order and visible columns are one setting for every Explorer. A change in one shows in the others, and new Explorers and later launches keep it. They are stored under `[explorer]` in the [config](/docs/config).

## Inspector And Quick Look

Turn the inspector on in the View menu. It shows when the pane is wide enough. Drag the divider to resize it. The inspector shows image previews, text previews for common plain-text and source files, folder information, and generic metadata for anything else.

Press `Space` to open Quick Look for the selected item without changing directory or opening a separate app. Press `Space` or `Escape` to dismiss it, or `Enter` to open the item. Audio and video files open in the Plexi media player when you press `Enter`.
