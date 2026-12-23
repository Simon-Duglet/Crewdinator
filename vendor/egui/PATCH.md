# Patched egui 0.36.2

Copy of egui 0.36.2 with changes (search for "claude-factory patch") so that label text selection can cover more
than the part of a scroll area that is on screen, which the chat log needs to drag-select and Ctrl+A a long
conversation. Stock egui drops the selection as soon as one end of it scrolls out of view.

- `widgets/label.rs`: a selectable label out of view still goes through the selection while one is active.
- `widgets/hyperlink.rs`: the same for links, whose text was missing from what was copied.
- `painter.rs`: `is_hidden`, for the two above: in a pass that will be discarded (a new table asks for that) labels out
  of view still join the selection, which was dropped for want of an end otherwise.
- `widgets/text_edit/builder.rs`: read-only text (egui_commonmark's code blocks) drawn in a selection scope is selected
  and copied with the labels around it instead of on its own. The outline of the field that has the focus is
  `hyperlink_color`, not that of selected text.
- `text_selection/label_text_selection.rs`:
  - `LabelSelectionState::is_active(ctx)` and `LabelSelectionState::select_all(ctx, on)` (every label drawn while on is fully selected and copied), and `keep_selection(ctx, on)` (nothing changes or clears the selection, for while a context menu is open).
  - `LabelSelectionState::scope(ctx, id)`: a selection only covers labels drawn in the scope it began in, so a drag out of the chat log does not select the labels around it.
  - `LabelSelectionState::ends(ctx)`: the widgets holding the two ends of the selection, which a list that only lays
    out its visible rows must keep drawing. `in_scope(ctx)`: whether a scope is set.
  - The right mouse button never changes the selection.
  - The drag logic no longer clips label rects to the view, and a pointer dragged out of the scroll area counts as over the label it lines up with (but not over the indentation of a label that continues a line, where the line's other labels are).
- `text_selection/text_cursor_state.rs`: the right mouse button never changes a selection in a text field either.
- `text_selection/visuals.rs`: the highlight of a newline that starts a wrapped label (egui_commonmark's paragraph breaks) goes where the label starts, not at the left edge over the previous label's text.
- `context.rs`: `has_requested_repaint` is about a repaint wanted now, not also about one wanted later. bevy_egui draws at
  once for either, so a blinking text cursor kept the window drawing all the time; the app draws ten times a second anyway.

When bumping egui, re-apply these changes (or drop the vendor directory and the `[patch.crates-io]` entry if upstream supports it).
