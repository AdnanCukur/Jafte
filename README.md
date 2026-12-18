<p align="center"><img src="assets/icon-256.png" width="128" alt="jafte icon"></p>

# jafte

**Jafte is just a fucking text editor.** Minimal, fast, no bloat, zero config.

![jafte with a 1 GB CSV open](assets/screenshot.png)

## Why?

I got tired of slow native text editors that take forever to open a 1 GB CSV
file. The fast ones I found were either paid, bloated, ad-infested, huge, or
needed work to debloat and make minimal. Jafte is 8 MB installed, has no
config, and is just a text editor.

## How fast

A 1 GB CSV (11 million lines) on an M3 Pro:

| | |
|---|---|
| Open and show it | ~10 ms |
| Jump to the last line | instant |
| Search the whole file | 10–60 ms |
| Save after editing a row | under 1 s, in the background |
| Memory | ~115 MB, regardless of file size |

It never loads the whole file into memory. The file is memory-mapped, edits
sit on top of it, and line numbers are counted in the background on all cores.

## Install

```sh
./bundle.sh
cp -r dist/jafte.app /Applications/
```

Or just `cargo run --release -- some-huge-file.csv`.

## Keys

| | |
|---|---|
| ⌘N | New file |
| ⌘O, or drop files | Open (each file in its own tab) |
| ⌘W | Close tab |
| ⌃Tab / ⌃⇧Tab, ⇧⌘] / ⇧⌘[ | Next / previous tab |
| ⌘1…⌘8, ⌘9 | Go to tab, last tab |
| ⌘S / ⇧⌘S | Save / Save As |
| ⌘F, Enter / ⇧Enter | Find next / previous |
| ⌘L | Go to line |
| ⌘Z / ⇧⌘Z | Undo / redo |
| ⌘A ⌘C ⌘X ⌘V | The usual |

That's it.

## License

MIT
