# Patched egui_commonmark_backend 0.25.0

Copy of egui_commonmark_backend 0.25.0 with these changes (search for "claude-factory patch"):

- `elements.rs`, `number_point`: the number of a list item is a label as wide as it needs. Stock paints it in the width
  of four spaces, so a chat message showed "10." as "0.", and a copy left the numbers out.
- `elements.rs`, `newline`: the empty row between two blocks is about half as high as one with text, not a whole blank line.
- `misc.rs`, `Style::to_richtext`: bold text and headings use the family of the `Heading` text style (stock only changes their
  colour), and lines are apart by `spacing.extra_text_line_spacing`, which stock ignores for rich text.

When bumping egui_commonmark, re-apply them (or drop the directory and its `[patch.crates-io]` entry if upstream does it).
