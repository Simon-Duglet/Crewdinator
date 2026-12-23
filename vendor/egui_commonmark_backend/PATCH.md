# Patched egui_commonmark_backend 0.25.0

Copy of egui_commonmark_backend 0.25.0 with one change (search for "claude-factory patch"):

- `elements.rs`, `number_point`: the number of a list item is a label as wide as it needs. Stock paints it in the width
  of four spaces, so a chat message showed "10." as "0.", and a copy left the numbers out.

When bumping egui_commonmark, re-apply it (or drop the directory and its `[patch.crates-io]` entry if upstream does it).
