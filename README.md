# imessage-md

Export your macOS Messages history to Markdown for offline reading in
[Obsidian](https://obsidian.md): one folder per conversation, one file per year,
attachments copied beside them.

Message decoding (the `attributedBody` typedstream, tapbacks, edits, unsent
messages, replies, app and link balloons) comes from the
[`imessage-database`](https://crates.io/crates/imessage-database) crate by
ReagentX, the library behind
[imessage-exporter](https://github.com/ReagentX/imessage-exporter).

## Install

Needs Rust 1.88 or newer.

```sh
cargo install --git https://github.com/unxmaal/imessage-md
```

or from a checkout: `cargo build --release` and use `target/release/imessage-md`.

## Full Disk Access

`~/Library/Messages` and the Contacts databases are protected by macOS. Give
your terminal app Full Disk Access (System Settings > Privacy & Security >
Full Disk Access) before running `snapshot`. `export` reads only the snapshot
and needs no special access.

## Usage

Two steps. Both refuse an output path inside any git work tree.

```sh
imessage-md snapshot --out ~/Backups/messages-snapshot
imessage-md export --snapshot ~/Backups/messages-snapshot --out ~/Obsidian/Messages
```

### `snapshot --out <dir>`

Makes a consistent copy of everything the export needs, safe to run while
Messages is open:

- `chat.db` through the SQLite online backup API (handles the live WAL);
- `Attachments/` and `StickerCache/`, copying only files whose size or
  modification time changed since the last snapshot into the same directory;
- the Contacts databases, `AddressBook-v22.abcddb` and
  `Sources/*/AddressBook-v22.abcddb`, also through the backup API.

`--messages` and `--address-book` point it at other source directories.

Before copying files it prints how many attachments are on disk, in iCloud
only, or missing for another reason (link-preview thumbnails are not counted).

### `export --snapshot <dir> --out <vault dir>`

Writes Markdown from the snapshot and never touches the live databases.
Times are in the local time zone; `--utc` renders UTC instead. At the end it
prints a summary: conversations, messages, year files written or unchanged,
attachments copied, already present, in iCloud only or missing, unresolved handles, and
messages that belong to no conversation.

Run it again on a newer snapshot and it rewrites only year files whose content
changed and copies only attachments that are not already in the vault. The
same snapshot always produces byte-identical files.

## Output layout

```
<vault>/
  .imessage-md-state.tsv        chat guid -> folder name, keeps names stable
  Alice Example/
    2023.md
    2024.md
    attachments/
      1234-IMG_0001.HEIC
      1240-report.pdf
  Trip/
    2024.md
  _unfiled/
    +15550109999/
      2017.md
```

- A conversation folder is named after the group's name, or the contact names
  of its participants (phone numbers and emails resolved through Contacts;
  unknown handles show as themselves). Names are made filesystem-safe and
  disambiguated with ` (2)`, ` (3)`. Once chosen, a folder keeps its name even
  if a contact is renamed later; the mapping lives in the state file.
- Chats that Messages split across iMessage, SMS and RCS for the same people
  are merged into one conversation, as imessage-exporter does.
- Messages whose chat row is gone (Messages sometimes deletes a chat but
  leaves its messages; imessage-exporter calls them orphaned) are not dropped.
  An ordinary message whose handle has exactly one one-to-one conversation goes
  into it. Everything else, including group membership events of deleted
  groups, goes to `_unfiled/<name or handle>/` with the same layout
  (`_unfiled/Unknown/` when there is no handle). Orphan tapbacks attach to
  their parent wherever it is. The summary counts each destination and any
  skips with their reason.
- Each year file starts with YAML frontmatter: `title`, `group_name` (for
  named groups), `year`, `service`, `chat_guids`, `participants` (name and
  handle) and `messages`.
- Messages sit under `## YYYY-MM-DD` headings as `**Name** HH:MM` followed by
  the text. Your own messages are `Me`.
- Tapbacks appear under the message they react to (`*Reactions: ❤️ Bob*`),
  replies quote their parent (`> Replying to **Me**: ...`), edits show
  `*(edited; was: "...")*`, unsent messages and group changes appear as italic
  event lines, link previews as Markdown links.
- Images and videos are embedded (`![[attachments/x.jpg]]`), other files linked
  (`[[attachments/x.pdf]]`). HEIC is copied as-is; Obsidian on macOS shows it.
- Attachments that are in iCloud only appear as
  `*in iCloud, not downloaded: name*`; any other absent file as
  `*missing attachment: name*`. Both are counted and never stop the export.

## Attachments in iCloud

With Messages in iCloud, a Mac keeps the message history but not every
attachment file. An attachment whose `transfer_state` is 0 in `chat.db` has
not been downloaded; one at 5 is on disk. On the first machine measured, 0
accounted for 92% of attachments and was spread over every year, not just old
ones. These are local observations; Apple does not document the column.

To bring files back before a snapshot:

- System Settings, your Apple Account, iCloud, Messages, Sync Now. Apple does
  not document that this downloads attachments, but on the first machine
  measured it took them from 8% to 98% downloaded (1.9 GB to 26 GB) in about
  an hour. It is done when the count of `transfer_state` 0 stops falling:
  `sqlite3 -readonly ~/Library/Messages/chat.db "select transfer_state, count(*) from attachment group by 1"`
- Per conversation instead: Messages, select a conversation, click the Info
  button, then Download at the bottom.
  ([Apple](https://support.apple.com/en-md/guide/messages/icht02671c2f/14.0/mac/15.0),
  [imessage-exporter FAQ](https://github.com/ReagentX/imessage-exporter/blob/develop/docs/faq.md))
- Then run `snapshot` again; only new files are copied. Make sure the disk has
  room: attachments can be many times the size of `chat.db`.

Avoid deleting attachments on the Mac to make room: users report it can remove
them from iCloud and your other devices too. A Keep Messages setting other
than Forever deletes old conversations with their attachments.

## Privacy

This repository is public, and message content never enters it.

- Both commands refuse an output path (and `export` a snapshot path) inside
  any git work tree.
- Tests build a tiny synthetic `chat.db` and Contacts database at run time.
  No real messages, handles, names or snapshots are committed.
- Nothing is sent anywhere; the tool only reads local files and writes the
  snapshot and vault you name.

## License

MIT
